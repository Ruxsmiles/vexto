//! 邮件账号模型与供应商预设（M1）。
//!
//! 配置里只存 `password_enc`（DPAPI 密文），不提供明文密码字段。供应商预设
//! 覆盖 QQ / 163 / 126 / Gmail / iCloud；Outlook / M365 不做预设，因为基本
//! 认证已被封、且首版不支持 OAuth2。

use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use super::secret;

fn d_imap_port() -> u16 {
    993
}

fn d_smtp_port() -> u16 {
    465
}

fn d_poll_secs() -> u32 {
    120
}

fn d_true() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MailAccount {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub email: String,
    #[serde(default = "d_custom")]
    pub provider: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password_enc: String,
    #[serde(default)]
    pub imap_host: String,
    #[serde(default = "d_imap_port")]
    pub imap_port: u16,
    #[serde(default = "d_ssl")]
    pub imap_tls: String,
    #[serde(default)]
    pub smtp_host: String,
    #[serde(default = "d_smtp_port")]
    pub smtp_port: u16,
    #[serde(default = "d_ssl")]
    pub smtp_tls: String,
    #[serde(default = "d_poll_secs")]
    pub poll_secs: u32,
    #[serde(default = "d_true")]
    pub notify: bool,
    #[serde(default)]
    pub sent_copy: bool,
    #[serde(default = "d_true")]
    pub enabled: bool,
}

fn d_custom() -> String {
    "custom".to_string()
}

fn d_ssl() -> String {
    "ssl".to_string()
}

impl Default for MailAccount {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            email: String::new(),
            provider: d_custom(),
            username: String::new(),
            password_enc: String::new(),
            imap_host: String::new(),
            imap_port: d_imap_port(),
            imap_tls: d_ssl(),
            smtp_host: String::new(),
            smtp_port: d_smtp_port(),
            smtp_tls: d_ssl(),
            poll_secs: d_poll_secs(),
            notify: true,
            sent_copy: false,
            enabled: true,
        }
    }
}

/// 供应商预设。`custom` 不在表里（手填）。
#[derive(Clone, Copy, Debug)]
pub struct ProviderPreset {
    pub provider: &'static str,
    pub imap_host: &'static str,
    pub imap_port: u16,
    pub imap_tls: &'static str,
    pub smtp_host: &'static str,
    pub smtp_port: u16,
    pub smtp_tls: &'static str,
}

pub const PRESETS: &[ProviderPreset] = &[
    ProviderPreset {
        provider: "qq",
        imap_host: "imap.qq.com",
        imap_port: 993,
        imap_tls: "ssl",
        smtp_host: "smtp.qq.com",
        smtp_port: 465,
        smtp_tls: "ssl",
    },
    ProviderPreset {
        provider: "163",
        imap_host: "imap.163.com",
        imap_port: 993,
        imap_tls: "ssl",
        smtp_host: "smtp.163.com",
        smtp_port: 465,
        smtp_tls: "ssl",
    },
    ProviderPreset {
        provider: "126",
        imap_host: "imap.126.com",
        imap_port: 993,
        imap_tls: "ssl",
        smtp_host: "smtp.126.com",
        smtp_port: 465,
        smtp_tls: "ssl",
    },
    ProviderPreset {
        provider: "gmail",
        imap_host: "imap.gmail.com",
        imap_port: 993,
        imap_tls: "ssl",
        smtp_host: "smtp.gmail.com",
        smtp_port: 465,
        smtp_tls: "ssl",
    },
    ProviderPreset {
        provider: "icloud",
        imap_host: "imap.mail.me.com",
        imap_port: 993,
        imap_tls: "ssl",
        smtp_host: "smtp.mail.me.com",
        smtp_port: 587,
        smtp_tls: "starttls",
    },
];

/// 设置页下拉的选项（文案由 locale 覆盖）。
pub const PROVIDER_OPTIONS: &[(&str, &str)] = &[
    ("custom", "自定义"),
    ("qq", "QQ 邮箱"),
    ("163", "网易 163"),
    ("126", "网易 126"),
    ("gmail", "Gmail"),
    ("icloud", "iCloud"),
];

