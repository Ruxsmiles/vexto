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
const COLLAPSE_LINE: f64 = 5.0;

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
/// 失焦代次：点标题栏时可能瞬时失焦，延迟确认避免闪一下收起/展开。
static FOCUS_SEQ: AtomicU64 = AtomicU64::new(0);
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AnimKind {
    Collapse,
    Expand,
}

#[derive(Clone, Copy, Debug)]
struct CollapsedInfo {
    expanded_pos: PhysicalPosition<i32>,
    expanded_size: PhysicalSize<u32>,
    edge: Edge,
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
    let started = std::time::Instant::now();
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
        // 隐藏期间可能保留着上次的 skip_taskbar；打开时按当前吸附态恢复。
        let _ = win.set_skip_taskbar(DOCKED.load(Ordering::SeqCst));
        emit_active(app, &id);
        crate::dlog::dlog(&format!(
            "notes: 复用显示 created=0 {}ms",
            started.elapsed().as_millis()
        ));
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
        .skip_taskbar(false)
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
    crate::dlog::dlog(&format!(
        "notes: 新建窗口 created=1 {}ms",
        started.elapsed().as_millis()
    ));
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
    FOCUS_SEQ.fetch_add(1, Ordering::SeqCst);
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
    FOCUS_SEQ.fetch_add(1, Ordering::SeqCst);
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
    crate::dlog::dlog("notes: collapse 请求");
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
    crate::dlog::dlog("notes: collapse 执行");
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
    let outer = win.outer_size().unwrap_or(size);
    let center_x = pos.x + outer.width as i32 / 2;
    let center_y = pos.y + outer.height as i32 / 2;
    let (ax, ay, aw, ah, scale) = work_area_for(app, center_x, center_y);
    let line = ((COLLAPSE_LINE * scale).round() as i32).max(3);
    let threshold = (EDGE_SNAP_PX * scale).round() as i32;
    // 外框位置与客户区之间有一圈不可见边框；不扣掉它，右边会几乎看不见，
    // 左边/上边又会比设定值厚。
    let (dx, dy) = win
        .inner_position()
        .map(|p| (p.x - pos.x, p.y - pos.y))
        .unwrap_or((0, 0));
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
        edge,
    });
    // 不缩放窗口，只把整窗平移出屏幕，留下一条贴边线条指示位置。
    let (tx, ty) = collapse_target(pos, size, (ax, ay, aw, ah), (dx, dy), edge, line);
    // 吸附收起后自动置顶；未吸附的窗口保持普通层级。
    let _ = win.set_always_on_top(true);
    let _ = win.set_skip_taskbar(DOCKED.load(Ordering::SeqCst));
    // 内容等动画完全移出屏幕后再隐藏，避免收起过程中出现整块主色调残影。
    animate_to(
        app,
        win,
        PhysicalPosition::new(tx, ty),
        size,
        AnimKind::Collapse,
    );
    Ok(())
}

pub fn expand(app: &AppHandle) -> Result<bool, String> {
    crate::dlog::dlog("notes: expand 请求");
    if ANIMATING.load(Ordering::SeqCst) {
        // 收起动画还没跑完：先记下，动画结束后补一次展开。
        EXPAND_PENDING.store(true, Ordering::SeqCst);
        return Ok(true);
    }
    let Some(mut info) = COLLAPSED.lock().unwrap_or_else(|e| e.into_inner()).take() else {
        return Ok(false);
    };
    let Some(win) = app.get_webview_window(NOTES_LABEL) else {
        return Ok(false);
    };
    // 鼠标就在收起窗口内（悬停边线或点边线）时贴边展开，保证光标落在展开后的
    // 窗口里；否则光标在窗口外，前端会立刻又把它收起，形成来回闪烁。
    if cursor_inside(&win) {
        if let (Ok(pos), Ok(inner)) = (win.outer_position(), win.inner_size()) {
            let outer = win.outer_size().unwrap_or(inner);
            let (ax, ay, aw, ah, _) = work_area_for(
                app,
                pos.x + outer.width as i32 / 2,
                pos.y + outer.height as i32 / 2,
            );
            let max_x = (ax + aw - outer.width as i32).max(ax);
            let max_y = (ay + ah - outer.height as i32).max(ay);
            let p = info.expanded_pos;
            info.expanded_pos = match info.edge {
                Edge::Left => PhysicalPosition::new(ax, p.y.clamp(ay, max_y)),
                Edge::Right => PhysicalPosition::new(ax + aw - outer.width as i32, p.y.clamp(ay, max_y)),
                Edge::Top => PhysicalPosition::new(p.x.clamp(ax, max_x), ay),
            };
        }
    }
    let _ = app.emit("note:collapsed", false);
    animate_to(
        app,
        win,
        info.expanded_pos,
        info.expanded_size,
        AnimKind::Expand,
    );
    Ok(true)
}

