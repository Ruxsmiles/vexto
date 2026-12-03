//! 本地「已发送」列表（M2）。
//!
//! 首版不写入服务器 Sent（`mail_sent_copy` 只影响后续版本 / IMAP APPEND），
//! 这里维护一份本地记录：时间、收件人、主题与正文摘要，最多 200 条。

use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config;

const MAX_SENT: usize = 200;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SentMeta {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub account: String,
    #[serde(default)]
    pub to: String,
    #[serde(default)]
    pub cc: String,
    #[serde(default)]
    pub subject: String,
    /// 正文前 120 个字符。
    #[serde(default)]
    pub preview: String,
    #[serde(default)]
    pub at_ms: i64,
}

pub fn path() -> PathBuf {
    config::data_dir().join("mail-sent.json")
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn preview(body: &str) -> String {
    let one_line: String = body
        .chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .collect();
    one_line.trim().chars().take(120).collect()
}

pub fn load_from(p: &Path) -> Vec<SentMeta> {
    let Ok(text) = std::fs::read_to_string(p) else {
        return Vec::new();
    };
    serde_json::from_str::<Vec<SentMeta>>(&text).unwrap_or_default()
}

pub fn save_to(p: &Path, items: &[SentMeta]) -> Result<(), String> {
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("无法创建目录：{e}"))?;
    }
    let tmp = p.with_extension("json.tmp");
    let text = serde_json::to_string(items).map_err(|e| format!("序列化已发送列表失败：{e}"))?;
    let write = || -> std::io::Result<()> {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        if let Err(rename_err) = std::fs::rename(&tmp, p) {
            std::fs::copy(&tmp, p).map_err(|copy_err| {
                std::io::Error::new(
                    rename_err.kind(),
                    format!("{rename_err}；复制回退也失败：{copy_err}"),
                )
            })?;
            let _ = std::fs::remove_file(&tmp);
        }
        Ok(())
    };
    if let Err(e) = write() {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("写入已发送列表失败：{e}"));
    }
    Ok(())
}

/// 追加一条并落盘；失败不影响「信已经发出去了」的结果，由调用方只记日志。
pub fn append(account: &str, to: &str, cc: &str, subject: &str, body: &str) -> Result<SentMeta, String> {
    let meta = SentMeta {
        id: format!("s{}{:x}", now_ms(), std::process::id()),
        account: account.to_string(),
        to: to.to_string(),
        cc: cc.to_string(),
        subject: subject.to_string(),
        preview: preview(body),
        at_ms: now_ms(),
    };
    let p = path();
    let mut items = load_from(&p);
    items.insert(0, meta.clone());
    items.truncate(MAX_SENT);
    save_to(&p, &items)?;
    Ok(meta)
}

pub fn list(limit: usize) -> Vec<SentMeta> {
    let mut items = load_from(&path());
    items.truncate(limit);
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "vexto-mail-sent-{}-{tag}.json",
            std::process::id()
        ))
    }

    #[test]
    fn save_and_load_roundtrip() {
        let p = temp_path("roundtrip");
        let _ = std::fs::remove_file(&p);
        let items = vec![SentMeta {
            id: "s1".into(),
            account: "a1".into(),
            to: "b@example.com".into(),
            cc: String::new(),
            subject: "hi".into(),
            preview: "hello".into(),
            at_ms: 1,
        }];
        save_to(&p, &items).unwrap();
        let loaded = load_from(&p);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].subject, "hi");
        assert!(!p.with_extension("json.tmp").exists());
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn corrupt_file_is_empty() {
        let p = temp_path("corrupt");
        std::fs::write(&p, b"nope").unwrap();
        assert!(load_from(&p).is_empty());
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn preview_flattens_newlines_and_caps_length() {
        let text = format!("line1\nline2{}", "x".repeat(200));
        let p = preview(&text);
        assert!(!p.contains('\n'));
        assert_eq!(p.chars().count(), 120);
    }
}
