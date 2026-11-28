//! 整理：episode → memory（调模型提炼）+ 懒触发。
//!
//! 触发逻辑（不常驻、不定时）：
//!   任何 memory 命令启动时调用 `maybe_trigger`：
//!     - 没有 pending episode       → 什么都不做
//!     - 今天已经整理过             → 什么都不做
//!     - 1 小时内失败过             → 什么都不做
//!     - 已有别的进程在整理         → 什么都不做
//!   否则 spawn 一个 detached 子进程跑 `_consolidate_bg`，父进程立即返回。

use anyhow::{anyhow, Result};
use serde_json::json;
use std::path::Path;
use std::process::{Command, Stdio};

use crate::db::{now_iso, same_utc_day, Db};

/// 一次整理最多处理多少个 episode（防止一次跑太久）
const EPISODE_BATCH: i64 = 20;
/// 单个 episode 送进模型的最大字符数（超了截断）
const EPISODE_MAX_CHARS: usize = 12_000;

pub struct LlmConfig {
    pub base_url: String,
    /// 多个 key 轮换，减少单 key 限流
    pub api_keys: Vec<String>,
    pub model: String,
}

impl LlmConfig {
    pub fn from_env() -> Result<Self> {
        let base_url = std::env::var("MEMORY_API_BASE")
            .or_else(|_| std::env::var("GLM_API_BASE"))
            .unwrap_or_else(|_| "https://ark.cn-beijing.volces.com/api/v3".to_string());

        // 优先 MEMORY_API_KEYS / GLM_API_KEYS（逗号或换行分隔），退回单 key
        let raw = std::env::var("MEMORY_API_KEYS")
            .or_else(|_| std::env::var("GLM_API_KEYS"))
            .or_else(|_| std::env::var("MEMORY_API_KEY"))
            .or_else(|_| std::env::var("GLM_API_KEY"))
            .map_err(|_| anyhow!("没找到 API key：设 MEMORY_API_KEY 或 GLM_API_KEY"))?;

        let api_keys: Vec<String> = raw
            .split(|c| c == ',' || c == '\n' || c == ';')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if api_keys.is_empty() {
            return Err(anyhow!("API key 为空"));
        }

        // 火山方舟的模型名（也可填推理接入点 ID，形如 ep-xxxxx）
        let model = std::env::var("MEMORY_CHAT_MODEL")
            .or_else(|_| std::env::var("MEMORY_MODEL"))
            .unwrap_or_else(|_| "doubao-1-5-lite-32k-250115".to_string());
        Ok(Self {
            base_url,
            api_keys,
            model,
        })
    }
}

static KEY_ROTATE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// 从 key 池里轮换取一个（chat 和 embedding 共用）。
pub fn next_key(keys: &[String]) -> &str {
    if keys.is_empty() {
        return "";
    }
    let i = KEY_ROTATE.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % keys.len();
    &keys[i]
}

fn next_key_cfg<'a>(cfg: &'a LlmConfig) -> &'a str {
    next_key(&cfg.api_keys)
}

/// 清理模型输出：去掉 markdown 代码块包裹和前导客套话。
fn clean_output(s: &str) -> String {
    let s = s.trim();
    // ```xxx ... ```
    if let Some(start) = s.find("```") {
        let rest = &s[start + 3..];
        let rest = rest.split_once('\n').map(|(_, b)| b).unwrap_or(rest);
        if let Some(end) = rest.rfind("```") {
            return rest[..end].trim().to_string();
        }
        return rest.trim().to_string();
    }
    s.to_string()
}

const PROMPT_SYSTEM: &str = "你是一个记忆提炼器。从给定的文本里抽取值得长期保存的信息。\n\
只输出结果，不要解释。";

const PROMPT_RULES: &str = r#"规则：
1. **一条只讲一件事**。不同话题必须分成多条，绝不合并。
2. 每条不超过 60 字。超过就说明你把几件事塞一起了，拆开。
3. 只提炼确定的、以后可能用得上：事实、决定、偏好、踩坑经验、关键配置。
4. 不提炼：寒暄、过程性讨论、临时状态、说完就过期的东西。
5. 每条独立可读，不用「这个」「那个」「上面提到的」指代。
6. 只输出结果行。不要解释、不要序号、不要 markdown、不要引号。

输出格式（每行一条）：
<重要度1-5>|<标签,逗号分隔>|<完整句子>

重要度：
5 = 项目方向、不可逆决定、血泪教训
4 = 关键配置、明确偏好、踩过的坑
3 = 一般事实、约定
2 = 边缘细节

示例：
输入：
用户：记忆库用 Rust 写，不需要媒体处理。
用户：数据模型是一切皆记忆，图片录音算附件。
用户：整理放后台，每次调 CLI 检查今天整理没。
用户：数据库不要放具体项目标签，这是模板。

输出：
5|技术选型|记忆库用 Rust 写，不做媒体处理
5|数据模型|一切皆记忆，记忆即文本，图片录音算附件
4|整理机制|整理在后台异步跑，每次调 CLI 时检查今天是否整理过
4|项目定位|数据库不放具体项目标签，留作模板二次开发

