//! 每账号本地邮件缓存（M1）。
//!
//! 文件：`%APPDATA%\vexto\mail\<account-id>.json`（开发构建自动是 `vexto-dev`）。
//! 只保存转换后的纯文本正文与元数据，不保存原始 MIME / HTML / 附件。
//!
//! 去重键是 `(uidvalidity, uid)`；`message_id` 作为兜底。`last_uid` 与
//! `seen` 必须先落盘再发通知，崩溃重启后不会重复提醒。

use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::config;

pub const MAX_MESSAGES: usize = 200;
pub const MAX_SEEN: usize = 2000;
// M2 通知去重使用；M1 先落结构，避免下一阶段再改缓存格式。
#[allow(dead_code)]
pub const MAX_NOTIFIED: usize = 2000;const VERSION: u32 = 1;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MailMeta {
    #[serde(default)]
    pub uid: u64,
    #[serde(default)]
    pub message_id: String,
    #[serde(default)]
    pub subject: String,
    /// 展示用「显示名 <地址>」。
    #[serde(default)]
    pub from: String,
    #[serde(default)]
    pub from_addr: String,
    #[serde(default)]
    pub to: String,
    /// 邮件时间（毫秒，UTC）。没有 Date 头时用 IMAP INTERNALDATE。
    #[serde(default)]
    pub date_ms: i64,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub unread: bool,
    /// 转换后的纯文本正文。
    #[serde(default)]
    pub body: String,
    /// 正文超出上限被截断。
    #[serde(default)]
    pub truncated: bool,
    /// 邮件过大，只取了头部。
    #[serde(default)]
    pub too_large: bool,
    /// 解析失败的提示；空 = 正常。
    #[serde(default)]
    pub parse_error: String,
    /// 提取到的验证码候选（M2）。
    #[serde(default)]
    pub otp: Vec<String>,
}

impl MailMeta {
    pub fn key(uidvalidity: u32, uid: u64) -> String {
        format!("{uidvalidity}:{uid}")
    }

    /// 列表接口不要正文，避免把全部邮件塞进 IPC。
    pub fn summary_json(&self) -> serde_json::Value {
        serde_json::json!({
            "uid": self.uid,
            "message_id": self.message_id,
            "subject": self.subject,
            "from": self.from,
            "from_addr": self.from_addr,
            "date_ms": self.date_ms,
            "size": self.size,
            "unread": self.unread,
            "too_large": self.too_large,
            "parse_error": self.parse_error,
            "otp": self.otp,
        })
    }

