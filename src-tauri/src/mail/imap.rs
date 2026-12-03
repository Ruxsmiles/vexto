//! IMAP 收信（M1）。
//!
//! 每次轮询新建连接（不做 IDLE、不做多连接并发，避免触发限流）。登录后对
//! QQ / 163 / 126 发送 RFC 2971 `ID` 命令（不发可能被判定 Unsafe Login）。
//! `async-imap` 0.10 自带 `Session::id()`，不需要原始命令通道。
//!
//! 拉取用 `BODY.PEEK[]`，不会把服务器上的邮件置为已读；超过正文上限的邮件
//! 只取 `BODY.PEEK[HEADER]`，并标记「邮件过大」。

use std::collections::HashMap;
use std::fmt;
use std::time::Duration;

use async_imap::types::Flag;
use async_imap::Session;
use async_native_tls::TlsConnector;
use futures_util::TryStreamExt;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;

use super::account::{self, MailAccount};
use super::cache::{self, MailCache, MailMeta};
use super::parse;
use crate::config::Config;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const IO_TIMEOUT: Duration = Duration::from_secs(45);

/// SSL / STARTTLS / 明文三种底层连接统一装箱，Session 的泛型参数才不会分叉。
trait Stream: AsyncRead + AsyncWrite + Unpin + fmt::Debug + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + fmt::Debug + Send> Stream for T {}
type BoxStream = Box<dyn Stream>;

#[derive(Debug)]
pub enum PollError {
    /// 认证失败：服务层要长退避（30 分钟）并置 `auth` 状态。
    Auth(String),
    /// 网络 / TLS / 超时。
    Network(String),
    /// 协议或本地缓存错误。
    Protocol(String),
}

impl PollError {
    pub fn stage(&self) -> &'static str {
        match self {
            PollError::Auth(_) => "auth",
            PollError::Network(_) => "network",
            PollError::Protocol(_) => "protocol",
        }
    }

    pub fn message(&self) -> &str {
        match self {
            PollError::Auth(m) | PollError::Network(m) | PollError::Protocol(m) => m,
        }
    }
}

impl fmt::Display for PollError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

fn network(e: impl fmt::Display) -> PollError {
    PollError::Network(format!("无法连接邮件服务器：{e}"))
}

fn protocol(e: impl fmt::Display) -> PollError {
    PollError::Protocol(format!("邮件服务器返回错误：{e}"))
}

fn classify_login(e: impl fmt::Display) -> PollError {
    let text = e.to_string();
    let lower = text.to_ascii_lowercase();
    if lower.contains("auth")
        || lower.contains("login")
        || lower.contains("password")
        || lower.contains("credential")
        || lower.contains("invalid")
    {
        PollError::Auth(format!(
            "登录失败，请检查邮箱地址与授权码 / 应用专用密码：{text}"
        ))
    } else {
        protocol(text)
    }
}

fn wants_id(provider: &str) -> bool {
    matches!(provider, "qq" | "163" | "126")
}

async fn open_client(acc: &MailAccount) -> Result<async_imap::Client<BoxStream>, PollError> {
    let host = acc.imap_host.trim().to_string();
    if host.is_empty() {
        return Err(PollError::Protocol("未填写 IMAP 服务器".to_string()));
    }
    let port = acc.imap_port;
    let tcp = TcpStream::connect((host.as_str(), port))
        .await
        .map_err(network)?;

    match acc.imap_tls.as_str() {
        "none" => {
            let mut client = async_imap::Client::new(Box::new(tcp) as BoxStream);
            read_greeting(&mut client).await?;
            Ok(client)
        }
        "starttls" => {
            let mut client = async_imap::Client::new(Box::new(tcp) as BoxStream);
            read_greeting(&mut client).await?;
            client
                .run_command_and_check_ok("STARTTLS", None)
                .await
                .map_err(protocol)?;
            let stream = client.into_inner();
            let tls = TlsConnector::new()
                .connect(host.as_str(), stream)
                .await
                .map_err(|e| PollError::Network(format!("TLS 握手失败：{e}")))?;
            // STARTTLS 之后没有服务器问候语。
            Ok(async_imap::Client::new(Box::new(tls) as BoxStream))
        }
        _ => {
            let tls = TlsConnector::new()
                .connect(host.as_str(), tcp)
                .await
                .map_err(|e| PollError::Network(format!("TLS 握手失败：{e}")))?;
            let mut client = async_imap::Client::new(Box::new(tls) as BoxStream);
            read_greeting(&mut client).await?;
            Ok(client)
        }
    }
}

