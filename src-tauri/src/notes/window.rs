//! 便签窗口的创建、几何持久化与置顶。
//!
//! 窗口 label 固定 `note-<id>`。`OPEN` 记录**当前可见**的便签：轻量模式关时
//! 关闭只是 `hide`，窗口还在但不再计入上限；再次打开会复用同一个 WebView。
//!
//! 创建窗口必须回到 Tauri 主线程；从 IPC 命令里同步建第二个 WebView 会卡在
//! 0x0（会话 16/18/62 的坑），所以命令侧走 [`open_note_async`] 延迟 300 ms。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use rust_i18n::t;
use tauri::{AppHandle, Emitter, Manager, PhysicalPosition, PhysicalSize, WebviewUrl, WebviewWindowBuilder};

use super::store::{self, Note};

pub const NOTE_PREFIX: &str = "note-";
/// 同一窗口连续 move/resize 的几何写入节流窗口。
const GEOMETRY_DEBOUNCE_MS: u64 = 300;

static OPEN: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(|| Mutex::new(HashSet::new()));
static GEOM_PENDING: LazyLock<Mutex<HashMap<String, u64>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static GEOM_SEQ: AtomicU64 = AtomicU64::new(0);

pub fn label_for(id: &str) -> String {
    format!("{NOTE_PREFIX}{id}")
}

fn lock_open() -> std::sync::MutexGuard<'static, HashSet<String>> {
    OPEN.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn open_count() -> usize {
    lock_open().len()
}

pub fn is_open(id: &str) -> bool {
    lock_open().contains(id)
}

/// 窗口销毁时清掉记录。返回被清掉的便签 id。
pub fn forget(label: &str) -> Option<String> {
    let id = label.strip_prefix(NOTE_PREFIX)?.to_string();
    lock_open().remove(&id);
    Some(id)
}

fn max_open() -> usize {
    crate::config::load().notes_max_open.clamp(1, 10) as usize
}

pub fn limit_error() -> String {
    t!("error.notes.limitReached", max = max_open()).into_owned()
}

/// 从 IPC 命令打开：校验失败同步返回；建窗延迟到下一个事件循环 tick。
pub fn open_note_async(app: &AppHandle, id: String) {
    let a = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        let b = a.clone();
        let _ = a.run_on_main_thread(move || {
            match open_note_window(&b, &id) {
                Ok(()) => {
                    let _ = b.emit("notes:changed", ());
                }
                Err(e) => {
                    crate::dlog::dlog(&format!("notes: 打开便签 {id} 失败：{e}"));
                    let _ = b.emit("notes:open-failed", e);
                }
            }
        });
    });
}

/// 创建 / 聚焦一个便签窗口。**必须在主线程调用。**
pub fn open_note_window(app: &AppHandle, id: &str) -> Result<(), String> {
    let note = store::get(id)?;
    let label = label_for(id);
    let already_open = is_open(id);

    if let Some(win) = app.get_webview_window(&label) {
        if !already_open && open_count() >= max_open() {
            return Err(limit_error());
        }
        let _ = win.show();
        let _ = win.unminimize();
        let _ = win.set_focus();
        let _ = win.set_always_on_top(note.pinned);
        lock_open().insert(id.to_string());
        let _ = store::set_window_open(id, true);
        return Ok(());
    }

    if open_count() >= max_open() {
        return Err(limit_error());
    }

    let (px, py, pw, ph) = restore_geometry(app, &note);
    let win = WebviewWindowBuilder::new(app, &label, WebviewUrl::App("note.html".into()))
        .title(t!("window.note").into_owned())
        .inner_size(note.w as f64, note.h as f64)
        .min_inner_size(store::MIN_W as f64, store::MIN_H as f64)
        .decorations(false)
        .shadow(true)
        .resizable(true)
        .always_on_top(note.pinned)
        .visible(false)
        .additional_browser_args(crate::popup::WEBVIEW_ARGS)
        .build()
        .map_err(|e| format!("创建便签窗口失败：{e}"))?;

    let _ = win.set_position(PhysicalPosition::new(px, py));
    let _ = win.set_size(PhysicalSize::new(pw, ph));
    install_events(&win, app.clone(), id.to_string());
    lock_open().insert(id.to_string());
    let _ = store::set_window_open(id, true);
    Ok(())
}

