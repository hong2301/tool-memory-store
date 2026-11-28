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
    pub fn from_config(c: &crate::config::Config) -> Result<Self> {
        if !c.has_keys() {
            return Err(anyhow!(
                "没配 API key：在 <数据目录>/config.json 的 api_keys，或设 MEMORY_API_KEYS"
            ));
        }
        Ok(Self {
            base_url: c.api_base.clone(),
            api_keys: c.api_keys.clone(),
            model: c.chat_model.clone(),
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

/// 让模型判断每条新记忆该怎么处理（新增 / 合并 / 覆盖 / 丢弃）。
/// 一条记忆操作
#[derive(Debug)]
enum Op {
    New(String),
    Merge(i64, String),
    Update(i64, String),
    Skip,
}

const MERGE_PROMPT: &str = r#"下面是对比：新提炼出的记忆 vs 库里已有的相似记忆。

对每一条新记忆，判断怎么处理：

NEW    : 库里那条讲的是别的事，直接新增
MERGE  : 和旧的是同一件事的不同方面/细节，合并成一条更完整的
UPDATE : 旧的那条过时或不准确了，用新的替换
SKIP   : 新的不如旧的准确，丢掉

输出格式（每行一条，不要序号、不要解释）：
<操作>|<旧记忆id，NEW 时写 ->|<最终内容>

新记忆：
{NEW}

库里相似记忆：
{OLD}"#;

fn plan_ops(
    cfg: &LlmConfig,
    new_items: &[(i64, Option<String>, String)],
    old_items: &[(i64, String)],
) -> Result<Vec<Op>> {
    let new_list: String = new_items
        .iter()
        .enumerate()
        .map(|(i, (_, _, c))| format!("{}. {}", i + 1, c))
        .collect::<Vec<_>>()
        .join("
");
    let old_list: String = old_items
        .iter()
        .map(|(id, c)| format!("#{} {}", id, c))
        .collect::<Vec<_>>()
        .join("
");

    let user = MERGE_PROMPT
        .replace("{NEW}", &new_list)
        .replace("{OLD}", &old_list);

    let body = serde_json::json!({
        "model": cfg.model,
        "messages": [
            {"role": "system", "content": "你在整理一份长期记忆库，只输出结果行。"},
            {"role": "user", "content": user}
        ],
        "temperature": 0.2,
        "max_tokens": 1500,
        "thinking": {"type": "disabled"}
    });

    let url = format!("{}/chat/completions", cfg.base_url.trim_end_matches('/'));
    let mut last_err = String::new();
    for attempt in 0..3u32 {
        let key = next_key_cfg(cfg);
        let r = ureq::post(&url)
            .set("Authorization", &format!("Bearer {key}"))
            .set("Content-Type", "application/json")
            .timeout(std::time::Duration::from_secs(60))
            .send_json(body.clone());
        match r {
            Ok(resp) => {
                let v: serde_json::Value =
                    resp.into_json().map_err(|e| anyhow!("响应不是 JSON：{e}"))?;
                let text = v["choices"][0]["message"]["content"]
                    .as_str()
                    .ok_or_else(|| anyhow!("没有 content"))?;
                return Ok(parse_ops(text));
            }
            Err(ureq::Error::Status(code, resp)) => {
                let b = resp.into_string().unwrap_or_default();
                last_err = format!("HTTP {code}: {}", b.chars().take(120).collect::<String>());
                if !(code == 429 || (500..600).contains(&code)) {
                    return Err(anyhow!("{last_err}"));
                }
                std::thread::sleep(std::time::Duration::from_secs(2 + attempt as u64));
            }
            Err(e) => {
                last_err = format!("{e}");
                std::thread::sleep(std::time::Duration::from_secs(2));
            }
        }
    }
    Err(anyhow!("判断失败：{last_err}"))
}

fn parse_ops(text: &str) -> Vec<Op> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line
            .trim_start_matches(|c: char| matches!(c, '-' | '*' | '•' | ' '))
            .trim();
        if line.is_empty() {
            continue;
        }
        let parts: Vec<&str> = line.split('|').collect();
        if parts.len() < 3 {
            continue;
        }
        let kind = parts[0].trim().to_uppercase();
        let id_part = parts[1].trim();
        let content = parts[2..].join("|").trim().to_string();
        if content.is_empty() {
            continue;
        }
        let id = id_part.trim_start_matches('#').parse::<i64>().ok();
        match (kind.as_str(), id) {
            ("NEW", _) => out.push(Op::New(content)),
            ("MERGE", Some(i)) => out.push(Op::Merge(i, content)),
            ("UPDATE", Some(i)) => out.push(Op::Update(i, content)),
            ("SKIP", _) => out.push(Op::Skip),
            _ => {}
        }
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
    // 本批已写入的 (内容, id)，用于批内去重
    let mut batch: Vec<(String, i64)> = Vec::new();

    // ── 先把整批标成 processing（防并发重复处理）
    let mut claimed: Vec<i64> = Vec::new();
    for ep in &episodes {
        if db.episode_mark(ep.id, "processing").is_ok() {
            claimed.push(ep.id);
        }
    }
    if claimed.is_empty() {
        return Ok(0);
    }

    // ── 合并成一段再提炼
    //
    // 逐条提炼看不到前因后果，模型分不清「过程」和「结论」，
    // 会把「你看到我鼠标了吗」这种一问一答也记成事实。
    // 整批拼起来才能判断哪句是结论。
    let mut combined = String::new();
    for ep in &episodes {
        if !claimed.contains(&ep.id) {
            continue;
        }
        let body = ep.content.trim();
        if body.is_empty() {
            continue;
        }
        if combined.chars().count() + body.chars().count() > EPISODE_MAX_CHARS {
            break;
        }
        combined.push_str("
---
");
        combined.push_str(body);
    }
    let combined = combined.trim().to_string();

    if combined.is_empty() {
        for id in &claimed {
            let _ = db.episode_mark(*id, "consolidated");
        }
        return Ok(0);
    }

    match extract(cfg, &combined) {
        Ok(mut items) => {
            // ── 记忆改进：找出和新内容相关的旧记忆，让模型判断 MERGE/UPDATE/NEW
            if let Some(d) = dedup {
                let mut relate: Vec<(i64, String)> = Vec::new();
                for (_, _, content) in &items {
                    if let Some(v) = crate::embed::embed(d.cfg, d.keys, content).ok() {
                        for (id, bytes) in db.memory_vectors().unwrap_or_default() {
                            let cos = crate::embed::cosine(&v, &crate::embed::from_bytes(&bytes));
                            if cos >= 0.75 && !relate.iter().any(|(i, _)| *i == id) {
                                if let Ok(Some(m)) = db.memory_get(id) {
                                    relate.push((id, m.content));
                                }
                            }
                        }
                    }
                }
                if !relate.is_empty() {
                    match plan_ops(cfg, &items, &relate) {
                        Ok(ops) => {
                            if verbose {
                                eprintln!("  发现 {} 条相关旧记忆，模型判断：{} 个操作", relate.len(), ops.len());
                            }
                            for op in ops {
                                match op {
                                    Op::New(c) => {
                                        // 用 c 替换掉同名的新条目内容
                                        if let Some(slot) = items.iter_mut().find(|(_, _, x)| *x == c) {
                                            slot.2 = c;
                                        }
                                    }
                                    Op::Merge(id, merged) => {
                                        db.memory_update(id, &merged)?;
                                        db.memory_bump_importance(id, 1)?;
                                        if let Some(d) = dedup {
                                            if let Ok(v) = crate::embed::embed(d.cfg, d.keys, &merged) {
                                                let _ = db.memory_set_vector(id, &crate::embed::to_bytes(&v));
                                            }
                                        }
                                        // 从待写列表里去掉对应的新条目
                                        items.retain(|(_, _, c)| !merged.contains(c.as_str()) || *c == merged);
                                        if verbose {
                                            eprintln!("  合并 → #{}: {}", id, merged);
                                        }
                                    }
                                    Op::Update(id, updated) => {
                                        db.memory_update(id, &updated)?;
                                        if let Some(d) = dedup {
                                            if let Ok(v) = crate::embed::embed(d.cfg, d.keys, &updated) {
                                                let _ = db.memory_set_vector(id, &crate::embed::to_bytes(&v));
                                            }
                                        }
                                        items.retain(|(_, _, c)| !updated.contains(c.as_str()) || *c == updated);
                                        if verbose {
                                            eprintln!("  覆盖 #{}: {}", id, updated);
                                        }
                                    }
                                    Op::Skip => {
                                        if verbose {
                                            eprintln!("  丢弃（旧的更准）");
                                        }
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            if verbose {
                                eprintln!("  判断失败（跳过改进，只新增）：{e}");
                            }
                        }
                    }
                }
            }

            for (importance, tags, content) in items {
                // 完全相同的跳过，改为提升已有条目的权重
                if let Some(existing) = db.memory_find_same(&content)? {
                    db.memory_bump_importance(existing, 1)?;
                    if verbose {
                        eprintln!("  跳过重复（提升 #{}）", existing);
                    }
                    continue;
                }
                // 批内重复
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
                // 语义重复
                if let Some(d) = dedup {
                    if let Some(existing) = d.find(db, &content) {
                        db.memory_bump_importance(existing, 1)?;
                        if verbose {
                            eprintln!("  语义重复（提升 #{}）：{}", existing, content);
                        }
                        continue;
                    }
                }
                let id = db.memory_add(&content, tags.as_deref(), importance, None)?;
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
            for id in &claimed {
                let _ = db.episode_mark(*id, "consolidated");
            }
        }
        Err(e) => {
            errors.push(format!("batch({} 条): {e}", claimed.len()));
            for id in &claimed {
                let _ = db.episode_mark(*id, "pending");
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
