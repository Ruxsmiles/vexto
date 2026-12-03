//! 邮件后台服务（M1）。
//!
//! 参照 `transfer/server.rs` 的「独立线程 + 私有 tokio runtime + 取消令牌」模式，
//! 不占用 Tauri 的 async 运行时。每账号一个顺序轮询任务；网络错误指数退避
//! 5/15/60/300 秒，认证错误长退避 30 分钟并置 `auth` 状态。

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use serde::Serialize;
use tauri::{AppHandle, Emitter};
use tokio_util::sync::CancellationToken;

use super::account::{self, MailAccount};
use super::imap::{self, PollError};
use crate::config::{self, Config};

#[derive(Clone, Debug, Default, Serialize)]
pub struct MailStatus {
    pub running: bool,
    pub accounts: u32,
    pub unread_total: u32,
    pub error: String,
}

struct Globals {
    running: Mutex<bool>,
    stop: Mutex<Option<CancellationToken>>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    runtime: Mutex<Option<tokio::runtime::Handle>>,
    status: Mutex<MailStatus>,
    /// 账号 → 未读数（服务层缓存，设置页状态行不触发网络请求）。
    unread: Mutex<HashMap<String, u32>>,
    /// 正在轮询的账号，避免定时轮询与手动刷新叠加。
    inflight: Mutex<HashSet<String>>,
}

static GLOBALS: OnceLock<Globals> = OnceLock::new();

fn globals() -> &'static Globals {
    GLOBALS.get_or_init(|| Globals {
        running: Mutex::new(false),
        stop: Mutex::new(None),
        thread: Mutex::new(None),
        runtime: Mutex::new(None),
        status: Mutex::new(MailStatus::default()),
        unread: Mutex::new(HashMap::new()),
        inflight: Mutex::new(HashSet::new()),
    })
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn refresh_unread_total(g: &Globals, status: &mut MailStatus) {
    status.unread_total = lock(&g.unread).values().sum();
}

/// 退避序列（纯函数，便于单测）。
#[derive(Default)]
pub struct Backoff {
    step: usize,
}

impl Backoff {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        self.step = 0;
    }

    /// 记录一次失败并返回下一次等待时长。
    pub fn fail(&mut self, err: &PollError) -> Duration {
        match err {
            PollError::Auth(_) => {
                self.step = 0;
                Duration::from_secs(30 * 60)
            }
            _ => {
                const STEPS: [u64; 4] = [5, 15, 60, 300];
                let secs = STEPS[self.step.min(STEPS.len() - 1)];
                self.step = (self.step + 1).min(STEPS.len() - 1);
                Duration::from_secs(secs)
            }
        }
    }
}

/// 启动邮件服务。没有可用账号也算启动成功（状态「未配置账号」）。
pub fn start(app: &AppHandle) -> Result<(), String> {
    let g = globals();
    {
        let mut running = lock(&g.running);
        if *running {
            return Ok(());
        }
        *running = true;
    }

    let cfg = config::load();
    let accounts = account::active_accounts(&cfg);
    {
        let mut status = lock(&g.status);
        status.running = true;
        status.accounts = accounts.len() as u32;
        status.error = String::new();
        refresh_unread_total(g, &mut status);
    }

    if accounts.is_empty() {
        crate::dlog::dlog("mail: 服务已启动，但没有可用账号");
        return Ok(());
    }

    let token = CancellationToken::new();
    *lock(&g.stop) = Some(token.clone());
    let thread_app = app.clone();
    let account_count = cfg.mail_accounts.len();
    let handle = match std::thread::Builder::new()
        .name("vexto-mail".to_string())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    crate::dlog::warn(&format!("mail: 创建运行时失败：{e}"));
                    *lock(&globals().running) = false;
                    let mut st = lock(&globals().status);
                    st.running = false;
                    st.error = "邮件服务启动失败".to_string();
                    return;
                }
            };
            *lock(&globals().runtime) = Some(rt.handle().clone());
            rt.block_on(async move {
                let mut tasks = Vec::new();
                for acc in accounts {
                    tasks.push(tokio::spawn(account_loop(
                        thread_app.clone(),
                        acc,
                        cfg.clone(),
                        token.clone(),
                    )));
                }
                token.cancelled().await;
                for task in tasks {
                    let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
                }
            });
            rt.shutdown_timeout(Duration::from_secs(3));
            *lock(&globals().runtime) = None;
            crate::dlog::dlog("mail: 服务线程已退出");
        })
    {
        Ok(h) => h,
        Err(e) => {
            *lock(&g.running) = false;
            let mut st = lock(&g.status);
            st.running = false;
            st.error = "邮件服务启动失败".to_string();
            return Err(format!("无法启动邮件服务线程：{e}"));
        }
    };
    *lock(&g.thread) = Some(handle);
    crate::dlog::dlog(&format!("mail: 服务已启动，{account_count} 个账号"));
    Ok(())
}

