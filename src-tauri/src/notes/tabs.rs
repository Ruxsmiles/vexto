//! 便签单窗口 + 标签页（ADR-111 的后续形态）。
//!
//! 所有便签共用一个 `notes` WebView，前端通过标签切换；窗口几何、置顶与
//! 贴边收起只维护一份。数据仍按 `notes.json` 里的单条便签保存。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use rust_i18n::t;
use tauri::{
    AppHandle, Emitter, Manager, PhysicalPosition, PhysicalSize, WebviewUrl, WebviewWindowBuilder,
};

use super::store::{self, Note};

pub const NOTES_LABEL: &str = "notes";
const TAB_W: u32 = 64;
const TAB_H: u32 = 96;
const EDGE_SNAP_PX: f64 = 18.0;

static ACTIVE: LazyLock<Mutex<Option<String>>> = LazyLock::new(|| Mutex::new(None));
static COLLAPSED: LazyLock<Mutex<Option<CollapsedInfo>>> = LazyLock::new(|| Mutex::new(None));
static ANIMATING: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Edge {
    Left,
    Right,
}

#[derive(Clone, Copy, Debug)]
struct CollapsedInfo {
    expanded_pos: PhysicalPosition<i32>,
    expanded_size: PhysicalSize<u32>,
}

fn active() -> Option<String> {
    ACTIVE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

fn set_active_id(id: Option<String>) {
    *ACTIVE.lock().unwrap_or_else(|e| e.into_inner()) = id;
}

pub fn active_id() -> Option<String> {
    active()
}

pub fn window_open(app: &AppHandle) -> bool {
    app.get_webview_window(NOTES_LABEL)
        .and_then(|w| w.is_visible().ok())
        .unwrap_or(false)
}

fn emit_active(app: &AppHandle, id: &str) {
    let _ = app.emit("notes:active", id.to_string());
}

/// 打开/聚焦单窗口，并选中 `id`；`None` 时沿用当前活动便签。
pub fn open(app: &AppHandle, id: Option<String>) -> Result<(), String> {
    let current = active();
    let target = id
        .or(current)
        .or_else(|| store::restore_candidates().first().map(|n| n.id.clone()))
        .or_else(|| store::list(None).first().map(|m| m.id.clone()));
    let Some(id) = target else {
        return Err(crate::i18n::t_or("error.notes.notFound", "便签不存在"));
    };
    let note = store::get(&id)?;
    set_active_id(Some(id.clone()));
    let _ = store::set_active(&id);

    if let Some(win) = app.get_webview_window(NOTES_LABEL) {
        let _ = expand(app);
        let _ = win.show();
        let _ = win.unminimize();
        let _ = win.set_focus();
        let _ = win.set_always_on_top(note.pinned);
        emit_active(app, &id);
        return Ok(());
    }

    let (px, py, pw, ph) = restore_geometry(app, &note);
    let win = WebviewWindowBuilder::new(app, NOTES_LABEL, WebviewUrl::App("note.html".into()))
        .title(t!("window.note").into_owned())
        .inner_size(note.w as f64, note.h as f64)
        .min_inner_size(TAB_W as f64, TAB_H as f64)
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
    install_events(&win, app.clone());
    emit_active(app, &id);
    Ok(())
}

pub fn set_active(app: &AppHandle, id: &str) -> Result<(), String> {
    let note = store::get(id)?;
    set_active_id(Some(id.to_string()));
    store::set_active(id)?;
    if let Some(win) = app.get_webview_window(NOTES_LABEL) {
        let _ = win.set_always_on_top(note.pinned);
        // 切换标签不移动窗口；把当前窗口几何记到新标签，重启时沿用。
        if let (Ok(pos), Ok(size)) = (win.outer_position(), win.inner_size()) {
            let scale = win.scale_factor().unwrap_or(1.0);
            let scale = if scale.is_finite() && scale > 0.0 {
                scale
            } else {
                1.0
            };
            let _ = store::set_geometry(
                id,
                (pos.x as f64 / scale).round() as i32,
                (pos.y as f64 / scale).round() as i32,
                (size.width as f64 / scale).round() as u32,
                (size.height as f64 / scale).round() as u32,
            );
        }
        let _ = expand(app);
    }
    emit_active(app, id);
    Ok(())
}

pub fn close(app: &AppHandle) -> Result<(), String> {
    let _ = store::clear_window_open();
    set_active_id(None);
    *COLLAPSED.lock().unwrap_or_else(|e| e.into_inner()) = None;
    ANIMATING.store(false, Ordering::SeqCst);
    if let Some(win) = app.get_webview_window(NOTES_LABEL) {
        let _ = win.hide();
        if win.is_visible().unwrap_or(false) {
            let _ = win.destroy();
            crate::mem::trim_soon(1200);
        }
    }
    Ok(())
}

pub fn close_all(app: &AppHandle) {
    let _ = store::clear_window_open();
    set_active_id(None);
    *COLLAPSED.lock().unwrap_or_else(|e| e.into_inner()) = None;
    ANIMATING.store(false, Ordering::SeqCst);
    if let Some(win) = app.get_webview_window(NOTES_LABEL) {
        let _ = win.destroy();
        crate::mem::trim_soon(1200);
    }
}

pub fn hotkey_pressed(app: &AppHandle) {
    let cfg = crate::config::load();
    if !cfg.enable_notes {
        return;
    }
    if window_open(app) {
        let _ = open(app, None);
        return;
    }
    if cfg.notes_reuse_empty {
        if let Some(note) = store::find_blank() {
            let _ = open(app, Some(note.id));
            return;
        }
    }
    if let Some(id) = active() {
        if store::get(&id).is_ok() {
            let _ = open(app, Some(id));
            return;
        }
    }
    match store::new_note(cfg.notes_default_pinned) {
        Ok(note) => {
            let _ = open(app, Some(note.id));
        }
        Err(e) => crate::dlog::dlog(&format!("notes: 热键新建失败：{e}")),
    }
}

pub fn restore_on_start(app: &AppHandle) {
    let cfg = crate::config::load();
    if !cfg.enable_notes || !cfg.notes_restore_on_start {
        return;
    }
    if let Some(note) = store::restore_candidates().first() {
        if let Err(e) = open(app, Some(note.id.clone())) {
            crate::dlog::dlog(&format!("notes: 启动恢复失败：{e}"));
        }
    }
}

pub fn apply_pin(app: &AppHandle, id: &str, pinned: bool) {
    if active().as_deref() == Some(id) {
        if let Some(win) = app.get_webview_window(NOTES_LABEL) {
            let _ = win.set_always_on_top(pinned);
        }
        if !pinned && crate::config::load().notes_collapse_mode == "pinned" {
            let _ = expand(app);
        }
    }
}

/// 删除当前活动便签后，切到剩余最近一条；没有就关窗。
pub fn after_delete(app: &AppHandle, deleted: &str) {
    if active().as_deref() != Some(deleted) {
        return;
    }
    let next = store::list(None).first().map(|m| m.id.clone());
    match next {
        Some(id) => {
            let _ = set_active(app, &id);
            let _ = open(app, Some(id));
        }
        None => {
            let _ = close(app);
        }
    }
}

pub fn should_collapse(note: &Note) -> bool {
    match crate::config::load().notes_collapse_mode.as_str() {
        "off" => false,
        "all" => true,
        _ => note.pinned,
    }
}

fn work_area_for(app: &AppHandle, x: i32, y: i32) -> (i32, i32, i32, i32, f64) {
    let monitor = app
        .monitor_from_point(x as f64, y as f64)
        .ok()
        .flatten()
        .or_else(|| app.primary_monitor().ok().flatten());
    if let Some(m) = monitor {
        let wa = m.work_area();
        return (
            wa.position.x,
            wa.position.y,
            wa.size.width as i32,
            wa.size.height as i32,
            m.scale_factor(),
        );
    }
    let (x, y, w, h) = crate::ocr::virtual_screen();
    (x, y, w, h, 1.0)
}

pub fn collapse(app: &AppHandle) -> Result<(), String> {
    if ANIMATING.load(Ordering::SeqCst)
        || COLLAPSED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    {
        return Ok(());
    }
    let Some(id) = active() else {
        return Ok(());
    };
    let note = store::get(&id)?;
    if !should_collapse(&note) {
        return Ok(());
    }
    let Some(win) = app.get_webview_window(NOTES_LABEL) else {
        return Ok(());
    };
    if !win.is_visible().unwrap_or(false) {
        return Ok(());
    }
    let (Ok(pos), Ok(size)) = (win.outer_position(), win.inner_size()) else {
        return Ok(());
    };
    let center_x = pos.x + size.width as i32 / 2;
    let center_y = pos.y + size.height as i32 / 2;
    let (ax, ay, aw, ah, scale) = work_area_for(app, center_x, center_y);
    let tw = ((TAB_W as f64 * scale).round() as u32).max(1);
    let th = ((TAB_H as f64 * scale).round() as u32).max(1);
    let edge = if center_x < ax + aw / 2 {
        Edge::Left
    } else {
        Edge::Right
    };
    let tab_y = pos.y.clamp(ay, (ay + ah - th as i32).max(ay));
    let expanded_x = if edge == Edge::Right {
        (ax + aw - size.width as i32).max(ax)
    } else {
        ax
    };
    let expanded_y = (tab_y + th as i32 / 2 - size.height as i32 / 2)
        .clamp(ay, (ay + ah - size.height as i32).max(ay));
    *COLLAPSED.lock().unwrap_or_else(|e| e.into_inner()) = Some(CollapsedInfo {
        expanded_pos: PhysicalPosition::new(expanded_x, expanded_y),
        expanded_size: size,
    });
    let tab_x = if edge == Edge::Right {
        ax + aw - tw as i32
    } else {
        ax
    };
    let _ = app.emit("note:collapsed", true);
    animate_to(
        win,
        pos,
        size,
        PhysicalPosition::new(tab_x, tab_y),
        PhysicalSize::new(tw, th),
    );
    Ok(())
}

pub fn expand(app: &AppHandle) -> Result<(), String> {
    if ANIMATING.load(Ordering::SeqCst) {
        return Ok(());
    }
    let info = COLLAPSED.lock().unwrap_or_else(|e| e.into_inner()).take();
    let Some(info) = info else {
        return Ok(());
    };
    if let Some(win) = app.get_webview_window(NOTES_LABEL) {
        let from_pos = win.outer_position().unwrap_or(info.expanded_pos);
        let from_size = win.inner_size().unwrap_or(info.expanded_size);
        let _ = app.emit("note:collapsed", false);
        animate_to(win, from_pos, from_size, info.expanded_pos, info.expanded_size);
    }
    Ok(())
}

fn animate_to(
    win: tauri::WebviewWindow,
    from_pos: PhysicalPosition<i32>,
    from_size: PhysicalSize<u32>,
    to_pos: PhysicalPosition<i32>,
    to_size: PhysicalSize<u32>,
) {
    ANIMATING.store(true, Ordering::SeqCst);
    std::thread::spawn(move || {
        const STEPS: i32 = 10;
        for i in 1..=STEPS {
            std::thread::sleep(Duration::from_millis(12));
            let t = i as f64 / STEPS as f64;
            let e = 1.0 - (1.0 - t) * (1.0 - t);
            let x = from_pos.x + ((to_pos.x - from_pos.x) as f64 * e).round() as i32;
            let y = from_pos.y + ((to_pos.y - from_pos.y) as f64 * e).round() as i32;
            let w = (from_size.width as i64
                + ((to_size.width as i64 - from_size.width as i64) as f64 * e).round() as i64)
                .max(1) as u32;
            let h = (from_size.height as i64
                + ((to_size.height as i64 - from_size.height as i64) as f64 * e).round() as i64)
                .max(1) as u32;
            let _ = win.set_position(PhysicalPosition::new(x, y));
            let _ = win.set_size(PhysicalSize::new(w, h));
        }
        ANIMATING.store(false, Ordering::SeqCst);
    });
}

fn snap_to_edge(app: &AppHandle) {
    if ANIMATING.load(Ordering::SeqCst)
        || COLLAPSED.lock().unwrap_or_else(|e| e.into_inner()).is_some()
        || !crate::config::load().notes_edge_snap
    {
        return;
    }
    let Some(win) = app.get_webview_window(NOTES_LABEL) else {
        return;
    };
    let (Ok(pos), Ok(size)) = (win.outer_position(), win.inner_size()) else {
        return;
    };
    let (ax, ay, aw, ah, scale) = work_area_for(
        app,
        pos.x + size.width as i32 / 2,
        pos.y + size.height as i32 / 2,
    );
    let threshold = (EDGE_SNAP_PX * scale).round() as i32;
    let mut nx = pos.x;
    let mut ny = pos.y;
    if pos.x - ax <= threshold {
        nx = ax;
    } else if ax + aw - (pos.x + size.width as i32) <= threshold {
        nx = ax + aw - size.width as i32;
    }
    if pos.y - ay <= threshold {
        ny = ay;
    } else if ay + ah - (pos.y + size.height as i32) <= threshold {
        ny = ay + ah - size.height as i32;
    }
    if nx != pos.x || ny != pos.y {
        let _ = win.set_position(PhysicalPosition::new(nx, ny));
    }
}

fn schedule_geometry(app: &AppHandle, label: &str) {
    if label != NOTES_LABEL
        || ANIMATING.load(Ordering::SeqCst)
        || COLLAPSED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    {
        return;
    }
    let Some(id) = active() else {
        return;
    };
    let app = app.clone();
    let label = label.to_string();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        if ANIMATING.load(Ordering::SeqCst)
            || COLLAPSED
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_some()
        {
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
        let _ = store::set_geometry(
            &id,
            (pos.x as f64 / scale).round() as i32,
            (pos.y as f64 / scale).round() as i32,
            (size.width as f64 / scale).round() as u32,
            (size.height as f64 / scale).round() as u32,
        );
    });
}

