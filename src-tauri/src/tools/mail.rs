//! 邮件工具的设置分区（M1）。
//!
//! 账号列表用通用 `Field::list`；前端不认识邮件，全部由这里的 schema 驱动。
//! 字段 key 与 `config::Config` 一一对应。

use super::{Field, Section, Tool};
use crate::config;
use crate::mail::{account, service};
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
        if on {
            // 先起服务再落配置：起不来就别把 enable_mail 写成 true。
            if let Some(app) = crate::app_handle() {
                service::start(app)?;
            }
            cfg.enable_mail = true;
            config::save(&cfg)
        } else {
            service::stop();
            cfg.enable_mail = false;
            config::save(&cfg)
        }
    }

    fn status_line(&self) -> String {
        let cfg = config::load();
        if !cfg.enable_mail {
            return t!("status.line.mailOff").into_owned();
        }
        if cfg.mail_accounts.is_empty() {
            return t!("status.line.mailNoAccount").into_owned();
        }
        let status = service::status();
        if !status.error.is_empty() {
            return t!("status.line.mailError").into_owned();
        }
        if status.running {
            return t!("status.line.mailRunning", unread = status.unread_total).into_owned();
        }
        t!("status.line.mailStopped").into_owned()
    }

    fn status_kind(&self) -> &'static str {
        let cfg = config::load();
        if !cfg.enable_mail {
            return "ok";
        }
        let status = service::status();
        if !status.error.is_empty() {
            return "error";
        }
        if !cfg.mail_accounts.is_empty() && !status.running {
            return "warn";
        }
        "ok"
    }

    fn sections(&self) -> Vec<Section> {
        vec![
            Section::new(
                "accounts",
                "邮箱账号",
                vec![
                    Field::list("mail_accounts", "已配置的邮箱", account_fields())
                        .summary(&["name", "email", "provider"])
                        .add_dialog()
                        .test_action("mail_test_account")
                        .test_arg("account")
                        .icon("mail")
                        .help("授权码 / 应用专用密码只在保存时用 Windows DPAPI 加密，配置文件里不出现明文。"),
                ],
            ),
            Section::new(
                "notify",
                "通知",
                vec![
                    Field::switch("mail_notify", "新邮件系统通知"),
                    Field::switch("mail_notify_show_code", "通知中显示完整验证码")
                        .help("关闭后验证码会打码显示（例如 12****56），适合锁屏时也能看到通知的场景。"),
                    Field::switch("mail_auto_copy_code", "自动复制验证码")
                        .help("只有恰好提取到一个验证码时才复制；多候选不猜，也不会覆盖剪贴板。"),
                    Field::number_unit("mail_fetch_limit", "每次最多拉取", 10, 50, "封"),
                    Field::number_unit("mail_body_max_kb", "正文大小上限", 16, 512, "KB")
                        .help("超过上限的邮件只取头部，正文请到邮箱客户端查看。"),
                ],
            ),
            Section::new(
                "advanced",
                "高级",
                vec![
                    Field::dir("mail_attachment_dir", "附件保存目录")
                        .help("附件下载在后续版本提供。"),
                    Field::number_unit("mail_max_attachment_mb", "单个附件上限", 1, 100, "MB"),
                    Field::switch("mail_sent_copy", "发送后保存到服务器已发送")
                        .help("首版只维护本地已发送列表；写入服务器 Sent 在后续版本提供。"),
                    Field::switch("mail_mark_read_on_open", "打开邮件时标记为已读"),
                ],
            ),
        ]
    }
}

fn account_fields() -> Vec<Field> {
    vec![
        Field::text_hint("name", "名称", "例如 工作邮箱"),
        Field::text_hint("email", "邮箱地址", "name@example.com"),
        Field::select("provider", "邮箱服务商", account::PROVIDER_OPTIONS),
        Field::text_hint("username", "登录用户名", "留空则使用邮箱地址"),
        Field::password("password_enc", "授权码 / 应用专用密码")
            .help("不是登录密码。QQ / 163 / 126 需在邮箱设置里开启 IMAP/SMTP 并生成授权码；Gmail / iCloud 使用应用专用密码。Outlook / Microsoft 365 不支持。"),
        Field::text_hint("imap_host", "IMAP 服务器", "imap.example.com"),
        Field::number_unit("imap_port", "IMAP 端口", 1, 65535, ""),
        Field::select(
            "imap_tls",
            "IMAP 加密",
            &[("ssl", "SSL/TLS"), ("starttls", "STARTTLS"), ("none", "不加密")],
        ),
        Field::text_hint("smtp_host", "SMTP 服务器", "smtp.example.com"),
        Field::number_unit("smtp_port", "SMTP 端口", 1, 65535, ""),
        Field::select(
            "smtp_tls",
            "SMTP 加密",
            &[("ssl", "SSL/TLS"), ("starttls", "STARTTLS"), ("none", "不加密")],
        ),
        Field::number_unit("poll_secs", "收取间隔", 60, 900, "秒"),
        Field::switch("notify", "新邮件通知"),
        Field::switch("sent_copy", "发送后保存到服务器已发送"),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::FieldKind;
    use std::collections::HashSet;

    #[test]
    fn sections_are_accounts_notify_advanced() {
        let t = Mail;
        let ids: Vec<&str> = t.sections().iter().map(|s| s.id).collect();
        assert_eq!(ids, vec!["accounts", "notify", "advanced"]);
    }

    #[test]
    fn accounts_list_declares_test_arg_and_icon() {
        let t = Mail;
        let field = t.sections().remove(0).fields.remove(0);
        match field.kind {
            FieldKind::List {
                test_action,
                test_arg,
                icon,
                active_key,
                ..
            } => {
                assert_eq!(test_action, Some("mail_test_account"));
                assert_eq!(test_arg, Some("account"));
                assert_eq!(icon, Some("mail"));
                assert!(active_key.is_none(), "邮件账号没有「当前使用」");
            }
            other => panic!("第一个字段应该是 list：{other:?}"),
        }
    }

    #[test]
    fn account_item_fields_have_unique_keys() {
        let mut seen = HashSet::new();
        for f in account_fields() {
            assert!(seen.insert(f.key), "账号字段 key 重复：{}", f.key);
        }
        let keys: Vec<&str> = seen.into_iter().collect();
        for expected in [
            "email",
            "provider",
            "password_enc",
            "imap_host",
            "imap_port",
            "imap_tls",
            "smtp_host",
            "smtp_port",
            "smtp_tls",
            "poll_secs",
            "notify",
            "sent_copy",
        ] {
            assert!(keys.contains(&expected), "缺少字段 {expected}");
        }
    }

    #[test]
    fn notification_defaults_are_declared_on_config() {
        let cfg = config::Config::default();
        assert!(cfg.mail_notify_show_code);
        assert!(cfg.mail_auto_copy_code);
        assert!(cfg.mail_mark_read_on_open);
    }
}
