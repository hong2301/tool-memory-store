//! 向量化：把文本转成 embedding，用于语义检索。
//!
//! 与 chat 共用同一个 provider（MEMORY_API_BASE / MEMORY_API_KEYS），
//! 只是走 /embeddings 端点。
//!
//! 设计原则：**失败必须降级**。embedding 拿不到就退回关键词检索，
//! 不能因为网络或余额问题让 query 直接失败。

use anyhow::{anyhow, Result};
use serde_json::json;

use crate::consolidate::next_key;

#[derive(Clone)]
pub struct EmbedConfig {
    pub base_url: String,
    pub model: String,
    pub dimensions: u32,
}

impl EmbedConfig {
    pub fn from_env() -> Option<Self> {
        let model = std::env::var("MEMORY_EMBED_MODEL")
            .ok()
            .or_else(|| Some("top-embedding".to_string()))?;
        if model.trim().is_empty() {
            return None;
        }
        let base_url = std::env::var("MEMORY_EMBED_BASE")
            .or_else(|_| std::env::var("MEMORY_API_BASE"))
            .unwrap_or_else(|_| "https://ark.cn-beijing.volces.com/api/v3".to_string());
        let dimensions = std::env::var("MEMORY_EMBED_DIM")
            .ok()
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(2048);
        Some(Self { base_url, model, dimensions })
    }

    pub fn enabled(&self) -> bool {
        true
    }
}

/// 一次算一条文本的向量。返回 f32 数组。
pub fn embed(cfg: &EmbedConfig, keys: &[String], text: &str) -> Result<Vec<f32>> {
    if keys.is_empty() {
        return Err(anyhow!("没有 API key"));
    }
    let url = format!("{}/embeddings/multimodal", cfg.base_url.trim_end_matches('/'));

    let mut last_err = String::new();
    for attempt in 0..3u32 {
        let key = next_key(keys);
        let body = json!({
            "model": cfg.model,
            "input": [{ "type": "text", "text": text }],
        });
        let r = ureq::post(&url)
            .set("Authorization", &format!("Bearer {key}"))
            .set("Content-Type", "application/json")
            .timeout(std::time::Duration::from_secs(20))
            .send_json(body);

        match r {
            Ok(resp) => {
                let v: serde_json::Value =
                    resp.into_json().map_err(|e| anyhow!("响应不是 JSON：{e}"))?;
                let arr = v["data"]["embedding"]
                    .as_array()
                    .or_else(|| v["data"][0]["embedding"].as_array())
                    .ok_or_else(|| anyhow!("响应里没有 embedding：{}", v))?;
                let vec: Vec<f32> = arr
                    .iter()
                    .filter_map(|x| x.as_f64().map(|f| f as f32))
                    .collect();
                if vec.is_empty() {
                    return Err(anyhow!("embedding 为空"));
                }
                return Ok(vec);
            }
            Err(ureq::Error::Status(code, resp)) => {
                let body_txt = resp.into_string().unwrap_or_default();
                last_err = format!(
                    "HTTP {code}: {}",
                    body_txt.chars().take(160).collect::<String>()
                );
                // 1113 余额不足 / 401 鉴权 → 不重试
                if !(code == 429 || (500..600).contains(&code)) {
                    return Err(anyhow!("{last_err}"));
                }
                std::thread::sleep(std::time::Duration::from_secs(1 + attempt as u64));
            }
            Err(e) => {
                last_err = format!("{e}");
                std::thread::sleep(std::time::Duration::from_secs(1));
            }
        }
    }
    Err(anyhow!("重试 3 次仍失败：{last_err}"))
}

/// f32 数组 ↔ 字节（存 SQLite BLOB）
pub fn to_bytes(v: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(v.len() * 4);
    for f in v {
        out.extend_from_slice(&f.to_le_bytes());
    }
    out
}

pub fn from_bytes(b: &[u8]) -> Vec<f32> {
    b.chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

/// 余弦相似度（两个向量长度不一致时返回 0）
pub fn cosine(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let mut dot = 0.0f32;
    let mut na = 0.0f32;
    let mut nb = 0.0f32;
    for i in 0..a.len() {
        dot += a[i] * b[i];
        na += a[i] * a[i];
        nb += b[i] * b[i];
    }
    if na == 0.0 || nb == 0.0 {
        return 0.0;
    }
    dot / (na.sqrt() * nb.sqrt())
}
