//! 便签的 IPC 命令。存储逻辑在 `store.rs`；窗口管理在 N1 接入 `window.rs`。

use serde_json::{json, Value};
use tauri::{AppHandle, Emitter};

use super::store;

/// 工具箱列表：只返回元数据 + 预览，不把正文塞进 IPC。
#[tauri::command]
pub fn note_list(query: Option<String>) -> Vec<Value> {
    store::list(query)
        .into_iter()
        .filter_map(|m| serde_json::to_value(m).ok())
        .collect()
}

#[tauri::command]
pub fn note_get(id: String) -> Result<Value, String> {
    let note = store::get(&id)?;
    serde_json::to_value(note).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn note_new(app: AppHandle) -> Result<Value, String> {
    let pinned = crate::config::load().notes_default_pinned;
    let note = store::new_note(pinned)?;
    let meta = json!({
        "id": note.id,
        "title": note.title,
        "preview": "",
        "created_ms": note.created_ms,
        "updated_ms": note.updated_ms,
        "pinned": note.pinned,
        "window_open": note.window_open,
    });
    notify(&app);
    Ok(meta)
}

/// N0 只校验并落 `window_open`；N1 起在这里创建 `note-<id>` 窗口。
#[tauri::command]
pub fn note_open(id: String, app: AppHandle) -> Result<(), String> {
    store::get(&id)?;
    store::set_window_open(&id, true)?;
    notify(&app);
    Ok(())
}

#[tauri::command]
pub fn note_save(id: String, title: String, body: String, app: AppHandle) -> Result<Value, String> {
    let updated_ms = store::save_note(&id, &title, &body)?;
    notify(&app);
    Ok(json!({ "updated_ms": updated_ms }))
}

#[tauri::command]
pub fn note_set_geometry(id: String, x: i32, y: i32, w: u32, h: u32) -> Result<(), String> {
    store::set_geometry(&id, x, y, w, h)
}

#[tauri::command]
pub fn note_toggle_pin(id: String, app: AppHandle) -> Result<bool, String> {
    let pinned = store::toggle_pin(&id)?;
    notify(&app);
    Ok(pinned)
}

#[tauri::command]
pub fn note_delete(id: String, app: AppHandle) -> Result<bool, String> {
    let ok = store::delete(&id)?;
    notify(&app);
    Ok(ok)
}

#[tauri::command]
pub fn note_clear(app: AppHandle) -> Result<u32, String> {
    let n = store::clear()?;
    notify(&app);
    Ok(n)
}

/// N0 只落 `window_open=false`；N1 起按轻量模式 destroy/hide。
#[tauri::command]
pub fn note_close(id: String, app: AppHandle) -> Result<(), String> {
    let _ = store::set_window_open(&id, false);
    notify(&app);
    Ok(())
}

#[tauri::command]
pub fn notes_status() -> Value {
    let max = crate::config::load().notes_max_open.clamp(1, 10);
    json!({
        "open": store::open_count(),
        "max": max,
        "total": store::total(),
        "storage_warning": store::warning(),
    })
}

fn notify(app: &AppHandle) {
    let _ = app.emit("notes:changed", ());
}