fn cursor_inside(win: &tauri::WebviewWindow) -> bool {
    let (Ok(pos), Ok(size)) = (win.outer_position(), win.outer_size()) else {
        return false;
    };
    let (cx, cy) = crate::popup::cursor();
    cx >= pos.x && cx < pos.x + size.width as i32 && cy >= pos.y && cy < pos.y + size.height as i32
}

fn animate_to(
    app: &AppHandle,
    win: tauri::WebviewWindow,
    to_pos: PhysicalPosition<i32>,
    to_size: PhysicalSize<u32>,
    kind: AnimKind,
) {
    let gen = ANIM_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    ANIMATING.store(true, Ordering::SeqCst);
    let from_pos = win.outer_position().unwrap_or(to_pos);
    let from_size = win.inner_size().unwrap_or(to_size);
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
        match kind {
            AnimKind::Collapse => {
                // 窗口已经完全移出屏幕，此时再切到边线背景，不会留下主色调残影。
                let _ = app.emit("note:collapsed", true);
                // WebView 在窗口失焦且只剩一条边时不派发 mousemove，
                // 由后端轮询光标，移入边线即展开。
                watch_collapsed_hover(app.clone(), to_pos, to_size);
            }
            AnimKind::Expand => {
                if let Some(w) = app.get_webview_window(NOTES_LABEL) {
                    if let (Ok(p), Ok(s)) = (w.outer_position(), w.outer_size()) {
                        let _ = w.set_always_on_top(docked_at(&app, p, s).is_some());
                    }
                }
            }
        }
        if EXPAND_PENDING.swap(false, Ordering::SeqCst) {
            let _ = expand(&app);
        }
    });
}

/// 收起后轮询光标：只要光标进入窗口（此时窗口只剩边缘一条），就展开。
/// 收起期间 WebView 可能收不到鼠标事件，不能只靠前端 mouseenter。
/// 使用收起后的固定矩形，轮询期间不再调用窗口 API，避免给主线程添负担。
fn watch_collapsed_hover(
    app: AppHandle,
    pos: PhysicalPosition<i32>,
    size: PhysicalSize<u32>,
) {
    std::thread::spawn(move || {
        loop {
            if COLLAPSED
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_none()
            {
                return;
            }
            if ANIMATING.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(80));
                continue;
            }
            let (cx, cy) = crate::popup::cursor();
            if cx >= pos.x
                && cx < pos.x + size.width as i32
                && cy >= pos.y
                && cy < pos.y + size.height as i32
            {
                crate::dlog::dlog("notes: 光标进入边线，触发展开");
                let _ = expand(&app);
                return;
            }
            std::thread::sleep(Duration::from_millis(80));
        }
    });
}

/// 移动停手后的落点：先把越界边框夹回工作区，再判断是否落在吸附区域。
/// 吸附区域只决定「是否吸附」，不会把窗口拉到紧贴边缘。
fn settle_position(
    pos: PhysicalPosition<i32>,
    size: PhysicalSize<u32>,
    (ax, ay, aw, ah): (i32, i32, i32, i32),
    threshold: i32,
    snap_enabled: bool,
) -> (i32, i32, Option<Dock>) {
    let max_x = (ax + aw - size.width as i32).max(ax);
    let max_y = (ay + ah - size.height as i32).max(ay);
    let mut nx = pos.x;
    let mut ny = pos.y;
    let mut dock = None;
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
        // 底部贴任务栏上沿，但底部不算吸附边。
        ny = max_y;
    }
    if snap_enabled && dock.is_none() {
        if pos.x - ax <= threshold {
            dock = Some(Dock::Left);
        } else if ax + aw - (pos.x + size.width as i32) <= threshold {
            dock = Some(Dock::Right);
        } else if pos.y - ay <= threshold {
            dock = Some(Dock::Top);
        }
    }
    (nx, ny, dock)
}

