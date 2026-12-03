//! 通知点击的中央路由（M2）。
//!
//! Windows toast 的点击回调只能拿到 title / body，插件没有 payload。这里在
//! 发送通知时记录 `(title, body) → 目标`，点击时反查并按目标打开窗口。
//! 只保留最近 50 条；查不到时保留旧的兜底逻辑。

use std::sync::Mutex;

use tauri::AppHandle;
use tauri_plugin_notification::NotificationExt;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    Update,
    Download { path: String },
    Mail { account: String, uid: u64 },
    /// 互传当前没有系统通知；保留目标类型给后续接入，路由分支已实现。
    #[allow(dead_code)]
    Transfer,
}

#[derive(Clone, Debug)]
struct Entry {
    title: String,
    body: String,
    target: Target,
}

static ENTRIES: Mutex<Vec<Entry>> = Mutex::new(Vec::new());
const MAX_ENTRIES: usize = 50;

pub fn record(title: &str, body: &str, target: Target) {
    let mut g = match ENTRIES.lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    g.retain(|e| !(e.title == title && e.body == body));
    g.push(Entry {
        title: title.to_string(),
        body: body.to_string(),
        target,
    });
    if g.len() > MAX_ENTRIES {
        let drop = g.len() - MAX_ENTRIES;
        g.drain(0..drop);
    }
}

pub fn lookup(title: &str, body: &str) -> Option<Target> {
    let g = match ENTRIES.lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    g.iter()
        .rev()
        .find(|e| e.title == title && e.body == body)
        .map(|e| e.target.clone())
}

/// 在**主线程**执行目标动作。窗口 / 设置页的创建都要求主线程。
fn dispatch(app: &AppHandle, target: &Target) {
    match target {
        Target::Update => crate::popup::open_settings_at(app, "about"),
        Target::Download { path } => {
            // 保留用户「点击通知打开文件夹 / 下载列表」的选择。
            if crate::config::load().notify_click_action == "folder"
                && !path.trim().is_empty()
                && crate::fileops::reveal(path).is_ok()
            {
                return;
            }
            crate::popup::open_main_window(app);
        }
        Target::Mail { account, uid } => crate::popup::open_mail_at(app, account, *uid),
        Target::Transfer => crate::popup::open_main_window_with_view(app, "transfer"),
    }
}

/// 注册「点击通知」处理器。**只在 setup 里调一次**。
pub fn register_click(app: &AppHandle) {
    let handle = app.clone();
    let r = app.notification().on_action(move |e| {
        if e.action_id() != "tap" {
            return;
        }
        let body = e
            .notification()
            .and_then(|n| n.body())
            .unwrap_or_default()
            .to_string();
        let title = e
            .notification()
            .and_then(|n| n.title())
            .unwrap_or_default()
            .to_string();
        // 正文可能包含验证码（邮件通知），日志只记标题，不落正文。
        crate::dlog::dlog(&format!("notify: 点击通知 title={title}"));

        if let Some(target) = lookup(&title, &body) {
            let h = handle.clone();
            let _ = handle.run_on_main_thread(move || dispatch(&h, &target));
            return;
        }

        // 旧兜底：更新通知（按标题）、下载文件夹动作、最后打开工具箱。
        if crate::update::handle_notification_click(&handle, &title, &body) {
            return;
        }
        let cfg = crate::config::load();
        if cfg.notify_click_action == "folder" {
            if let Some(path) = crate::download::notify::lookup(&body) {
                if !path.trim().is_empty() && crate::fileops::reveal(&path).is_ok() {
                    return;
                }
            }
        }
        let h = handle.clone();
        let _ = handle.run_on_main_thread(move || crate::popup::open_main_window(&h));
    });
    if let Err(err) = r {
        crate::dlog::dlog(&format!("notify: 注册点击回调失败：{err}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // 路由表是进程级全局量，测试串行避免互相清空。
    static LOCK: Mutex<()> = Mutex::new(());

    fn clear() {
        ENTRIES.lock().unwrap().clear();
    }

    #[test]
    fn record_and_lookup_exact_key() {
        let _g = LOCK.lock().unwrap();
        clear();
        record("t1", "b1", Target::Update);
        assert_eq!(lookup("t1", "b1"), Some(Target::Update));
        assert_eq!(lookup("t1", "other"), None);
    }

    #[test]
    fn same_key_is_replaced() {
        let _g = LOCK.lock().unwrap();
        clear();
        record("t", "b", Target::Update);
        record(
            "t",
            "b",
            Target::Mail {
                account: "a".into(),
                uid: 7,
            },
        );
        assert_eq!(
            lookup("t", "b"),
            Some(Target::Mail {
                account: "a".into(),
                uid: 7
            })
        );
    }

    #[test]
    fn keeps_only_recent_entries() {
        let _g = LOCK.lock().unwrap();
        clear();
        for i in 0..(MAX_ENTRIES + 5) {
            record(&format!("t{i}"), &format!("b{i}"), Target::Transfer);
        }
        let len = ENTRIES.lock().unwrap().len();
        assert_eq!(len, MAX_ENTRIES);
        assert!(lookup("t0", "b0").is_none());
        assert_eq!(lookup("t54", "b54"), Some(Target::Transfer));
        clear();
    }
}
