//! 便签的 IPC 命令。存储逻辑在 `store.rs`，单窗口/标签页在 `tabs.rs`。
//!
//! 这些命令都是 `async`：同步命令会在主线程执行，自动保存（每 400 ms）和
//! 整份 `notes.json` 的磁盘写入会把整个程序的 IPC 一起堵住。

use serde_json::{json, Value};
use tauri::{AppHandle, Emitter};

use super::{store, tabs};

#[tauri::command]
pub async fn note_list(query: Option<String>) -> Vec<Value> {
    store::list(query)
        .into_iter()
        .filter_map(|m| serde_json::to_value(m).ok())
        .collect()
}

#[tauri::command]
pub async fn note_get(id: String, window: tauri::WebviewWindow) -> Result<Value, String> {
    let id = resolve_id(id, &window);
    let note = store::get(&id)?;
    serde_json::to_value(note).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn note_new(app: AppHandle) -> Result<Value, String> {
    let cfg = crate::config::load();
    let note = store::new_note(cfg.notes_default_pinned)?;
    tabs::open(&app, Some(note.id.clone()))?;
    notify(&app);
    Ok(json!({
        "id": note.id,
        "title": note.title,
        "preview": "",
        "created_ms": note.created_ms,
        "updated_ms": note.updated_ms,
        "pinned": note.pinned,
        "window_open": note.window_open,
    }))
}

#[tauri::command]
pub async fn note_open(id: String, app: AppHandle) -> Result<(), String> {
    store::get(&id)?;
    tabs::open(&app, Some(id))
}

#[tauri::command]
pub async fn note_set_active(id: String, app: AppHandle) -> Result<(), String> {
    tabs::set_active(&app, &id)
}

#[tauri::command]
pub async fn note_window_state() -> Value {
    json!({
        "active": tabs::active_id(),
    })
}

#[tauri::command]
pub async fn note_save(
    id: String,
    title: String,
    body: String,
    app: AppHandle,
    window: tauri::WebviewWindow,
) -> Result<Value, String> {
    let id = resolve_id(id, &window);
    let updated_ms = store::save_note(&id, &title, &body)?;
    notify(&app);
    Ok(json!({ "updated_ms": updated_ms }))
}

#[tauri::command]
pub async fn note_set_geometry(id: String, x: i32, y: i32, w: u32, h: u32) -> Result<(), String> {
    store::set_geometry(&id, x, y, w, h)
}

#[tauri::command]
pub async fn note_toggle_pin(id: String, app: AppHandle) -> Result<bool, String> {
    let pinned = store::toggle_pin(&id)?;
    tabs::apply_pin(&app, &id, pinned);
    notify(&app);
    Ok(pinned)
}

#[tauri::command]
pub async fn note_delete(id: String, app: AppHandle) -> Result<bool, String> {
    let ok = store::delete(&id)?;
    if ok {
        tabs::after_delete(&app, &id);
    }
    notify(&app);
    Ok(ok)
}

#[tauri::command]
pub async fn note_clear(app: AppHandle) -> Result<u32, String> {
    let n = store::clear()?;
    tabs::close_all(&app);
    notify(&app);
    Ok(n)
}

#[tauri::command]
pub async fn note_close(app: AppHandle) -> Result<(), String> {
    tabs::close(&app)?;
    notify(&app);
    Ok(())
}

#[tauri::command]
pub async fn note_collapse(app: AppHandle) -> Result<(), String> {
    tabs::collapse(&app)
}

#[tauri::command]
pub async fn note_expand(app: AppHandle) -> Result<bool, String> {
    tabs::expand(&app)
}

#[tauri::command]
pub async fn notes_status(app: AppHandle) -> Value {
    json!({
        "open": if tabs::window_open(&app) { 1 } else { 0 },
        "max": 1,
        "total": store::total(),
        "storage_warning": store::warning(),
    })
}

fn resolve_id(id: String, window: &tauri::WebviewWindow) -> String {
    if !id.is_empty() {
        return id;
    }
    window
        .label()
        .strip_prefix("note-")
        .unwrap_or("")
        .to_string()
}

fn notify(app: &AppHandle) {
    let _ = app.emit("notes:changed", ());
}
