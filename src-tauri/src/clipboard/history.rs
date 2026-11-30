//! 本机剪贴板历史：`%APPDATA%\vexto\clipboard-history.json`（ADR-106）。
//!
//! 一条 = 一次文本剪贴板变化。最新的在最前面；同原文再次出现时把旧记录
//! 提到最前并更新时间，不重复占位。条数与总字节都设上限，避免长期使用
//! 把配置文件撑大。写入用「临时文件 + rename」，避免写一半断电。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// 单条文本上限：64 KiB（UTF-8）。再大的内容没有阅读/翻译价值。
pub const MAX_TEXT_BYTES: usize = 64 * 1024;
/// 历史文件总预算：2 MiB。超出后从尾部删最旧的。
pub const MAX_FILE_BYTES: usize = 2 * 1024 * 1024;
/// 条数允许范围。
pub const MIN_ENTRIES: usize = 10;
pub const MAX_ENTRIES: usize = 1000;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ClipEntry {
    /// 删除用的唯一 id。
    pub id: String,
    pub text: String,
    /// 记录时间（毫秒时间戳）。
    pub at_ms: u64,
}

/// 文件路径（与 `config.json` 同目录；开发构建自动落在 `vexto-dev`）。
pub fn path() -> PathBuf {
    crate::config::data_dir().join("clipboard-history.json")
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 读全部（最新的在前）。文件不存在 / 坏掉一律当空——历史坏了不该挡住剪贴板。
fn load_from(p: &Path) -> Vec<ClipEntry> {
    let Ok(text) = fs::read_to_string(p) else {
        return Vec::new();
    };
    let mut items = serde_json::from_str::<Vec<ClipEntry>>(&text).unwrap_or_default();
    items.sort_by_key(|a| std::cmp::Reverse(a.at_ms));
    items
}

fn save_to(p: &Path, items: &[ClipEntry]) {
    if let Some(dir) = p.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let Ok(text) = serde_json::to_string(items) else {
        return;
    };
    let tmp = p.with_extension("json.tmp");
    if fs::write(&tmp, text.as_bytes()).is_err() {
        return;
    }
    if fs::rename(&tmp, p).is_err() {
        let _ = fs::remove_file(&tmp);
    }
}

fn trim(items: &mut Vec<ClipEntry>, max_entries: usize) {
    let cap = max_entries.clamp(MIN_ENTRIES, MAX_ENTRIES);
    if items.len() > cap {
        items.truncate(cap);
    }
    let mut total = 0usize;
    let mut keep = 0usize;
    for (i, e) in items.iter().enumerate() {
        total += e.text.len() + 128;
        if total > MAX_FILE_BYTES {
            break;
        }
        keep = i + 1;
    }
    if keep < items.len() {
        items.truncate(keep.max(1));
    }
}

/// 记一条文本。返回是否真的写入（内容为空/超长/与最新一条相同 → false）。
pub fn record(text: &str, max_entries: usize) -> bool {
    record_to(&path(), text, max_entries)
}

fn record_to(p: &Path, text: &str, max_entries: usize) -> bool {
    static LOCK: Mutex<()> = Mutex::new(());
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());

    if text.trim().is_empty() || text.len() > MAX_TEXT_BYTES {
        return false;
    }

    let mut items = load_from(p);
    let at = now_ms();

    // 与最新一条相同：剪贴板事件经常重复触发，不重复记也不改时间。
    if items.first().is_some_and(|e| e.text == text) {
        return false;
    }

    // 同原文再次出现：复用原 id，提到最前并更新时间。
    let mut entry = ClipEntry {
        id: uuid::Uuid::new_v4().to_string(),
        text: text.to_string(),
        at_ms: at,
    };
    if let Some(i) = items.iter().position(|e| e.text == text) {
        let mut old = items.remove(i);
        old.at_ms = at;
        entry = old;
    }

    items.insert(0, entry);
    trim(&mut items, max_entries);
    save_to(p, &items);
    true
}

