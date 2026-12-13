//! 检索：分词 + 权重 + 排序。
//!
//! 为什么不用 FTS5：
//!   中文 2 字词（「偏好」「脚本」）在 trigram 分词器下查不到（要求 ≥3 字符），
//!   在 unicode61 下整句又会被当做一个 token。
//! 所以用「bigram 切分 + LIKE + 命中计数」：
//!   记忆库量级（几千到几万条）完全够用，中英文都准。

use crate::db::{days_since, Db, Memory};
use crate::embed::{self, EmbedConfig};
use anyhow::Result;

/// 语义重排所需的上下文（不启用时为 None）
pub struct Semantic<'a> {
    pub cfg: &'a EmbedConfig,
    pub keys: &'a [String],
}

/// 权重半衰期：30 天没访问，权重减半
const HALF_LIFE_DAYS: f64 = 30.0;
/// LIKE 预筛的候选上限（防止全表扫描太慢）
const CANDIDATE_LIMIT: i64 = 500;
/// 语义融合结果的最低分。和关键词阶段的 `min_score` **不同量纲**
/// （融合分 = 0.4×关键词归一 + 0.6×余弦，天然在 0~1），
/// 所以这里的阈值不跟着 `--min-score` 走。
const FUSION_MIN_SCORE: f64 = 0.25;

#[derive(Debug, Clone)]
pub struct SearchOptions {
    pub top: usize,
    pub min_score: f64,
    /// 排除这些 id（会话已注入过的）
    pub exclude: Vec<i64>,
    pub tag: Option<String>,
}

impl Default for SearchOptions {
    fn default() -> Self {
        Self {
            top: 5,
            min_score: 0.0,
            exclude: Vec::new(),
            tag: None,
        }
    }
}

/// 分词：英文按词、中文按 2 字滑窗。
pub fn tokenize(text: &str) -> Vec<String> {
    let cleaned: String = text
        .chars()
        .map(|c| match c {
            '"' | '\'' | '*' | '(' | ')' | ':' | '^' | '+' | '-' | '!' | '?' | '、' | '，' | '。'
            | '；' | '：' | '！' | '？' => ' ',
            _ => c,
        })
        .collect();

    let mut out: Vec<String> = Vec::new();

    // 英文 / 数字 / 路径片段（≥2 字符）
    let mut buf = String::new();
    for ch in cleaned.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '.' || ch == '/' {
            buf.push(ch);
        } else {
            if buf.chars().count() >= 2 {
                out.push(buf.to_lowercase());
            }
            buf.clear();
        }
    }
    if buf.chars().count() >= 2 {
        out.push(buf.to_lowercase());
    }

    // 中文：连续汉字串按 2 字滑窗
    let mut cjk = String::new();
    for ch in cleaned.chars() {
        if is_cjk(ch) {
            cjk.push(ch);
        } else {
            push_cjk_grams(&cjk, &mut out);
            cjk.clear();
        }
    }
    push_cjk_grams(&cjk, &mut out);

    // 去重，保留顺序
    let mut seen = std::collections::HashSet::new();
    out.retain(|w| seen.insert(w.clone()));
    out
}

fn is_cjk(c: char) -> bool {
    matches!(c as u32, 0x4E00..=0x9FFF | 0x3400..=0x4DBF)
}

fn push_cjk_grams(s: &str, out: &mut Vec<String>) {
    let chars: Vec<char> = s.chars().collect();
    if chars.is_empty() {
        return;
    }
    if chars.len() <= 2 {
        out.push(chars.iter().collect());
        return;
    }
    for i in 0..chars.len() - 1 {
        out.push(chars[i..i + 2].iter().collect());
    }
}