pub fn preset(provider: &str) -> Option<&'static ProviderPreset> {
    PRESETS.iter().find(|p| p.provider == provider)
}

/// 按邮箱域名推断供应商（只用于 `custom` 且 host 留空的场景）。
pub fn infer_provider(email: &str) -> Option<&'static str> {
    let domain = email.rsplit_once('@')?.1.trim().to_ascii_lowercase();
    match domain.as_str() {
        "qq.com" => Some("qq"),
        "163.com" => Some("163"),
        "126.com" => Some("126"),
        "gmail.com" | "googlemail.com" => Some("gmail"),
        "icloud.com" | "me.com" | "mac.com" => Some("icloud"),
        _ => None,
    }
}

static ID_SEQ: AtomicU32 = AtomicU32::new(0);

fn new_id() -> String {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let n = ID_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("a{ms:x}{n:x}")
}

fn apply_preset(acc: &mut MailAccount, p: &ProviderPreset) {
    // 只在用户没填服务器时补预设，避免覆盖手填的自定义 host / port。
    if acc.imap_host.is_empty() {
        acc.imap_host = p.imap_host.to_string();
        acc.imap_port = p.imap_port;
        acc.imap_tls = p.imap_tls.to_string();
    }
    if acc.smtp_host.is_empty() {
        acc.smtp_host = p.smtp_host.to_string();
        acc.smtp_port = p.smtp_port;
        acc.smtp_tls = p.smtp_tls.to_string();
    }
}

fn valid_tls(v: &str) -> bool {
    matches!(v, "ssl" | "starttls" | "none")
}

fn normalize_one(acc: &mut MailAccount, index: usize) {
    acc.id = acc.id.trim().to_string();
    if acc.id.is_empty() {
        acc.id = new_id();
    }
    acc.name = acc.name.trim().to_string();
    acc.email = acc.email.trim().to_string();
    acc.username = acc.username.trim().to_string();
    acc.provider = acc.provider.trim().to_ascii_lowercase();
    acc.imap_host = acc.imap_host.trim().to_string();
    acc.smtp_host = acc.smtp_host.trim().to_string();
    acc.imap_tls = acc.imap_tls.trim().to_ascii_lowercase();
    acc.smtp_tls = acc.smtp_tls.trim().to_ascii_lowercase();

    if preset(&acc.provider).is_none() {
        acc.provider = "custom".to_string();
    }
    if acc.provider == "custom" && acc.imap_host.is_empty() {
        if let Some(p) = infer_provider(&acc.email) {
            acc.provider = p.to_string();
        }
    }
    if let Some(p) = preset(&acc.provider) {
        apply_preset(acc, p);
    }
    if acc.username.is_empty() {
        acc.username = acc.email.clone();
    }
    if !valid_tls(&acc.imap_tls) {
        acc.imap_tls = "ssl".to_string();
    }
    if !valid_tls(&acc.smtp_tls) {
        acc.smtp_tls = "ssl".to_string();
    }
    if acc.imap_port == 0 {
        acc.imap_port = d_imap_port();
    }
    if acc.smtp_port == 0 {
        acc.smtp_port = d_smtp_port();
    }
    acc.poll_secs = acc.poll_secs.clamp(60, 900);

    // 名称留空用邮箱兜底，避免设置页卡片没有标题。
    if acc.name.is_empty() {
        acc.name = if acc.email.is_empty() {
            format!("账号 {}", index + 1)
        } else {
            acc.email.clone()
        };
    }
}

