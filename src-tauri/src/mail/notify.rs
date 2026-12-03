//! 新邮件通知 + 验证码提取（M2）。
//!
//! 通知先落盘缓存（`imap::poll_account` 已完成）再发送；每封邮件用
//! `(uidvalidity, uid)` 记录「已通知」，重启不会重复。恰好一个验证码时按设置
//! 自动复制，并走剪贴板一次性抑制，不进历史。

use rust_i18n::t;
use tauri::AppHandle;
use tauri_plugin_notification::NotificationExt;

use super::account::MailAccount;
use super::cache::{self, MailMeta};
use super::imap::PollOutcome;
use super::otp;
use crate::config::Config;

fn clip_chars(s: &str, max: usize) -> String {
    s.trim().chars().take(max).collect()
}

fn account_label(acc: &MailAccount) -> String {
    if acc.name.trim().is_empty() {
        acc.email.clone()
    } else {
        acc.name.clone()
    }
}

fn body_for(cfg: &Config, meta: &MailMeta, codes: &[String]) -> String {
    let subject = if meta.subject.trim().is_empty() {
        t!("notify.mailNoSubject").into_owned()
    } else {
        clip_chars(&meta.subject, 100)
    };
    let from = if meta.from.trim().is_empty() {
        meta.from_addr.clone()
    } else {
        clip_chars(&meta.from, 80)
    };
    match codes.len() {
        0 => t!("notify.mailBody", subject = subject, from = from).into_owned(),
        1 => {
            let display = if cfg.mail_notify_show_code {
                codes[0].clone()
            } else {
                otp::mask(&codes[0])
            };
            t!(
                "notify.mailBodyWithCode",
                subject = subject,
                from = from,
                code = display
            )
            .into_owned()
        }
        _ => t!("notify.mailBodyMultiple", subject = subject, from = from).into_owned(),
    }
}

/// 对一批新邮件发通知，并更新缓存里的「已通知」标记。
pub fn on_new_mail(app: &AppHandle, acc: &MailAccount, cfg: &Config, outcome: &PollOutcome) {
    if !cfg.mail_notify || !acc.notify || outcome.new_messages.is_empty() {
        return;
    }
    let mut cache = cache::load(&acc.id);
    let uidvalidity = cache.uidvalidity;
    let title = t!("notify.mailTitle", account = account_label(acc)).into_owned();
    let mut changed = false;

    for meta in &outcome.new_messages {
        if !meta.unread || cache.is_notified(uidvalidity, meta.uid) {
            continue;
        }
        let codes = if meta.otp.is_empty() {
            otp::candidates_of(&meta.subject, &meta.body)
        } else {
            meta.otp.clone()
        };
        if let Some(saved) = cache.find_mut(meta.uid) {
            if saved.otp != codes {
                saved.otp = codes.clone();
            }
        }
        let body = body_for(cfg, meta, &codes);
        crate::notify_router::record(
            &title,
            &body,
            crate::notify_router::Target::Mail {
                account: acc.id.clone(),
                uid: meta.uid,
            },
        );
        if let Err(e) = app
            .notification()
            .builder()
            .title(&title)
            .body(&body)
            .show()
        {
            crate::dlog::warn(&format!("mail: 发送通知失败：{e}"));
        }
        if codes.len() == 1 && cfg.mail_auto_copy_code {
            if let Err(e) = crate::clipboard::write_secret_text(&codes[0]) {
                crate::dlog::warn(&format!("mail: 复制验证码失败：{e}"));
            }
        }
        cache.mark_notified(uidvalidity, meta.uid);
        changed = true;
    }

    if changed {
        if let Err(e) = cache::save(&acc.id, &cache) {
            crate::dlog::warn(&format!("mail: 保存通知状态失败：{e}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn body_shows_full_code_when_enabled() {
        let cfg = Config {
            mail_notify_show_code: true,
            ..Config::default()
        };
        let meta = MailMeta {
            subject: "Your code".into(),
            from: "Service <no-reply@example.com>".into(),
            ..MailMeta::default()
        };
        let body = body_for(&cfg, &meta, &["123456".to_string()]);
        assert!(body.contains("123456"), "{body}");
        assert!(!body.contains("****"));
    }

    #[test]
    fn body_masks_code_when_disabled() {
        let cfg = Config {
            mail_notify_show_code: false,
            ..Config::default()
        };
        let meta = MailMeta {
            subject: "Your code".into(),
            ..MailMeta::default()
        };
        let body = body_for(&cfg, &meta, &["123456".to_string()]);
        assert!(body.contains("12****56"), "{body}");
        assert!(!body.contains("123456"));
    }

    #[test]
    fn multiple_codes_are_not_shown() {
        let cfg = Config::default();
        let meta = MailMeta {
            subject: "Codes".into(),
            ..MailMeta::default()
        };
        let body = body_for(&cfg, &meta, &["111111".into(), "222222".into()]);
        assert!(!body.contains("111111"));
        assert!(!body.contains("222222"));
    }
}
