//! 验证码提取（M2）。
//!
//! 规则刻意保守：只认关键词附近的 4–8 位数字，排除年份、日期、金额、手机号、
//! 订单号；有多个不同候选时**不猜、不自动复制**。宁可让用户自己看邮件。

/// 关键词（小写比较）。中英文都覆盖。
const KEYWORDS: &[&str] = &[
    "验证码",
    "校验码",
    "动态码",
    "确认码",
    "登录码",
    "verification code",
    "security code",
    "one-time code",
    "one-time password",
    "otp",
    "passcode",
];

fn normalize(text: &str) -> String {
    // 全角数字 → 半角；全角冒号等不参与匹配，保持原样即可。
    text.chars()
        .map(|c| match c {
            '０'..='９' => char::from_u32(c as u32 - 0xff10 + b'0' as u32).unwrap_or(c),
            _ => c,
        })
        .collect()
}

fn is_digit(c: char) -> bool {
    c.is_ascii_digit()
}

/// 从 `start` 开始找第一个候选数字串，允许数字之间夹一个空格或短横线。
/// 返回（合并后的数字, 起始字符下标, 结束字符下标（不含））。
fn scan_digits(chars: &[char], start: usize) -> Option<(String, usize, usize)> {
    let mut i = start;
    while i < chars.len() && !is_digit(chars[i]) {
        i += 1;
    }
    if i >= chars.len() {
        return None;
    }
    let begin = i;
    let mut out = String::new();
    while i < chars.len() {
        let c = chars[i];
        if is_digit(c) {
            out.push(c);
            i += 1;
            continue;
        }
        if (c == ' ' || c == '-') && i + 1 < chars.len() && is_digit(chars[i + 1]) {
            i += 1;
            continue;
        }
        break;
    }
    if out.is_empty() {
        None
    } else {
        Some((out, begin, i))
    }
}

/// 从 `end`（不含）向前找数字串，返回（数字, 起始下标, 结束下标）。
fn scan_digits_back(chars: &[char], end: usize) -> Option<(String, usize, usize)> {
    let mut i = end;
    while i > 0 && !is_digit(chars[i - 1]) {
        i -= 1;
    }
    if i == 0 {
        return None;
    }
    let stop = i;
    let mut out = Vec::new();
    while i > 0 {
        let c = chars[i - 1];
        if is_digit(c) {
            out.push(c);
            i -= 1;
            continue;
        }
        if (c == ' ' || c == '-') && i >= 2 && is_digit(chars[i - 2]) {
            i -= 1;
            continue;
        }
        break;
    }
    if out.is_empty() {
        None
    } else {
        out.reverse();
        Some((out.into_iter().collect(), i, stop))
    }
}

fn valid_date(digits: &str) -> bool {
    if digits.len() != 8 {
        return false;
    }
    let (y, rest) = digits.split_at(4);
    let (m, d) = rest.split_at(2);
    let (Ok(y), Ok(m), Ok(d)) = (y.parse::<u32>(), m.parse::<u32>(), d.parse::<u32>()) else {
        return false;
    };
    (1900..=2100).contains(&y) && (1..=12).contains(&m) && (1..=31).contains(&d)
}

fn rejected(chars: &[char], start: usize, end: usize, digits: &str) -> bool {
    let len = digits.len();
    if !(4..=8).contains(&len) {
        return true;
    }
    // 4 位年份
    if len == 4 {
        if let Ok(n) = digits.parse::<u32>() {
            if (1900..=2099).contains(&n) {
                return true;
            }
        }
    }
    // YYYYMMDD 日期
    if valid_date(digits) {
        return true;
    }
    // 紧邻其他数字或**拉丁字母**（订单号 / 变量名）；中文字符紧邻不算。
    if start > 0 {
        let prev = chars[start - 1];
        if prev.is_ascii_alphanumeric() {
            return true;
        }
    }
    if end < chars.len() {
        let next = chars[end];
        if next.is_ascii_alphanumeric() {
            return true;
        }
    }
    // 金额 / 百分比 / 小数：跳过至多一个空格后紧邻这些符号时视为金额。
    let symbol_at = |mut i: isize, step: isize| -> Option<char> {
        for _ in 0..2 {
            if i < 0 || i as usize >= chars.len() {
                return None;
            }
            let c = chars[i as usize];
            if c == ' ' || c == '\t' {
                i += step;
                continue;
            }
            return Some(c);
        }
        None
    };
    for c in [symbol_at(start as isize - 1, -1), symbol_at(end as isize, 1)]
        .into_iter()
        .flatten()
    {
        if matches!(c, '.' | '%' | '¥' | '￥' | '$' | '€' | '元' | '块') {
            return true;
        }
    }
    false
}

fn collect(chars: &[char], keyword_start: usize, keyword_end: usize, out: &mut Vec<String>) {
    // 关键词之后 0–24 个非数字字符内的**所有**数字串（多个候选也不猜）。
    let after_end = (keyword_end + 24).min(chars.len());
    let mut cursor = keyword_end;
    while cursor < after_end {
        let Some((digits, start, end)) = scan_digits(chars, cursor) else {
            break;
        };
        if end > after_end {
            break;
        }
        if !rejected(chars, start, end, &digits) {
            out.push(digits);
        }
        cursor = end;
    }
    // 关键词之前 0–12 个非数字字符内出现的数字串。
    let before_start = keyword_start.saturating_sub(12);
    if let Some((digits, start, end)) = scan_digits_back(chars, keyword_start) {
        if start >= before_start && !rejected(chars, start, end, &digits) {
            out.push(digits);
        }
    }
}

