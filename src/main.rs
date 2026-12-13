//! memory —— 通用记忆库
//!
//! 一切皆记忆，记忆即文本，附件从属。

mod blob;
mod config;
mod consolidate;
mod embed;
mod db;
mod maintain;
mod search;

use anyhow::{anyhow, Result};
use clap::{Parser, Subcommand};
use std::path::PathBuf;

use config::Config;
use db::{now_iso, Db, NewMemory};
use embed::EmbedConfig;
use search::{search_with, SearchOptions, Semantic};

/// 读一次统一的 API 配置（chat 和 embedding 共用 base/key）
fn api_keys() -> Vec<String> {
    std::env::var("MEMORY_API_KEYS")
        .or_else(|_| std::env::var("GLM_API_KEYS"))
        .or_else(|_| std::env::var("MEMORY_API_KEY"))
        .or_else(|_| std::env::var("GLM_API_KEY"))
        .map(|raw| {
            raw.split(|c| c == ',' || c == ';' || c == '\n')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// 给一条记忆算向量（失败静默，留给 reindex 补）
fn try_embed(db: &Db, cfg: &EmbedConfig, keys: &[String], id: i64, content: &str) {
    if let Ok(v) = embed::embed(cfg, keys, content) {
        let _ = db.memory_set_vector(id, &embed::to_bytes(&v));
    }
}

#[derive(Parser)]
#[command(name = "memory", version, about = "通用记忆库：一切皆记忆，记忆即文本")]
struct Cli {
    /// 数据目录（默认 $MEMORY_HOME 或 ./data）
    #[arg(long, global = true, env = "MEMORY_HOME")]
    data: Option<String>,

    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// 写入一条记忆
    Add {
        content: String,
        #[arg(long)]
        tags: Option<String>,
        #[arg(long, default_value_t = 3)]
        importance: i64,
        /// 同时挂上附件（可多次）
        #[arg(long = "attach")]
        attach: Vec<String>,
    },
    /// 检索：给一句话，返回权重最高的几条
    Query {
        text: String,
        #[arg(long, default_value_t = 5)]
        top: usize,
        /// 结果最低分；不传则用 config.json 里的 min_score
        #[arg(long)]
        min_score: Option<f64>,
        /// 排除这些 id（逗号分隔），用于会话已注入去重
        #[arg(long)]
        exclude: Option<String>,
        #[arg(long)]
        tag: Option<String>,
        /// 纯文本输出（默认 JSON）
        #[arg(long)]
        plain: bool,
    },
    /// 取一条完整记忆（含附件）
    Get {
        id: i64,
        #[arg(long)]
        text: bool,
    },
    /// 看一条记忆的版本链：它取代了谁、又被谁取代
    History { id: i64 },
    /// 列最近的记忆
    List {
        #[arg(long, default_value_t = 20)]
        limit: i64,
        #[arg(long)]
        tag: Option<String>,
    },
    /// 给某条记忆挂附件
    Attach {
        id: i64,
        file: String,
        #[arg(long)]
        kind: Option<String>,
    },
    /// 软删除（不物理删，可恢复）
    Forget { id: i64 },
    /// 初始化数据目录：建库 + 写一份 config.json 示例
    Init,
    /// 统计
    Stats,
    /// 存入待整理素材（不进检索）。给一段文本，或从 stdin 读
    Stage {
        /// 文本内容；省略或写 `-` 时从 stdin 读
        text: Option<String>,
        #[arg(long)]
        source: Option<String>,
    },
    /// 整理：episode → memory（需要模型）。一次连续消化多批，直到 pending 清空
    Consolidate {
        /// dry-run 时列出全部 pending（默认只列一批）
        #[arg(long)]
        all: bool,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        verbose: bool,
    },
    /// 整理日记：主人写的日记 → 这只猫自己的持久特征（"灵魂"）
    ///
    /// 和 consolidate 的区别：输入不是 episode 表，是一段直接给的文本；
    /// prompt 不同（事件→特征）；写进去的 importance 只给 4-5。
    Diary {
        /// 日记正文；省略或写 `-` 时从 stdin 读
        text: Option<String>,
        /// 这篇日记的日期（可选），会拼到正文开头
        #[arg(long)]
        date: Option<String>,
        /// 只提炼看结果，不写库
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        verbose: bool,
    },

    /// 库自身的维护（不需要模型）
    Prune {
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        verbose: bool,
    },
    /// 导出 JSONL
    Export { file: String },
    /// 从 JSONL 导入
    Import { file: String },
    /// 给还没有向量的记忆补算（换 embedding 模型后要跑一次）
    Reindex {
        #[arg(long)]
        verbose: bool,
    },

    /// 内部：后台整理入口（不列在 help 里）
    #[command(hide = true)]
    #[command(name = "_consolidate_bg")]
    ConsolidateBg,
}

fn data_dir(cli: &Cli) -> PathBuf {
    match &cli.data {
        Some(d) => PathBuf::from(d),
        None => {
            let env = std::env::var("MEMORY_HOME").ok();
            match env {
                Some(d) => PathBuf::from(d),
                None => PathBuf::from("data"),
            }
        }
    }
}

fn main() {
    if let Err(e) = run() {
        eprintln!("错误：{e}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    let dir = data_dir(&cli);
    let db = Db::open(&dir)?;

    match cli.cmd {
        Cmd::Add {
            content,
            tags,
            importance,
            attach,
        } => {
            let nm = NewMemory {
                content: &content,
                tags: tags.as_deref(),
                importance: importance.clamp(1, 3),
                source: "manual",
                mtype: "fact",
                from_episodes: None,
                valid_from: None,
            };
            let id = db.memory_add(&nm)?;
            let conf = Config::load(&dir);
            if let Some(cfg) = EmbedConfig::from_config(&conf) {
                try_embed(&db, &cfg, &conf.api_keys, id, &content);
            }
            for f in &attach {
                link_attachment(&db, id, f, None)?;
            }
            println!("{}", serde_json::json!({"id": id, "ok": true}));
        }

        Cmd::Query {
            text,
            top,
            min_score,
            exclude,
            tag,
            plain,
        } => {
            let exclude_ids: Vec<i64> = exclude
                .as_deref()
                .map(|s| {
                    s.split(',')
                        .filter_map(|x| x.trim().parse::<i64>().ok())
                        .collect()
                })
                .unwrap_or_default();
            let conf = Config::load(&dir);
            let opts = SearchOptions {
                top,
                // 命令行显式给了就用命令行的（含显式 0），否则用配置里的阈值
                min_score: min_score.unwrap_or(conf.min_score),
                exclude: exclude_ids,
                tag,
            };
            let cfg_opt = EmbedConfig::from_config(&conf);
            let sem = cfg_opt.as_ref().map(|c| Semantic {
                cfg: c,
                keys: &conf.api_keys,
            });
            let hits = search_with(&db, &text, &opts, sem.as_ref())?;
            db.memory_touch(&hits.iter().map(|m| m.id).collect::<Vec<_>>())?;

            if plain {
                if hits.is_empty() {
                    println!("（无相关记忆）");
                } else {
                    for m in &hits {
                        let tags = m.tags.as_deref().unwrap_or("");
                        println!(
                            "[#{} {:.1}分 {} {}] {}",
                            m.id,
                            m.score.unwrap_or(0.0),
                            m.mtype,
                            if tags.is_empty() { String::new() } else { format!(" {}", tags) },
                            m.content
                        );
                        for a in &m.attachments {
                            println!("    {} {}", a.kind, a.path);
                        }
                    }
                }
            } else {
                println!("{}", serde_json::to_string_pretty(&hits)?);
            }
            // 输出之后才检查是否要整理（零打扰）
            consolidate::maybe_trigger(&db, &dir);
        }

        Cmd::Get { id, text: plain } => match db.memory_get(id)? {
            Some(m) => {
                if plain {
                    println!("#{} [{}] {} {}", m.id, m.importance, m.mtype, m.content);
                    if let Some(s) = m.superseded_by {
                        println!("  ⤷ 已被 #{} 取代", s);
                    }
                    if let Some(s) = m.supersedes {
                        println!("  ⤶ 取代了 #{}（历史版本）", s);
                    }
                    if let Some(eps) = &m.from_episodes {
                        println!("  来源 episode: {}", eps);
                    }
                    for a in &m.attachments {
                        println!("  {} {} ({} B)", a.kind, a.path, a.size.unwrap_or(0));
                    }
                } else {
                    println!("{}", serde_json::to_string_pretty(&m)?);
                }
            }
            None => {
                eprintln!("没有 #{}（或已标记 stale）", id);
                std::process::exit(2);
            }
        },

        Cmd::History { id } => {
            let chain = db.memory_chain(id)?;
            if chain.is_empty() {
                eprintln!("没有 #{}", id);
                std::process::exit(2);
            }
            println!("#{} 共 {} 个版本（从旧到新）：", id, chain.len());
            for m in &chain {
                println!(
                    "  #{:<4} {:<10} [{}] {} {}{}",
                    m.id,
                    m.valid_from.as_deref().unwrap_or(&m.created_at),
                    m.importance,
                    m.mtype,
                    m.content,
                    if m.superseded_by.is_some() { "  (已取代)" } else { "  (当前)" }
                );
            }
        }

        Cmd::List { limit, tag } => {
            let items = db.memory_list(limit, tag.as_deref())?;
            for m in &items {
                let tags = m.tags.as_deref().unwrap_or("");
                println!(
                    "#{:<5} [{}] {:<10} {}{}",
                    m.id,
                    m.importance,
                    m.mtype,
                    m.content,
                    if tags.is_empty() { String::new() } else { format!("  ({})", tags) }
                );
            }
            println!("--- 共 {} 条", items.len());
        }

        Cmd::Attach { id, file, kind } => {
            if db.memory_get(id)?.is_none() {
                return Err(anyhow!("没有 #{}", id));
            }
            let aid = link_attachment(&db, id, &file, kind.as_deref())?;
            println!("{}", serde_json::json!({"attachment_id": aid, "ok": true}));
        }

        Cmd::Forget { id } => {
            let ok = db.memory_forget(id)?;
            println!("{}", serde_json::json!({"forgotten": ok, "id": id}));
            if !ok {
                std::process::exit(2);
            }
        }

        Cmd::Init => {
            let wrote = Config::write_example(&dir)?;
            println!(
                "{}",
                serde_json::json!({
                    "data_dir": dir.display().to_string(),
                    "config_written": wrote,
                    "db": dir.join("memory.db").display().to_string(),
                })
            );
            if wrote {
                eprintln!("已写 {}，把 api_keys / chat_model / embed_model 填上", dir.join("config.json").display());
            }
        }

        Cmd::Stats => {
            println!("{}", serde_json::to_string_pretty(&db.stats()?)?);
            consolidate::maybe_trigger(&db, &dir);
        }

        Cmd::Stage { text, source } => {
            // stage 只认文本。文件和其它东西都是附件，读取是调用方的事。
            let content = match text.as_deref() {
                Some(s) if s != "-" => s.to_string(),
                _ => {
                    use std::io::Read;
                    let mut s = String::new();
                    std::io::stdin().read_to_string(&mut s)?;
                    s
                }
            };
            if content.trim().is_empty() {
                return Err(anyhow!("内容为空，没有东西可存"));
            }
            let id = db.episode_add(&content, source.as_deref())?;
            println!("{}", serde_json::json!({"episode_id": id, "ok": true}));
            consolidate::maybe_trigger(&db, &dir);
        }

        Cmd::Consolidate {
            all,
            dry_run,
            verbose,
        } => {
            let conf = Config::load(&dir);
            if dry_run {
                // dry-run 只是列清单，不需要模型也不需要 key
                let total = db.pending_count()?;
                let eps = db.episode_pending(if all { total.max(1) } else { 20 })?;
                println!("待整理 episode：{} 条（下面列 {} 条）", total, eps.len());
                for e in &eps {
                    println!(
                        "  #{} [{}] {} 字",
                        e.id,
                        e.source.as_deref().unwrap_or("-"),
                        e.content.chars().count()
                    );
                }
                return Ok(());
            }
            let cfg = consolidate::LlmConfig::from_config(&conf)?;
            let pid = std::process::id();
            if !db.lock_acquire(pid)? {
                return Err(anyhow!("另一个整理进程正在跑"));
            }
            let ecfg = EmbedConfig::from_config(&conf);
            let dedup = ecfg.as_ref().map(|c| consolidate::Dedup {
                cfg: c,
                keys: &conf.api_keys,
                threshold: conf.dedup_threshold,
            });
            let result = consolidate::run(&db, &cfg, dedup.as_ref(), verbose);
            let _ = db.lock_release(pid);
            let n = result?;
            println!("{}", serde_json::json!({"written": n, "ok": true}));
        }

        Cmd::Diary {
            text,
            date,
            dry_run,
            verbose,
        } => {
            let content = match text.as_deref() {
                Some(s) if s != "-" => s.to_string(),
                _ => {
                    use std::io::Read;
                    let mut s = String::new();
                    std::io::stdin().read_to_string(&mut s)?;
                    s
                }
            };
            if content.trim().is_empty() {
                return Err(anyhow!("日记是空的"));
            }

            let conf = Config::load(&dir);
            let cfg = consolidate::LlmConfig::from_config(&conf)?;
            let ecfg = EmbedConfig::from_config(&conf);
            let dedup = ecfg.as_ref().map(|c| consolidate::Dedup {
                cfg: c,
                keys: &conf.api_keys,
                threshold: conf.dedup_threshold,
            });

            match consolidate::run_diary(
                &db,
                &cfg,
                dedup.as_ref(),
                &content,
                date.as_deref(),
                dry_run,
                verbose,
            ) {
                Ok(st) => {
                    println!(
                        "{}",
                        serde_json::json!({
                            "ok": true,
                            "dry_run": dry_run,
                            "extracted": st.extracted,
                            "written": st.written,
                            "merged": st.merged,
                            "skipped": st.skipped,
                        })
                    );
                    if dry_run {
                        eprintln!("（dry-run，没有写库）");
                    }
                }
                Err(e) => {
                    // 整理失败时原文不一定还在（用户不存文件），
                    // 所以把正文打到 stderr，至少能捞回来。
                    eprintln!("整理失败：{e}");
                    eprintln!("--- 下面是这篇日记的原文，可以重新喂一次 ---");
                    eprintln!("{content}");
                    return Err(e);
                }
            }
        }

        Cmd::ConsolidateBg => {
            let pid = std::process::id();
            if !db.lock_acquire(pid)? {
                return Ok(());
            }
            let bg_conf = Config::load(&dir);
            let cfg = match consolidate::LlmConfig::from_config(&bg_conf) {
                Ok(c) => c,
                Err(e) => {
                    let _ = db.meta_set("last_attempt_at", &now_iso());
                    let _ = db.meta_set("last_error", &format!("{e}"));
                    let _ = db.lock_release(pid);
                    return Ok(());
                }
            };
            let ecfg = EmbedConfig::from_config(&bg_conf);
            let dedup = ecfg.as_ref().map(|c| consolidate::Dedup {
                cfg: c,
                keys: &bg_conf.api_keys,
                threshold: bg_conf.dedup_threshold,
            });
            let r = consolidate::run(&db, &cfg, dedup.as_ref(), false);
            let _ = db.lock_release(pid);
            r?;
        }

        Cmd::Prune { dry_run, verbose } => {
            let opts = maintain::PruneOptions {
                dry_run,
                ..Default::default()
            };
            let r = maintain::run(&db, &opts, verbose)?;
            println!(
                "{}",
                serde_json::json!({
                    "merged": r.merged,
                    "demoted": r.demoted,
                    "promoted": r.promoted,
                    "staled": r.staled,
                    "dry_run": dry_run,
                })
            );
        }

        Cmd::Export { file } => {
            let items = db.memory_list(1_000_000, None)?;
            let mut out = String::new();
            for m in &items {
                out.push_str(&serde_json::to_string(m)?);
                out.push('\n');
            }
            std::fs::write(&file, out)?;
            println!("{}", serde_json::json!({"exported": items.len(), "file": file}));
        }

        Cmd::Reindex { verbose } => {
            let conf = Config::load(&dir);
            let cfg = EmbedConfig::from_config(&conf)
                .ok_or_else(|| anyhow!("没配 embed_model / api_keys，无法补向量"))?;
            let keys = conf.api_keys.clone();
            let missing = db.memory_missing_vectors()?;
            if missing.is_empty() {
                println!("{}", serde_json::json!({"done": 0, "msg": "所有记忆都有向量"}));
                return Ok(());
            }
            let mut ok = 0usize;
            let mut fail = 0usize;
            for (id, content) in &missing {
                match embed::embed(&cfg, &keys, content) {
                    Ok(v) => {
                        db.memory_set_vector(*id, &embed::to_bytes(&v))?;
                        ok += 1;
                        if verbose {
                            eprintln!("  #{} ✓ ({} 维)", id, v.len());
                        }
                    }
                    Err(e) => {
                        fail += 1;
                        if verbose {
                            eprintln!("  #{} ✗ {e}", id);
                        }
                    }
                }
            }
            println!("{}", serde_json::json!({"done": ok, "failed": fail}));
        }

        Cmd::Import { file } => {
            let text = std::fs::read_to_string(&file)?;
            let mut n = 0usize;
            for line in text.lines() {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                let v: serde_json::Value = match serde_json::from_str(line) {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                let content = v["content"].as_str().unwrap_or("").to_string();
                if content.is_empty() {
                    continue;
                }
                if db.memory_find_same(&content)?.is_some() {
                    continue;
                }
                let imp = v["importance"].as_i64().unwrap_or(3).clamp(1, 5);
                let tags = v["tags"].as_str();
                let mtype = v["mtype"].as_str().unwrap_or("fact");
                let source = v["source"].as_str().unwrap_or("manual");
                let from_eps = v["from_episodes"].as_str();
                let valid = v["valid_from"].as_str();
                let nm = NewMemory {
                    content: &content,
                    tags,
                    importance: imp,
                    source,
                    mtype,
                    from_episodes: from_eps,
                    valid_from: valid,
                };
                db.memory_add(&nm)?;
                n += 1;
            }
            println!("{}", serde_json::json!({"imported": n}));
        }
    }

    Ok(())
}

fn link_attachment(db: &Db, memory_id: i64, file: &str, kind_override: Option<&str>) -> Result<i64> {
    let src = PathBuf::from(file);
    let (rel, hash, size) = blob::store(&db.blobs_dir(), &src)?;
    let mime = blob::mime_of(&src);
    let kind = kind_override
        .map(|s| s.to_string())
        .unwrap_or_else(|| blob::kind_of(&src, mime).to_string());
    db.attachment_add(memory_id, &kind, &rel, mime, Some(size), Some(&hash))
}
