//! 邮件账号模型（M1 起填充）。S0 只放数据结构，供 Config 反序列化与设置页占位。

use serde::{Deserialize, Serialize};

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