async fn read_greeting(client: &mut async_imap::Client<BoxStream>) -> Result<(), PollError> {
    match tokio::time::timeout(IO_TIMEOUT, client.read_response()).await {
        Ok(Some(Ok(_))) => Ok(()),
        Ok(Some(Err(e))) => Err(network(e)),
        Ok(None) => Err(PollError::Network("邮件服务器提前断开连接".to_string())),
        Err(_) => Err(PollError::Network("等待邮件服务器问候超时".to_string())),
    }
}

/// 建立连接并登录。调用方负责 `logout()`。
async fn connect(acc: &MailAccount) -> Result<Session<BoxStream>, PollError> {
    let user = if acc.username.trim().is_empty() {
        acc.email.clone()
    } else {
        acc.username.clone()
    };
    let password = account::password(acc).map_err(PollError::Auth)?;
    let fut = async move {
        let client = open_client(acc).await?;
        let mut session = client
            .login(user, password)
            .await
            .map_err(|(e, _)| classify_login(e))?;
        if wants_id(&acc.provider) {
            // 不支持的服务器会返回 BAD；忽略即可，不能因此判定登录失败。
            if let Err(e) = session
                .id([
                    ("name", Some("Vexto")),
                    ("version", Some(env!("CARGO_PKG_VERSION"))),
                    ("vendor", Some("vexto")),
                ])
                .await
            {
                crate::dlog::warn(&format!(
                    "mail: 账号 {} 的 IMAP ID 命令被忽略：{e}",
                    acc.id
                ));
            }
        }
        Ok::<_, PollError>(session)
    };
    match tokio::time::timeout(CONNECT_TIMEOUT, fut).await {
        Ok(r) => r,
        Err(_) => Err(PollError::Network("连接邮件服务器超时".to_string())),
    }
}

#[derive(Clone, Debug, Default)]
pub struct PollOutcome {
    /// 需要发通知的新邮件（首次同步 / UIDVALIDITY 变化时为空）。
    pub new_messages: Vec<MailMeta>,
    pub unread: u32,
    pub warning: Option<String>,
    pub first_sync: bool,
}

/// 拉取一个账号的新邮件；缓存先落盘，调用方再发通知。
///
/// 返回的 [`PollOutcome::new_messages`] 只在 UIDVALIDITY 未变化且确实是新
/// UID 时非空；首次同步与 UIDVALIDITY 变化都不通知历史邮件。
pub async fn poll_account(acc: &MailAccount, cfg: &Config) -> Result<PollOutcome, PollError> {
    let mut session = connect(acc).await?;
    let mut cache = cache::load(&acc.id);
    let result = tokio::time::timeout(
        IO_TIMEOUT,
        sync_session(&mut session, acc, cfg, &mut cache),
    )
    .await;
    let _ = session.logout().await;
    let outcome = match result {
        Ok(r) => r?,
        Err(_) => return Err(PollError::Network("收取邮件超时".to_string())),
    };
    // 先落盘 last_uid / seen，再交给调用方发通知；崩溃后不会重复提醒。
    cache::save(&acc.id, &cache).map_err(PollError::Protocol)?;
    Ok(outcome)
}