如果整段都不值得记，只输出 NONE。"#;

/// 调一次模型，返回提炼出的 (重要度, 标签, 内容) 列表。
fn extract(cfg: &LlmConfig, content: &str) -> Result<Vec<(i64, Option<String>, String)>> {
    let text = truncate_chars(content, EPISODE_MAX_CHARS);
    let user = format!("{}\n\n---\n\n以下是需要提炼的文本：\n\n{}", PROMPT_RULES, text);

    let body = json!({
        "model": cfg.model,
        "messages": [
            {"role": "system", "content": PROMPT_SYSTEM},
            {"role": "user", "content": user}
        ],
        "temperature": 0.3,
        "max_tokens": 2000,
        "thinking": {"type": "disabled"}
    });

    let url = format!("{}/chat/completions", cfg.base_url.trim_end_matches('/'));

    // 429 / 5xx 换 key 重试；401/403 余额或鉴权问题不重试
    let mut last_err = String::new();
    for attempt in 0..3u32 {
        let key = next_key_cfg(cfg);
        let r = ureq::post(&url)
            .set("Authorization", &format!("Bearer {key}"))
            .set("Content-Type", "application/json")
            .timeout(std::time::Duration::from_secs(90))
            .send_json(body.clone());

        match r {
            Ok(resp) => {
                let v: serde_json::Value = resp
                    .into_json()
                    .map_err(|e| anyhow!("响应不是 JSON：{e}"))?;
                let text = v["choices"][0]["message"]["content"]
                    .as_str()
                    .ok_or_else(|| anyhow!("响应里没有 content：{}", v))?;
                return Ok(parse_extracted(&clean_output(text)));
            }
            Err(ureq::Error::Status(code, resp)) => {
                let body_txt = resp.into_string().unwrap_or_default();
                last_err = format!("HTTP {code}: {}", body_txt.chars().take(200).collect::<String>());
                let retryable = code == 429 || (500..600).contains(&code);
                if !retryable {
                    return Err(anyhow!("{last_err}"));
                }
                std::thread::sleep(std::time::Duration::from_secs(2 + attempt as u64 * 2));
            }
            Err(e) => {
                last_err = format!("{e}");
                std::thread::sleep(std::time::Duration::from_secs(2));
            }
        }
    }
    Err(anyhow!("重试 3 次仍失败：{last_err}"))
}

fn parse_extracted(text: &str) -> Vec<(i64, Option<String>, String)> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.eq_ignore_ascii_case("NONE") {
            continue;
        }
        // 去掉可能的 markdown 列表符号
        let line = line
            .trim_start_matches(|c: char| matches!(c, '-' | '*' | '•' | ' '))
            .trim();
        let parts: Vec<&str> = line.split('|').collect();
        if parts.len() < 3 {
            continue;
        }
        let importance = parts[0].trim().parse::<i64>().unwrap_or(3).clamp(1, 5);
        let tags = parts[1].trim();
        let content = parts[2..].join("|").trim().to_string();
        if content.is_empty() {
            continue;
        }
        let tags_opt = if tags.is_empty() {
            None
        } else {
            Some(tags.to_string())
        };
        out.push((importance, tags_opt, content));
    }
    out
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push_str("\n…（已截断）");
    out
}

/// 两句话的字符 bigram Jaccard 相似度（0~1）。
/// 用于**同一批**提炼结果的去重——不依赖网络，也不会因 API 失败而静默失效。
fn jaccard(a: &str, b: &str) -> f64 {
    use std::collections::HashSet;
    let grams = |s: &str| -> HashSet<String> {
        let chars: Vec<char> = s
            .chars()
            .filter(|c| !c.is_whitespace() && !matches!(c, '，' | '。' | '、' | '；' | '：' | ',' | '.' | ';' | ':'))
            .collect();
        chars.windows(2).map(|w| w.iter().collect::<String>()).collect()
    };
    let sa = grams(a);
    let sb = grams(b);
    if sa.is_empty() || sb.is_empty() {
        return 0.0;
    }
    let inter = sa.intersection(&sb).count() as f64;
    let union = sa.union(&sb).count() as f64;
    inter / union
}

/// 语义去重用的上下文
pub struct Dedup<'a> {
    pub cfg: &'a crate::embed::EmbedConfig,
    pub keys: &'a [String],
    /// 相似度阈值，超过就认为重复
    pub threshold: f32,
}

impl<'a> Dedup<'a> {
    /// 在库里找语义重复的记忆，找到返回 id
    fn find(&self, db: &Db, content: &str) -> Option<i64> {
        let v = crate::embed::embed(self.cfg, self.keys, content).ok()?;
        let vecs = db.memory_vectors().ok()?;
        let mut best: Option<(i64, f32)> = None;
        for (id, bytes) in vecs {
            let cos = crate::embed::cosine(&v, &crate::embed::from_bytes(&bytes));
            if cos >= self.threshold && best.map_or(true, |(_, b)| cos > b) {
                best = Some((id, cos));
            }
        }
        best.map(|(id, _)| id)
    }
}

