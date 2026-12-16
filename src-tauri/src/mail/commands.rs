//! 邮件 IPC 命令。M1 提供收信 / 测试；发信与通知路由在 M2 补齐。

use serde_json::{json, Value};
use std::time::Duration;

use super::{account, cache, imap, secret, sent, service, smtp};
use crate::config;

#[tauri::command]
pub async fn mail_status() -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(mail_status_blocking)
        .await
        .map_err(|e| format!("读取邮件状态失败：{e}"))?
}

fn mail_status_blocking() -> Result<Value, String> {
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
    Ok(json!({
        "running": status.running,
        "accounts": cfg.mail_accounts.len(),
        "account_list": list,
        "unread_total": status.unread_total,
        "mark_read_on_open": cfg.mail_mark_read_on_open,
        "error": status.error,
    }))
}

#[tauri::command]
pub async fn mail_messages(
    account: String,
    offset: u32,
    limit: u32,
) -> Result<Vec<Value>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let cache = cache::load(&account);
        cache
            .list(offset as usize, limit.clamp(1, 100) as usize)
            .into_iter()
            .map(|m| m.summary_json())
            .collect()
    })
    .await
    .map_err(|e| format!("读取邮件列表失败：{e}"))
}

#[tauri::command]
pub async fn mail_message(account: String, uid: u64) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let cache = cache::load(&account);
        cache
            .find(uid)
            .map(|m| m.detail_json())
            .ok_or_else(|| "本地缓存里没有这封邮件，请先刷新".to_string())
    })
    .await
    .map_err(|e| format!("读取邮件失败：{e}"))?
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
        .map_err(|e| e.message().to_string())?;
    service::sync_unread_from_cache(&acc.id);
    Ok(())
}

#[tauri::command]
pub async fn mail_send(draft: Value) -> Result<Value, String> {
    let draft: smtp::Draft =
        serde_json::from_value(draft).map_err(|e| format!("邮件内容格式不正确：{e}"))?;
    let cfg = config::load();
    let acc = account::by_id(&cfg, &draft.account)
        .cloned()
        .ok_or_else(|| "账号不存在".to_string())?;

    let acc_for_send = acc.clone();
    let draft_for_send = draft.clone();
    let outcome = tokio::time::timeout(
        smtp::SEND_TIMEOUT + Duration::from_secs(5),
        tauri::async_runtime::spawn_blocking(move || smtp::send(&acc_for_send, &draft_for_send)),
    )
    .await;
    let message_id = match outcome {
        Err(_) => return Err("发送超时，请检查网络或 SMTP 设置".to_string()),
        Ok(Err(e)) => return Err(format!("发送任务失败：{e}")),
        Ok(Ok(r)) => r?,
    };

    // 信已经发出去了；本地列表写失败只记日志，不把成功报成失败。
    let recipients = smtp::recipients_text(&draft);
    if let Err(e) = sent::append(
        &acc.id,
        &recipients,
        draft.cc.trim(),
        draft.subject.trim(),
        &draft.body,
    ) {
        crate::dlog::warn(&format!("mail: 写入已发送列表失败：{e}"));
    }
    Ok(json!({ "ok": true, "message_id": message_id }))
}

/// 测试连接：草稿里的明文授权码只在内存里加密后使用，不落盘。
#[tauri::command]
pub async fn mail_test_account(account: Value) -> Result<Value, String> {
    let draft: account::MailAccount = serde_json::from_value(account)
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
    sent::list(limit.clamp(1, 200) as usize)
        .into_iter()
        .filter_map(|m| serde_json::to_value(m).ok())
        .collect()
}

/// 手动复制验证码：与自动复制共用一次性抑制，避免进入剪贴板历史。
#[tauri::command]
pub fn mail_copy_code(text: String) -> Result<(), String> {
    crate::clipboard::write_secret_text(&text)
}

#[tauri::command]
pub fn take_pending_mail_focus() -> Option<Value> {
    crate::popup::take_pending_mail_focus()
        .map(|(account, uid)| json!({ "account": account, "uid": uid }))
}
