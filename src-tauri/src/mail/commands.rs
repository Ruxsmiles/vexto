//! 邮件 IPC 命令。M1 提供收信 / 测试；发信与通知路由在 M2 补齐。

use serde_json::{json, Value};

use super::{account, cache, imap, secret, service};
use crate::config;

#[tauri::command]
pub fn mail_status() -> Value {
    let cfg = config::load();
    let status = service::status();
    let list: Vec<Value> = cfg
        .mail_accounts
        .iter()
        .map(|a| {
            let unread = if service::running() {
                service::unread_for(&a.id)
            } else {
                cache::load(&a.id).unread_count()
            };
            json!({
                "id": a.id,
                "name": a.name,
                "email": a.email,
                "provider": a.provider,
                "enabled": a.enabled,
                "unread": unread,
            })
        })
        .collect();
    json!({
        "running": status.running,
        "accounts": cfg.mail_accounts.len(),
        "account_list": list,
        "unread_total": status.unread_total,
        "error": status.error,
    })
}

#[tauri::command]
pub fn mail_messages(account: String, offset: u32, limit: u32) -> Vec<Value> {
    let cache = cache::load(&account);
    cache
        .list(offset as usize, limit.clamp(1, 100) as usize)
        .into_iter()
        .map(|m| m.summary_json())
        .collect()
}

#[tauri::command]
pub fn mail_message(account: String, uid: u64) -> Result<Value, String> {
    let cache = cache::load(&account);
    cache
        .find(uid)
        .map(|m| m.detail_json())
        .ok_or_else(|| "本地缓存里没有这封邮件，请先刷新".to_string())
}

#[tauri::command]
pub fn mail_refresh(account: Option<String>) -> Result<(), String> {
    service::refresh(account)
}

#[tauri::command]
pub async fn mail_mark_read(account: String, uid: u64) -> Result<(), String> {
    let cfg = config::load();
    if !cfg.mail_mark_read_on_open {
        return Ok(());
    }
    let acc = account::by_id(&cfg, &account)
        .cloned()
        .ok_or_else(|| "账号不存在".to_string())?;
    imap::mark_read(&acc, uid)
        .await
        .map_err(|e| e.message().to_string())
}

#[tauri::command]
pub fn mail_send(draft: Value) -> Result<Value, String> {
    let _ = draft;
    Err("发信将在下一阶段接入".to_string())
}

/// 测试连接：草稿里的明文授权码只在内存里加密后使用，不落盘。
#[tauri::command]
pub async fn mail_test_account(account_value: Value) -> Result<Value, String> {
    let draft: account::MailAccount = serde_json::from_value(account_value)
        .map_err(|e| format!("账号配置格式不正确：{e}"))?;
    let mut accounts = vec![draft];
    let warnings = account::normalize_accounts(&mut accounts)?;
    let mut acc = accounts.remove(0);
    if acc.password_enc.trim().is_empty() {
        let cfg = config::load();
        if let Some(saved) = account::by_id(&cfg, &acc.id) {
            acc.password_enc = saved.password_enc.clone();
        }
    } else {
        acc.password_enc = secret::protect(&acc.password_enc)?;
    }
    match imap::test_account(&acc).await {
        Ok(()) => Ok(json!({
            "ok": true,
            "stage": "imap",
            "error": "",
            "warnings": warnings,
        })),
        Err(e) => Ok(json!({
            "ok": false,
            "stage": e.stage(),
            "error": e.message(),
            "warnings": warnings,
        })),
    }
}

#[tauri::command]
pub fn mail_sent_list(limit: u32) -> Vec<Value> {
    let _ = limit;
    Vec::new()
}

#[tauri::command]
pub fn take_pending_mail_focus() -> Option<Value> {
    None
}
