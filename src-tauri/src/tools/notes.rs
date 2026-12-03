//! 便签工具的设置分区。S0 只注册工具，N0 起补字段与状态。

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
            vec![Field::note("notes_scaffold", "便签设置将在后续阶段补全")],
        )]
    }
}
