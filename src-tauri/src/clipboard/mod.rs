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
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// 邮件验证码写入剪贴板后的一次性抑制窗口。
///
/// 设置成固定 2 秒：我们自己写入后立刻设置，剪贴板监听读到同一文本时跳过历史；
/// 用户在 2 秒内手动复制同一段文本也会被跳过，这个代价可以接受。
const SUPPRESS_WINDOW: Duration = Duration::from_secs(2);
static SUPPRESS: Mutex<Option<(String, Instant)>> = Mutex::new(None);

pub fn suppress_text(text: &str) {
    if let Ok(mut g) = SUPPRESS.lock() {
        *g = Some((text.to_string(), Instant::now()));
    }
}

pub fn should_suppress(text: &str) -> bool {
    let Ok(mut g) = SUPPRESS.lock() else {
        return false;
    };
    let Some((expected, at)) = g.as_ref() else {
        return false;
    };
    if at.elapsed() > SUPPRESS_WINDOW {
        *g = None;
        return false;
    }
    if expected == text {
        *g = None;
        return true;
    }
    false
}

/// 写入验证码并确保它不进入剪贴板历史。
pub fn write_secret_text(text: &str) -> Result<(), String> {
    suppress_text(text);
    match win::write_secret_text(text) {
        Ok(()) => Ok(()),
        Err(e) => {
            // Win32 失败时退回 arboard；一次性抑制仍然生效。
            crate::capture::write_clipboard_text(text);
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // 抑制状态是进程级全局量；两条测试串行，避免互相覆盖。
    static LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn suppression_matches_once() {
        let _g = LOCK.lock().unwrap();
        let text = "vexto-suppress-test-123";
        suppress_text(text);
        assert!(should_suppress(text));
        assert!(!should_suppress(text), "只应抑制一次");
    }

    #[test]
    fn suppression_ignores_other_text() {
        let _g = LOCK.lock().unwrap();
        suppress_text("code-1111");
        assert!(!should_suppress("code-2222"));
        assert!(should_suppress("code-1111"), "其他文本不应消耗抑制窗口");
    }
}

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