/// 单条记忆的权重。
///
/// `coverage` = 查询词被命中的比例（0~1）
///
/// 衰减（decay）是「多久没被检索到」，不是「内容有多旧」。
/// 它防的是僵尸条目长期占位。但 importance=5 的记忆不衰减 ——
/// 那些是灵魂锚点（毛色、生日、最固定的习惯），三个月没被问到
/// 也不该掉到 importance 2 的新记忆后面。
pub fn weight(importance: i64, access_count: i64, accessed_at: &str, coverage: f64) -> f64 {
    let imp = importance.clamp(1, 5) as f64;
    let decay = if importance >= 5 {
        1.0
    } else {
        (-std::f64::consts::LN_2 * days_since(accessed_at) / HALF_LIFE_DAYS).exp()
    };
    let freq = 1.0 + (1.0 + access_count as f64).ln();
    imp * decay * freq * coverage * 3.0
}

/// 检索。返回按权重降序排列的记忆（含 attachments）。
pub fn search(db: &Db, query: &str, opts: &SearchOptions) -> Result<Vec<Memory>> {
    search_with(db, query, opts, None)
}

/// 带语义重排的检索：关键词负责召回，向量负责排序。
pub fn search_with(
    db: &Db,
    query: &str,
    opts: &SearchOptions,
    semantic: Option<&Semantic>,
) -> Result<Vec<Memory>> {
    let words = tokenize(query);
    if words.is_empty() {
        return Ok(Vec::new());
    }

    // LIKE 预筛：命中任意一个词就进候选
    let where_clause = words
        .iter()
        .enumerate()
        .map(|(i, _)| {
            let n = i + 1;
            format!("(content LIKE ?{n} OR COALESCE(tags,'') LIKE ?{n})")
        })
        .collect::<Vec<_>>()
        .join(" OR ");
    let sql = format!(
        "SELECT id, content, importance, tags, source, created_at, accessed_at, access_count, from_episode
           FROM memory
          WHERE stale = 0 AND ({})
          ORDER BY accessed_at DESC
          LIMIT {}",
        where_clause, CANDIDATE_LIMIT
    );

    let mut stmt = db.conn.prepare(&sql)?;
    let params: Vec<String> = words.iter().map(|w| format!("%{}%", w)).collect();
    let param_refs: Vec<&dyn rusqlite::ToSql> =
        params.iter().map(|s| s as &dyn rusqlite::ToSql).collect();

    let rows = stmt.query_map(param_refs.as_slice(), |r| {
        Ok(Memory {
            id: r.get(0)?,
            content: r.get(1)?,
            importance: r.get(2)?,
            tags: r.get(3)?,
            source: r.get(4)?,
            created_at: r.get(5)?,
            accessed_at: r.get(6)?,
            access_count: r.get(7)?,
            from_episode: r.get(8)?,
            attachments: Vec::new(),
            score: None,
        })
    })?;

    let exclude: std::collections::HashSet<i64> = opts.exclude.iter().copied().collect();
    let mut hits: Vec<Memory> = Vec::new();

    for row in rows {
        let mut m = row?;
        if exclude.contains(&m.id) {
            continue;
        }
        if let Some(ref tag) = opts.tag {
            let tags = m.tags.clone().unwrap_or_default();
            if !tags.split(',').any(|t| t.trim() == tag.as_str()) {
                continue;
            }
        }

        let hay = format!("{} {}", m.content, m.tags.clone().unwrap_or_default()).to_lowercase();
        let mut hit = 0usize;
        for w in &words {
            if hay.contains(w.as_str()) {
                hit += 1;
            }
        }
        if hit == 0 {
            continue;
        }
        let coverage = hit as f64 / words.len() as f64;
        let score = weight(m.importance, m.access_count, &m.accessed_at, coverage);
        if score < opts.min_score {
            continue;
        }
        m.score = Some(score);
        hits.push(m);
    }

    // 语义检索：关键词 ∪ 向量（并集），再融合分数
    //
    // 只靠关键词筛候选会漏掉「语义相关但字面不重合」的记忆
    // （bigram 要求连续 2 字相同，太苛刻），所以向量单独出候选。
    if let Some(sem) = semantic {
        if let Ok(qv) = embed::embed(sem.cfg, sem.keys, query) {
            // 全库算余弦（几千条量级，<10ms）
            let vecs = db.memory_vectors().unwrap_or_default();
            let mut by_vec: Vec<(i64, f64)> = vecs
                .iter()
                .map(|(id, b)| (*id, embed::cosine(&qv, &embed::from_bytes(b)) as f64))
                .collect();
            by_vec.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
            by_vec.truncate(50);

            // 把向量候选里没被关键词命中的补进来
            //
            // exclude / tag 必须在这里再过一遍：关键词阶段已经过滤过，
            // 但向量通道是另一条路。漏了就会把本会话已经注入过的记忆
            // 反复塞回上下文（而且注入会 touch 加权，越漏越稳）。
            let existing: std::collections::HashSet<i64> = hits.iter().map(|m| m.id).collect();
            let mut kw_scores: std::collections::HashMap<i64, f64> = hits
                .iter()
                .map(|m| (m.id, m.score.unwrap_or(0.0)))
                .collect();
            let max_kw = kw_scores.values().cloned().fold(0.0f64, f64::max).max(1e-6);

            for (id, _) in &by_vec {
                if existing.contains(id) || exclude.contains(id) {
                    continue;
                }
                if let Ok(Some(m)) = db.memory_get(*id) {
                    if let Some(ref tag) = opts.tag {
                        let tags = m.tags.clone().unwrap_or_default();
                        if !tags.split(',').any(|t| t.trim() == tag.as_str()) {
                            continue;
                        }
                    }
                    kw_scores.insert(*id, 0.0);
                    hits.push(m);
                }
            }

            // 融合：0.4 × 关键词归一 + 0.6 × 余弦
            let cos_map: std::collections::HashMap<i64, f64> = by_vec.into_iter().collect();
            for m in hits.iter_mut() {
                let kw = kw_scores.get(&m.id).copied().unwrap_or(0.0) / max_kw;
                let cos = cos_map.get(&m.id).copied().unwrap_or(0.0);
                m.score = Some(0.4 * kw + 0.6 * cos);
            }
            // 过滤掉两边都很低的
            hits.retain(|m| m.score.unwrap_or(0.0) >= FUSION_MIN_SCORE);
        }
    }

    hits.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    hits.truncate(opts.top);

    // 补 attachments
    for m in &mut hits {
        m.attachments = db.attachments_of(m.id)?;
    }

    Ok(hits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokenize_cjk_uses_bigrams() {
        // 中文两字词必须能查到（FTS5 的 trigram 做不到这点）
        assert_eq!(tokenize("偏好"), vec!["偏好".to_string()]);
        assert_eq!(tokenize("配色方案"), vec!["配色", "色方", "方案"]);
    }

    #[test]
    fn tokenize_mixed_lowercases_ascii() {
        let t = tokenize("API 接口 base");
        assert!(t.contains(&"api".to_string()));
        assert!(t.contains(&"base".to_string()));
        assert!(t.contains(&"接口".to_string()));
    }

    #[test]
    fn tokenize_dedups() {
        let t = tokenize("猫猫猫");
        assert_eq!(t, vec!["猫猫".to_string()]);
    }

    #[test]
    fn anchor_memory_never_decays() {
        let old = "2020-01-01T00:00:00Z";
        let now = crate::db::now_iso();
        // importance=5 是灵魂锚点，多久没被问都一样重
        assert_eq!(weight(5, 0, old, 1.0), weight(5, 0, &now, 1.0));
        // 普通记忆会衰减
        assert!(weight(3, 0, old, 1.0) < weight(3, 0, &now, 1.0));
    }

    #[test]
    fn coverage_scales_score() {
        let now = crate::db::now_iso();
        assert!(weight(3, 0, &now, 1.0) > weight(3, 0, &now, 0.5));
    }
}
