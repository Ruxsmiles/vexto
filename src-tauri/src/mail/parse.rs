//! MIME 解析与 HTML → 纯文本（M1）。
//!
//! 首版只保留纯文本：优先 `text/plain`，没有则把 `text/html` 用本文件的小型
//! 状态机转成文本（去 script/style/iframe/object/form、解码实体、只保留
//! http/https/mailto 链接）。**绝不在前端用 `v-html`**，也不加载远程图片。
//!
//! 正文超过 `mail_body_max_kb` 时截断并标记；整封邮件超过上限时由 IMAP
//! 层只取头部，这里不负责判断大小。

use mail_parser::{Addr, Address, MessageParser, PartType};

/// HTML 转文本后允许出现的控制字符只有 \n 与 \t；bidi 覆盖字符一并去掉。
fn is_bad_char(c: char) -> bool {
    let u = c as u32;
    (u < 0x20 && c != '\n' && c != '\t')
        || (0x202a..=0x202e).contains(&u)
        || (0x2066..=0x2069).contains(&u)
        || u == 0x7f
}

fn sanitize(mut s: String) -> String {
    if s.chars().any(is_bad_char) {
        s = s.chars().filter(|c| !is_bad_char(*c)).collect();
    }
    s
}

fn normalize_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut space_run = false;
    let mut newline_run = 0u8;
    for ch in s.chars() {
        match ch {
            '\r' => {}
            '\n' => {
                space_run = false;
                newline_run = (newline_run + 1).min(2);
            }
            ' ' | '\t' | '\u{00a0}' | '\u{200b}' | '\u{feff}' => {
                if newline_run > 0 {
                    continue;
                }
                space_run = true;
            }
            _ => {
                if newline_run > 0 {
                    for _ in 0..newline_run {
                        out.push('\n');
                    }
                    newline_run = 0;
                } else if space_run && !out.ends_with(' ') && !out.is_empty() {
                    out.push(' ');
                }
                space_run = false;
                out.push(ch);
            }
        }
    }
    out.trim().to_string()
}

