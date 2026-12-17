//! The `format` keyword. Unknown formats are accepted.

use crate::validate::translate_pattern;
use std::net::{Ipv4Addr, Ipv6Addr};

pub fn is_valid(format: &str, s: &str) -> bool {
    match format {
        "date" => is_date(s),
        "time" => is_time(s),
        "date-time" => {
            s.len() > 10
                && s.is_char_boundary(10)
                && is_date(&s[..10])
                && s[10..].starts_with(['T', 't'])
                && is_time(&s[11..])
        }
        "email" => s.rsplit_once('@').is_some_and(|(local, domain)| {
            let quoted = local.len() > 1 && local.starts_with('"') && local.ends_with('"');
            let dots = local.starts_with('.') || local.ends_with('.') || local.contains("..");
            let odd = dots || local.contains([' ', '@']);
            !local.is_empty() && !domain.is_empty() && !domain.contains(' ') && (quoted || !odd)
        }),
        "ipv4" => s.parse::<Ipv4Addr>().is_ok(),
        "ipv6" => s.parse::<Ipv6Addr>().is_ok(),
        "uri" => {
            s.is_ascii()
                && !s.contains(char::is_control)
                && !s.contains([' ', '<', '>', '"', '{', '}', '|', '\\', '^', '`'])
                && url::Url::parse(s).is_ok()
        }
        "uuid" => {
            s.len() == 36
                && s.bytes().enumerate().all(|(i, b)| match i {
                    8 | 13 | 18 | 23 => b == b'-',
                    _ => b.is_ascii_hexdigit(),
                })
        }
        "regex" => fancy_regex::Regex::new(&translate_pattern(s)).is_ok(),
        _ => true,
    }
}

/// Parses exactly two ASCII digits.
fn two(s: &str) -> Option<u32> {
    let digits = s.len() == 2 && s.bytes().all(|b| b.is_ascii_digit());
    digits.then(|| s.parse().ok()).flatten()
}

fn is_date(s: &str) -> bool {
    let parts: Vec<_> = s.split('-').collect();
    let [year, month, day] = parts[..] else {
        return false;
    };
    if year.len() != 4 || !year.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let (Ok(year), Some(month), Some(day)) = (year.parse::<u32>(), two(month), two(day)) else {
        return false;
    };
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days = match month {
        2 => 28 + u32::from(leap),
        4 | 6 | 9 | 11 => 30,
        1..=12 => 31,
        _ => return false,
    };
    (1..=days).contains(&day)
}

/// An RFC 3339 time, which requires an offset.
fn is_time(s: &str) -> bool {
    let check = || {
        if !s.is_ascii() {
            return None;
        }
        let hour = two(s.get(..2)?)?;
        let minute = two(s.get(3..5)?)?;
        let second = two(s.get(6..8)?)?;
        if &s[2..3] != ":" || &s[5..6] != ":" {
            return None;
        }
        let mut rest = &s[8..];
        if let Some(fraction) = rest.strip_prefix('.') {
            let end = fraction.find(|c: char| !c.is_ascii_digit())?;
            if end == 0 {
                return None;
            }
            rest = &fraction[end..];
        }
        let offset = if rest.eq_ignore_ascii_case("z") {
            0
        } else {
            let (h, m) = rest.get(1..)?.split_once(':')?;
            let (h, m) = (two(h)?, two(m)?);
            if h > 23 || m > 59 {
                return None;
            }
            match &rest[..1] {
                "+" => (h * 60 + m) as i32,
                "-" => -((h * 60 + m) as i32),
                _ => return None,
            }
        };
        // Leap seconds only happen at the end of a UTC day.
        let utc = ((hour * 60 + minute) as i32 - offset).rem_euclid(24 * 60);
        let max_second = if utc == 24 * 60 - 1 { 60 } else { 59 };
        Some(hour < 24 && minute < 60 && second <= max_second)
    };
    check().unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::is_valid;

    #[test]
    fn checks_formats() {
        assert!(is_valid("date-time", "2024-02-29T23:59:60Z"));
        assert!(is_valid("date-time", "2024-02-29T12:00:00.5+02:00"));
        assert!(!is_valid("date-time", "2023-02-29T12:00:00Z"));
        assert!(!is_valid("date-time", "2024-02-29 12:00:00Z"));
        assert!(!is_valid("time", "12:00:00"));
        assert!(is_valid("uri", "https://example.com/a?b#c"));
        assert!(!is_valid("uri", "/relative"));
        assert!(!is_valid("email", "nobody"));
        assert!(is_valid("made-up", "anything"));
    }
}
