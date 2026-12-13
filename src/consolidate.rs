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

use crate::db::{now_iso, same_utc_day, Db, NewMemory};

/// 一次整理最多处理多少个 episode（防止一次跑太久）
const EPISODE_BATCH: i64 = 20;
/// 一次 `run` 最多连续消化多少批（每批 EPISODE_BATCH 条）
const MAX_BATCHES_PER_RUN: usize = 10;
/// pending 超过这个数就不再「一天一次」，改成每 BACKLOG_RETRY_SECS 拉起一次
const BIG_BACKLOG: i64 = 200;
/// 积压状态下的触发冷却（秒）
const BACKLOG_RETRY_SECS: f64 = 1800.0;
/// 单个 episode 送进模型的最大字符数（超了截断）
const EPISODE_MAX_CHARS: usize = 12_000;

/// 单次 run 的批数上限，可用 MEMORY_MAX_BATCHES 覆盖（调试/补积压时用）
fn max_batches() -> usize {
    std::env::var("MEMORY_MAX_BATCHES")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(MAX_BATCHES_PER_RUN)
}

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
6. **写了变化就保留变化**。文本里出现「以前…现在…」「不再…了」「开始…了」这类转变，
   要把转变本身写进去：「以前不爱吃苹果，现在爱吃了」。只写结论会丢掉来路。
   但如果是路径/账号/参数这类配置变了，只写新值，旧值写进去会误导。
7. 只输出结果行。不要解释、不要序号、不要 markdown、不要引号。

输出格式（每行一条）：
<重要度1-5>|<类型>|<标签,逗号分隔>|<完整句子>

重要度：
5 = 项目方向、不可逆决定、血泪教训
4 = 关键配置、明确偏好、踩过的坑
3 = 一般事实、约定
2 = 边缘细节

类型（只能从下面六个里挑一个，写不进去就选 fact）：
fact       客观事实、可验证的信息
preference 偏好、习惯、口味、喜好
decision   定下来的决定、约定、规矩
event      某个时间点发生的事
config     参数、路径、账号、工具用法
relation   人物关系、称呼、归属

示例：
输入：
用户：记忆库用 Rust 写，不需要媒体处理。
用户：数据模型是一切皆记忆，图片录音算附件。
用户：整理放后台，每次调 CLI 检查今天整理没。
用户：数据库不要放具体项目标签，这是模板。

输出：
5|config|技术选型|记忆库用 Rust 写，不做媒体处理
5|fact|数据模型|一切皆记忆，记忆即文本，图片录音算附件
4|config|整理机制|整理在后台异步跑，每次调 CLI 时检查今天是否整理过
4|decision|项目定位|数据库不放具体项目标签，留作模板二次开发

如果整段都不值得记，只输出 NONE。"#;

/// 日记整理的 prompt。
///
/// 和聊天整理的区别：
///   · 输入是主人写的第一人称日记（主人保证质量，不在这里做人称检测/转换）
///   · 提炼的本质是「事件 → 特征」：今天做了什么 → 我是什么样
///   · 重要度只给 4 和 5 两档（见谓词），保 5 的稀缺性
const DIARY_SYSTEM: &str = "你是一个记忆提炼器。从日记里提炼出这只猫自己的、持久的特征。
只输出结果，不要解释。";

const DIARY_RULES: &str = r#"规则：
1. 输入是主人以第一人称写的日记，讲的是同一只猫。
2. 提炼「事件 → 特征」：今天做了什么 → 我是什么样的人/猫。
   例：「我今天在纸箱里睡了一下午」→「我喜欢纸箱，能睡一下午」
3. 只保留会一直成立的。一次性的事（今天吃了什么、今天去了哪）不记。
4. 保留具体细节——「叫都叫不动」比「喜欢纸箱」有味道得多。
5. 整篇一起看，注意上下文。不要逐句提炼，那样会失真。
   例：「今天躲在床底下一整天」单看会变成「我喜欢床底」，
   但如果前后文写着「家里来了客人」，就该是「有客人我会躲起来」。