fn decode_entities(chunk: &str) -> String {
    let mut out = String::with_capacity(chunk.len());
    let mut rest = chunk;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        let after = &rest[pos..];
        let Some(end) = after.find(';').filter(|end| *end <= 12) else {
            out.push('&');
            rest = &after[1..];
            continue;
        };
        let entity = &after[1..end];
        let decoded = if let Some(num) = entity.strip_prefix('#') {
            let code = if let Some(hex) = num.strip_prefix('x').or_else(|| num.strip_prefix('X')) {
                u32::from_str_radix(hex, 16).ok()
            } else {
                num.parse::<u32>().ok()
            };
            code.and_then(char::from_u32)
        } else {
            match entity.to_ascii_lowercase().as_str() {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some(' '),
                "copy" => Some('©'),
                "reg" => Some('®'),
                "hellip" => Some('…'),
                "mdash" => Some('—'),
                "ndash" => Some('–'),
                "lsquo" => Some('‘'),
                "rsquo" => Some('’'),
                "ldquo" => Some('“'),
                "rdquo" => Some('”'),
                "middot" => Some('·'),
                "bull" => Some('•'),
                "times" => Some('×'),
                "laquo" => Some('«'),
                "raquo" => Some('»'),
                _ => None,
            }
        };
        match decoded {
            Some(c) => out.push(c),
            None => out.push_str(&after[..=end]),
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

fn tag_name(tag_lower: &str) -> (bool, &str) {
    let t = tag_lower.trim_start();
    let (closing, t) = match t.strip_prefix('/') {
        Some(rest) => (true, rest.trim_start()),
        None => (false, t),
    };
    let name: String = t
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric())
        .collect::<String>();
    // 返回的 &str 指向 tag_lower，保持生命周期简单：直接再取一次长度。
    let len = name.len();
    (closing, &t[..len])
}

fn attr_value(tag_original: &str, tag_lower: &str, name: &str) -> Option<String> {
    let mut from = 0;
    while let Some(pos) = tag_lower[from..].find(name) {
        let start = from + pos;
        // 必须是独立属性名：前一个字符是空白或标签名之后。
        let before_ok = start == 0
            || tag_lower.as_bytes()[start - 1].is_ascii_whitespace()
            || tag_lower.as_bytes()[start - 1] == b'"';
        let after = start + name.len();
        let after_trim = tag_lower[after..].trim_start();
        if before_ok && after_trim.starts_with('=') {
            let value_start = tag_lower.len() - after_trim.len() + 1;
            let raw = tag_original[value_start..].trim_start();
            let value = if let Some(rest) = raw.strip_prefix('"') {
                rest.split('"').next().unwrap_or("")
            } else if let Some(rest) = raw.strip_prefix('\'') {
                rest.split('\'').next().unwrap_or("")
            } else {
                raw.split(|c: char| c.is_whitespace() || c == '>')
                    .next()
                    .unwrap_or("")
            };
            return Some(decode_entities(value.trim()).trim().to_string());
        }
        from = after.max(start + 1);
    }
    None
}

fn safe_link(url: &str) -> Option<&str> {
    let lower = url.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("mailto:")
    {
        Some(url)
    } else {
        None
    }
}

/// HTML → 纯文本。不引入 DOM/渲染依赖，只做首版邮件需要的固定子集。
pub fn html_to_text(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let bytes = html.as_bytes();
    let mut out = String::with_capacity(html.len().min(64 * 1024));
    let mut i = 0usize;
    // 正在跳过 script/style/iframe/object/form 的内容。
    let mut skipping: Option<&'static str> = None;
    // 正在收集 <a> 的可见文字与 href。
    let mut link: Option<(Option<String>, String)> = None;
    let mut pending_newline = false;
    let mut pending_item = false;

    let push_text = |out: &mut String, link: &mut Option<(Option<String>, String)>, text: &str| {
        if text.is_empty() {
            return;
        }
        match link {
            Some((_, buf)) => buf.push_str(text),
            None => out.push_str(text),
        }
    };

    while i < bytes.len() {
        if bytes[i] == b'<' {
            if lower[i..].starts_with("<!--") {
                match lower[i + 4..].find("-->") {
                    Some(end) => {
                        i += 4 + end + 3;
                        continue;
                    }
                    None => break,
                }
            }
            let Some(rel) = lower[i..].find('>') else {
                break;
            };
            let tag_original = &html[i + 1..i + rel];
            let tag_lower = &lower[i + 1..i + rel];
            i += rel + 1;

            if let Some(name) = skipping {
                let (closing, got) = tag_name(tag_lower);
                if closing && got == name {
                    skipping = None;
                }
                continue;
            }

            let (closing, name) = tag_name(tag_lower);
            if !closing && matches!(name, "script" | "style" | "iframe" | "object" | "form") {
                skipping = Some(match name {
                    "script" => "script",
                    "style" => "style",
                    "iframe" => "iframe",
                    "object" => "object",
                    _ => "form",
                });
                continue;
            }
            match name {
                "br" => {
                    pending_newline = true;
                    if link.is_some() {
                        push_text(&mut out, &mut link, " ");
                    }
                }
                "li" => {
                    if !closing {
                        pending_newline = true;
                        pending_item = true;
                    }
                }
                "p" | "div" | "tr" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "blockquote"
                | "table" | "ul" | "ol" => {
                    pending_newline = true;
                }
                "a" => {
                    if !closing {
                        let href = attr_value(tag_original, tag_lower, "href");
                        link = Some((href, String::new()));
                    } else if let Some((href, text)) = link.take() {
                        let text = text.trim().to_string();
                        let href = href.as_deref().and_then(safe_link);
                        match (text.is_empty(), href) {
                            (false, Some(url)) => {
                                out.push_str(&text);
                                out.push_str(" (");
                                out.push_str(url);
                                out.push(')');
                            }
                            (false, None) => out.push_str(&text),
                            (true, Some(url)) => out.push_str(url),
                            (true, None) => {}
                        }
                    }
                }
                _ => {}
            }
            continue;
        }

        let end = lower[i..].find('<').map(|x| i + x).unwrap_or(bytes.len());
        if skipping.is_some() {
            i = end;
            continue;
        }
        let chunk = &html[i..end];
        let decoded = decode_entities(chunk);
        if link.is_none() {
            if pending_newline {
                out.push('\n');
                pending_newline = false;
            }
            if pending_item {
                out.push_str("- ");
                pending_item = false;
            }
        }
        push_text(&mut out, &mut link, &decoded);
        i = end;
    }

    if let Some((_, text)) = link.take() {
        out.push_str(&text);
    }
    normalize_ws(&sanitize(out))
}

/// HTML 转文本后按 UTF-8 边界截断；返回 (文本, 是否截断)。
pub fn truncate_text(text: &str, max_bytes: usize) -> (String, bool) {
    if text.len() <= max_bytes {
        return (text.to_string(), false);
    }
    let mut cut = max_bytes;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    (text[..cut].to_string(), true)
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    // Howard Hinnant 的 days_from_civil，避免为邮件时间引入 chrono 直接依赖。
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn date_ms(dt: &mail_parser::DateTime) -> i64 {
    let local = days_from_civil(dt.year as i64, dt.month as i64, dt.day as i64) * 86400
        + dt.hour as i64 * 3600
        + dt.minute as i64 * 60
        + dt.second as i64;
    let signed = (dt.tz_hour as i64 * 3600 + dt.tz_minute as i64 * 60)
        * if dt.tz_before_gmt { -1 } else { 1 };
    (local - signed) * 1000
}

fn fmt_addr(a: &Addr<'_>) -> String {
    match (a.name.as_deref(), a.address.as_deref()) {
        (Some(name), Some(addr)) if !name.trim().is_empty() => format!("{name} <{addr}>"),
        (_, Some(addr)) => addr.to_string(),
        (Some(name), None) => name.to_string(),
        _ => String::new(),
    }
}

fn addr_list<'a, 'x>(a: &'a Address<'x>) -> Vec<&'a Addr<'x>> {
    a.iter().collect()
}

#[derive(Clone, Debug, Default)]
pub struct ParsedMessage {
    pub subject: String,
    pub from: String,
    pub from_addr: String,
    pub to: String,
    pub message_id: String,
    pub date_ms: i64,
    pub body: String,
    pub truncated: bool,
    pub parse_error: String,
}

/// 解析一封原始邮件。`max_body_kb` = 正文上限。
pub fn parse(raw: &[u8], max_body_kb: u32) -> ParsedMessage {
    let Some(message) = MessageParser::default().parse(raw) else {
        return ParsedMessage {
            parse_error: "无法解析邮件内容".to_string(),
            ..ParsedMessage::default()
        };
    };
    let from_addrs = message.from().map(addr_list).unwrap_or_default();
    let from = from_addrs
        .first()
        .map(|a| fmt_addr(a))
        .unwrap_or_default();
    let from_addr = from_addrs
        .first()
        .and_then(|a| a.address.as_deref())
        .unwrap_or("")
        .to_string();
    let to = message
        .to()
        .map(addr_list)
        .unwrap_or_default()
        .iter()
        .take(20)
        .map(|a| fmt_addr(a))
        .collect::<Vec<_>>()
        .join(", ");

    let body = match message.text_part(0).map(|p| &p.body) {
        // 真正的 text/plain：原样保留（只清理控制字符）。
        Some(PartType::Text(text)) => sanitize(text.to_string()),
        // html-only 邮件会被 mail-parser 放进 text_body 的转换视图；
        // 首版要求用我们自己的转换器（去 script/style、过滤链接协议），
        // 所以只要原文是 Html 就走下面的分支。
        _ => {
            if message.html_body_count() > 0 {
                html_to_text(
                    &message
                        .body_html(0)
                        .map(|s| s.into_owned())
                        .unwrap_or_default(),
                )
            } else if message.text_body_count() > 0 {
                sanitize(
                    message
                        .body_text(0)
                        .map(|s| s.into_owned())
                        .unwrap_or_default(),
                )
            } else {
                String::new()
            }
        }
    };
    let (body, truncated) = truncate_text(&body, max_body_kb as usize * 1024);

    ParsedMessage {
        subject: message.subject().unwrap_or("").trim().to_string(),
        from,
        from_addr,
        to,
        message_id: message.message_id().unwrap_or("").trim().to_string(),
        date_ms: message.date().map(date_ms).unwrap_or(0),
        body,
        truncated,
        parse_error: String::new(),
    }
}

/// 超大邮件只取头部时使用：正文留空，但主题 / 发件人 / 时间照常解析。
pub fn parse_headers(raw: &[u8]) -> ParsedMessage {
    let mut p = parse(raw, 1);
    p.body.clear();
    p.truncated = false;
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text_body_is_used() {
        let raw = b"From: Alice <alice@example.com>\r\nTo: Bob <bob@example.com>\r\nSubject: hello\r\nDate: Sat, 20 Nov 2021 14:22:01 -0800\r\nMessage-ID: <m1@example.com>\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nHello Bob,\r\nline two";
        let p = parse(raw, 128);
        assert_eq!(p.subject, "hello");
        assert_eq!(p.from, "Alice <alice@example.com>");
        assert_eq!(p.from_addr, "alice@example.com");
        assert_eq!(p.to, "Bob <bob@example.com>");
        assert_eq!(p.message_id, "m1@example.com");
        assert_eq!(p.body, "Hello Bob,\nline two");
        assert_eq!(p.date_ms, 1_637_446_921_000);
        assert!(p.parse_error.is_empty());
    }

    #[test]
    fn multipart_alternative_prefers_plain_text() {
        let raw = b"From: a@example.com\r\nSubject: s\r\nMIME-Version: 1.0\r\nContent-Type: multipart/alternative; boundary=b\r\n\r\n--b\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nplain body\r\n--b\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<p>html body</p>\r\n--b--\r\n";
        let p = parse(raw, 128);
        assert_eq!(p.body, "plain body");
    }

    #[test]
    fn html_fallback_strips_scripts_and_styles() {
        let raw = b"From: a@example.com\r\nSubject: s\r\nMIME-Version: 1.0\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<html><head><style>.x{color:red}</style><script>alert(1)</script></head><body><p>Hello&nbsp;<b>world</b></p><p>Second</p></body></html>";
        let p = parse(raw, 128);
        assert_eq!(p.body, "Hello world\nSecond");
        assert!(!p.body.contains("alert"));
        assert!(!p.body.contains("color"));
    }

    #[test]
    fn html_links_keep_text_and_safe_url() {
        assert_eq!(
            html_to_text(r#"<a href="https://example.com/x">Example</a>"#),
            "Example (https://example.com/x)"
        );
        assert_eq!(
            html_to_text(r#"<a href="javascript:alert(1)">Click</a>"#),
            "Click"
        );
        assert_eq!(
            html_to_text(r#"<a href="mailto:a@b.c">Mail</a>"#),
            "Mail (mailto:a@b.c)"
        );
    }

    #[test]
    fn html_entities_and_control_chars() {
        assert_eq!(html_to_text("A &amp; B &#65; &#x42;"), "A & B A B");
        let dirty = "ok\u{202e}evil\u{0007}\nline";
        let clean = html_to_text(dirty);
        assert!(!clean.contains('\u{202e}'));
        assert!(!clean.contains('\u{0007}'));
        assert!(clean.contains("ok"));
    }

    #[test]
    fn html_list_items_and_breaks() {
        assert_eq!(
            html_to_text("<ul><li>one</li><li>two</li></ul><div>end</div>"),
            "- one\n- two\nend"
        );
    }

    #[test]
    fn body_is_truncated_at_char_boundary() {
        let text = "你好世界".repeat(100);
        let (cut, truncated) = truncate_text(&text, 10);
        assert!(truncated);
        assert!(cut.len() <= 10);
        assert!(cut.is_char_boundary(cut.len()));
    }

    #[test]
    fn unparseable_message_reports_error() {
        let p = parse(b"", 128);
        assert!(!p.parse_error.is_empty());
    }

    #[test]
    fn oversized_message_headers_only() {
        let raw = b"From: a@example.com\r\nSubject: big\r\nContent-Type: text/plain\r\n\r\nbody";
        let p = parse_headers(raw);
        assert_eq!(p.subject, "big");
        assert!(p.body.is_empty());
    }

    #[test]
    fn date_with_positive_offset() {
        let dt = mail_parser::DateTime::parse_rfc3339("2021-11-20T14:22:01+08:00").unwrap();
        // 14:22 +08:00 = 06:22 UTC。
        assert_eq!(date_ms(&dt), 1_637_389_321_000);
    }
}