pub fn stop() {
    let g = globals();
    if let Some(token) = lock(&g.stop).take() {
        token.cancel();
    }
    if let Some(handle) = lock(&g.thread).take() {
        // 最多等 3 秒；任务在 select! 里等待取消，正常几毫秒就退出。
        for _ in 0..60 {
            if handle.is_finished() {
                let _ = handle.join();
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        // 还没退出就 detach：进程退出 / 下次启动会覆盖，不能卡住主线程。
    }
    *lock(&g.runtime) = None;
    *lock(&g.running) = false;
    {
        let mut status = lock(&g.status);
        status.running = false;
        status.error = String::new();
    }
    crate::dlog::dlog("mail: 服务已停止");
}

pub fn running() -> bool {
    *lock(&globals().running)
}

pub fn status() -> MailStatus {
    let g = globals();
    let mut status = lock(&g.status).clone();
    status.running = *lock(&g.running);
    refresh_unread_total(g, &mut status);
    status
}

/// 设置页保存账号 / 通知字段后异步重启，避免保存请求卡在 stop() 上。
pub fn restart_async(app: AppHandle) {
    std::thread::spawn(move || {
        stop();
        if config::load().enable_mail {
            if let Err(e) = start(&app) {
                crate::dlog::warn(&format!("mail: 重启失败：{e}"));
            }
        }
    });
}

/// 手动刷新：立即返回，结果通过 `mail:event` 推给前端。
pub fn refresh(account: Option<String>) -> Result<(), String> {
    let g = globals();
    let Some(rt) = lock(&g.runtime).clone() else {
        return Err("邮件服务未运行".to_string());
    };
    let Some(app) = crate::app_handle().cloned() else {
        return Err("应用尚未就绪".to_string());
    };
    let cfg = config::load();
    let targets: Vec<MailAccount> = match account {
        Some(id) => account::by_id(&cfg, &id).cloned().into_iter().collect(),
        None => account::active_accounts(&cfg),
    };
    if targets.is_empty() {
        return Err("没有可刷新的账号".to_string());
    }
    for acc in targets {
        let app = app.clone();
        let cfg = cfg.clone();
        rt.spawn(async move {
            poll_one(&app, &acc, &cfg).await;
        });
    }
    Ok(())
}

fn try_begin(account_id: &str) -> bool {
    lock(&globals().inflight).insert(account_id.to_string())
}

fn end(account_id: &str) {
    lock(&globals().inflight).remove(account_id);
}

async fn account_loop(
    app: AppHandle,
    acc: MailAccount,
    cfg: Config,
    stop: CancellationToken,
) {
    let mut backoff = Backoff::new();
    loop {
        if stop.is_cancelled() {
            return;
        }
        if !try_begin(&acc.id) {
            // 手动刷新正在跑，等下一轮，避免两个任务同时写同一个缓存文件。
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                _ = stop.cancelled() => return,
            }
            continue;
        }
        let result = tokio::select! {
            r = imap::poll_account(&acc, &cfg) => Some(r),
            _ = stop.cancelled() => None,
        };
        let Some(result) = result else {
            end(&acc.id);
            return;
        };
        match result {
            Ok(outcome) => {
                backoff.reset();
                report_ok(&app, &acc, &cfg, outcome);
            }
            Err(err) => {
                let delay = backoff.fail(&err);
                report_error(&acc, &err);
                end(&acc.id);
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {}
                    _ = stop.cancelled() => return,
                }
                continue;
            }
        }
        end(&acc.id);
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(acc.poll_secs.max(60) as u64)) => {}
            _ = stop.cancelled() => return,
        }
    }
}