/// 前端关闭流程：落 `window_open=false`，按轻量模式 destroy/hide。
pub fn close_note_window(app: &AppHandle, id: &str, delete_if_blank: bool) -> Result<(), String> {
    lock_open().remove(id);
    let _ = store::set_window_open(id, false);
    if delete_if_blank && store::get(id).map(|note| note.is_blank()).unwrap_or(false) {
        let _ = store::delete(id);
    }
    if let Some(win) = app.get_webview_window(&label_for(id)) {
        if crate::config::load().lite_mode {
            let _ = win.destroy();
            crate::mem::trim_soon(1200);
        } else {
            let _ = win.hide();
        }
    }
    Ok(())
}

/// 删除便签时无条件销毁窗口（hide 会留下一个指向已删记录的窗口）。
pub fn destroy_window(app: &AppHandle, id: &str) {
    lock_open().remove(id);
    if let Some(win) = app.get_webview_window(&label_for(id)) {
        let _ = win.destroy();
        crate::mem::trim_soon(1200);
    }
}

/// 停用便签工具时收掉所有便签窗口（包括轻量模式下 hide 挂起的）。
pub fn close_all(app: &AppHandle) {
    let ids: Vec<String> = app
        .webview_windows()
        .keys()
        .filter_map(|label| label.strip_prefix(NOTE_PREFIX).map(str::to_string))
        .collect();
    for id in ids {
        let _ = store::set_window_open(&id, false);
        if let Some(win) = app.get_webview_window(&label_for(&id)) {
            let _ = win.destroy();
        }
    }
    lock_open().clear();
    crate::mem::trim_soon(1200);
}

pub fn apply_pin(app: &AppHandle, id: &str, pinned: bool) {
    if let Some(win) = app.get_webview_window(&label_for(id)) {
        let _ = win.set_always_on_top(pinned);
    }
}

/// 热键：优先复用空便签，否则新建；达到上限时提示。
/// 热键回调本来就在事件循环线程，可以直接建窗。
pub fn hotkey_pressed(app: &AppHandle) {
    let cfg = crate::config::load();
    if !cfg.enable_notes {
        return;
    }
    if cfg.notes_reuse_empty {
        if let Some(note) = store::find_blank() {
            if is_open(&note.id) || open_count() < max_open() {
                match open_note_window(app, &note.id) {
                    Ok(()) => return,
                    Err(e) => {
                        limit_hint(app, &e);
                        return;
                    }
                }
            }
        }
    }
    if open_count() >= max_open() {
        limit_hint(app, &limit_error());
        return;
    }
    match store::new_note(cfg.notes_default_pinned) {
        Ok(note) => {
            if let Err(e) = open_note_window(app, &note.id) {
                crate::dlog::dlog(&format!("notes: 热键新建窗口失败：{e}"));
                let _ = store::delete(&note.id);
                limit_hint(app, &e);
            }
        }
        Err(e) => limit_hint(app, &e),
    }
}

/// 打不开就切到工具箱便签页，并发一条提示让前端弹 toast。
fn limit_hint(app: &AppHandle, message: &str) {
    crate::dlog::dlog(&format!("notes: {message}"));
    crate::popup::open_main_window_with_view(app, "notes");
    let _ = app.emit("notes:limit", message.to_string());
}

/// 启动恢复：按更新时间倒序恢复上次开着的窗口，最多 `notes_max_open` 张。
/// **必须在主线程调用**（`RunEvent::Ready`）。
pub fn restore_on_start(app: &AppHandle) {
    let cfg = crate::config::load();
    if !cfg.enable_notes || !cfg.notes_restore_on_start {
        return;
    }
    let max = max_open();
    for (index, note) in store::restore_candidates().into_iter().enumerate() {
        if index >= max {
            // 超出上限的那些保持「上次开着」没有意义，否则下次启动还会重试。
            let _ = store::set_window_open(&note.id, false);
            continue;
        }
        if let Err(e) = open_note_window(app, &note.id) {
            crate::dlog::dlog(&format!("notes: 启动恢复 {} 失败：{e}", note.id));
        }
    }
}