6. **写了变化就保留变化**。日记里出现「以前…现在…」「不再…」「开始…了」
   这类转变，要把转变本身提炼出来，不要只记当前状态。
   例：「我不太去纸箱睡了，现在喜欢趴腿上」
   →「我以前爱睡纸箱，现在更喜欢趴在泰运长临腿上」
   转变本身也是灵魂的一部分，丢了就只剩一个没有来路的现状。
7. 一条只讲一件事，不超过 60 字。
8. 每条独立可读，不用「这个」「那个」指代。

输出格式（每行一条）：
<重要度 4 或 5>|<类型>|<标签,逗号分隔>|<完整句子>

重要度只有两档：
5 = 核心特征：不会变的（毛色、品种、生日），或反复出现的（最突出的性格、最固定的习惯）
4 = 其他持久特征：会变但慢的，或只出现过一两次的（喜欢某个玩具、怕某种声音、跟谁更亲近）

类型（只能从下面三个里挑）：
preference 喜好、习惯、怕的东西
fact       自身特征：外貌、品种、生日、身体
relation   跟谁亲近、跟谁疏远、怎么相处
（日记里的一次性事件本来就不记，所以没有 event）

底线：不低于 4。

示例：
输入：
2026-11-20
我今天又在纸箱里睡了整个下午，叫都叫不动。晚上泰运长临煮了鸡胸肉，我吃得特别快。
2026-11-22
家里来了客人，我躲在床底下待了一整天。客人走了才敢出来。

输出：
5|preference|习惯|我喜欢纸箱，能在里面睡一下午，叫都叫不动
4|preference|饮食|我喜欢鸡胸肉，吃得很快
5|preference|性格|有客人来我会躲起来，等客人走了才出来

如果整篇都不值得记，只输出 NONE。"#;

