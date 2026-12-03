//! Windows 剪贴板监听：message-only 窗口 + `AddClipboardFormatListener`。
//!
//! 监听线程只负责收 `WM_CLIPBOARDUPDATE`，读剪贴板、隐私标记判断和历史
//! 写入都在同一条线程里完成（剪贴板事件不频繁，简单优先）。
//! 停止时向该线程投递 `WM_QUIT` 并 join，确保 `RemoveClipboardFormatListener`
//! 被调用。

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc;
use std::sync::Mutex;
use std::thread::JoinHandle;
use std::time::Duration;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{HGLOBAL, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::DataExchange::{
    AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData,
    GetClipboardSequenceNumber, IsClipboardFormatAvailable, OpenClipboard,
    RegisterClipboardFormatW, RemoveClipboardFormatListener, SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE,
};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, PostQuitMessage,
    PostThreadMessageW, RegisterClassW, TranslateMessage, HWND_MESSAGE, MSG, WINDOW_EX_STYLE,
    WINDOW_STYLE, WM_CLIPBOARDUPDATE, WM_DESTROY, WM_QUIT, WNDCLASSW,
};

use super::history;
use crate::config;
use crate::dlog;

static RUNNING: AtomicBool = AtomicBool::new(false);
static PAUSED: AtomicBool = AtomicBool::new(false);
static THREAD_ID: AtomicU32 = AtomicU32::new(0);
static GENERATION: AtomicU32 = AtomicU32::new(0);
static THREAD: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);
static POLL_THREAD: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);

const CLASS_NAME: &str = "VextoClipboardListener";

pub fn running() -> bool {
    RUNNING.load(Ordering::SeqCst)
}

pub fn paused() -> bool {
    PAUSED.load(Ordering::SeqCst)
}

pub fn set_paused(on: bool) {
    PAUSED.store(on, Ordering::SeqCst);
}

/// 启动监听。窗口创建失败会返回原因，调用方据此提示用户。
pub fn start() -> Result<(), String> {
    if RUNNING.load(Ordering::SeqCst) {
        return Ok(());
    }
    THREAD_ID.store(0, Ordering::SeqCst);
    let generation = GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    let (tx, rx) = mpsc::channel::<Result<(), String>>();
    let handle = std::thread::Builder::new()
        .name("vexto-clipboard".into())
        .spawn(move || run(tx, format!("{CLASS_NAME}-{generation}")))
        .map_err(|e| format!("剪贴板监听线程启动失败：{e}"))?;
    *THREAD.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);

    match rx.recv_timeout(Duration::from_secs(3)) {
        Ok(Ok(())) => {
            // 兜底轮询：少数程序（输入法跨设备粘贴等）写剪贴板时不一定
            // 触发 WM_CLIPBOARDUPDATE，或首次读取时还没渲染。800ms 看一次
            // 序列号，变化了才真正读文本，开销可忽略。
            match std::thread::Builder::new()
                .name("vexto-clipboard-poll".into())
                .spawn(move || poll_loop(generation))
            {
                Ok(h) => {
                    *POLL_THREAD.lock().unwrap_or_else(|e| e.into_inner()) = Some(h);
                }
                Err(e) => dlog::dlog(&format!("clipboard: 轮询线程启动失败：{e}")),
            }
            Ok(())
        }
        Ok(Err(e)) => Err(e),
        Err(_) => Err("剪贴板监听启动超时".to_string()),
    }
}