/// 把保存的逻辑坐标按当前显示器缩放转成物理坐标，并夹进工作区；
/// 显示器被拔掉 / 坐标完全在屏幕外时，在目标显示器居中。
fn restore_geometry(app: &AppHandle, note: &Note) -> (i32, i32, u32, u32) {
    let primary = app.primary_monitor().ok().flatten();
    let primary_scale = primary
        .as_ref()
        .map(|m| m.scale_factor())
        .filter(|s| s.is_finite() && *s > 0.0)
        .unwrap_or(1.0);
    let guess_x = (note.x as f64 * primary_scale).round() as i32;
    let guess_y = (note.y as f64 * primary_scale).round() as i32;
    let monitor = app
        .monitor_from_point(guess_x as f64, guess_y as f64)
        .ok()
        .flatten()
        .or(primary);
    let scale = monitor
        .as_ref()
        .map(|m| m.scale_factor())
        .filter(|s| s.is_finite() && *s > 0.0)
        .unwrap_or(1.0);

    let pw = ((note.w as f64 * scale).round() as i64)
        .max((store::MIN_W as f64 * scale).round() as i64) as u32;
    let ph = ((note.h as f64 * scale).round() as i64)
        .max((store::MIN_H as f64 * scale).round() as i64) as u32;
    let mut px = (note.x as f64 * scale).round() as i32;
    let mut py = (note.y as f64 * scale).round() as i32;

    let (ax, ay, aw, ah) = monitor
        .as_ref()
        .map(|m| {
            let wa = m.work_area();
            (
                wa.position.x,
                wa.position.y,
                wa.size.width as i32,
                wa.size.height as i32,
            )
        })
        .unwrap_or_else(crate::ocr::virtual_screen);

    let visible_h = px + pw as i32 > ax && py + ph as i32 > ay && px < ax + aw && py < ay + ah;
    if visible_h {
        px = px.clamp(ax, (ax + aw - pw as i32).max(ax));
        py = py.clamp(ay, (ay + ah - ph as i32).max(ay));
    } else {
        px = ax + ((aw - pw as i32).max(0)) / 2;
        py = ay + ((ah - ph as i32).max(0)) / 2;
    }
    (px, py, pw, ph)
}

fn install_events(win: &tauri::WebviewWindow, app: AppHandle, id: String) {
    let label = win.label().to_string();
    win.on_window_event(move |event| match event {
        tauri::WindowEvent::Moved(_) | tauri::WindowEvent::Resized(_) => {
            schedule_geometry(&app, &label);
        }
        tauri::WindowEvent::Destroyed => {
            forget(&label);
            let _ = store::set_window_open(&id, false);
        }
        _ => {}
    });
}

fn schedule_geometry(app: &AppHandle, label: &str) {
    let seq = GEOM_SEQ.fetch_add(1, Ordering::SeqCst) + 1;
    GEOM_PENDING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(label.to_string(), seq);
    let app = app.clone();
    let label = label.to_string();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(GEOMETRY_DEBOUNCE_MS));
        let current = GEOM_PENDING
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&label)
            .copied();
        if current != Some(seq) {
            return;
        }
        let Some(win) = app.get_webview_window(&label) else {
            return;
        };
        let scale = win.scale_factor().unwrap_or(1.0);
        let scale = if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            1.0
        };
        let (Ok(pos), Ok(size)) = (win.outer_position(), win.inner_size()) else {
            return;
        };
        let x = (pos.x as f64 / scale).round() as i32;
        let y = (pos.y as f64 / scale).round() as i32;
        let w = (size.width as f64 / scale).round() as u32;
        let h = (size.height as f64 / scale).round() as u32;
        if let Some(id) = label.strip_prefix(NOTE_PREFIX) {
            let _ = store::set_geometry(id, x, y, w, h);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_round_trip() {
        let label = label_for("n1abc");
        assert_eq!(label, "note-n1abc");
        assert_eq!(label.strip_prefix(NOTE_PREFIX), Some("n1abc"));
    }

    #[test]
    fn forget_ignores_non_note_labels() {
        assert!(forget("main").is_none());
        assert!(forget("settings").is_none());
    }
}