/// 日记里的日期（可选）：拼到正文开头，让模型知道是什么时候的事。
fn diary_with_date(date: Option<&str>, text: &str) -> String {
    match date {
        Some(d) if !d.trim().is_empty() => format!("{}
{}", d.trim(), text),
        _ => text.to_string(),
    }
}

/// 调一次模型，返回提炼出的 (重要度, 标签, 内容) 列表。
fn extract(cfg: &LlmConfig, content: &str) -> Result<Vec<Item>> {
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

/// 日记整理专用：prompt 不同，但 LLM 调用逻辑一致。
fn extract_diary(cfg: &LlmConfig, content: &str) -> Result<Vec<Item>> {
    let text = truncate_chars(content, EPISODE_MAX_CHARS);
    let user = format!("{}\n\n---\n\n以下是需要提炼的文本：\n\n{}", DIARY_RULES, text);

    let body = json!({
        "model": cfg.model,
        "messages": [
            {"role": "system", "content": DIARY_SYSTEM},
            {"role": "user", "content": user}
        ],
        "temperature": 0.3,
        "max_tokens": 3000,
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

/// 提炼出来的一条候选记忆。
#[derive(Debug, Clone)]
struct Item {
    importance: i64,
    /// 语义类型：fact / preference / decision / event / config / relation
    mtype: String,
    tags: Option<String>,
    content: String,
}

/// 模型偶尔会自己编类型，白名单外的统一落到 fact。
fn normalize_mtype(s: &str) -> String {
    const KINDS: [&str; 6] = ["fact", "preference", "decision", "event", "config", "relation"];
    let s = s.trim().to_lowercase();
    if KINDS.contains(&s.as_str()) {
        s
    } else {
        "fact".to_string()
    }
}

fn parse_extracted(text: &str) -> Vec<Item> {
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
        // 新格式 imp|type|tags|content；老格式（3 段）没有类型，当 fact
        let (mtype, tags, content) = if parts.len() >= 4 {
            (
                normalize_mtype(parts[1]),
                parts[2].trim(),
                parts[3..].join("|"),
            )
        } else {
            ("fact".to_string(), parts[1].trim(), parts[2..].join("|"))
        };
        let content = content.trim().to_string();
        if content.is_empty() {
            continue;
        }
        let tags = tags.trim();
        out.push(Item {
            importance,
            mtype,
            tags: if tags.is_empty() { None } else { Some(tags.to_string()) },
            content,
        });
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
UPDATE : 旧的那条过时或不准确了，用新的替换。
         如果是偏好/关系的转变（以前…现在…），新内容要把转变写进去；
         如果是配置/事实（路径、账号、参数），只写新值，旧值别留在句子里（会误导）
SKIP   : 新的不如旧的准确，丢掉

输出格式（每行一条，不要序号、不要解释）：
<操作>|<旧记忆id，NEW 时写 ->|<最终内容>

新记忆：
{NEW}

库里相似记忆：
{OLD}"#;

fn plan_ops(
    cfg: &LlmConfig,
    new_items: &[Item],
    old_items: &[(i64, String)],
) -> Result<Vec<Op>> {
    let new_list: String = new_items
        .iter()
        .enumerate()
        .map(|(i, it)| format!("{}. {}", i + 1, it.content))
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
    let mut total = 0usize;
    let mut errors: Vec<String> = Vec::new();

    // 上次整理如果被强杀，会有一批 episode 卡在 processing；超过 30 分钟就收回来
    let _ = db.episode_reclaim_stale(30);

    // 一次 run 连续消化多批，直到 pending 清空或达到上限。
    //
    // 原来只处理一批（EPISODE_BATCH 条）就返回，而 maybe_trigger 又限制
    // 「一天一次」——于是每天最多消化 20 条，素材每天进来几十条，积压永远清不完。
    for _ in 0..max_batches() {
        match run_batch(db, cfg, dedup, verbose) {
            Ok(Some(n)) => total += n,
            Ok(None) => break, // pending 已空
            Err(e) => {
                // 出错就停：这批已退回 pending，交给 1 小时冷却再试
                errors.push(format!("{e}"));
                break;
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

    Ok(total)
}

/// 消化一批 episode。`Ok(None)` 表示已经没有 pending 了。
fn run_batch(
    db: &Db,
    cfg: &LlmConfig,
    dedup: Option<&Dedup>,
    verbose: bool,
) -> Result<Option<usize>> {
    let episodes = db.episode_pending(EPISODE_BATCH)?;
    if episodes.is_empty() {
        return Ok(None);
    }

    let mut written = 0usize;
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
        return Ok(Some(0));
    }

    // ── 合并成一段再提炼
    //
    // 逐条提炼看不到前因后果，模型分不清「过程」和「结论」，
    // 会把「你看到我鼠标了吗」这种一问一答也记成事实。
    // 整批拼起来才能判断哪句是结论。
    let mut combined = String::new();
    let mut included: Vec<i64> = Vec::new();
    for ep in &episodes {
        if !claimed.contains(&ep.id) {
            continue;
        }
        let body = ep.content.trim();
        if body.is_empty() {
            // 空内容没有信息，直接算处理过，不进 combined
            let _ = db.episode_mark(ep.id, "consolidated");
            continue;
        }
        let first = included.is_empty();
        let body = if first {
            // 第一条无论如何要进来：若这批一条都没拼进去，就会全部退回 pending、
            // 下一轮又取到同一批 → 死循环。单条超长就截断。
            truncate_chars(body, EPISODE_MAX_CHARS)
        } else {
            body.to_string()
        };
        // 首条不再过长度检查（已截断到上限），否则超长单条会被 break 掉、永远卡住
        if !first && combined.chars().count() + body.chars().count() > EPISODE_MAX_CHARS {
            break;
        }
        if !combined.is_empty() {
            combined.push_str("\n---\n");
        }
        combined.push_str(&body);
        included.push(ep.id);
    }
    let combined = combined.trim().to_string();

    // 被字符上限挡在 combined 外面的退回 pending，留给下一批。
    // 原来这批不论拼没拼进去都标 consolidated，素材会被静默吞掉。
    for id in &claimed {
        if !included.contains(id) {
            let _ = db.episode_mark(*id, "pending");
        }
    }

    if combined.is_empty() {
        return Ok(Some(0));
    }

    match extract(cfg, &combined) {
        Ok(mut items) => {
            // ── 记忆改进：找出和新内容相关的旧记忆，让模型判断 MERGE/UPDATE/NEW
            if let Some(d) = dedup {
                let mut relate: Vec<(i64, String)> = Vec::new();
                for it in &items {
                    if let Some(v) = crate::embed::embed(d.cfg, d.keys, &it.content).ok() {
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
                                        if let Some(slot) = items.iter_mut().find(|it| it.content == c) {
                                            slot.content = c;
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
                                        items.retain(|it| !merged.contains(it.content.as_str()) || it.content == merged);
                                        if verbose {
                                            eprintln!("  合并 → #{}: {}", id, merged);
                                        }
                                    }
                                    Op::Update(id, updated) => {
                                        // 用取代链，不覆盖：旧条目留着，以后能回答
                                        // 「我以前是怎么认为的」
                                        match db.memory_get(id)? {
                                            Some(old) => {
                                                let nm = NewMemory {
                                                    content: &updated,
                                                    tags: old.tags.as_deref(),
                                                    importance: old.importance,
                                                    source: &old.source,
                                                    mtype: &old.mtype,
                                                    from_episodes: old.from_episodes.as_deref(),
                                                    valid_from: None,
                                                };
                                                let new_id = db.memory_supersede(id, &nm)?;
                                                if let Some(d) = dedup {
                                                    if let Ok(v) = crate::embed::embed(d.cfg, d.keys, &updated) {
                                                        let _ = db.memory_set_vector(new_id, &crate::embed::to_bytes(&v));
                                                    }
                                                }
                                                if verbose {
                                                    eprintln!("  覆盖 #{} → #{}", id, new_id);
                                                }
                                            }
                                            None => {
                                                if verbose {
                                                    eprintln!("  覆盖失败：#{} 不存在", id);
                                                }
                                            }
                                        }
                                        items.retain(|it| !updated.contains(it.content.as_str()) || it.content == updated);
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

            // 这一批的 episode id 就是这条记忆的溯源线索
            let from_eps: String = included
                .iter()
                .map(|i| i.to_string())
                .collect::<Vec<_>>()
                .join(",");

            for Item { importance, mtype, tags, content } in items {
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
                let nm = NewMemory {
                    content: &content,
                    tags: tags.as_deref(),
                    importance,
                    source: "chat",
                    mtype: &mtype,
                    from_episodes: Some(&from_eps),
                    valid_from: None,
                };
                let id = db.memory_add(&nm)?;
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
            // 只把真正拼进 combined 的标成完成（被字符上限挡住的已在上面退回 pending）
            for id in &included {
                let _ = db.episode_mark(*id, "consolidated");
            }
        }
        Err(e) => {
            for id in &claimed {
                let _ = db.episode_mark(*id, "pending");
            }
            return Err(anyhow!("batch({} 条): {e}", claimed.len()));
        }
    }

    Ok(Some(written))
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
    let backlog = match db.pending_count() {
        Ok(0) | Err(_) => return,
        Ok(n) => n,
    };

    // 2) 最近整理过吗
    //
    // 默认一天一次（零打扰）。但积压成规模后这个节奏永远清不完
    // （一天进来几十条、一天只消化一批），所以积压超过阈值时
    // 改成一个较短的冷却窗口，让积压能自愈。
    if let Some(last) = db.meta_get("last_consolidated_at") {
        if !last.is_empty() {
            let too_soon = if backlog > BIG_BACKLOG {
                let elapsed = crate::db::parse_iso(&now_iso()) - crate::db::parse_iso(&last);
                elapsed.as_seconds_f64() < BACKLOG_RETRY_SECS
            } else {
                same_utc_day(&last, &now_iso())
            };
            if too_soon {
                return;
            }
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

// ─────────────────────────────────────────────────────────────────────────
// 日记整理：主人写的日记 → 这只猫自己的持久特征（"灵魂"）
//
// 和 consolidate 的区别：
//   · 输入不是 episode 表，是一段直接给进来的文本（原文用户自己保存，不落盘）
//   · prompt 不同（事件 → 特征，importance 只给 4-5）
//   · 写入时 source='diary'
//   · 其余的 MERGE / 去重逻辑完全复用
// ─────────────────────────────────────────────────────────────────────────

/// 日记整理的结果统计。
pub struct DiaryStats {
    pub extracted: usize,
    pub written: usize,
    pub merged: usize,
    pub skipped: usize,
}

/// 把一段日记整理进记忆库。
///
/// `dry_run` 为 true 时只提炼 + 判断，不写库。
pub fn run_diary(
    db: &Db,
    cfg: &LlmConfig,
    dedup: Option<&Dedup>,
    text: &str,
    date: Option<&str>,
    dry_run: bool,
    verbose: bool,
) -> Result<DiaryStats> {
    let body = diary_with_date(date, text);
    if body.trim().is_empty() {
        return Ok(DiaryStats { extracted: 0, written: 0, merged: 0, skipped: 0 });
    }

    let mut items = extract_diary(cfg, &body)?;
    // importance 只给 4-5 两档，低于 4 抬到 4（日记整理不产生"噪音层"）
    for it in items.iter_mut() {
        it.importance = it.importance.clamp(4, 5);
    }
    let extracted = items.len();

    if verbose {
        eprintln!("  提炼出 {} 条", extracted);
        for it in &items {
            eprintln!(
                "    [{}] {} ({}, {})",
                it.importance,
                it.content,
                it.mtype,
                it.tags.as_deref().unwrap_or("-")
            );
        }
    }

    if dry_run {
        return Ok(DiaryStats { extracted, written: 0, merged: 0, skipped: 0 });
    }

    // ── MERGE：找相关的旧记忆，让模型判断 NEW / MERGE / UPDATE / SKIP
    let mut relate: Vec<(i64, String)> = Vec::new();
    if let Some(d) = dedup {
        for it in &items {
            if let Some(v) = crate::embed::embed(d.cfg, d.keys, &it.content).ok() {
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
    }

    let mut merged = 0usize;
    let mut skipped = 0usize;

    if !relate.is_empty() {
        match plan_ops(cfg, &items, &relate) {
            Ok(ops) => {
                if verbose {
                    eprintln!("  发现 {} 条相关旧记忆，模型判断：{} 个操作", relate.len(), ops.len());
                }
                for op in ops {
                    match op {
                        Op::New(c) => {
                            items.retain(|it| it.content != c);
                        }
                        Op::Merge(id, content) => {
                            if db.memory_update(id, &content).is_ok() {
                                if let Some(d) = dedup {
                                    if let Ok(v) = crate::embed::embed(d.cfg, d.keys, &content) {
                                        let _ = db.memory_set_vector(id, &crate::embed::to_bytes(&v));
                                    }
                                }
                                merged += 1;
                                if verbose {
                                    eprintln!("  合并 #{}: {}", id, content);
                                }
                            }
                            items.retain(|it| it.content != content);
                        }
                        Op::Update(id, content) => {
                            // 日记层的转变尤其要留痕：灵魂是怎么变的
                            if let Ok(Some(old)) = db.memory_get(id) {
                                let nm = NewMemory {
                                    content: &content,
                                    tags: old.tags.as_deref(),
                                    importance: old.importance,
                                    source: &old.source,
                                    mtype: &old.mtype,
                                    from_episodes: old.from_episodes.as_deref(),
                                    valid_from: None,
                                };
                                if let Ok(new_id) = db.memory_supersede(id, &nm) {
                                    if let Some(d) = dedup {
                                        if let Ok(v) = crate::embed::embed(d.cfg, d.keys, &content) {
                                            let _ = db.memory_set_vector(new_id, &crate::embed::to_bytes(&v));
                                        }
                                    }
                                    merged += 1;
                                    if verbose {
                                        eprintln!("  覆盖 #{} → #{}: {}", id, new_id, content);
                                    }
                                }
                            }
                            items.retain(|it| it.content != content);
                        }
                        Op::Skip => {
                            skipped += 1;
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

    // ── 写入
    let mut written = 0usize;
    let mut batch: Vec<(String, i64)> = Vec::new();
    for Item { importance, mtype, tags, content } in items {
        if let Some(existing) = db.memory_find_same(&content)? {
            db.memory_bump_importance(existing, 1)?;
            skipped += 1;
            if verbose {
                eprintln!("  跳过重复（提升 #{}）", existing);
            }
            continue;
        }
        if let Some((_, id)) = batch.iter().find(|(prev, _)| jaccard(prev, &content) >= 0.7) {
            db.memory_bump_importance(*id, 1)?;
            skipped += 1;
            continue;
        }
        if let Some(d) = dedup {
            if let Some(existing) = d.find(db, &content) {
                db.memory_bump_importance(existing, 1)?;
                skipped += 1;
                if verbose {
                    eprintln!("  语义重复（提升 #{}）：{}", existing, content);
                }
                continue;
            }
        }
        let nm = NewMemory {
            content: &content,
            tags: tags.as_deref(),
            importance,
            source: "diary",
            mtype: &mtype,
            from_episodes: None,
            valid_from: None,
        };
        let id = db.memory_add(&nm)?;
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

    Ok(DiaryStats { extracted, written, merged, skipped })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jaccard_identical_is_one() {
        assert_eq!(jaccard("猫咪喜欢纸箱", "猫咪喜欢纸箱"), 1.0);
    }

    #[test]
    fn jaccard_unrelated_is_low() {
        assert!(jaccard("配色方案", "今天下雨") < 0.2);
    }

    #[test]
    fn truncate_keeps_short_intact() {
        assert_eq!(truncate_chars("短句", 10), "短句");
    }

    #[test]
    fn truncate_marks_cut() {
        let out = truncate_chars("一二三四五", 2);
        assert!(out.starts_with("一二"));
        assert!(out.contains("已截断"));
    }

    #[test]
    fn clean_output_strips_code_fence() {
        let got = clean_output("```json\n[\"a\"]\n```");
        assert_eq!(got, "[\"a\"]");
    }

    #[test]
    fn max_batches_env_override() {
        // 只验证默认值不会因为环境变量缺失而崩
        assert!(max_batches() >= 1);
    }

    #[test]
    fn parse_new_format_has_type() {
        let items = parse_extracted("4|preference|饮食|我以前不爱吃苹果，现在爱吃了");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].importance, 4);
        assert_eq!(items[0].mtype, "preference");
        assert_eq!(items[0].tags.as_deref(), Some("饮食"));
        assert_eq!(items[0].content, "我以前不爱吃苹果，现在爱吃了");
    }

    #[test]
    fn parse_old_format_falls_back_to_fact() {
        // 老格式（模型没按新 prompt 输出）不能崩，也不能丢条目
        let items = parse_extracted("3|技术选型|记忆库用 Rust 写");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].mtype, "fact");
        assert_eq!(items[0].content, "记忆库用 Rust 写");
    }

    #[test]
    fn parse_unknown_type_normalized() {
        let items = parse_extracted("3|随便编的|标签|内容");
        assert_eq!(items[0].mtype, "fact");
    }

    #[test]
    fn parse_keeps_pipe_in_content() {
        let items = parse_extracted("3|fact|t|a|b|c");
        assert_eq!(items[0].content, "a|b|c");
    }

    #[test]
    fn parse_skips_none_and_blank() {
        assert!(parse_extracted("NONE").is_empty());
        assert!(parse_extracted("").is_empty());
        assert!(parse_extracted("只有两段|x").is_empty());
    }
}
