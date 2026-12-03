//! 邮件命令占位。S0 只稳定 IPC 名称，M1/M2 再填实现。

use serde_json::{json, Value};

#[tauri::command]
pub fn mail_status() -> Value {
    json!({
        "running": false,
        "accounts": 0,
        "unread_total": 0,
        "error": "",
    })
}

#[tauri::command]
pub fn mail_messages(account: String, offset: u32, limit: u32) -> Vec<Value> {
    let _ = (account, offset, limit);
    Vec::new()
}

#[tauri::command]
pub fn mail_message(account: String, uid: u64) -> Result<Value, String> {
    let _ = (account, uid);
    Err("mail not implemented".to_string())
}

#[tauri::command]
pub fn mail_refresh(account: Option<String>) -> Result<(), String> {
    let _ = account;
    Ok(())
}

#[tauri::command]
pub fn mail_mark_read(account: String, uid: u64) -> Result<(), String> {
    let _ = (account, uid);
    Ok(())
}

#[tauri::command]
pub fn mail_send(draft: Value) -> Result<Value, String> {
    let _ = draft;
    Err("mail not implemented".to_string())
}

#[tauri::command]
pub fn mail_test_account(account: Value) -> Result<Value, String> {
    let _ = account;
    Err("mail not implemented".to_string())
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