fn candidates(subject: &str, body: &str) -> Vec<String> {
    let subject: String = subject.chars().take(200).collect();
    let body: String = body.chars().take(4000).collect();
    let text = normalize(&format!("{subject}\n{body}"));
    let lower = text.to_lowercase();
    let chars: Vec<char> = lower.chars().collect();
    let original: Vec<char> = text.chars().collect();
    // lower 与 text 逐字符对应（中文与 ASCII 数字长度不变；仅个别 Unicode 会变长，
    // 这里保守地要求长度一致，否则放弃本次提取，避免错位误报）。
    if chars.len() != original.len() {
        return Vec::new();
    }
    let mut found = Vec::new();
    for kw in KEYWORDS {
        let mut from_byte = 0;
        while let Some(pos) = lower[from_byte..].find(kw) {
            let start_byte = from_byte + pos;
            let end_byte = start_byte + kw.len();
            // find() 返回字节偏移；collect 用的是字符下标，中文必须换算。
            let start = lower[..start_byte].chars().count();
            let end = lower[..end_byte].chars().count();
            collect(&chars, start, end, &mut found);
            from_byte = end_byte;
        }
    }
    let mut unique = Vec::new();
    for code in found {
        if !unique.contains(&code) {
            unique.push(code);
        }
    }
    unique
}

/// 提取结果：0 个 / 恰好 1 个 / 多个不同候选。
///
/// 生产路径直接使用 [`candidates_of`] 把候选存进缓存；这个枚举保留给
/// 需要「恰好一个才复制」语义的调用方与单测。
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OtpResult {
    None,
    One(String),
    Multiple(Vec<String>),
}

#[allow(dead_code)]
pub fn extract(subject: &str, body: &str) -> OtpResult {
    let mut codes = candidates(subject, body);
    match codes.len() {
        0 => OtpResult::None,
        1 => OtpResult::One(codes.remove(0)),
        _ => OtpResult::Multiple(codes),
    }
}

/// 给缓存 / UI 用：所有候选（多个时按出现顺序）。
pub fn candidates_of(subject: &str, body: &str) -> Vec<String> {
    candidates(subject, body)
}

/// 通知里打码显示：保留首尾各两位。
pub fn mask(code: &str) -> String {
    let chars: Vec<char> = code.chars().collect();
    if chars.len() <= 4 {
        return "****".to_string();
    }
    let head: String = chars.iter().take(2).collect();
    let tail: String = chars.iter().skip(chars.len() - 2).collect();
    format!("{head}****{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(text: &str) -> String {
        match extract("", text) {
            OtpResult::One(c) => c,
            other => panic!("应提取到一个验证码，实际：{other:?}（原文：{text}）"),
        }
    }

    #[test]
    fn chinese_keyword_after() {
        assert_eq!(one("您的验证码是 123456，5 分钟内有效"), "123456");
        assert_eq!(one("登录校验码：8842"), "8842");
        // 中文与数字紧邻也算合法边界（常见「验证码123456」）。
        assert_eq!(one("验证码123456"), "123456");
    }

    #[test]
    fn english_keywords() {
        assert_eq!(one("Your verification code is 483920"), "483920");
        assert_eq!(one("OTP: 778812"), "778812");
        assert_eq!(one("use this one-time password 12345678"), "12345678");
    }

    #[test]
    fn keyword_before_number() {
        assert_eq!(one("123456 是本次验证码"), "123456");
    }

    #[test]
    fn full_width_digits_and_separators() {
        assert_eq!(one("验证码：１２３４５６"), "123456");
        assert_eq!(one("验证码 123 456"), "123456");
        assert_eq!(one("验证码 123-456"), "123456");
    }

    #[test]
    fn years_and_dates_are_rejected() {
        assert_eq!(extract("", "验证码有效期至 2026 年"), OtpResult::None);
        assert_eq!(extract("", "验证码 20251203"), OtpResult::None);
    }

    #[test]
    fn phone_and_order_numbers_are_rejected() {
        assert_eq!(
            extract("", "验证码已发送至 13800138000"),
            OtpResult::None
        );
        assert_eq!(extract("", "订单号 202312345678 验证码"), OtpResult::None);
        assert_eq!(extract("", "订单 A123456 的验证码"), OtpResult::None);
    }

    #[test]
    fn amounts_are_rejected_but_code_survives() {
        assert_eq!(extract("", "支付金额 1234 元，验证码 5678"), OtpResult::One("5678".into()));
        assert_eq!(extract("", "金额 123.45 元，验证码 998877"), OtpResult::One("998877".into()));
    }

    #[test]
    fn multiple_candidates_are_not_guessed() {
        match extract("", "验证码 111111 或 222222") {
            OtpResult::Multiple(v) => assert_eq!(v, vec!["111111", "222222"]),
            other => panic!("应为多候选：{other:?}"),
        }
    }

    #[test]
    fn no_keyword_means_none() {
        assert_eq!(extract("", "hello 123456 world"), OtpResult::None);
    }

    #[test]
    fn code_must_not_touch_letters() {
        assert_eq!(extract("", "验证码 X123456Y"), OtpResult::None);
    }

    #[test]
    fn digits_longer_than_eight_are_ignored() {
        assert_eq!(extract("", "验证码 123456789"), OtpResult::None);
    }

    #[test]
    fn mask_keeps_edges() {
        assert_eq!(mask("123456"), "12****56");
        assert_eq!(mask("1234"), "****");
    }
}
