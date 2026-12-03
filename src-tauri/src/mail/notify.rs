//! 新邮件通知（M1 占位，M2 接入验证码提取与剪贴板）。

use tauri::AppHandle;

use super::account::MailAccount;
use super::imap::PollOutcome;
use crate::config::Config;

/// M1 只收信；通知、验证码与中央路由在 M2 补齐。
pub fn on_new_mail(_app: &AppHandle, _acc: &MailAccount, _cfg: &Config, _outcome: &PollOutcome) {}
