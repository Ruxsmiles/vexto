//! 便签的 IPC 命令。存储逻辑在 `store.rs`，窗口管理在 `window.rs`。

use serde_json::{json, Value};
use tauri::{AppHandle, Emitter};

use super::{store, window};

/// 工具箱列表：只返回元数据 + 预览，不把正文塞进 IPC。
#[tauri::command]
pub fn note_list(query: Option<String>) -> Vec<Value> {
    store::list(query)
        .into_iter()
        .filter_map(|m| serde_json::to_value(m).ok())
        .collect()
}

#[tauri::command]
pub fn note_get(id: String, window: tauri::WebviewWindow) -> Result<Value, String> {
    let id = resolve_id(id, &window);
    let note = store::get(&id)?;
    serde_json::to_value(note).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn note_new(app: AppHandle) -> Result<Value, String> {
    let cfg = crate::config::load();
    if window::open_count() >= cfg.notes_max_open.clamp(1, 10) as usize {
        return Err(window::limit_error());
    }
    let note = store::new_note(cfg.notes_default_pinned)?;
    window::open_note_async(&app, note.id.clone());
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

#[tauri::command]
pub fn note_open(id: String, app: AppHandle) -> Result<(), String> {
    store::get(&id)?;
    if !window::is_open(&id) && window::open_count() >= window_max() {
        return Err(window::limit_error());
    }
    window::open_note_async(&app, id);
    Ok(())
}

#[tauri::command]
pub fn note_save(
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
pub fn note_set_geometry(id: String, x: i32, y: i32, w: u32, h: u32) -> Result<(), String> {
    store::set_geometry(&id, x, y, w, h)
}

#[tauri::command]
pub fn note_toggle_pin(id: String, app: AppHandle) -> Result<bool, String> {
    let pinned = store::toggle_pin(&id)?;
    window::apply_pin(&app, &id, pinned);
    notify(&app);
    Ok(pinned)
}

#[tauri::command]
pub fn note_delete(id: String, app: AppHandle) -> Result<bool, String> {
    let ok = store::delete(&id)?;
    if ok {
        window::destroy_window(&app, &id);
    }
    notify(&app);
    Ok(ok)
}

#[tauri::command]
pub fn note_clear(app: AppHandle) -> Result<u32, String> {
    let ids: Vec<String> = store::list(None).into_iter().map(|meta| meta.id).collect();
    let n = store::clear()?;
    for id in ids {
        window::destroy_window(&app, &id);
    }
    notify(&app);
    Ok(n)
}

#[tauri::command]
pub fn note_close(
    id: String,
    app: AppHandle,
    window: tauri::WebviewWindow,
) -> Result<(), String> {
    let id = resolve_id(id, &window);
    window::close_note_window(&app, &id, true)?;
    notify(&app);
    Ok(())
}

#[tauri::command]
pub fn note_collapse(id: String, app: AppHandle) -> Result<(), String> {
    window::collapse_note_window(&app, &id)
}

#[tauri::command]
pub fn note_expand(id: String, app: AppHandle) -> Result<(), String> {
    window::expand_note_window(&app, &id)
}

#[tauri::command]
pub fn notes_status() -> Value {
    json!({
        "open": window::open_count(),
        "max": window_max(),
        "total": store::total(),
        "storage_warning": store::warning(),
    })
}

fn window_max() -> usize {
    crate::config::load().notes_max_open.clamp(1, 10) as usize
}

/// 前端 `noteId` 为空时用当前窗口 label 兜底，避免关闭按钮静默失效。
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
