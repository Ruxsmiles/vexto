//! 旧版多窗口便签的兼容清理。
//!
//! 便签已改为单窗口 `notes` + 标签页；这里只保留旧 `note-<id>` label 的
//! 前缀与清理函数，供极轻模式回收上一版本可能残留的隐藏窗口。

pub const NOTE_PREFIX: &str = "note-";

pub fn forget(label: &str) -> Option<String> {
    label.strip_prefix(NOTE_PREFIX).map(str::to_string)
}
