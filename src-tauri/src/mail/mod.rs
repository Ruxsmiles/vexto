//! 邮件工具：账号 / DPAPI / IMAP 收信 / 缓存 / 后台服务（M1），
//! SMTP 发信、验证码与通知路由在 M2 补齐。

pub mod account;
pub mod cache;
pub mod commands;
pub mod imap;
pub mod notify;
pub mod otp;
pub mod parse;
pub mod secret;
pub mod sent;
pub mod service;
pub mod smtp;
