//! 便签单窗口 + 标签页（ADR-111 的后续形态）。
//!
//! 所有便签共用一个 `notes` WebView，前端通过标签切换；窗口几何、置顶与
//! 贴边收起只维护一份。数据仍按 `notes.json` 里的单条便签保存。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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
const EDGE_SNAP_PX: f64 = 24.0;
/// 收起后留在屏幕边缘的线条厚度（逻辑像素）。
const COLLAPSE_LINE: f64 = 8.0;

static ACTIVE: LazyLock<Mutex<Option<String>>> = LazyLock::new(|| Mutex::new(None));
static COLLAPSED: LazyLock<Mutex<Option<CollapsedInfo>>> = LazyLock::new(|| Mutex::new(None));
static ANIMATING: AtomicBool = AtomicBool::new(false);
/// 动画进行中收到的展开请求。丢弃它会让前端切到展开布局、窗口却停在
/// 64×96 的标签尺寸，看起来像卡住且关不掉。
static EXPAND_PENDING: AtomicBool = AtomicBool::new(false);
/// 动画代次。关闭窗口或开始新动画时自增，旧线程下一步就退出，
/// 避免两个动画线程同时移动窗口。
static ANIM_GEN: AtomicU64 = AtomicU64::new(0);
/// 几何上报代次：每次移动/缩放只让最后一个防抖线程落盘。
static GEOMETRY_SEQ: AtomicU64 = AtomicU64::new(0);
/// 吸附代次：停手后只执行最后一次吸附检查。
static SNAP_SEQ: AtomicU64 = AtomicU64::new(0);
/// 本轮是否真的吸附过。不能用「离边缘多近」判断：新便签默认位置就在
/// 右侧 24 px，按距离会被误判成已吸附，一失焦就收起。
static DOCKED: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Edge {
    Left,
    Right,
    Top,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Dock {
    Left,
    Right,
    Top,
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
        .maximizable(false)
        .always_on_top(false)
        .visible(false)
        .additional_browser_args(crate::popup::WEBVIEW_ARGS)
        .build()
        .map_err(|e| format!("创建便签窗口失败：{e}"))?;
    let _ = win.set_position(PhysicalPosition::new(px, py));
    let _ = win.set_size(PhysicalSize::new(pw, ph));
    DOCKED.store(false, Ordering::SeqCst);
    install_events(&win, app.clone());
    emit_active(app, &id);
    Ok(())
}

pub fn set_active(app: &AppHandle, id: &str) -> Result<(), String> {
    store::get(id)?;
    set_active_id(Some(id.to_string()));
    store::set_active(id)?;
    if let Some(win) = app.get_webview_window(NOTES_LABEL) {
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
    let collapsed_info = COLLAPSED.lock().unwrap_or_else(|e| e.into_inner()).take();
    EXPAND_PENDING.store(false, Ordering::SeqCst);
    ANIM_GEN.fetch_add(1, Ordering::SeqCst);
    ANIMATING.store(false, Ordering::SeqCst);
    DOCKED.store(false, Ordering::SeqCst);
    if let Some(win) = app.get_webview_window(NOTES_LABEL) {
        // 关窗时如果正收成贴边小标签，先把几何还原成展开态再隐藏：
        // 否则下次从工具箱打开会是一个 64×96、又无法展开的窗口。
        if let Some(info) = collapsed_info {
            let _ = win.set_position(info.expanded_pos);
            let _ = win.set_size(info.expanded_size);
            let _ = app.emit("note:collapsed", false);
        }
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
    EXPAND_PENDING.store(false, Ordering::SeqCst);
    ANIM_GEN.fetch_add(1, Ordering::SeqCst);
    ANIMATING.store(false, Ordering::SeqCst);
    DOCKED.store(false, Ordering::SeqCst);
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
    match store::new_note() {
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
    // 空便签不恢复：用户看到一张空白窗口会以为程序每次启动都在自动新建。
    // 上次退出时留下的空便签也顺手清掉，避免长期堆在工具箱列表里。
    let candidates = store::restore_candidates();
    match candidates.iter().find(|n| !n.is_blank()) {
        Some(note) => {
            if let Err(e) = open(app, Some(note.id.clone())) {
                crate::dlog::dlog(&format!("notes: 启动恢复失败：{e}"));
            }
        }
        None => {
            for note in &candidates {
                let _ = store::delete(&note.id);
            }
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

/// 便签是否停靠在屏幕边缘；只有吸附过的便签失焦才收起。
fn docked_at(app: &AppHandle, pos: PhysicalPosition<i32>, size: PhysicalSize<u32>) -> Option<Dock> {
    let (ax, ay, aw, _ah, scale) = work_area_for(
        app,
        pos.x + size.width as i32 / 2,
        pos.y + size.height as i32 / 2,
    );
    let threshold = (EDGE_SNAP_PX * scale).round() as i32;
    if pos.x - ax <= threshold {
        return Some(Dock::Left);
    }
    if ax + aw - (pos.x + size.width as i32) <= threshold {
        return Some(Dock::Right);
    }
    if pos.y - ay <= threshold {
        return Some(Dock::Top);
    }
    None
}

pub fn should_collapse() -> bool {
    match crate::config::load().notes_collapse_mode.as_str() {
        "off" => false,
        "all" => true,
        // 兼容旧配置里的 "pinned"：置顶开关已移除，按「吸附边缘才收起」处理。
        _ => DOCKED.load(Ordering::SeqCst),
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
    if !should_collapse() {
        return Ok(());
    }
    let Some(win) = app.get_webview_window(NOTES_LABEL) else {
        return Ok(());
    };
    if !win.is_visible().unwrap_or(false) {
        return Ok(());
    }
    // 收起优先于尚未执行的展开请求，否则动画结束会把窗口又撑开。
    EXPAND_PENDING.store(false, Ordering::SeqCst);
    let (Ok(pos), Ok(size)) = (win.outer_position(), win.inner_size()) else {
        return Ok(());
    };
    let center_x = pos.x + size.width as i32 / 2;
    let center_y = pos.y + size.height as i32 / 2;
    let (ax, ay, aw, ah, scale) = work_area_for(app, center_x, center_y);
    let line = ((COLLAPSE_LINE * scale).round() as i32).max(4);
    let max_x = (ax + aw - size.width as i32).max(ax);
    let max_y = (ay + ah - size.height as i32).max(ay);
    let threshold = (EDGE_SNAP_PX * scale).round() as i32;
    // 顶部优先：左上/右上角同时靠近左右和上边时向上收起。
    let edge = if pos.y - ay <= threshold {
        Edge::Top
    } else if center_x < ax + aw / 2 {
        Edge::Left
    } else {
        Edge::Right
    };
    // 记住收起前的真实几何，展开时原样恢复。
    *COLLAPSED.lock().unwrap_or_else(|e| e.into_inner()) = Some(CollapsedInfo {
        expanded_pos: pos,
        expanded_size: size,
    });
    // 不缩放窗口，只把整窗平移出屏幕，留下一条贴边线条指示位置。
    let (tx, ty) = match edge {
        Edge::Top => (pos.x.clamp(ax, max_x), ay - size.height as i32 + line),
        Edge::Left => (ax - size.width as i32 + line, pos.y.clamp(ay, max_y)),
        Edge::Right => (ax + aw - line, pos.y.clamp(ay, max_y)),
    };
    // 吸附收起后自动置顶；未吸附的窗口保持普通层级。
    let _ = win.set_always_on_top(true);
    let _ = app.emit("note:collapsed", true);
    animate_to(
        app,
        win,
        pos,
        size,
        PhysicalPosition::new(tx, ty),
        size,
        false,
    );
    Ok(())
}

pub fn expand(app: &AppHandle) -> Result<bool, String> {
    if ANIMATING.load(Ordering::SeqCst) {
        // 收起动画还没跑完：先记下，动画结束后补一次展开。
        EXPAND_PENDING.store(true, Ordering::SeqCst);
        return Ok(true);
    }
    let info = COLLAPSED.lock().unwrap_or_else(|e| e.into_inner()).take();
    let Some(info) = info else {
        return Ok(false);
    };
    if let Some(win) = app.get_webview_window(NOTES_LABEL) {
        let from_pos = win.outer_position().unwrap_or(info.expanded_pos);
        let from_size = win.inner_size().unwrap_or(info.expanded_size);
        let _ = app.emit("note:collapsed", false);
        animate_to(
            app,
            win,
            from_pos,
            from_size,
            info.expanded_pos,
            info.expanded_size,
            true,
        );
        Ok(true)
    } else {
        Ok(false)
    }
}

fn animate_to(
    app: &AppHandle,
    win: tauri::WebviewWindow,
    from_pos: PhysicalPosition<i32>,
    from_size: PhysicalSize<u32>,
    to_pos: PhysicalPosition<i32>,
    to_size: PhysicalSize<u32>,
    recheck_topmost: bool,
) {
    let gen = ANIM_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    ANIMATING.store(true, Ordering::SeqCst);
    let app = app.clone();
    std::thread::spawn(move || {
        const STEPS: i32 = 10;
        for i in 1..=STEPS {
            std::thread::sleep(Duration::from_millis(12));
            if ANIM_GEN.load(Ordering::SeqCst) != gen {
                // 窗口已关闭或有更新的动画接手，旧线程立即退场。
                return;
            }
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
        if recheck_topmost {
            if let Some(w) = app.get_webview_window(NOTES_LABEL) {
                let _ = w.set_always_on_top(docked_at(&app, to_pos, to_size).is_some());
            }
        }
        if EXPAND_PENDING.swap(false, Ordering::SeqCst) {
            let _ = expand(&app);
        }
    });
}

fn schedule_snap(app: &AppHandle) {
    if ANIMATING.load(Ordering::SeqCst)
        || COLLAPSED.lock().unwrap_or_else(|e| e.into_inner()).is_some()
    {
        return;
    }
    let snap_enabled = crate::config::load().notes_edge_snap;
    let seq = SNAP_SEQ.fetch_add(1, Ordering::SeqCst) + 1;
    let app = app.clone();
    std::thread::spawn(move || {
        // 停手之后才吸附：拖动过程中不抢位置，用户才能把窗口从边缘拖出来。
        std::thread::sleep(Duration::from_millis(160));
        if SNAP_SEQ.load(Ordering::SeqCst) != seq {
            return;
        }
        if ANIMATING.load(Ordering::SeqCst)
            || COLLAPSED
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_some()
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
            &app,
            pos.x + size.width as i32 / 2,
            pos.y + size.height as i32 / 2,
        );
        let threshold = (EDGE_SNAP_PX * scale).round() as i32;
        let max_x = (ax + aw - size.width as i32).max(ax);
        let max_y = (ay + ah - size.height as i32).max(ay);
        let mut nx = pos.x;
        let mut ny = pos.y;
        let mut dock = None;
        // 先处理拖出屏幕：停手后把越界的边框贴回工作区。底部贴任务栏，
        // 但底部不算吸附边，不因此置顶或收起。
        if nx < ax {
            nx = ax;
            dock = Some(Dock::Left);
        } else if nx > max_x {
            nx = max_x;
            dock = Some(Dock::Right);
        }
        if ny < ay {
            ny = ay;
            if dock.is_none() {
                dock = Some(Dock::Top);
            }
        } else if ny > max_y {
            ny = max_y;
        }
        // 未出界时再做 24px 吸附；左右优先于上。
        if snap_enabled && dock.is_none() {
            if pos.x - ax <= threshold {
                nx = ax;
                dock = Some(Dock::Left);
            } else if ax + aw - (pos.x + size.width as i32) <= threshold {
                nx = ax + aw - size.width as i32;
                dock = Some(Dock::Right);
            } else if pos.y - ay <= threshold {
                ny = ay;
                dock = Some(Dock::Top);
            }
        }
        if nx != pos.x || ny != pos.y {
            let _ = win.set_position(PhysicalPosition::new(nx, ny));
        }
        DOCKED.store(dock.is_some(), Ordering::SeqCst);
        // 吸附后自动置顶；离开边缘恢复普通层级。
        let _ = win.set_always_on_top(dock.is_some());
    });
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
    // 拖动时 Moved 事件很密：只让最后一个防抖线程落盘，避免几十个线程
    // 同时写整份 notes.json 把主线程拖住。
    let seq = GEOMETRY_SEQ.fetch_add(1, Ordering::SeqCst) + 1;
    let app = app.clone();
    let label = label.to_string();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        if GEOMETRY_SEQ.load(Ordering::SeqCst) != seq {
            return;
        }
        if ANIMATING.load(Ordering::SeqCst)
            || COLLAPSED
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_some()
        {
            return;
        }
        // 300ms 内可能已经切换了标签，按当前活动便签落盘。
        let Some(id) = active() else {
            return;
        };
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
            schedule_snap(&app);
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
