//! 本机剪贴板历史（ADR-106）的设置分区。
//!
//! 只做本机：监听 Windows 文本剪贴板、落盘、工具箱页面查看/翻译。
//! 不做局域网共享，因此没有端口、证书、配对字段。

use super::{Field, Section, Tool};
use crate::clipboard;
use crate::config;
use rust_i18n::t;

pub struct Clipboard;

impl Tool for Clipboard {
    fn id(&self) -> &'static str {
        "clipboard"
    }

    fn name(&self) -> &'static str {
        "剪贴板"
    }

    fn desc(&self) -> &'static str {
        "记录本机剪贴板文本，可查看和翻译"
    }

    fn icon(&self) -> &'static str {
        "clipboard"
    }

    fn enabled(&self) -> bool {
        config::load().enable_clipboard
    }

    fn set_enabled(&self, on: bool) -> Result<(), String> {
        let mut cfg = config::load();
        if on {
            // 先起监听再落盘：起不来就别把 enable_clipboard 写成 true，
            // 否则下次启动还会撞同一个错（与互传工具同款顺序）。
            if cfg.clipboard_history_enabled {
                clipboard::start()?;
            }
            cfg.enable_clipboard = true;
            config::save(&cfg)
        } else {
            clipboard::stop();
            cfg.enable_clipboard = false;
            config::save(&cfg)
        }
    }

    fn status_line(&self) -> String {
        let cfg = config::load();
        if !cfg.enable_clipboard {
            return t!("status.line.clipboardOff").into_owned();
        }
        if !cfg.clipboard_history_enabled {
            return t!("status.line.clipboardRecordingOff").into_owned();
        }
        if clipboard::paused() {
            return t!("status.line.clipboardPaused").into_owned();
        }
        if !clipboard::running() {
            return t!("status.line.clipboardStopped").into_owned();
        }
        t!(
            "status.line.clipboardRunning",
            n = clipboard::list().len()
        )
        .into_owned()
    }

    fn status_kind(&self) -> &'static str {
        let cfg = config::load();
        if !cfg.enable_clipboard || !cfg.clipboard_history_enabled {
            return "ok";
        }
        if clipboard::paused() {
            return "warn";
        }
        if clipboard::running() {
            "ok"
        } else {
            "error"
        }
    }

    fn sections(&self) -> Vec<Section> {
        vec![Section::new(
            "general",
            "通用",
            vec![
                Field::switch("clipboard_history_enabled", "记录剪贴板历史")
                    .help("关闭后不再新增记录，已有记录保留")
                    .help_tip(),
                Field::number_unit("clipboard_history_size", "保留条数", 10, 1000, "条")
                    .show_if("clipboard_history_enabled", "true"),
                Field::switch("clipboard_ignore_sensitive", "忽略敏感内容")
                    .help("密码管理器等标记为「不记录」的内容不会进入历史")
                    .help_tip(),
            ],
        )]
    }
}