/// 停止监听并等待线程退出。多次调用安全。
pub fn stop() {
    if !RUNNING.swap(false, Ordering::SeqCst) {
        return;
    }
    GENERATION.fetch_add(1, Ordering::SeqCst);
    let id = THREAD_ID.load(Ordering::SeqCst);
    if id != 0 {
        // 窗口刚建好时消息队列可能还没就绪；投递失败就短暂重试。
        for _ in 0..50 {
            let ok = unsafe {
                PostThreadMessageW(id, WM_QUIT, WPARAM(0), LPARAM(0)).is_ok()
            };
            if ok {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    if let Some(handle) = THREAD.lock().unwrap_or_else(|e| e.into_inner()).take() {
        let _ = handle.join();
    }
    if let Some(handle) = POLL_THREAD.lock().unwrap_or_else(|e| e.into_inner()).take() {
        let _ = handle.join();
    }
}

fn poll_loop(generation: u32) {
    let mut last = unsafe { GetClipboardSequenceNumber() };
    while RUNNING.load(Ordering::SeqCst) && GENERATION.load(Ordering::SeqCst) == generation {
        std::thread::sleep(Duration::from_millis(800));
        if !RUNNING.load(Ordering::SeqCst) || GENERATION.load(Ordering::SeqCst) != generation {
            break;
        }
        let seq = unsafe { GetClipboardSequenceNumber() };
        if seq != last {
            last = seq;
            on_update();
        }
    }
}

fn run(tx: mpsc::Sender<Result<(), String>>, class_name: String) {
    unsafe {
        let module = match GetModuleHandleW(None) {
            Ok(m) => m,
            Err(e) => {
                let _ = tx.send(Err(format!("GetModuleHandleW 失败：{e}")));
                RUNNING.store(false, Ordering::SeqCst);
                return;
            }
        };
        let instance = HINSTANCE(module.0);
        let class_name: Vec<u16> = class_name.encode_utf16().chain(std::iter::once(0)).collect();

        let mut wc = std::mem::zeroed::<WNDCLASSW>();
        wc.lpfnWndProc = Some(wndproc);
        wc.hInstance = instance;
        wc.lpszClassName = PCWSTR(class_name.as_ptr());
        if RegisterClassW(&wc) == 0 {
            let _ = tx.send(Err("RegisterClassW 失败".to_string()));
            RUNNING.store(false, Ordering::SeqCst);
            return;
        }

        let hwnd = match CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class_name.as_ptr()),
            PCWSTR(class_name.as_ptr()),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(instance),
            None,
        ) {
            Ok(h) => h,
            Err(e) => {
                let _ = tx.send(Err(format!("CreateWindowExW 失败：{e}")));
                RUNNING.store(false, Ordering::SeqCst);
                return;
            }
        };

        if let Err(e) = AddClipboardFormatListener(hwnd) {
            let _ = tx.send(Err(format!("AddClipboardFormatListener 失败：{e}")));
            let _ = windows::Win32::UI::WindowsAndMessaging::DestroyWindow(hwnd);
            RUNNING.store(false, Ordering::SeqCst);
            return;
        }

        THREAD_ID.store(GetCurrentThreadId(), Ordering::SeqCst);
        RUNNING.store(true, Ordering::SeqCst);
        dlog::dlog("clipboard: 监听已启动");
        let _ = tx.send(Ok(()));

        let mut msg = MSG::default();
        loop {
            let ret = GetMessageW(&mut msg, None, 0, 0);
            if ret.0 <= 0 {
                break;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let _ = RemoveClipboardFormatListener(hwnd);
        let _ = windows::Win32::UI::WindowsAndMessaging::DestroyWindow(hwnd);
        THREAD_ID.store(0, Ordering::SeqCst);
        RUNNING.store(false, Ordering::SeqCst);
        dlog::dlog("clipboard: 监听已停止");
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_CLIPBOARDUPDATE => {
            on_update();
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn on_update() {
    if paused() {
        return;
    }
    if record_current() {
        emit_changed();
    }
}

/// 手动「读取当前剪贴板」：不受暂停影响，但仍尊重记录开关与敏感内容设置。
pub fn capture_now() -> bool {
    if record_current() {
        emit_changed();
        true
    } else {
        false
    }
}

fn record_current() -> bool {
    let cfg = config::load();
    if !cfg.enable_clipboard || !cfg.clipboard_history_enabled {
        return false;
    }
    if cfg.clipboard_ignore_sensitive && clipboard_is_sensitive() {
        return false;
    }
    let Some(text) = read_text() else {
        return false;
    };
    // 邮件验证码的一次性抑制：即使关闭了「忽略敏感内容」，也不进历史。
    if super::should_suppress(&text) {
        return false;
    }
    history::record(&text, cfg.clipboard_history_size as usize)
}

fn emit_changed() {
    if let Some(app) = crate::app_handle() {
        use tauri::Emitter;
        let _ = app.emit("clipboard:changed", ());
    }
}

fn read_text() -> Option<String> {
    // 少数程序写入剪贴板后要过一会儿才渲染出文本；多等一会儿再放弃。
    for attempt in 0..10 {
        if let Ok(mut cb) = arboard::Clipboard::new() {
            if let Ok(text) = cb.get_text() {
                return Some(text);
            }
        }
        if attempt < 9 {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    None
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub(crate) fn format_id(name: &str) -> u32 {
    let w = wide(name);
    unsafe { RegisterClipboardFormatW(PCWSTR(w.as_ptr())) }
}

/// 写一段标记为「不要记录」的文本（邮件验证码）。
///
/// 优先用 Win32 同时设置 `ExcludeClipboardContentFromMonitorProcessing`；
/// 失败时退回 arboard，由 [`super::should_suppress`] 的一次性窗口兜底。
pub(crate) fn write_secret_text(text: &str) -> Result<(), String> {
    let data = wide(text);
    let bytes = data.len() * 2;
    unsafe {
        OpenClipboard(None).map_err(|e| format!("打开剪贴板失败：{e}"))?;
        if let Err(e) = EmptyClipboard() {
            let _ = CloseClipboard();
            return Err(format!("清空剪贴板失败：{e}"));
        }
        // 先标排除格式：剪贴板监控（包括 Windows 历史）看到它就不会记录。
        let exclude = format_id("ExcludeClipboardContentFromMonitorProcessing");
        if exclude != 0 {
            let _ = SetClipboardData(exclude, None);
        }
        let h = match GlobalAlloc(GMEM_MOVEABLE, bytes) {
            Ok(h) => h,
            Err(e) => {
                let _ = CloseClipboard();
                return Err(format!("分配剪贴板内存失败：{e}"));
            }
        };
        let ptr = GlobalLock(h);
        if ptr.is_null() {
            let _ = windows::Win32::Foundation::GlobalFree(Some(h));
            let _ = CloseClipboard();
            return Err("锁定剪贴板内存失败".to_string());
        }
        std::ptr::copy_nonoverlapping(data.as_ptr() as *const u8, ptr as *mut u8, bytes);
        let _ = GlobalUnlock(h);
        // CF_UNICODETEXT = 13。windows 0.62 把它 gate 在 Ole 下，不为一个常量开整个 feature。
        if let Err(e) = SetClipboardData(13, Some(HANDLE(h.0))) {
            let _ = windows::Win32::Foundation::GlobalFree(Some(h));
            let _ = CloseClipboard();
            return Err(format!("写入剪贴板失败：{e}"));
        }
        let _ = CloseClipboard();
    }
    Ok(())
}

/// 密码管理器等会设置这些格式，阻止剪贴板监控读取内容。
/// 打不开剪贴板时按「不敏感」处理——宁可记一条，也不要静默丢掉所有内容。
fn clipboard_is_sensitive() -> bool {
    unsafe {
        if OpenClipboard(None).is_err() {
            return false;
        }
        let mut sensitive = false;

        let exclude = format_id("ExcludeClipboardContentFromMonitorProcessing");
        if exclude != 0 && IsClipboardFormatAvailable(exclude).is_ok() {
            sensitive = true;
        }

        if !sensitive {
            for name in ["CanIncludeInClipboardHistory", "CanUploadToCloudClipboard"] {
                let fmt = format_id(name);
                if fmt == 0 || IsClipboardFormatAvailable(fmt).is_err() {
                    continue;
                }
                if let Ok(handle) = GetClipboardData(fmt) {
                    let mem = HGLOBAL(handle.0);
                    let ptr = GlobalLock(mem);
                    if !ptr.is_null() {
                        let value = std::ptr::read_unaligned(ptr as *const u32);
                        let _ = GlobalUnlock(mem);
                        if value == 0 {
                            sensitive = true;
                            break;
                        }
                    }
                }
            }
        }

        let _ = CloseClipboard();
        sensitive
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 真实剪贴板 + message-only 窗口的端到端验证。默认 ignore：
    /// 需要桌面会话、会改进程级 APPDATA，必须单线程跑：
    /// `cargo test clipboard_listener -- --ignored --test-threads=1`
    #[test]
    #[ignore = "需要真实剪贴板与桌面会话；用 --ignored --test-threads=1 跑"]
    fn listener_records_text_change() {
        let dir = std::env::temp_dir().join(format!(
            "vexto-clip-listener-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // 测试进程单独跑，APPDATA 只影响本测试里的数据目录。
        std::env::set_var("APPDATA", &dir);

        start().expect("监听启动失败");
        let previous = arboard::Clipboard::new()
            .ok()
            .and_then(|mut c| c.get_text().ok());
        let text = format!("vexto clipboard listener test {}", std::process::id());
        let mut cb = arboard::Clipboard::new().expect("打开剪贴板失败");
        cb.set_text(text.clone()).expect("写剪贴板失败");
        drop(cb);

        let mut found = false;
        for _ in 0..40 {
            if crate::clipboard::list().iter().any(|e| e.text == text) {
                found = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        stop();
        if let Some(prev) = previous {
            if let Ok(mut cb) = arboard::Clipboard::new() {
                let _ = cb.set_text(prev);
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(found, "剪贴板变化没有写入历史");
    }
}