/// 全部记录（最新在前）。
pub fn list() -> Vec<ClipEntry> {
    load_from(&path())
}

/// 删一条。返回是否删到了。
pub fn remove(id: &str) -> bool {
    remove_from(&path(), id)
}

fn remove_from(p: &Path, id: &str) -> bool {
    static LOCK: Mutex<()> = Mutex::new(());
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut items = load_from(p);
    let before = items.len();
    items.retain(|e| e.id != id);
    if items.len() == before {
        return false;
    }
    save_to(p, &items);
    true
}

/// 清空。文件保留为空数组，不删文件。
pub fn clear() {
    clear_from(&path())
}

fn clear_from(p: &Path) {
    static LOCK: Mutex<()> = Mutex::new(());
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    save_to(p, &[]);
}

/// 条数上限改小时立刻裁剪一次。
pub fn trim_to(max_entries: usize) {
    trim_to_path(&path(), max_entries)
}

fn trim_to_path(p: &Path, max_entries: usize) {
    static LOCK: Mutex<()> = Mutex::new(());
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut items = load_from(p);
    trim(&mut items, max_entries);
    save_to(p, &items);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!("lb-clip-history-{name}-{}.json", now_ms()));
        let _ = fs::remove_file(&p);
        p
    }

    #[test]
    fn record_newest_first_and_dedupes_same_text() {
        let p = tmp("order");
        assert!(record_to(&p, "hello", 100));
        assert!(record_to(&p, "world", 100));
        let items = load_from(&p);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].text, "world");
        assert_eq!(items[1].text, "hello");
        // 同原文再次出现：提到最前，保留原 id，不新增
        let id = items[1].id.clone();
        assert!(record_to(&p, "hello", 100));
        let items = load_from(&p);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].text, "hello");
        assert_eq!(items[0].id, id);
        let _ = fs::remove_file(&p);
    }

    #[test]
    fn repeated_head_is_ignored() {
        let p = tmp("head");
        assert!(record_to(&p, "same", 100));
        assert!(!record_to(&p, "same", 100));
        assert_eq!(load_from(&p).len(), 1);
        let _ = fs::remove_file(&p);
    }

    #[test]
    fn empty_and_oversized_are_skipped() {
        let p = tmp("limits");
        assert!(!record_to(&p, "   ", 100));
        assert!(!record_to(&p, &"x".repeat(MAX_TEXT_BYTES + 1), 100));
        assert!(load_from(&p).is_empty());
        let _ = fs::remove_file(&p);
    }

    #[test]
    fn caps_by_count() {
        let p = tmp("count");
        for i in 0..20 {
            assert!(record_to(&p, &format!("text-{i}"), 10));
        }
        let items = load_from(&p);
        assert_eq!(items.len(), 10);
        assert_eq!(items[0].text, "text-19");
        let _ = fs::remove_file(&p);
    }

    #[test]
    fn caps_by_total_bytes() {
        let p = tmp("bytes");
        let big = "x".repeat(60 * 1024);
        for i in 0..40 {
            assert!(record_to(&p, &format!("{big}{i}"), 1000));
        }
        let items = load_from(&p);
        let total: usize = items.iter().map(|e| e.text.len() + 128).sum();
        assert!(total <= MAX_FILE_BYTES);
        assert!(!items.is_empty());
        let _ = fs::remove_file(&p);
    }

    #[test]
    fn remove_and_clear() {
        let p = tmp("remove");
        record_to(&p, "a", 100);
        record_to(&p, "b", 100);
        let id = load_from(&p)[0].id.clone();
        assert!(remove_from(&p, &id));
        assert_eq!(load_from(&p).len(), 1);
        assert!(!remove_from(&p, "missing"));
        clear_from(&p);
        assert!(load_from(&p).is_empty());
        let _ = fs::remove_file(&p);
    }

    #[test]
    fn broken_file_is_treated_as_empty() {
        let p = tmp("broken");
        fs::write(&p, b"{not json").unwrap();
        assert!(load_from(&p).is_empty());
        let _ = fs::remove_file(&p);
    }
}
