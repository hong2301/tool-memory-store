//! 库自身的维护：合并重复 / 降权陈旧 / 提升高频 / 清理。
//!
//! 不需要模型，纯统计。

use crate::db::{days_since, Db};
use anyhow::Result;

#[derive(Debug, Default)]
pub struct PruneReport {
    pub merged: usize,
    pub demoted: usize,
    pub promoted: usize,
    pub staled: usize,
}

pub struct PruneOptions {
    pub dry_run: bool,
    /// 相似度判定的最小共享前缀长度（内容前 N 字相同视为重复）
    pub dedupe_prefix: usize,
    /// 多少天没访问就降权
    pub demote_after_days: f64,
    /// 命中多少次就升权
    pub promote_hits: i64,
    /// 多少天没访问且 importance=1 就标记 stale
    pub stale_after_days: f64,
}

impl Default for PruneOptions {
    fn default() -> Self {
        Self {
            dry_run: false,
            dedupe_prefix: 24,
            demote_after_days: 180.0,
            promote_hits: 10,
            stale_after_days: 365.0,
        }
    }
}

pub fn run(db: &Db, opts: &PruneOptions, verbose: bool) -> Result<PruneReport> {
    let mut report = PruneReport::default();

    // ── 1. 合并重复：内容前 N 字相同 → 保留 access_count 最高的，其余标记 stale
    {
        let mut stmt = db.conn.prepare(
            "SELECT id, content, access_count, importance
               FROM memory WHERE stale = 0 ORDER BY access_count DESC, id ASC",
        )?;
        let rows: Vec<(i64, String, i64, i64)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .filter_map(|r| r.ok())
            .collect();

        let mut seen: std::collections::HashMap<String, i64> = std::collections::HashMap::new();
        for (id, content, _hits, _imp) in rows {
            let key: String = content
                .chars()
                .take(opts.dedupe_prefix)
                .collect::<String>()
                .to_lowercase();
            if key.is_empty() {
                continue;
            }
            match seen.get(&key) {
                Some(&keep_id) => {
                    if verbose {
                        eprintln!("  合并 #{} → #{}", id, keep_id);
                    }
                    if !opts.dry_run {
                        // 不删，挂成「被取代」——重复的条目也是历史
                        db.memory_link_superseded(id, keep_id)?;
                        db.memory_bump_importance(keep_id, 1)?;
                    }
                    report.merged += 1;
                }
                None => {
                    seen.insert(key, id);
                }
            }
        }
    }

    // ── 2. 降权陈旧：很久没访问的
    {
        let mut stmt = db.conn.prepare(
            "SELECT id, accessed_at, importance FROM memory WHERE stale = 0 AND importance > 1",
        )?;
        let rows: Vec<(i64, String, i64)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .filter_map(|r| r.ok())
            .collect();

        for (id, accessed_at, importance) in rows {
            if days_since(&accessed_at) > opts.demote_after_days {
                if verbose {
                    eprintln!("  降权 #{} ({}→{})", id, importance, importance - 1);
                }
                if !opts.dry_run {
                    db.conn.execute(
                        "UPDATE memory SET importance = importance - 1 WHERE id = ?",
                        [id],
                    )?;
                }
                report.demoted += 1;
            }
        }
    }

    // ── 3. 提升高频：被反复检索命中的
    {
        let mut stmt = db.conn.prepare(
            "SELECT id, access_count, importance FROM memory WHERE stale = 0 AND importance < 5",
        )?;
        let rows: Vec<(i64, i64, i64)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .filter_map(|r| r.ok())
            .collect();

        for (id, hits, importance) in rows {
            if hits >= opts.promote_hits {
                if verbose {
                    eprintln!("  升权 #{} ({}→{})", id, importance, importance + 1);
                }
                if !opts.dry_run {
                    db.conn.execute(
                        "UPDATE memory SET importance = importance + 1 WHERE id = ?",
                        [id],
                    )?;
                }
                report.promoted += 1;
            }
        }
    }

    // ── 4. 标记 stale：低权重 + 长期未用
    {
        let mut stmt = db
            .conn
            .prepare("SELECT id, accessed_at FROM memory WHERE stale = 0 AND importance = 1")?;
        let rows: Vec<(i64, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .filter_map(|r| r.ok())
            .collect();

        for (id, accessed_at) in rows {
            if days_since(&accessed_at) > opts.stale_after_days {
                if verbose {
                    eprintln!("  标记 stale #{}", id);
                }
                if !opts.dry_run {
                    db.memory_forget(id)?;
                }
                report.staled += 1;
            }
        }
    }

    Ok(report)
}
