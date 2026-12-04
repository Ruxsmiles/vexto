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
                Field::number_unit("notes_max_open", "最多同时打开", 1, 10, "张")
                    .help("超过上限时热键 / 新建会提示先关闭一张"),
                Field::switch("notes_restore_on_start", "启动时恢复上次打开的便签"),
                Field::switch("notes_reuse_empty", "优先复用空便签")
                    .help("热键打开时若已有空白便签，直接聚焦它而不是新建"),
                Field::switch("notes_default_pinned", "新便签默认置顶"),
                Field::select(
                    "notes_collapse_mode",
                    "失焦自动收起",
                    &[
                        ("off", "不收起"),
                        ("pinned", "仅置顶便签"),
                        ("all", "所有便签"),
                    ],
                )
                .help("收成屏幕边缘的小标签，鼠标移入展开；普通便签默认不收起。"),
                Field::switch("notes_edge_snap", "拖动时靠近屏幕边缘自动吸附"),
            ],
        )]
    }
}