/// 真正跑整理。`db` 已经被调用方打开并抢到锁。
pub fn run(db: &Db, cfg: &LlmConfig, dedup: Option<&Dedup>, verbose: bool) -> Result<usize> {
    let episodes = db.episode_pending(EPISODE_BATCH)?;
    if episodes.is_empty() {
        return Ok(0);
    }

    let mut written = 0usize;
    let mut errors: Vec<String> = Vec::new();
    /// 本批已写入的 (内容, id)，用于批内去重
    let mut batch: Vec<(String, i64)> = Vec::new();

    for ep in &episodes {
        // 先占位：立刻标成 processing，避免后台整理和手动整理并发时
        // 都读到同一条 pending（LLM 调用有 2~5 秒窗口）
        if db.episode_mark(ep.id, "processing").is_err() {
            continue;
        }
        match extract(cfg, &ep.content) {
            Ok(items) => {
                for (importance, tags, content) in items {
                    // 完全相同的跳过，改为提升已有条目的权重
                    if let Some(existing) = db.memory_find_same(&content)? {
                        db.memory_bump_importance(existing, 1)?;
                        if verbose {
                            eprintln!("  跳过重复（提升 #{}）", existing);
                        }
                        continue;
                    }
                    // 批内重复（不同 episode 或同一段里 LLM 自己重复了）
                    if let Some((_, id)) = batch
                        .iter()
                        .find(|(prev, _)| jaccard(prev, &content) >= 0.7)
                    {
                        db.memory_bump_importance(*id, 1)?;
                        if verbose {
                            eprintln!("  批内重复（提升 #{}）：{}", id, content);
                        }
                        continue;
                    }

                    // 语义重复也跳过（措辞不同但意思一样）
                    if let Some(d) = dedup {
                        if let Some(existing) = d.find(db, &content) {
                            db.memory_bump_importance(existing, 1)?;
                            if verbose {
                                eprintln!("  语义重复（提升 #{}）：{}", existing, content);
                            }
                            continue;
                        }
                    }
                    let id = db.memory_add(&content, tags.as_deref(), importance, Some(ep.id))?;
                    // 新记忆立刻算向量，供本次整理后续条目去重
                    if let Some(d) = dedup {
                        if let Ok(v) = crate::embed::embed(d.cfg, d.keys, &content) {
                            let _ = db.memory_set_vector(id, &crate::embed::to_bytes(&v));
                        }
                    }
                    batch.push((content.clone(), id));
                    written += 1;
                    if verbose {
                        eprintln!("  + #{} [{}] {}", id, importance, content);
                    }
                }
                db.episode_mark(ep.id, "consolidated")?;
            }
            Err(e) => {
                errors.push(format!("episode #{}: {e}", ep.id));
                // 失败退回 pending，下次重试
                let _ = db.episode_mark(ep.id, "pending");
            }
        }
    }

    let now = now_iso();
    db.meta_set("last_attempt_at", &now)?;
    if errors.is_empty() {
        db.meta_set("last_consolidated_at", &now)?;
        db.meta_set("last_error", "")?;
    } else {
        db.meta_set("last_error", &errors.join("; "))?;
    }

    Ok(written)
}

/// 懒触发：在任意命令启动时调用，必要时起后台子进程。
///
/// 设计目标是「零打扰」：
///   - 检查只用 meta 表两次查询（微秒级）
///   - 触发用 spawn 不 wait，父进程立刻继续
pub fn maybe_trigger(db: &Db, data_dir: &Path) {
    // 测试时可设 MEMORY_NO_AUTO=1 关掉自动整理
    if std::env::var("MEMORY_NO_AUTO").map(|v| v == "1").unwrap_or(false) {
        return;
    }
    // 1) 有活干吗
    match db.pending_count() {
        Ok(0) | Err(_) => return,
        Ok(_) => {}
    }

    // 2) 今天整理过吗
    if let Some(last) = db.meta_get("last_consolidated_at") {
        if !last.is_empty() && same_utc_day(&last, &now_iso()) {
            return;
        }
    }

    // 3) 最近失败过吗（1 小时冷却）
    if let Some(last_err_at) = db.meta_get("last_attempt_at") {
        if !last_err_at.is_empty() {
            let err = db.meta_get("last_error").unwrap_or_default();
            if !err.is_empty() {
                let elapsed = crate::db::parse_iso(&now_iso()) - crate::db::parse_iso(&last_err_at);
                if elapsed.as_seconds_f64() < 3600.0 {
                    return;
                }
            }
        }
    }

    // 4) 已有进程在跑吗
    if db.lock_held().unwrap_or(true) {
        return;
    }

    // 5) 起后台子进程（不等待）
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let mut cmd = Command::new(exe);
    cmd.arg("_consolidate_bg")
        .arg("--data")
        .arg(data_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        cmd.creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS);
    }

    let _ = cmd.spawn();
}
