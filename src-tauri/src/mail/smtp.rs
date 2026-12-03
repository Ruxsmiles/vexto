//! SMTP 发信（M2）。
//!
//! 纯文本邮件；收件人按 `,` / `;` 分隔，最多 50 个；主题最多 500 字，正文最多
//! 1 MB。连接 / 发送超时 60 秒。密码只在内存里存在，错误文案不含密码。

use serde::Deserialize;
use std::time::Duration;

use lettre::message::{Mailbox, Message};
use lettre::transport::smtp::authentication::Credentials;
use lettre::transport::smtp::client::{Tls, TlsParameters};
use lettre::{Address, SmtpTransport, Transport};

use super::account::{self, MailAccount};

pub const MAX_RECIPIENTS: usize = 50;
pub const MAX_SUBJECT_CHARS: usize = 500;
pub const MAX_BODY_BYTES: usize = 1024 * 1024;
pub const SEND_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, Default, Deserialize)]
pub struct Draft {
    #[serde(default)]
    pub account: String,
    #[serde(default)]
    pub to: String,
    #[serde(default)]
    pub cc: String,
    #[serde(default)]
    pub subject: String,
    #[serde(default)]
    pub body: String,
}

fn parse_recipients(input: &str, label: &str) -> Result<Vec<Mailbox>, String> {
    let mut out = Vec::new();
    for part in input.split([',', ';']) {
        let s = part.trim();
        if s.is_empty() {
            continue;
        }
        let address: Address = s
            .parse()
            .map_err(|_| format!("{label}地址格式不正确：{s}"))?;
        out.push(Mailbox::new(None, address));
    }
    Ok(out)
}

/// 校验草稿并返回（收件人, 抄送, 主题, 正文）。
pub fn validate(draft: &Draft) -> Result<(Vec<Mailbox>, Vec<Mailbox>, String, String), String> {
    let to = parse_recipients(&draft.to, "收件人")?;
    if to.is_empty() {
        return Err("请至少填写一个收件人".to_string());
    }
    if to.len() > MAX_RECIPIENTS {
        return Err(format!("收件人最多 {MAX_RECIPIENTS} 个"));
    }
    let cc = parse_recipients(&draft.cc, "抄送")?;
    if to.len() + cc.len() > MAX_RECIPIENTS {
        return Err(format!("收件人与抄送合计最多 {MAX_RECIPIENTS} 个"));
    }
    let subject = draft.subject.trim().to_string();
    if subject.chars().count() > MAX_SUBJECT_CHARS {
        return Err(format!("主题最多 {MAX_SUBJECT_CHARS} 个字符"));
    }
    if draft.body.len() > MAX_BODY_BYTES {
        return Err("正文最多 1 MB".to_string());
    }
    Ok((to, cc, subject, draft.body.clone()))
}

pub fn build_message(
    acc: &MailAccount,
    to: &[Mailbox],
    cc: &[Mailbox],
    subject: &str,
    body: &str,
    message_id: String,
) -> Result<Message, String> {
    let from_addr: Address = acc
        .email
        .parse()
        .map_err(|_| format!("发件邮箱地址格式不正确：{}", acc.email))?;
    let name = if acc.name.trim().is_empty() {
        None
    } else {
        Some(acc.name.clone())
    };
    let mut builder = Message::builder()
        .from(Mailbox::new(name, from_addr))
        .subject(subject)
        .message_id(Some(message_id));
    for m in to {
        builder = builder.to(m.clone());
    }
    for m in cc {
        builder = builder.cc(m.clone());
    }
    builder
        .body(body.to_string())
        .map_err(|e| format!("无法构建邮件：{e}"))
}

fn transport(acc: &MailAccount) -> Result<SmtpTransport, String> {
    let host = acc.smtp_host.trim();
    if host.is_empty() {
        return Err("未填写 SMTP 服务器".to_string());
    }
    let password = account::password(acc)?;
    let username = if acc.username.trim().is_empty() {
        acc.email.clone()
    } else {
        acc.username.clone()
    };
    let mut builder = SmtpTransport::builder_dangerous(host).port(acc.smtp_port);
    match acc.smtp_tls.as_str() {
        "ssl" => {
            let params = TlsParameters::new(host.to_string())
                .map_err(|e| format!("SMTP TLS 配置失败：{e}"))?;
            builder = builder.tls(Tls::Wrapper(params));
        }
        "starttls" => {
            let params = TlsParameters::new(host.to_string())
                .map_err(|e| format!("SMTP TLS 配置失败：{e}"))?;
            builder = builder.tls(Tls::Required(params));
        }
        _ => {}
    }
    Ok(builder
        .credentials(Credentials::new(username, password))
        .timeout(Some(SEND_TIMEOUT))
        .build())
}