async fn poll_one(app: &AppHandle, acc: &MailAccount, cfg: &Config) {
    if !try_begin(&acc.id) {
        return;
    }
    let result = imap::poll_account(acc, cfg).await;
    match result {
        Ok(outcome) => report_ok(app, acc, cfg, outcome),
        Err(err) => report_error(acc, &err),
    }
    end(&acc.id);
}

fn report_ok(app: &AppHandle, acc: &MailAccount, cfg: &Config, outcome: imap::PollOutcome) {
    let g = globals();
    lock(&g.unread).insert(acc.id.clone(), outcome.unread);
    {
        let mut status = lock(&g.status);
        status.error = String::new();
        refresh_unread_total(g, &mut status);
    }

    // M2 的通知在这里接入：先落盘缓存（poll_account 已保存），再通知。
    super::notify::on_new_mail(app, acc, cfg, &outcome);

    let payload = serde_json::json!({
        "type": "sync",
        "account": acc.id,
        "unread": outcome.unread,
        "new": outcome.new_messages.len(),
        "warning": outcome.warning,
        "first_sync": outcome.first_sync,
    });
    if let Err(e) = app.emit("mail:event", payload) {
        crate::dlog::warn(&format!("mail: 事件推送失败：{e}"));
    }
}

fn report_error(acc: &MailAccount, err: &PollError) {
    let g = globals();
    {
        let mut status = lock(&g.status);
        status.error = err.message().to_string();
    }
    crate::dlog::warn(&format!(
        "mail: 账号 {} 轮询失败（{}）：{}",
        acc.id,
        err.stage(),
        err.message()
    ));
    if let Some(app) = crate::app_handle() {
        let payload = serde_json::json!({
            "type": "error",
            "account": acc.id,
            "stage": err.stage(),
            "error": err.message(),
        });
        let _ = app.emit("mail:event", payload);
    }
}

/// 未读数（给命令层用，不触发网络）。
pub fn unread_for(account: &str) -> u32 {
    lock(&globals().unread).get(account).copied().unwrap_or(0)
}

/// 本地已读操作后同步服务层未读数，避免设置页 / 侧栏徽标滞后到下一轮轮询。
pub fn sync_unread_from_cache(account: &str) {
    let g = globals();
    let n = super::cache::load(account).unread_count();
    lock(&g.unread).insert(account.to_string(), n);
    let mut status = lock(&g.status);
    refresh_unread_total(g, &mut status);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_sequence_for_network_errors() {
        let mut b = Backoff::new();
        let err = PollError::Network("x".into());
        let seq: Vec<u64> = (0..5).map(|_| b.fail(&err).as_secs()).collect();
        assert_eq!(seq, vec![5, 15, 60, 300, 300]);
        b.reset();
        assert_eq!(b.fail(&err).as_secs(), 5);
    }

    #[test]
    fn auth_errors_back_off_for_thirty_minutes() {
        let mut b = Backoff::new();
        let err = PollError::Auth("x".into());
        assert_eq!(b.fail(&err).as_secs(), 1800);
        assert_eq!(b.fail(&err).as_secs(), 1800);
    }

    #[test]
    fn stop_without_start_is_idempotent() {
        stop();
        stop();
        assert!(!running());
    }
}
