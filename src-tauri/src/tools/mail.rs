//! 邮件工具的设置分区。S0 只注册工具，M1 起补账号与通知字段。

use super::{Field, Section, Tool};
use crate::config;
use rust_i18n::t;

pub struct Mail;

impl Tool for Mail {
    fn id(&self) -> &'static str {
        "mail"
    }

    fn name(&self) -> &'static str {
        "邮件"
    }

    fn desc(&self) -> &'static str {
        "配置邮箱后收发邮件"
    }

    fn icon(&self) -> &'static str {
        "mail"
    }

    fn enabled(&self) -> bool {
        config::load().enable_mail
    }

    fn set_enabled(&self, on: bool) -> Result<(), String> {
        let mut cfg = config::load();
        cfg.enable_mail = on;
        config::save(&cfg)
    }

    fn status_line(&self) -> String {
        let cfg = config::load();
        if !cfg.enable_mail {
            return t!("status.line.mailOff").into_owned();
        }
        t!("status.line.mailNoAccount").into_owned()
    }

    fn sections(&self) -> Vec<Section> {
        vec![Section::new(
            "general",
            "通用",
            vec![Field::note("mail_scaffold", "邮件设置将在后续阶段补全")],
        )]
    }
}