/// 保存前归一化账号：去空白、应用预设、按域名推断、夹取轮询间隔。
///
/// 返回可展示给用户的警告（重复账号），空 Vec = 没有警告。
pub fn normalize_accounts(accounts: &mut [MailAccount]) -> Result<Vec<String>, String> {
    if accounts.len() > 10 {
        return Err("最多只能配置 10 个邮箱账号".to_string());
    }
    for (i, acc) in accounts.iter_mut().enumerate() {
        normalize_one(acc, i);
    }
    let mut warnings = Vec::new();
    for i in 0..accounts.len() {
        for j in (i + 1)..accounts.len() {
            if !accounts[i].email.is_empty()
                && accounts[i].email.eq_ignore_ascii_case(&accounts[j].email)
                && accounts[i].imap_host == accounts[j].imap_host
            {
                warnings.push(format!(
                    "账号 {} 与 {} 的邮箱和 IMAP 服务器相同，可能重复",
                    accounts[i].name, accounts[j].name
                ));
            }
        }
    }
    Ok(warnings)
}

/// 保存前把明文授权码换成 DPAPI 密文。
///
/// - 空串且同 id 已有密文 → 保留原密文（UI 不改密码时不必重输）。
/// - 已带 `dpapi:v1:` 前缀 → 原样保留（幂等）。
/// - 其余视为新明文 → 加密；失败则整个保存失败，绝不落明文。
pub fn seal_passwords(
    new_cfg: &mut crate::config::Config,
    old_cfg: &crate::config::Config,
) -> Result<(), String> {
    for acc in &mut new_cfg.mail_accounts {
        let old = old_cfg.mail_accounts.iter().find(|a| a.id == acc.id);
        if acc.password_enc.trim().is_empty() {
            if let Some(old) = old {
                if !old.password_enc.is_empty() {
                    acc.password_enc = old.password_enc.clone();
                }
            }
            continue;
        }
        if acc.password_enc.starts_with(secret::PREFIX) {
            continue;
        }
        acc.password_enc = secret::protect(&acc.password_enc)?;
    }
    Ok(())
}

/// 解出账号授权码。只给连接代码用，不要写日志。
pub fn password(acc: &MailAccount) -> Result<String, String> {
    secret::unprotect(&acc.password_enc)
}

/// 需要后台轮询的账号：启用且有凭据。
pub fn active_accounts(cfg: &crate::config::Config) -> Vec<MailAccount> {
    cfg.mail_accounts
        .iter()
        .filter(|a| a.enabled && !a.password_enc.is_empty())
        .cloned()
        .collect()
}