    pub fn detail_json(&self) -> serde_json::Value {
        let mut v = self.summary_json();
        if let Some(obj) = v.as_object_mut() {
            obj.insert("to".to_string(), serde_json::json!(self.to));
            obj.insert("body".to_string(), serde_json::json!(self.body));
            obj.insert("truncated".to_string(), serde_json::json!(self.truncated));
        }
        v
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MailCache {
    #[serde(default = "d_version")]
    pub version: u32,
    #[serde(default)]
    pub uidvalidity: u32,
    #[serde(default)]
    pub last_uid: u64,
    /// `(uidvalidity, uid)` 持久化去重。
    #[serde(default)]
    pub seen: Vec<String>,
    /// 已经提取 / 通知过的 `(uidvalidity, uid)`。
    #[serde(default)]
    pub notified: Vec<String>,
    #[serde(default)]
    pub messages: Vec<MailMeta>,
}

fn d_version() -> u32 {
    VERSION
}

impl Default for MailCache {
    fn default() -> Self {
        Self {
            version: VERSION,
            uidvalidity: 0,
            last_uid: 0,
            seen: Vec::new(),
            notified: Vec::new(),
            messages: Vec::new(),
        }
    }
}

impl MailCache {
    pub fn is_seen(&self, uidvalidity: u32, uid: u64) -> bool {
        let key = MailMeta::key(uidvalidity, uid);
        self.seen.iter().any(|k| k == &key)
    }

    pub fn mark_seen(&mut self, uidvalidity: u32, uid: u64) {
        let key = MailMeta::key(uidvalidity, uid);
        if !self.seen.iter().any(|k| k == &key) {
            self.seen.push(key);
            if self.seen.len() > MAX_SEEN {
                let drop = self.seen.len() - MAX_SEEN;
                self.seen.drain(0..drop);
            }
        }
    }

    // M2：验证码通知去重。
    #[allow(dead_code)]
    pub fn is_notified(&self, uidvalidity: u32, uid: u64) -> bool {
        let key = MailMeta::key(uidvalidity, uid);
        self.notified.iter().any(|k| k == &key)
    }

    #[allow(dead_code)]
    pub fn mark_notified(&mut self, uidvalidity: u32, uid: u64) {
        let key = MailMeta::key(uidvalidity, uid);
        if !self.notified.iter().any(|k| k == &key) {
            self.notified.push(key);
            if self.notified.len() > MAX_NOTIFIED {
                let drop = self.notified.len() - MAX_NOTIFIED;
                self.notified.drain(0..drop);
            }
        }
    }

    /// UIDVALIDITY 变化或首次同步：清空本地缓存，不通知历史邮件。
    pub fn reset(&mut self, uidvalidity: u32, last_uid: u64) {
        self.uidvalidity = uidvalidity;
        self.last_uid = last_uid;
        self.seen.clear();
        self.notified.clear();
        self.messages.clear();
    }

    /// 插入一条；同 uid 覆盖，同 message_id 跳过（兜底去重）。
    pub fn push(&mut self, meta: MailMeta) {
        if !meta.message_id.is_empty()
            && self
                .messages
                .iter()
                .any(|m| m.uid != meta.uid && m.message_id == meta.message_id)
        {
            return;
        }
        self.messages.retain(|m| m.uid != meta.uid);
        self.messages.push(meta);
        self.trim();
    }

    fn trim(&mut self) {
        self.messages.sort_by_key(|m| std::cmp::Reverse(m.uid));
        self.messages.truncate(MAX_MESSAGES);
    }

    pub fn unread_count(&self) -> u32 {
        self.messages.iter().filter(|m| m.unread).count() as u32
    }

    pub fn find(&self, uid: u64) -> Option<&MailMeta> {
        self.messages.iter().find(|m| m.uid == uid)
    }

    pub fn find_mut(&mut self, uid: u64) -> Option<&mut MailMeta> {
        self.messages.iter_mut().find(|m| m.uid == uid)
    }

    /// 列表按时间倒序（没有时间时按 uid 倒序）。
    pub fn list(&self, offset: usize, limit: usize) -> Vec<&MailMeta> {
        let mut items: Vec<&MailMeta> = self.messages.iter().collect();
        items.sort_by(|a, b| b.date_ms.cmp(&a.date_ms).then(b.uid.cmp(&a.uid)));
        items.into_iter().skip(offset).take(limit).collect()
    }
}

/// 账号 id 只保留文件名安全字符，防止配置被手改成 `../x`。
fn safe_id(id: &str) -> String {
    let s: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if s.is_empty() {
        "account".to_string()
    } else {
        s
    }
}

pub fn dir() -> PathBuf {
    config::data_dir().join("mail")
}

pub fn path(account_id: &str) -> PathBuf {
    dir().join(format!("{}.json", safe_id(account_id)))
}

pub fn load(account_id: &str) -> MailCache {
    load_from(&path(account_id))
}

pub fn load_from(p: &Path) -> MailCache {
    let Ok(text) = std::fs::read_to_string(p) else {
        return MailCache::default();
    };
    match serde_json::from_str::<MailCache>(&text) {
        Ok(cache) => cache,
        Err(e) => {
            crate::dlog::warn(&format!("mail: 缓存解析失败 {}：{e}", p.display()));
            MailCache::default()
        }
    }
}

/// 原子写：`.tmp` → 改名。失败时删掉临时文件，不覆盖旧缓存。
pub fn save(account_id: &str, cache: &MailCache) -> Result<(), String> {
    save_to(&path(account_id), cache)
}

pub fn save_to(p: &Path, cache: &MailCache) -> Result<(), String> {
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("无法创建邮件缓存目录：{e}"))?;
    }
    let tmp = p.with_extension("json.tmp");
    let text = serde_json::to_string(cache).map_err(|e| format!("序列化邮件缓存失败：{e}"))?;
    let write = || -> std::io::Result<()> {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        if let Err(rename_err) = std::fs::rename(&tmp, p) {
            // 某些用户目录（应用容器 / 重定向的 AppData）是 reparse point，
            // 同目录 rename 会返回 ERROR_NOT_SAME_DEVICE；退回复制再删临时文件。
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
        return Err(format!(
            "写入邮件缓存失败（{} → {}）：{e}",
            tmp.display(),
            p.display()
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(uid: u64, msg_id: &str) -> MailMeta {
        MailMeta {
            uid,
            message_id: msg_id.to_string(),
            subject: format!("s{uid}"),
            date_ms: uid as i64 * 1000,
            unread: true,
            ..MailMeta::default()
        }
    }

    #[test]
    fn reset_clears_everything_and_sets_last_uid() {
        let mut c = MailCache::default();
        c.uidvalidity = 1;
        c.last_uid = 10;
        c.push(meta(11, "m11"));
        c.mark_seen(1, 11);
        c.reset(2, 99);
        assert_eq!(c.uidvalidity, 2);
        assert_eq!(c.last_uid, 99);
        assert!(c.messages.is_empty());
        assert!(c.seen.is_empty());
    }

    #[test]
    fn seen_keys_include_uidvalidity() {
        let mut c = MailCache::default();
        c.mark_seen(1, 7);
        assert!(c.is_seen(1, 7));
        assert!(!c.is_seen(2, 7), "UIDVALIDITY 变化后旧 key 不能命中");
    }

    #[test]
    fn message_id_dedupes() {
        let mut c = MailCache::default();
        c.push(meta(1, "same"));
        c.push(meta(2, "same"));
        assert_eq!(c.messages.len(), 1);
        assert_eq!(c.messages[0].uid, 1);
    }

    #[test]
    fn same_uid_is_replaced() {
        let mut c = MailCache::default();
        c.push(meta(1, "a"));
        let mut m = meta(1, "b");
        m.subject = "new".into();
        c.push(m);
        assert_eq!(c.messages.len(), 1);
        assert_eq!(c.messages[0].subject, "new");
    }

    #[test]
    fn trims_to_max_messages() {
        let mut c = MailCache::default();
        for uid in 0..(MAX_MESSAGES as u64 + 20) {
            c.push(meta(uid + 1, &format!("m{uid}")));
        }
        assert_eq!(c.messages.len(), MAX_MESSAGES);
        assert_eq!(c.messages[0].uid, MAX_MESSAGES as u64 + 20, "保留最新的");
    }

    #[test]
    fn list_is_newest_first_with_paging() {
        let mut c = MailCache::default();
        c.push(meta(1, "a"));
        c.push(meta(2, "b"));
        c.push(meta(3, "c"));
        let page = c.list(1, 1);
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].uid, 2);
    }

    #[test]
    fn atomic_save_and_load_roundtrip() {
        let dir = std::env::temp_dir().join(format!("vexto-mail-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p = dir.join("a1.json");
        let mut c = MailCache::default();
        c.push(meta(5, "m5"));
        c.last_uid = 5;
        save_to(&p, &c).unwrap();
        let loaded = load_from(&p);
        assert_eq!(loaded.last_uid, 5);
        assert_eq!(loaded.messages.len(), 1);
        assert!(!p.with_extension("json.tmp").exists(), "临时文件必须清理");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_cache_falls_back_to_default() {
        let dir = std::env::temp_dir().join(format!("vexto-mail-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("a1.json");
        std::fs::write(&p, b"not json").unwrap();
        let c = load_from(&p);
        assert!(c.messages.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn safe_id_rejects_path_traversal() {
        assert_eq!(safe_id("../x"), "___x");
        assert_eq!(safe_id(""), "account");
    }
}