/// 收起后的窗口外框位置：扣掉外框与客户区的不可见边框，保证每个方向
/// 露出的客户区宽度都正好是 `line`。
fn collapse_target(
    pos: PhysicalPosition<i32>,
    size: PhysicalSize<u32>,
    (ax, ay, aw, ah): (i32, i32, i32, i32),
    (dx, dy): (i32, i32),
    edge: Edge,
    line: i32,
) -> (i32, i32) {
    let max_x = (ax + aw - size.width as i32).max(ax);
    let max_y = (ay + ah - size.height as i32).max(ay);
    match edge {
        Edge::Top => (
            pos.x.clamp(ax, max_x),
            ay - size.height as i32 + line - dy,
        ),
        Edge::Left => (
            ax - size.width as i32 + line - dx,
            pos.y.clamp(ay, max_y),
        ),
        Edge::Right => (ax + aw - line - dx, pos.y.clamp(ay, max_y)),
    }
}

/// 点标题栏开始拖动时焦点可能瞬断；延迟确认，焦点回来就取消收起。
fn schedule_collapse(app: &AppHandle) {
    let seq = FOCUS_SEQ.fetch_add(1, Ordering::SeqCst) + 1;
    let app = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(220));
        if FOCUS_SEQ.load(Ordering::SeqCst) != seq {
            return;
        }
        if let Some(win) = app.get_webview_window(NOTES_LABEL) {
            if win.is_focused().unwrap_or(false) {
                return;
            }
        }
        let _ = collapse(&app);
    });
}

fn schedule_snap(app: &AppHandle) {    if ANIMATING.load(Ordering::SeqCst)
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
        let (Ok(pos), Ok(size)) = (win.outer_position(), win.outer_size()) else {
            return;
        };
        let (ax, ay, aw, ah, scale) = work_area_for(
            &app,
            pos.x + size.width as i32 / 2,
            pos.y + size.height as i32 / 2,
        );
        let threshold = (EDGE_SNAP_PX * scale).round() as i32;
        let (nx, ny, dock) =
            settle_position(pos, size, (ax, ay, aw, ah), threshold, snap_enabled);
        if nx != pos.x || ny != pos.y {
            let _ = win.set_position(PhysicalPosition::new(nx, ny));
        }
        DOCKED.store(dock.is_some(), Ordering::SeqCst);
        // 吸附后自动置顶；离开边缘恢复普通层级。吸附态不在任务栏显示图标。
        let _ = win.set_always_on_top(dock.is_some());
        let _ = win.set_skip_taskbar(dock.is_some());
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
            schedule_collapse(&app);
        }
        tauri::WindowEvent::Focused(true) => {
            FOCUS_SEQ.fetch_add(1, Ordering::SeqCst);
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

#[cfg(test)]
mod tests {
    use super::*;

    const AREA: (i32, i32, i32, i32) = (0, 0, 1920, 1040);

    #[test]
    fn collapse_leaves_same_client_width_on_every_edge() {
        let size = PhysicalSize::new(400, 300);
        let pos = PhysicalPosition::new(15, 300);
        let offset = (8, 8);
        let line = 5;

        let (lx, _) = collapse_target(pos, size, AREA, offset, Edge::Left, line);
        assert_eq!(lx + offset.0 + size.width as i32, line);

        let (rx, _) = collapse_target(pos, size, AREA, offset, Edge::Right, line);
        assert_eq!(rx + offset.0, AREA.2 - line);

        let (_, ty) = collapse_target(pos, size, AREA, offset, Edge::Top, line);
        assert_eq!(ty + offset.1 + size.height as i32, line);
    }

    #[test]
    fn settle_keeps_snap_zone_window_in_place() {
        let size = PhysicalSize::new(400, 300);
        // 距左边缘 15 px，落在 24 px 吸附区：只算吸附，不拉过去。
        let (x, y, dock) =
            settle_position(PhysicalPosition::new(15, 300), size, AREA, 24, true);
        assert_eq!((x, y), (15, 300));
        assert_eq!(dock, Some(Dock::Left));

        // 拖出屏幕：贴回工作区。
        let (x, _, dock) =
            settle_position(PhysicalPosition::new(-200, 300), size, AREA, 24, true);
        assert_eq!((x, dock), (0, Some(Dock::Left)));

        // 向下拖出：底边贴任务栏上沿，但不算吸附边。
        let (_, y, dock) =
            settle_position(PhysicalPosition::new(600, 1000), size, AREA, 24, true);
        assert_eq!(y, AREA.3 - size.height as i32);
        assert_eq!(dock, None);
    }

    #[test]
    fn snap_off_keeps_zone_but_does_not_dock() {
        let size = PhysicalSize::new(400, 300);
        let (x, _, dock) =
            settle_position(PhysicalPosition::new(15, 300), size, AREA, 24, false);
        assert_eq!(x, 15);
        assert_eq!(dock, None);
    }
}