pub fn by_id<'a>(
    cfg: &'a crate::config::Config,
    id: &str,
) -> Option<&'a MailAccount> {
    cfg.mail_accounts.iter().find(|a| a.id == id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn acc(provider: &str, email: &str) -> MailAccount {
        MailAccount {
            provider: provider.to_string(),
            email: email.to_string(),
            ..MailAccount::default()
        }
    }

    #[test]
    fn presets_cover_supported_providers() {
        for provider in ["qq", "163", "126", "gmail", "icloud"] {
            let p = preset(provider).unwrap_or_else(|| panic!("缺少预设 {provider}"));
            assert!(!p.imap_host.is_empty());
            assert!(!p.smtp_host.is_empty());
        }
        assert!(preset("outlook").is_none(), "首版不支持 Outlook");
    }

    #[test]
    fn normalize_applies_presets_and_username() {
        let mut accounts = vec![acc("qq", " someone@qq.com ")];
        normalize_accounts(&mut accounts).unwrap();
        let a = &accounts[0];
        assert_eq!(a.email, "someone@qq.com");
        assert_eq!(a.username, "someone@qq.com");
        assert_eq!(a.imap_host, "imap.qq.com");
        assert_eq!(a.imap_port, 993);
        assert_eq!(a.smtp_host, "smtp.qq.com");
        assert_eq!(a.smtp_port, 465);
        assert!(!a.id.is_empty());
    }

    #[test]
    fn custom_infers_provider_from_email_when_host_empty() {
        let mut accounts = vec![acc("custom", "a@icloud.com")];
        normalize_accounts(&mut accounts).unwrap();
        assert_eq!(accounts[0].provider, "icloud");
        assert_eq!(accounts[0].imap_host, "imap.mail.me.com");
        assert_eq!(accounts[0].smtp_port, 587);
        assert_eq!(accounts[0].smtp_tls, "starttls");
    }

    #[test]
    fn custom_keeps_manual_hosts() {
        let mut a = acc("custom", "a@example.com");
        a.imap_host = "mail.example.com".into();
        a.smtp_host = "mail.example.com".into();
        let mut accounts = vec![a];
        normalize_accounts(&mut accounts).unwrap();
        assert_eq!(accounts[0].provider, "custom");
        assert_eq!(accounts[0].imap_host, "mail.example.com");
    }

    #[test]
    fn poll_interval_and_ports_are_clamped() {
        let mut a = acc("custom", "a@example.com");
        a.poll_secs = 5;
        a.imap_port = 0;
        a.smtp_port = 0;
        a.imap_tls = "weird".into();
        let mut accounts = vec![a];
        normalize_accounts(&mut accounts).unwrap();
        assert_eq!(accounts[0].poll_secs, 60);
        assert_eq!(accounts[0].imap_port, 993);
        assert_eq!(accounts[0].smtp_port, 465);
        assert_eq!(accounts[0].imap_tls, "ssl");
    }

    #[test]
    fn max_ten_accounts() {
        let mut accounts: Vec<MailAccount> = (0..11).map(|i| acc("qq", &format!("{i}@qq.com"))).collect();
        assert!(normalize_accounts(&mut accounts).is_err());
    }

    #[test]
    fn duplicate_accounts_warn() {
        let mut accounts = vec![acc("qq", "a@qq.com"), acc("qq", "a@qq.com")];
        let warnings = normalize_accounts(&mut accounts).unwrap();
        assert_eq!(warnings.len(), 1);
    }

    #[test]
    fn seal_keeps_existing_cipher_and_never_stores_plaintext() {
        let mut old = Config::default();
        old.mail_accounts = vec![MailAccount {
            id: "a1".into(),
            password_enc: "dpapi:v1:EXISTING".into(),
            ..MailAccount::default()
        }];
        let mut new = old.clone();
        // UI 不改密码：空串 → 保留原密文。
        new.mail_accounts[0].password_enc = String::new();
        // 另一个账号输入了明文 → 必须变成密文。
        new.mail_accounts.push(MailAccount {
            id: "a2".into(),
            password_enc: "plain-secret".into(),
            ..MailAccount::default()
        });
        seal_passwords(&mut new, &old).unwrap();
        assert_eq!(new.mail_accounts[0].password_enc, "dpapi:v1:EXISTING");
        assert!(new.mail_accounts[1].password_enc.starts_with(secret::PREFIX));
        assert_ne!(new.mail_accounts[1].password_enc, "plain-secret");
        assert_eq!(password(&new.mail_accounts[1]).unwrap(), "plain-secret");
    }

    #[test]
    fn seal_is_idempotent() {
        let old = Config::default();
        let mut cfg = Config::default();
        cfg.mail_accounts = vec![MailAccount {
            id: "a1".into(),
            password_enc: secret::protect("secret").unwrap(),
            ..MailAccount::default()
        }];
        let before = cfg.mail_accounts[0].password_enc.clone();
        seal_passwords(&mut cfg, &old).unwrap();
        assert_eq!(cfg.mail_accounts[0].password_enc, before);
    }

    #[test]
    fn active_accounts_require_credentials_and_enabled() {
        let mut cfg = Config::default();
        cfg.mail_accounts = vec![
            MailAccount {
                id: "a".into(),
                enabled: true,
                password_enc: "dpapi:v1:x".into(),
                ..MailAccount::default()
            },
            MailAccount {
                id: "b".into(),
                enabled: true,
                ..MailAccount::default()
            },
            MailAccount {
                id: "c".into(),
                enabled: false,
                password_enc: "dpapi:v1:x".into(),
                ..MailAccount::default()
            },
        ];
        let ids: Vec<String> = active_accounts(&cfg).into_iter().map(|a| a.id).collect();
        assert_eq!(ids, vec!["a"]);
    }
}