fn install_events(win: &tauri::WebviewWindow, app: AppHandle) {
    let label = win.label().to_string();
    win.on_window_event(move |event| match event {
        tauri::WindowEvent::Moved(_) => {
            snap_to_edge(&app);
            schedule_geometry(&app, &label);
        }
        tauri::WindowEvent::Resized(_) => {
            schedule_geometry(&app, &label);
        }
        tauri::WindowEvent::Focused(false) => {
            let _ = collapse(&app);
        }
        tauri::WindowEvent::Focused(true) => {
            let _ = expand(&app);
        }
        tauri::WindowEvent::Destroyed => {
            set_active_id(None);
            *COLLAPSED.lock().unwrap_or_else(|e| e.into_inner()) = None;
            ANIMATING.store(false, Ordering::SeqCst);
            let _ = store::clear_window_open();
        }
        _ => {}
    });
}

fn restore_geometry(app: &AppHandle, note: &Note) -> (i32, i32, u32, u32) {
    let primary = app.primary_monitor().ok().flatten();
    let primary_scale = primary
        .as_ref()
        .map(|m| m.scale_factor())
        .filter(|s| s.is_finite() && *s > 0.0)
        .unwrap_or(1.0);
    let guess_x = (note.x as f64 * primary_scale).round() as i32;
    let guess_y = (note.y as f64 * primary_scale).round() as i32;
    let monitor = if note.positioned {
        app.monitor_from_point(guess_x as f64, guess_y as f64)
            .ok()
            .flatten()
            .or(primary)
    } else {
        let (cx, cy) = crate::popup::cursor();
        app.monitor_from_point(cx as f64, cy as f64)
            .ok()
            .flatten()
            .or(primary)
    };
    let scale = monitor
        .as_ref()
        .map(|m| m.scale_factor())
        .filter(|s| s.is_finite() && *s > 0.0)
        .unwrap_or(1.0);
    let pw = ((note.w as f64 * scale).round() as i64)
        .max((store::MIN_W as f64 * scale).round() as i64) as u32;
    let ph = ((note.h as f64 * scale).round() as i64)
        .max((store::MIN_H as f64 * scale).round() as i64) as u32;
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
    if !note.positioned {
        let margin = (24.0 * scale).round() as i32;
        return (
            (ax + aw - pw as i32 - margin).max(ax),
            ay + ((ah - ph as i32).max(0)) / 2,
            pw,
            ph,
        );
    }
    let mut px = (note.x as f64 * scale).round() as i32;
    let mut py = (note.y as f64 * scale).round() as i32;
    let visible = px + pw as i32 > ax && py + ph as i32 > ay && px < ax + aw && py < ay + ah;
    if visible {
        px = px.clamp(ax, (ax + aw - pw as i32).max(ax));
        py = py.clamp(ay, (ay + ah - ph as i32).max(ay));
    } else {
        px = ax + ((aw - pw as i32).max(0)) / 2;
        py = ay + ((ah - ph as i32).max(0)) / 2;
    }
    (px, py, pw, ph)
}
