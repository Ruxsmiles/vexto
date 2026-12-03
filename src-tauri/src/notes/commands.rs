//! 便签命令占位。S0 只稳定 IPC 名称，N0/N1 再填实现。

use serde_json::{json, Value};
use tauri::AppHandle;

#[tauri::command]
pub fn note_list(query: Option<String>) -> Vec<Value> {
    let _ = query;
    Vec::new()
}

#[tauri::command]
pub fn note_get(id: String) -> Result<Value, String> {
    let _ = id;
    Err("notes not implemented".to_string())
}

#[tauri::command]
pub fn note_new(app: AppHandle) -> Result<Value, String> {
    let _ = app;
    Err("notes not implemented".to_string())
}

#[tauri::command]
pub fn note_open(id: String, app: AppHandle) -> Result<(), String> {
    let _ = (id, app);
    Ok(())
}

#[tauri::command]
pub fn note_save(id: String, title: String, body: String) -> Result<Value, String> {
    let _ = (id, title, body);
    Err("notes not implemented".to_string())
}

#[tauri::command]
pub fn note_set_geometry(id: String, x: i32, y: i32, w: u32, h: u32) -> Result<(), String> {
    let _ = (id, x, y, w, h);
    Ok(())
}

#[tauri::command]
pub fn note_toggle_pin(id: String) -> Result<bool, String> {
    let _ = id;
    Ok(false)
}

#[tauri::command]
pub fn note_delete(id: String) -> Result<bool, String> {
    let _ = id;
    Ok(false)
}

#[tauri::command]
pub fn note_clear() -> Result<u32, String> {
    Ok(0)
}

#[tauri::command]
pub fn note_close(id: String, app: AppHandle) -> Result<(), String> {
    let _ = (id, app);
    Ok(())
}

#[tauri::command]
pub fn notes_status() -> Value {
    json!({
        "open": 0,
        "max": 5,
        "total": 0,
        "storage_warning": "",
    })
}
