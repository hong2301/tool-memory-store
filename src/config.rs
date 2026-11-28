//! 配置：优先级 环境变量 > `<数据目录>/config.json` > 内置默认
//!
//! 放在数据目录里的好处：配置跟着记忆库走，拷走目录就是完整环境。

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    /// API 基础地址（chat 和 embedding 共用）
    #[serde(default = "default_base")]
    pub api_base: String,
    /// API key 池，轮换使用
    #[serde(default)]
    pub api_keys: Vec<String>,
    /// 整理用的 chat 模型（火山是 ep-xxxxx，GLM 是 glm-4.5-air）
    #[serde(default = "default_chat")]
    pub chat_model: String,
    /// 向量化用的模型；为空则不启用语义检索
    #[serde(default)]
    pub embed_model: String,
    /// 向量维度
    #[serde(default = "default_dim")]
    pub embed_dim: u32,
    /// 语义检索的相似度阈值（低于这个分数的结果会被丢弃）
    #[serde(default = "default_min")]
    pub min_score: f64,
    /// 整理时判为"语义重复"的余弦阈值
    #[serde(default = "default_dedup")]
    pub dedup_threshold: f32,
}

fn default_base() -> String {
    "https://ark.cn-beijing.volces.com/api/v3".to_string()
}
fn default_chat() -> String {
    "doubao-1-5-lite-32k-250115".to_string()
}
fn default_dim() -> u32 {
    2048
}
fn default_min() -> f64 {
    0.25
}
fn default_dedup() -> f32 {
    0.9
}

impl Default for Config {
    fn default() -> Self {
        Self {
            api_base: default_base(),
            api_keys: Vec::new(),
            chat_model: default_chat(),
            embed_model: String::new(),
            embed_dim: default_dim(),
            min_score: default_min(),
            dedup_threshold: default_dedup(),
        }
    }
}

impl Config {
    /// 读配置：先读 `<data_dir>/config.json`（可以不存在），再用环境变量覆盖。
    pub fn load(data_dir: &Path) -> Self {
        let file = data_dir.join("config.json");
        let mut cfg: Config = if file.is_file() {
            std::fs::read_to_string(&file)
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default()
        } else {
            Config::default()
        };

        // ── 环境变量覆盖
        if let Ok(v) = std::env::var("MEMORY_API_BASE") {
            if !v.trim().is_empty() {
                cfg.api_base = v.trim().to_string();
            }
        }
        if let Ok(v) = std::env::var("MEMORY_API_KEYS").or_else(|_| std::env::var("MEMORY_API_KEY")) {
            let keys: Vec<String> = v
                .split(|c| c == ',' || c == ';' || c == '\n')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            if !keys.is_empty() {
                cfg.api_keys = keys;
            }
        }
        if let Ok(v) = std::env::var("MEMORY_CHAT_MODEL").or_else(|_| std::env::var("MEMORY_MODEL")) {
            if !v.trim().is_empty() {
                cfg.chat_model = v.trim().to_string();
            }
        }
        if let Ok(v) = std::env::var("MEMORY_EMBED_MODEL") {
            if !v.trim().is_empty() {
                cfg.embed_model = v.trim().to_string();
            }
        }
        if let Ok(v) = std::env::var("MEMORY_EMBED_DIM") {
            if let Ok(n) = v.parse::<u32>() {
                cfg.embed_dim = n;
            }
        }
        if let Ok(v) = std::env::var("MEMORY_MIN_SCORE") {
            if let Ok(n) = v.parse::<f64>() {
                cfg.min_score = n;
            }
        }

        cfg
    }

    /// 写一份示例配置（不存在时才写）。
    pub fn write_example(data_dir: &Path) -> Result<bool> {
        let file = data_dir.join("config.json");
        if file.exists() {
            return Ok(false);
        }
        std::fs::create_dir_all(data_dir)?;
        let text = serde_json::to_string_pretty(&Config::default())?;
        std::fs::write(&file, text + "\n")?;
        Ok(true)
    }

    pub fn has_keys(&self) -> bool {
        !self.api_keys.is_empty()
    }

    pub fn embed_enabled(&self) -> bool {
        !self.embed_model.trim().is_empty() && self.has_keys()
    }
}
