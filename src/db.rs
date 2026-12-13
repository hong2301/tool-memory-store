//! 存储层：schema、CRUD、meta。
//!
//! 设计原则：
//! - 一切皆记忆，记忆即文本。`memory.content` 是唯一可检索的东西。
//! - 附件（图片/音频/文件）从属于某条记忆，本身不参与检索。
//! - `episode` 是待整理的原料，整理后提炼成 `memory`。

use anyhow::{anyhow, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const SCHEMA_VERSION: &str = "2";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Memory {
    pub id: i64,
    pub content: String,
    pub importance: i64,
    pub tags: Option<String>,
    /// 来源：chat / diary / manual。决定默认权重和规则适用范围。
    #[serde(default)]
    pub source: String,
    pub created_at: String,
    pub accessed_at: String,
    pub access_count: i64,
    pub from_episode: Option<i64>,
    /// 来源 episode 的 id 列表（逗号分隔）。
    ///
    /// 整理是把整批素材合起来提炼的，一条记忆可能综合了好几条 episode，
    /// 所以没法只指到一条。这是唯一的溯源线索——「你是从哪知道的」。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_episodes: Option<String>,
    /// 被哪条取代（新版本）。被取代的不再参与检索，但仍可查历史。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<i64>,
    /// 取代了哪条（旧版本）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supersedes: Option<i64>,
    /// 语义类型：fact / preference / decision / event / config / relation。
    /// 不同类型该有不同的衰减和冲突规则。
    #[serde(default = "default_mtype")]
    pub mtype: String,
    /// 事件时间（不是写入时间）。矛盾消解、时效判断都该看它。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valid_from: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub attachments: Vec<Attachment>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<f64>,
}

fn default_mtype() -> String {
    "fact".into()
}

/// memory 表的列清单。所有 SELECT 都用它，避免加列时漏改。
pub const MEM_COLS: &str = "id, content, importance, tags, source, created_at, accessed_at, \
                            access_count, from_episode, from_episodes, superseded_by, \
                            supersedes, mtype, valid_from";

/// 写入一条新记忆所需的字段。
#[derive(Debug, Clone, Default)]
pub struct NewMemory<'a> {
    pub content: &'a str,
    pub tags: Option<&'a str>,
    pub importance: i64,
    pub source: &'a str,
    /// fact / preference / decision / event / config / relation
    pub mtype: &'a str,
    /// 来源 episode id 列表（逗号分隔），溯源用
    pub from_episodes: Option<&'a str>,
    /// 事件时间；None = 就是现在
    pub valid_from: Option<&'a str>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Attachment {
    pub id: i64,
    pub memory_id: i64,
    pub kind: String,
    pub path: String,
    pub mime: Option<String>,
    pub size: Option<i64>,
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Episode {
    pub id: i64,
    pub content: String,
    pub source: Option<String>,
    pub status: String,
    pub created_at: String,
    pub consolidated_at: Option<String>,
}

pub struct Db {
    pub conn: Connection,
    /// 数据目录（含 memory.db 和 blobs/）
    pub root: PathBuf,
}

impl Db {
    /// 打开（或初始化）数据目录。`root` 不存在就创建。
    pub fn open(root: &Path) -> Result<Self> {
        std::fs::create_dir_all(root)?;
        let file = root.join("memory.db");
        let conn = Connection::open(&file)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;

        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS episode (
              id              INTEGER PRIMARY KEY AUTOINCREMENT,
              content         TEXT NOT NULL,
              source          TEXT,
              status          TEXT NOT NULL DEFAULT 'pending',
              created_at      TEXT NOT NULL,
              consolidated_at TEXT
            );

            CREATE TABLE IF NOT EXISTS memory (
              id            INTEGER PRIMARY KEY AUTOINCREMENT,
              content       TEXT    NOT NULL,
              importance    INTEGER NOT NULL DEFAULT 3,
              tags          TEXT,
              created_at    TEXT    NOT NULL,
              accessed_at   TEXT    NOT NULL,
              access_count  INTEGER NOT NULL DEFAULT 0,
              from_episode  INTEGER,
              from_episodes TEXT,
              superseded_by INTEGER,
              supersedes    INTEGER,
              mtype         TEXT    NOT NULL DEFAULT 'fact',
              valid_from    TEXT,
              stale         INTEGER NOT NULL DEFAULT 0,
              source        TEXT    NOT NULL DEFAULT 'chat',
              vector        BLOB
            );
            CREATE INDEX IF NOT EXISTS idx_mem_accessed ON memory(accessed_at);
            CREATE INDEX IF NOT EXISTS idx_mem_stale    ON memory(stale);

            CREATE TABLE IF NOT EXISTS attachment (
              id         INTEGER PRIMARY KEY AUTOINCREMENT,
              memory_id  INTEGER NOT NULL REFERENCES memory(id) ON DELETE CASCADE,
              kind       TEXT    NOT NULL,
              path       TEXT    NOT NULL,
              mime       TEXT,
              size       INTEGER,
              sha256     TEXT,
              created_at TEXT    NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_att_memory ON attachment(memory_id);

            CREATE TABLE IF NOT EXISTS meta (
              key   TEXT PRIMARY KEY,
              value TEXT
            );

            -- 整理锁：一行代表一个正在跑的整理进程
            CREATE TABLE IF NOT EXISTS consolidate_lock (
              pid        INTEGER PRIMARY KEY,
              started_at TEXT NOT NULL
            );
            "#,
        )?;

        // 迁移：老库逐版本补列（幂等，新库已经建全就跳过）
        migrate(&conn)?;

        let db = Db {
            conn,
            root: root.to_path_buf(),
        };
        db.meta_set("schema_version", SCHEMA_VERSION)?;
        Ok(db)
    }

    // ── meta ────────────────────────────────────────────────────────────

    pub fn meta_get(&self, key: &str) -> Option<String> {
        self.conn
            .query_row("SELECT value FROM meta WHERE key = ?", params![key], |r| {
                r.get::<_, String>(0)
            })
            .optional()
            .ok()
            .flatten()
    }

    pub fn meta_set(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO meta(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    fn meta_set_once(&self, key: &str, value: &str) -> Result<()> {
        if self.meta_get(key).is_none() {
            self.meta_set(key, value)?;
        }
        Ok(())
    }

    // ── memory ──────────────────────────────────────────────────────────

    pub fn memory_add(&self, m: &NewMemory) -> Result<i64> {
        let now = now_iso();
        let valid = m.valid_from.unwrap_or(&now);
        self.conn.execute(
            "INSERT INTO memory(content, importance, tags, created_at, accessed_at,
                                source, mtype, from_episodes, valid_from)
             VALUES (?1, ?2, ?3, ?4, ?4, ?5, ?6, ?7, ?8)",
            params![
                m.content,
                m.importance,
                m.tags,
                now,
                m.source,
                m.mtype,
                m.from_episodes,
                valid
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// 用新内容取代一条旧记忆，保留整条链。
    ///
    /// 不直接覆盖 `content`：覆盖了历史就没了，也没法回答
    /// 「我以前是怎么认为的」。旧条目的 `superseded_by` 指向新条目，
    /// 新条目的 `supersedes` 指回旧条目；检索默认只看未被取代的。
    pub fn memory_supersede(&self, old_id: i64, m: &NewMemory) -> Result<i64> {
        let tx = self.conn.unchecked_transaction()?;
        let now = now_iso();
        let valid = m.valid_from.unwrap_or(&now);
        tx.execute(
            "INSERT INTO memory(content, importance, tags, created_at, accessed_at,
                                source, mtype, from_episodes, valid_from, supersedes)
             VALUES (?1, ?2, ?3, ?4, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                m.content,
                m.importance,
                m.tags,
                now,
                m.source,
                m.mtype,
                m.from_episodes,
                valid,
                old_id
            ],
        )?;
        let new_id = tx.last_insert_rowid();
        tx.execute(
            "UPDATE memory SET superseded_by = ?1 WHERE id = ?2",
            params![new_id, old_id],
        )?;
        tx.commit()?;
        Ok(new_id)
    }

    /// 只建立取代关系，不写新条目（维护时合并重复用）。
    pub fn memory_link_superseded(&self, dup_id: i64, keep_id: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE memory SET superseded_by = ?1 WHERE id = ?2",
            params![keep_id, dup_id],
        )?;
        Ok(())
    }

    pub fn memory_get(&self, id: i64) -> Result<Option<Memory>> {
        let sql = format!("SELECT {MEM_COLS} FROM memory WHERE id = ? AND stale = 0");
        let mut m = self
            .conn
            .query_row(&sql, params![id], row_to_memory)
            .optional()?;
        if let Some(ref mut mem) = m {
            mem.attachments = self.attachments_of(id)?;
        }
        Ok(m)
    }

    pub fn memory_list(&self, limit: i64, tag: Option<&str>) -> Result<Vec<Memory>> {
        let mut out = Vec::new();
        match tag {
            Some(t) => {
                let sql = format!(
                    "SELECT {MEM_COLS} FROM memory
                      WHERE stale = 0 AND superseded_by IS NULL
                        AND (',' || COALESCE(tags,'') || ',') LIKE ?
                      ORDER BY created_at DESC LIMIT ?"
                );
                let mut stmt = self.conn.prepare(&sql)?;
                let rows = stmt.query_map(params![format!("%,{}%", t), limit], row_to_memory)?;
                for r in rows {
                    out.push(r?);
                }
            }
            None => {
                let sql = format!(
                    "SELECT {MEM_COLS} FROM memory
                      WHERE stale = 0 AND superseded_by IS NULL
                      ORDER BY created_at DESC LIMIT ?"
                );
                let mut stmt = self.conn.prepare(&sql)?;
                let rows = stmt.query_map(params![limit], row_to_memory)?;
                for r in rows {
                    out.push(r?);
                }
            }
        }
        Ok(out)
    }

    pub fn memory_forget(&self, id: i64) -> Result<bool> {
        let n = self
            .conn
            .execute("UPDATE memory SET stale = 1 WHERE id = ? AND stale = 0", params![id])?;
        Ok(n > 0)
    }

    /// 命中后累加访问次数、刷新 accessed_at（用于权重排序）。
    pub fn memory_touch(&self, ids: &[i64]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let now = now_iso();
        let tx = self.conn.unchecked_transaction()?;
        {
            let mut stmt = tx.prepare(
                "UPDATE memory SET accessed_at = ?1, access_count = access_count + 1 WHERE id = ?2",
            )?;
            for id in ids {
                stmt.execute(params![now, id])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// 写/更新某条记忆的向量。
    pub fn memory_set_vector(&self, id: i64, bytes: &[u8]) -> Result<()> {
        self.conn.execute(
            "UPDATE memory SET vector = ?1 WHERE id = ?2",
            params![bytes, id],
        )?;
        Ok(())
    }

    /// 取所有未 stale 记忆的 (id, vector)，给语义重排用。
    pub fn memory_vectors(&self) -> Result<Vec<(i64, Vec<u8>)>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, vector FROM memory
              WHERE stale = 0 AND superseded_by IS NULL AND vector IS NOT NULL",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?)))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// 还没算向量的记忆 id。
    pub fn memory_missing_vectors(&self) -> Result<Vec<(i64, String)>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, content FROM memory
              WHERE stale = 0 AND superseded_by IS NULL AND vector IS NULL",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// 改写某条记忆的内容（整理时 MERGE / UPDATE 用）。
    pub fn memory_update(&self, id: i64, content: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE memory SET content = ?1, accessed_at = ?2 WHERE id = ?3",
            params![content, now_iso(), id],
        )?;
        // 内容变了，旧向量作废，等重新算
        self.conn
            .execute("UPDATE memory SET vector = NULL WHERE id = ?1", params![id])?;
        Ok(())
    }

    /// 取一条记忆的完整版本链（从最旧到最新）。
    ///
    /// 沿 `supersedes` 往回走到最早的祖先，再沿 `superseded_by` 往前走到最新。
    /// 这就是「我以前是怎么认为的」。
    pub fn memory_chain(&self, id: i64) -> Result<Vec<Memory>> {
        let mut ids: Vec<i64> = Vec::new();

        // 往回：找最早的祖先
        let mut cur = Some(id);
        while let Some(c) = cur {
            if ids.contains(&c) {
                break;
            }
            let m = match self.memory_get(c)? {
                Some(m) => m,
                None => break,
            };
            ids.push(c);
            cur = m.supersedes;
        }
        ids.reverse();

        // 往前：一直跟到最新的版本
        let mut next = ids
            .last()
            .and_then(|last| self.memory_get(*last).ok().flatten())
            .and_then(|m| m.superseded_by);
        while let Some(n) = next {
            if ids.contains(&n) {
                break;
            }
            let m = match self.memory_get(n)? {
                Some(m) => m,
                None => break,
            };
            ids.push(n);
            next = m.superseded_by;
        }

        let mut out = Vec::new();
        for i in ids {
            if let Some(m) = self.memory_get(i)? {
                out.push(m);
            }
        }
        Ok(out)
    }

    /// 找一条内容完全相同（trim 后）的未标记记忆，用于整理时去重。
    pub fn memory_find_same(&self, content: &str) -> Result<Option<i64>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id FROM memory WHERE stale = 0 AND superseded_by IS NULL AND TRIM(content) = TRIM(?)",
                params![content],
                |r| r.get::<_, i64>(0),
            )
            .optional()?)
    }

    pub fn memory_bump_importance(&self, id: i64, delta: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE memory SET importance = MAX(1, MIN(5, importance + ?1)) WHERE id = ?2",
            params![delta, id],
        )?;
        Ok(())
    }

    // ── attachment ──────────────────────────────────────────────────────

    pub fn attachment_add(
        &self,
        memory_id: i64,
        kind: &str,
        path: &str,
        mime: Option<&str>,
        size: Option<i64>,
        sha256: Option<&str>,
    ) -> Result<i64> {
        let now = now_iso();
        self.conn.execute(
            "INSERT INTO attachment(memory_id, kind, path, mime, size, sha256, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![memory_id, kind, path, mime, size, sha256, now],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn attachments_of(&self, memory_id: i64) -> Result<Vec<Attachment>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, memory_id, kind, path, mime, size, sha256
               FROM attachment WHERE memory_id = ? ORDER BY id",
        )?;
        let rows = stmt.query_map(params![memory_id], |r| {
            Ok(Attachment {
                id: r.get(0)?,
                memory_id: r.get(1)?,
                kind: r.get(2)?,
                path: r.get(3)?,
                mime: r.get(4)?,
                size: r.get(5)?,
                sha256: r.get(6)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    // ── episode ─────────────────────────────────────────────────────────

    pub fn episode_add(&self, content: &str, source: Option<&str>) -> Result<i64> {
        let now = now_iso();
        self.conn.execute(
            "INSERT INTO episode(content, source, status, created_at) VALUES (?1, ?2, 'pending', ?3)",
            params![content, source, now],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn episode_pending(&self, limit: i64) -> Result<Vec<Episode>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, content, source, status, created_at, consolidated_at
               FROM episode WHERE status = 'pending' ORDER BY id LIMIT ?",
        )?;
        let rows = stmt.query_map(params![limit], |r| {
            Ok(Episode {
                id: r.get(0)?,
                content: r.get(1)?,
                source: r.get(2)?,
                status: r.get(3)?,
                created_at: r.get(4)?,
                consolidated_at: r.get(5)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn episode_mark(&self, id: i64, status: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE episode SET status = ?1, consolidated_at = ?2 WHERE id = ?3",
            params![status, now_iso(), id],
        )?;
        Ok(())
    }

    pub fn pending_count(&self) -> Result<i64> {
        Ok(self
            .conn
            .query_row("SELECT COUNT(*) FROM episode WHERE status = 'pending'", [], |r| {
                r.get(0)
            })?)
    }

    /// 把卡在 processing 太久的 episode 退回 pending。
    ///
    /// 整理会把整批先标 processing 防并发；如果进程中途被杀/断电，
    /// 这批就永远卡在那儿了。`consolidated_at` 对 processing 状态
    /// 写的是「开始处理时间」，用它判断。
    pub fn episode_reclaim_stale(&self, minutes: i64) -> Result<usize> {
        let n = self.conn.execute(
            "UPDATE episode SET status = 'pending'\n               WHERE status = 'processing' AND consolidated_at < ?1",
            params![now_iso_minus_minutes(minutes)],
        )?;
        Ok(n)
    }

    // ── 统计 ────────────────────────────────────────────────────────────

    pub fn stats(&self) -> Result<serde_json::Value> {
        let mem: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM memory WHERE stale = 0",
            [],
            |r| r.get(0),
        )?;
        let stale: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM memory WHERE stale = 1",
            [],
            |r| r.get(0),
        )?;
        let att: i64 = self.conn.query_row("SELECT COUNT(*) FROM attachment", [], |r| r.get(0))?;
        let ep_pending = self.pending_count()?;
        let ep_done: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM episode WHERE status = 'consolidated'",
            [],
            |r| r.get(0),
        )?;
        let by_kind: serde_json::Value = {
            let mut stmt = self
                .conn
                .prepare("SELECT kind, COUNT(*) FROM attachment GROUP BY kind")?;
            let mut map = serde_json::Map::new();
            let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
            for r in rows {
                let (k, v) = r?;
                map.insert(k, serde_json::json!(v));
            }
            serde_json::Value::Object(map)
        };
        let superseded: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM memory WHERE superseded_by IS NOT NULL",
            [],
            |r| r.get(0),
        )?;
        let by_type: serde_json::Value = {
            let mut stmt = self.conn.prepare(
                "SELECT mtype, COUNT(*) FROM memory WHERE stale = 0 AND superseded_by IS NULL GROUP BY mtype",
            )?;
            let mut map = serde_json::Map::new();
            let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
            for r in rows {
                let (k, v) = r?;
                map.insert(k, serde_json::json!(v));
            }
            serde_json::Value::Object(map)
        };
        Ok(serde_json::json!({
            "data_dir": self.root.display().to_string(),
            "db": self.root.join("memory.db").display().to_string(),
            "schema_version": self.meta_get("schema_version"),
            "memories": mem,
            "stale_memories": stale,
            "superseded_memories": superseded,
            "memories_by_type": by_type,
            "attachments": att,
            "attachments_by_kind": by_kind,
            "episodes_pending": ep_pending,
            "episodes_consolidated": ep_done,
            "last_consolidated_at": self.meta_get("last_consolidated_at"),
            "last_attempt_at": self.meta_get("last_attempt_at"),
            "last_error": self.meta_get("last_error"),
        }))
    }

    // ── 整理锁 ──────────────────────────────────────────────────────────

    /// 抢整理锁。抢到返回 true。
    pub fn lock_acquire(&self, pid: u32) -> Result<bool> {
        // 先清掉失效的锁（进程已经不在 / 超过 30 分钟）
        self.lock_reap()?;
        let r = self.conn.execute(
            "INSERT OR IGNORE INTO consolidate_lock(pid, started_at) VALUES (?1, ?2)",
            params![pid as i64, now_iso()],
        )?;
        Ok(r == 1)
    }

    pub fn lock_release(&self, pid: u32) -> Result<()> {
        self.conn
            .execute("DELETE FROM consolidate_lock WHERE pid = ?1", params![pid as i64])?;
        Ok(())
    }

    fn lock_reap(&self) -> Result<()> {
        let cutoff = crate::db::now_iso_minus_minutes(30);
        self.conn.execute(
            "DELETE FROM consolidate_lock WHERE started_at < ?1",
            params![cutoff],
        )?;
        Ok(())
    }

    pub fn lock_held(&self) -> Result<bool> {
        let n: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM consolidate_lock", [], |r| r.get(0))?;
        Ok(n > 0)
    }

    // ── 路径 ────────────────────────────────────────────────────────────

    pub fn blobs_dir(&self) -> PathBuf {
        self.root.join("blobs")
    }
}

// ── 迁移 ────────────────────────────────────────────────────────────────

/// 表里有没有这一列。
fn has_column(conn: &Connection, table: &str, col: &str) -> bool {
    let sql = format!("PRAGMA table_info({table})");
    let mut stmt = match conn.prepare(&sql) {
        Ok(s) => s,
        Err(_) => return false,
    };
    let mut rows = match stmt.query([]) {
        Ok(r) => r,
        Err(_) => return false,
    };
    let mut found = false;
    while let Some(row) = rows.next().unwrap_or(None) {
        if let Ok(name) = row.get::<_, String>(1) {
            if name == col {
                found = true;
                break;
            }
        }
    }
    found
}

/// 加列；已存在则不动。SQLite 没有 `ADD COLUMN IF NOT EXISTS`，只能自己查。
fn ensure_column(conn: &Connection, table: &str, col: &str, decl: &str) -> Result<bool> {
    if has_column(conn, table, col) {
        return Ok(false);
    }
    conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {col} {decl}"))?;
    Ok(true)
}

/// 逐版本迁移：只加列、只回填，不做破坏性操作。
///
/// 老库可能跳着版本升上来，所以每一步都靠「列是否存在」判断，可重复执行。
fn migrate(conn: &Connection) -> Result<()> {
    // ── v1：语义检索与来源分层
    ensure_column(conn, "memory", "vector", "BLOB")?;
    if ensure_column(conn, "memory", "source", "TEXT NOT NULL DEFAULT 'chat'")? {
        // 老库里没有 from_episode 的都是手写/工具写入的，标 manual 比 chat 准
        conn.execute("UPDATE memory SET source = 'manual' WHERE from_episode IS NULL", [])?;
    }

    // ── v2：溯源 / 版本链 / 语义类型 / 事件时间
    ensure_column(conn, "memory", "superseded_by", "INTEGER")?;
    ensure_column(conn, "memory", "supersedes", "INTEGER")?;
    if ensure_column(conn, "memory", "from_episodes", "TEXT")? {
        // 老的 from_episode 迁过来，溯源链从这一版开始真正写得上
        conn.execute(
            "UPDATE memory SET from_episodes = CAST(from_episode AS TEXT) WHERE from_episode IS NOT NULL",
            [],
        )?;
    }
    ensure_column(conn, "memory", "mtype", "TEXT NOT NULL DEFAULT 'fact'")?;
    if ensure_column(conn, "memory", "valid_from", "TEXT")? {
        // 老数据没有事件时间，用写入时间充数（比空着强）
        conn.execute("UPDATE memory SET valid_from = created_at WHERE valid_from IS NULL", [])?;
    }
    conn.execute_batch("CREATE INDEX IF NOT EXISTS idx_mem_superseded ON memory(superseded_by);")?;

    Ok(())
}

pub(crate) fn row_to_memory(r: &rusqlite::Row) -> rusqlite::Result<Memory> {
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
        from_episodes: r.get(9)?,
        superseded_by: r.get(10)?,
        supersedes: r.get(11)?,
        mtype: r.get(12)?,
        valid_from: r.get(13)?,
        attachments: Vec::new(),
        score: None,
    })
}

pub fn now_iso() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".into())
}

pub fn now_iso_minus_minutes(minutes: i64) -> String {
    let t = time::OffsetDateTime::now_utc() - time::Duration::minutes(minutes);
    t.format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".into())
}

/// 解析 RFC3339 → OffsetDateTime，失败时返回纪元。
pub fn parse_iso(s: &str) -> time::OffsetDateTime {
    time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339)
        .unwrap_or(time::OffsetDateTime::UNIX_EPOCH)
}

/// 两个时间是否同一天（UTC）。
pub fn same_utc_day(a: &str, b: &str) -> bool {
    let (x, y) = (parse_iso(a), parse_iso(b));
    x.date() == y.date()
}

/// 距今天数（可以带小数）。
pub fn days_since(iso: &str) -> f64 {
    let then = parse_iso(iso);
    let now = time::OffsetDateTime::now_utc();
    (now - then).as_seconds_f64() / 86_400.0
}

pub fn require_db_path(root: &Path) -> Result<PathBuf> {
    let p = root.join("memory.db");
    if !p.exists() {
        return Err(anyhow!("{} 不存在，先跑一次 memory add 或 memory init", p.display()));
    }
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 每次用独立的临时目录，用完删掉。
    fn tmp_db() -> Db {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("memory-test-{}-{}", std::process::id(), nanos));
        Db::open(&dir).expect("open")
    }

    fn add(db: &Db, content: &str, mtype: &str) -> i64 {
        db.memory_add(&NewMemory {
            content,
            tags: Some("t"),
            importance: 3,
            source: "chat",
            mtype,
            from_episodes: None,
            valid_from: None,
        })
        .expect("add")
    }

    #[test]
    fn open_is_idempotent_and_migrates() {
        let db = tmp_db();
        let dir = db.root.clone();
        assert_eq!(db.meta_get("schema_version").as_deref(), Some(SCHEMA_VERSION));
        // 重复 open 不应报错（迁移必须可重入）
        drop(db);
        let db2 = Db::open(&dir).expect("reopen");
        assert_eq!(db2.meta_get("schema_version").as_deref(), Some(SCHEMA_VERSION));
        drop(db2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn supersede_keeps_both_versions() {
        let db = tmp_db();
        let old = add(&db, "我不喜欢吃苹果", "preference");
        let new = db
            .memory_supersede(
                old,
                &NewMemory {
                    content: "以前不爱吃苹果，现在爱吃了",
                    tags: Some("饮食"),
                    importance: 4,
                    source: "chat",
                    mtype: "preference",
                    from_episodes: Some("12,13"),
                    valid_from: None,
                },
            )
            .expect("supersede");

        // 两个版本都在，链是通的
        let chain = db.memory_chain(new).expect("chain");
        assert_eq!(chain.len(), 2);
        assert_eq!(chain[0].id, old);
        assert_eq!(chain[1].id, new);
        assert_eq!(chain[1].supersedes, Some(old));
        assert_eq!(chain[1].from_episodes.as_deref(), Some("12,13"));

        // 但检索层只看当前版本
        assert!(db.memory_find_same("我不喜欢吃苹果").expect("find").is_none());
        assert!(db.memory_find_same("以前不爱吃苹果，现在爱吃了")
            .expect("find")
            .is_some());
        let listed = db.memory_list(10, None).expect("list");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, new);

        let dir = db.root.clone();
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn new_memory_carries_provenance() {
        let db = tmp_db();
        let id = db
            .memory_add(&NewMemory {
                content: "猫今天喝了水",
                tags: None,
                importance: 3,
                source: "chat",
                mtype: "event",
                from_episodes: Some("454,455"),
                valid_from: Some("2026-12-01T00:00:00Z"),
            })
            .expect("add");
        let m = db.memory_get(id).expect("get").expect("some");
        assert_eq!(m.mtype, "event");
        assert_eq!(m.from_episodes.as_deref(), Some("454,455"));
        assert_eq!(m.valid_from.as_deref(), Some("2026-12-01T00:00:00Z"));
        assert!(m.superseded_by.is_none());

        let dir = db.root.clone();
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn forget_still_hides_from_search() {
        let db = tmp_db();
        let id = add(&db, "一条会被忘掉的记忆", "fact");
        assert!(db.memory_forget(id).expect("forget"));
        assert!(db.memory_get(id).expect("get").is_none());
        let dir = db.root.clone();
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
