//! 本机剪贴板历史（ADR-106）。
//!
//! 只做三件事：监听 Windows 文本剪贴板、把内容持久化到
//! `clipboard-history.json`、给工具箱页面提供列表 / 删除 / 清空 / 暂停。
//! 不做局域网共享、不做图片、不做手机端——这些是后续独立阶段。
//!
//! 翻译复用现有的 `translate_text_only` 命令，不在这里重新接引擎。

pub mod history;
mod win;

pub use history::ClipEntry;

use crate::config;

/// 启动监听（不看配置，由调用方决定要不要起）。
pub fn start() -> Result<(), String> {
    win::start()
}

/// 按当前配置启动/停止监听。`enable_clipboard` 与
/// `clipboard_history_enabled` 同时为真才需要监听。
pub fn sync() {
    let cfg = config::load();
    if cfg.enable_clipboard && cfg.clipboard_history_enabled {
        if let Err(e) = win::start() {
            crate::dlog::dlog(&format!("clipboard: 启动失败：{e}"));
        }
    } else {
        win::stop();
    }
}

pub fn stop() {
    win::stop();
}

pub fn running() -> bool {
    win::running()
}

pub fn paused() -> bool {
    win::paused()
}

pub fn set_paused(on: bool) {
    win::set_paused(on);
}

/// 手动读取当前剪贴板并记录。事件漏报或内容延迟渲染时用。
pub fn capture_now() -> bool {
    win::capture_now()
}

pub fn list() -> Vec<ClipEntry> {
    history::list()
}

pub fn remove(id: &str) -> bool {
    history::remove(id)
}

pub fn clear() {
    history::clear()
}

/// 条数上限改小时裁剪。
pub fn trim(size: usize) {
    history::trim_to(size);
}
