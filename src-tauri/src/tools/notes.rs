//! 便签工具的设置分区。

use super::{Field, Section, Tool};
use crate::config;
use rust_i18n::t;

pub struct Notes;

impl Tool for Notes {
    fn id(&self) -> &'static str {
        "notes"
    }

    fn name(&self) -> &'static str {
        "便签"
    }

    fn desc(&self) -> &'static str {
        "快速记录便签，自动保存"
    }

    fn icon(&self) -> &'static str {
        "note"
    }

    fn enabled(&self) -> bool {
        config::load().enable_notes
    }

    fn set_enabled(&self, on: bool) -> Result<(), String> {
        let mut cfg = config::load();
        cfg.enable_notes = on;
        config::save(&cfg)
    }

    fn status_line(&self) -> String {
        let cfg = config::load();
        if !cfg.enable_notes {
            return t!("status.line.notesOff").into_owned();
        }
        t!("status.line.notesReady").into_owned()
    }

    fn sections(&self) -> Vec<Section> {
        vec![Section::new(
            "general",
            "通用",
            vec![
                Field::switch("notes_restore_on_start", "启动时恢复上次打开的便签")
                    .help("空便签不会被恢复，避免每次启动弹出空白窗口"),
                Field::switch("notes_reuse_empty", "优先复用空便签")
                    .help("热键打开时若已有空白便签，直接聚焦它而不是新建"),
                Field::select(
                    "notes_collapse_mode",
                    "失焦自动收起",
                    &[
                        ("off", "不收起"),
                        ("snapped", "靠近屏幕边缘时"),
                        ("all", "所有窗口"),
                    ],
                )
                .help("吸附在左/右/上边缘的便签失焦后平移到屏幕外，只在边缘留一条指示线；吸附与收起后自动置顶，离开边缘恢复普通层级。"),
                Field::switch("notes_edge_snap", "停手后靠近屏幕边缘自动吸附"),
            ],
        )]
    }
}
