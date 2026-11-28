//! 附件存储：按内容哈希寻址，天然去重。
//!
//! 布局：
//!   data/blobs/<sha256 前 2 位>/<sha256 后 62 位>
//!
//! 不解析内容——图片/音频/文档原样存，猜内容是模型的事。

use anyhow::{anyhow, Result};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

/// 把一个文件存进 blobs，返回 (相对路径, sha256, 大小)。
pub fn store(blobs_dir: &Path, src: &Path) -> Result<(String, String, i64)> {
    if !src.is_file() {
        return Err(anyhow!("不是文件：{}", src.display()));
    }
    let mut f = fs::File::open(src)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut size: i64 = 0;
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        size += n as i64;
    }
    let hash = format!("{:x}", hasher.finalize());
    let rel = format!("{}/{}", &hash[..2], &hash[2..]);
    let dest = blobs_dir.join(&rel);

    if !dest.exists() {
        fs::create_dir_all(dest.parent().unwrap())?;
        // 大文件用 copy 而不是读进内存
        fs::copy(src, &dest)?;
    }

    Ok((rel, hash, size))
}

/// 根据扩展名猜 mime（够用就行，猜不出返回 None）。
pub fn mime_of(path: &Path) -> Option<&'static str> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())?;
    Some(match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        "heic" => "image/heic",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "m4a" => "audio/mp4",
        "ogg" => "audio/ogg",
        "flac" => "audio/flac",
        "aac" => "audio/aac",
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "pdf" => "application/pdf",
        "txt" => "text/plain",
        "md" => "text/markdown",
        "json" => "application/json",
        "csv" => "text/csv",
        "zip" => "application/zip",
        _ => return None,
    })
}

/// 根据 mime 或扩展名判断 kind。
pub fn kind_of(path: &Path, mime: Option<&str>) -> &'static str {
    if let Some(m) = mime {
        if m.starts_with("image/") {
            return "image";
        }
        if m.starts_with("audio/") {
            return "audio";
        }
        if m.starts_with("video/") {
            return "video";
        }
        if m.starts_with("text/") {
            return "text";
        }
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "svg" | "heic" => "image",
        "mp3" | "wav" | "m4a" | "ogg" | "flac" | "aac" => "audio",
        "mp4" | "mov" | "webm" | "mkv" => "video",
        "txt" | "md" | "json" | "csv" => "text",
        _ => "file",
    }
}

/// 给调用方一个可直接读的绝对路径。
pub fn absolute(blobs_dir: &Path, rel: &str) -> PathBuf {
    blobs_dir.join(rel)
}