fn map_error(e: lettre::transport::smtp::Error) -> String {
    if e.is_permanent() {
        format!("邮件服务器拒绝了这封邮件：{e}")
    } else if e.is_transient() {
        format!("邮件服务器暂时不可用，请稍后重试：{e}")
    } else {
        format!("发送失败：{e}")
    }
}

/// 同步发送（命令层用 spawn_blocking 包起来）。
pub fn send(acc: &MailAccount, draft: &Draft) -> Result<String, String> {
    if !acc.enabled {
        return Err("账号已停用".to_string());
    }
    let (to, cc, subject, body) = validate(draft)?;
    let message_id = format!("<{}.{}@vexto>", now_ms(), uuid::Uuid::new_v4());
    let message = build_message(acc, &to, &cc, &subject, &body, message_id.clone())?;
    transport(acc)?
        .send(&message)
        .map_err(map_error)?;
    Ok(message_id)
}

pub fn recipients_text(draft: &Draft) -> String {
    draft
        .to
        .split([',', ';'])
        .chain(draft.cc.split([',', ';']))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(", ")
}

fn now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lettre::transport::stub::StubTransport;

    fn account() -> MailAccount {
        MailAccount {
            id: "a1".into(),
            email: "me@example.com".into(),
            name: "Me".into(),
            username: "me@example.com".into(),
            password_enc: super::super::secret::protect("secret").unwrap(),
            smtp_host: "smtp.example.com".into(),
            smtp_port: 465,
            smtp_tls: "ssl".into(),
            ..MailAccount::default()
        }
    }

    #[test]
    fn recipients_accept_commas_and_semicolons() {
        let to = parse_recipients("a@example.com, b@example.com;c@example.com", "收件人").unwrap();
        assert_eq!(to.len(), 3);
        assert_eq!(to[1].email.to_string(), "b@example.com");
    }

    #[test]
    fn invalid_recipient_is_rejected() {
        assert!(parse_recipients("not-an-email", "收件人").is_err());
    }

    #[test]
    fn validation_limits() {
        let mut d = Draft::default();
        d.to = "a@example.com".into();
        assert!(validate(&d).is_ok());
        d.subject = "x".repeat(MAX_SUBJECT_CHARS + 1);
        assert!(validate(&d).is_err());
        d.subject.clear();
        d.body = "x".repeat(MAX_BODY_BYTES + 1);
        assert!(validate(&d).is_err());
        let many = (0..=MAX_RECIPIENTS)
            .map(|i| format!("u{i}@example.com"))
            .collect::<Vec<_>>()
            .join(",");
        d.body.clear();
        d.to = many;
        assert!(validate(&d).is_err());
    }

    #[test]
    fn message_builds_and_stub_sends() {
        let acc = account();
        let (to, cc, subject, body) = validate(&Draft {
            account: "a1".into(),
            to: "you@example.com".into(),
            cc: "cc@example.com".into(),
            subject: "hello".into(),
            body: "plain text".into(),
        })
        .unwrap();
        let msg = build_message(&acc, &to, &cc, &subject, &body, "<id@vexto>".into()).unwrap();
        let stub = StubTransport::new_ok();
        stub.send(&msg).unwrap();
        let sent = stub.messages();
        let raw = &sent[0].1;
        assert!(raw.contains("To: you@example.com"));
        assert!(raw.contains("Cc: cc@example.com"));
        assert!(raw.contains("Subject: hello"));
        assert!(raw.contains("plain text"));
        assert!(raw.contains("Message-ID: <id@vexto>"));
    }

    #[test]
    fn empty_recipient_is_rejected() {
        let d = Draft {
            to: "  ".into(),
            ..Draft::default()
        };
        assert!(validate(&d).is_err());
    }
}