async fn sync_session<T>(
    session: &mut Session<T>,
    acc: &MailAccount,
    cfg: &Config,
    cache: &mut MailCache,
) -> Result<PollOutcome, PollError>
where
    T: AsyncRead + AsyncWrite + Unpin + fmt::Debug + Send,
{
    let mailbox = session.select("INBOX").await.map_err(protocol)?;
    let uidvalidity = mailbox.uid_validity.unwrap_or(1);
    let uidnext = mailbox.uid_next.unwrap_or(1) as u64;
    let first_sync = cache.uidvalidity == 0;
    let reset = cache.uidvalidity != uidvalidity;
    let previous_last = cache.last_uid;
    let mut warning = None;
    if reset {
        if !first_sync {
            warning = Some("邮箱状态已重置，本地缓存已清空".to_string());
        }
        cache.reset(uidvalidity, uidnext.saturating_sub(1));
        let _ = acc;
    }

    let limit = cfg.mail_fetch_limit.clamp(10, 50) as usize;
    let mut uids: Vec<u64> = if reset {
        // 首次 / 重置：只为列表拉最近 N 封，不通知。
        let all = session.uid_search("ALL").await.map_err(protocol)?;
        let mut v: Vec<u64> = all.into_iter().map(u64::from).collect();
        v.sort_unstable();
        let start = v.len().saturating_sub(limit);
        v[start..].to_vec()
    } else {
        let query = format!("UID {}:*", cache.last_uid.saturating_add(1));
        let found = session.uid_search(&query).await.map_err(protocol)?;
        let mut v: Vec<u64> = found
            .into_iter()
            .map(u64::from)
            .filter(|u| *u > cache.last_uid)
            .collect();
        v.sort_unstable();
        v.truncate(limit);
        v
    };
    uids.sort_unstable();
    uids.dedup();

    let max_bytes = cfg.mail_body_max_kb.clamp(16, 512) as u64 * 1024;
    let mut sizes: HashMap<u64, u64> = HashMap::new();
    if !uids.is_empty() {
        let set = uids
            .iter()
            .map(|u| u.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let items: Vec<_> = session
            .uid_fetch(&set, "(UID RFC822.SIZE)")
            .await
            .map_err(protocol)?
            .try_collect()
            .await
            .map_err(protocol)?;
        for item in items {
            if let Some(uid) = item.uid {
                sizes.insert(uid as u64, item.size.unwrap_or(0) as u64);
            }
        }
    }

    let mut new_messages = Vec::new();
    for uid in uids {
        let size = sizes.get(&uid).copied().unwrap_or(0);
        let too_large = size > max_bytes;
        let query = if too_large {
            "(UID INTERNALDATE FLAGS BODY.PEEK[HEADER])"
        } else {
            "(UID INTERNALDATE FLAGS BODY.PEEK[])"
        };
        let items: Vec<_> = session
            .uid_fetch(uid.to_string(), query)
            .await
            .map_err(protocol)?
            .try_collect()
            .await
            .map_err(protocol)?;
        let Some(item) = items.into_iter().next() else {
            continue;
        };
        let raw = if too_large {
            item.header().unwrap_or(&[])
        } else {
            item.body().unwrap_or(&[])
        };
        let mut parsed = if too_large {
            parse::parse_headers(raw)
        } else {
            parse::parse(raw, cfg.mail_body_max_kb.clamp(16, 512))
        };
        if parsed.date_ms == 0 {
            parsed.date_ms = item
                .internal_date()
                .map(|d| d.timestamp_millis())
                .unwrap_or(0);
        }
        let seen = item.flags().any(|f| matches!(f, Flag::Seen));
        let is_new = !reset && uid > previous_last && !cache.is_seen(uidvalidity, uid);
        let otp = super::otp::candidates_of(&parsed.subject, &parsed.body);
        let meta = MailMeta {
            uid,
            message_id: parsed.message_id.clone(),
            subject: parsed.subject.clone(),
            from: parsed.from,
            from_addr: parsed.from_addr,
            to: parsed.to,
            date_ms: parsed.date_ms,
            size,
            unread: !seen,
            body: parsed.body,
            truncated: parsed.truncated,
            too_large,
            parse_error: parsed.parse_error,
            otp,
        };
        cache.push(meta.clone());
        cache.mark_seen(uidvalidity, uid);
        if uid > cache.last_uid {
            cache.last_uid = uid;
        }
        if is_new {
            new_messages.push(meta);
        }
    }

    // 服务器侧未读数可能比本地缓存（最多 200 封）更准；取不到时退回本地。
    let server_unseen = session
        .status("INBOX", "(UNSEEN)")
        .await
        .ok()
        .and_then(|m| m.unseen);
    let unread = server_unseen.unwrap_or_else(|| cache.unread_count());

    Ok(PollOutcome {
        new_messages,
        unread,
        warning,
        first_sync,
    })
}

/// 在服务器上标为已读，并同步本地缓存。
pub async fn mark_read(acc: &MailAccount, uid: u64) -> Result<(), PollError> {
    let mut session = connect(acc).await?;
    let result = async {
        session.select("INBOX").await.map_err(protocol)?;
        let _: Vec<_> = session
            .uid_store(uid.to_string(), "+FLAGS (\\Seen)")
            .await
            .map_err(protocol)?
            .try_collect()
            .await
            .map_err(protocol)?;
        Ok::<_, PollError>(())
    }
    .await;
    let _ = session.logout().await;
    result?;
    let mut cache = cache::load(&acc.id);
    if let Some(meta) = cache.find_mut(uid) {
        meta.unread = false;
    }
    cache::save(&acc.id, &cache).map_err(PollError::Protocol)?;
    Ok(())
}

/// 设置页「测试」按钮：只验证 IMAP 登录与选箱，不拉邮件。
pub async fn test_account(acc: &MailAccount) -> Result<(), PollError> {
    let mut session = connect(acc).await?;
    let result = session.select("INBOX").await.map_err(protocol).map(|_| ());
    let _ = session.logout().await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// 一个最小脚本化 IMAP 服务器：足够覆盖登录、选箱、搜索、取大小、取正文。
    struct MockImap {
        pub port: u16,
        pub uidvalidity: u32,
        pub uidnext: u32,
        pub messages: Vec<(u32, String)>, // uid, raw rfc822
        pub auth_ok: bool,
    }

    async fn serve(mock: MockImap) -> u16 {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            sock.write_all(b"* OK mock ready\r\n").await.unwrap();
            let mut buf = Vec::new();
            loop {
                buf.clear();
                let mut byte = [0u8; 1];
                loop {
                    match sock.read(&mut byte).await {
                        Ok(0) | Err(_) => return,
                        Ok(_) => {
                            buf.push(byte[0]);
                            if buf.len() >= 2 && &buf[buf.len() - 2..] == b"\r\n" {
                                break;
                            }
                        }
                    }
                }
                let line = String::from_utf8_lossy(&buf).trim().to_string();
                let mut parts = line.splitn(2, ' ');
                let tag = parts.next().unwrap_or("").to_string();
                let cmd = parts.next().unwrap_or("").to_ascii_uppercase();
                if cmd.starts_with("LOGIN") {
                    if mock.auth_ok {
                        let _ = sock
                            .write_all(format!("{tag} OK LOGIN completed\r\n").as_bytes())
                            .await;
                    } else {
                        let _ = sock
                            .write_all(
                                format!("{tag} NO [AUTHENTICATIONFAILED] bad credentials\r\n")
                                    .as_bytes(),
                            )
                            .await;
                    }
                } else if cmd.starts_with("ID ") {
                    let _ = sock.write_all(b"* ID NIL\r\n").await;
                    let _ = sock
                        .write_all(format!("{tag} OK ID completed\r\n").as_bytes())
                        .await;
                } else if cmd.starts_with("SELECT") {
                    let mut out = format!(
                        "* OK [UIDVALIDITY {}] UIDs valid\r\n* OK [UIDNEXT {}] next\r\n* {} EXISTS\r\n",
                        mock.uidvalidity,
                        mock.uidnext,
                        mock.messages.len()
                    );
                    out.push_str(&format!("{tag} OK [READ-WRITE] SELECT completed\r\n"));
                    let _ = sock.write_all(out.as_bytes()).await;
                } else if cmd.starts_with("UID SEARCH") {
                    let ids: Vec<String> = mock.messages.iter().map(|m| m.0.to_string()).collect();
                    let _ = sock
                        .write_all(format!("* SEARCH {}\r\n", ids.join(" ")).as_bytes())
                        .await;
                    let _ = sock
                        .write_all(format!("{tag} OK SEARCH completed\r\n").as_bytes())
                        .await;
                } else if cmd.starts_with("UID FETCH") {
                    // 取第一段的 uid 集合；带 BODY 的请求返回正文，否则只返回大小。
                    let rest = cmd["UID FETCH".len()..].trim().to_string();
                    let set = rest.split_whitespace().next().unwrap_or("");
                    let wanted: Vec<u32> = set
                        .split(',')
                        .filter_map(|x| x.parse::<u32>().ok())
                        .collect();
                    let with_body = rest.contains("BODY.PEEK[]");
                    let with_header = rest.contains("BODY.PEEK[HEADER]");
                    let mut out = String::new();
                    for (i, (uid, raw)) in mock.messages.iter().enumerate() {
                        if !wanted.contains(uid) {
                            continue;
                        }
                        if with_body || with_header {
                            let data = if with_header {
                                let cut = raw.find("\r\n\r\n").map(|p| p + 4).unwrap_or(raw.len());
                                &raw[..cut]
                            } else {
                                raw.as_str()
                            };
                            out.push_str(&format!(
                                "* {} FETCH (UID {} RFC822.SIZE {} INTERNALDATE \"20-Nov-2021 22:22:01 +0000\" FLAGS () BODY[{}] {{{}}}\r\n",
                                i + 1,
                                uid,
                                raw.len(),
                                if with_header { "HEADER" } else { "" },
                                data.len()
                            ));
                            out.push_str(data);
                            out.push_str(")\r\n");
                        } else {
                            out.push_str(&format!(
                                "* {} FETCH (UID {} RFC822.SIZE {})\r\n",
                                i + 1,
                                uid,
                                raw.len()
                            ));
                        }
                    }
                    out.push_str(&format!("{tag} OK FETCH completed\r\n"));
                    let _ = sock.write_all(out.as_bytes()).await;
                } else if cmd.starts_with("STATUS") {
                    let _ = sock
                        .write_all(
                            format!("* STATUS INBOX (UNSEEN {})\r\n", mock.messages.len())
                                .as_bytes(),
                        )
                        .await;
                    let _ = sock
                        .write_all(format!("{tag} OK STATUS completed\r\n").as_bytes())
                        .await;
                } else if cmd.starts_with("LOGOUT") {
                    let _ = sock
                        .write_all(format!("* BYE bye\r\n{tag} OK LOGOUT completed\r\n").as_bytes())
                        .await;
                    return;
                } else {
                    let _ = sock
                        .write_all(format!("{tag} OK {cmd} completed\r\n").as_bytes())
                        .await;
                }
            }
        });
        port
    }

    fn account(port: u16, provider: &str) -> MailAccount {
        MailAccount {
            id: format!("test-{port}"),
            email: "user@example.com".to_string(),
            provider: provider.to_string(),
            username: "user@example.com".to_string(),
            password_enc: super::super::secret::protect("secret").unwrap(),
            imap_host: "127.0.0.1".to_string(),
            imap_port: port,
            imap_tls: "none".to_string(),
            smtp_host: "127.0.0.1".to_string(),
            smtp_port: port,
            smtp_tls: "none".to_string(),
            ..MailAccount::default()
        }
    }

    fn raw_mail(subject: &str) -> String {
        format!(
            "From: Alice <alice@example.com>\r\nTo: Bob <bob@example.com>\r\nSubject: {subject}\r\nDate: Sat, 20 Nov 2021 14:22:01 +0000\r\nMessage-ID: <{subject}@example.com>\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nbody of {subject}"
        )
    }

    async fn wait_server(port: u16) {
        // TcpListener 已经在监听；这里只给 server task 一点启动时间。
        let _ = port;
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    #[tokio::test]
    async fn login_select_and_first_sync_do_not_notify() {
        let mock = MockImap {
            port: 0,
            uidvalidity: 7,
            uidnext: 3,
            messages: vec![(1, raw_mail("one")), (2, raw_mail("two"))],
            auth_ok: true,
        };
        let port = serve(mock).await;
        wait_server(port).await;
        let acc = account(port, "custom");
        let mut cfg = Config::default();
        cfg.mail_fetch_limit = 20;
        let out = poll_account(&acc, &cfg).await.unwrap();
        assert!(out.first_sync);
        assert!(out.new_messages.is_empty(), "首次同步不能通知历史邮件");
        assert!(out.warning.is_none());
        let cache = cache::load(&acc.id);
        assert_eq!(cache.uidvalidity, 7);
        assert_eq!(cache.last_uid, 2);
        assert_eq!(cache.messages.len(), 2);
        assert_eq!(out.unread, 2);
        let _ = std::fs::remove_file(cache::path(&acc.id));
    }

    #[tokio::test]
    async fn incremental_sync_only_fetches_new_uids() {
        let mock = MockImap {
            port: 0,
            uidvalidity: 7,
            uidnext: 3,
            messages: vec![(1, raw_mail("one")), (2, raw_mail("two"))],
            auth_ok: true,
        };
        let port = serve(mock).await;
        let acc = account(port, "custom");
        let mut cfg = Config::default();
        cfg.mail_fetch_limit = 20;
        // 预置缓存：已经同步到 uid 2。
        let mut cache = MailCache::default();
        cache.reset(7, 2);
        cache.mark_seen(7, 1);
        cache.push(MailMeta {
            uid: 1,
            message_id: "<one@example.com>".into(),
            ..MailMeta::default()
        });
        cache.push(MailMeta {
            uid: 2,
            message_id: "<two@example.com>".into(),
            ..MailMeta::default()
        });
        cache::save(&acc.id, &cache).unwrap();
        let out = poll_account(&acc, &cfg).await.unwrap();
        assert!(!out.first_sync);
        assert!(out.warning.is_none());
        assert!(out.new_messages.is_empty(), "没有新 UID 时不该通知");
        let _ = std::fs::remove_file(cache::path(&acc.id));
    }

    #[tokio::test]
    async fn auth_failure_is_classified() {
        let mock = MockImap {
            port: 0,
            uidvalidity: 1,
            uidnext: 1,
            messages: vec![],
            auth_ok: false,
        };
        let port = serve(mock).await;
        let acc = account(port, "qq");
        let err = test_account(&acc).await.unwrap_err();
        assert_eq!(err.stage(), "auth", "{err}");
    }

    #[tokio::test]
    async fn uidvalidity_change_resets_without_notification() {
        let mock = MockImap {
            port: 0,
            uidvalidity: 9,
            uidnext: 2,
            messages: vec![(1, raw_mail("newbox"))],
            auth_ok: true,
        };
        let port = serve(mock).await;
        let acc = account(port, "custom");
        let mut cfg = Config::default();
        let mut cache = MailCache::default();
        cache.reset(3, 100);
        cache.push(MailMeta {
            uid: 100,
            message_id: "old".into(),
            ..MailMeta::default()
        });
        cache.mark_seen(3, 100);
        cache::save(&acc.id, &cache).unwrap();
        let out = poll_account(&acc, &cfg).await.unwrap();
        assert!(out.new_messages.is_empty(), "UIDVALIDITY 变化不通知");
        assert!(out.warning.is_some());
        let cache = cache::load(&acc.id);
        assert_eq!(cache.uidvalidity, 9);
        assert_eq!(cache.messages.len(), 1);
        assert_eq!(cache.messages[0].uid, 1);
        let _ = std::fs::remove_file(cache::path(&acc.id));
    }
}
