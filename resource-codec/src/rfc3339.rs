/// Strict RFC 3339 timestamp validator (zero external dependencies).
/// Accepts `YYYY-MM-DD[Tt ]HH:MM:SS(.frac)?(Z|z|[+-]HH:MM)` with real calendar bounds.
pub(crate) fn is_rfc3339(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() < 20 {
        return false;
    }
    let d4 = |i: usize| -> Option<u32> {
        let mut v = 0u32;
        for j in i..i + 4 {
            let c = *b.get(j)?;
            if !c.is_ascii_digit() {
                return None;
            }
            v = v * 10 + u32::from(c - b'0');
        }
        Some(v)
    };
    let d2 = |i: usize| -> Option<u32> {
        let (a, c) = (*b.get(i)?, *b.get(i + 1)?);
        if !a.is_ascii_digit() || !c.is_ascii_digit() {
            return None;
        }
        Some(u32::from(a - b'0') * 10 + u32::from(c - b'0'))
    };
    if b[4] != b'-'
        || b[7] != b'-'
        || !matches!(b[10], b'T' | b't' | b' ')
        || b[13] != b':'
        || b[16] != b':'
    {
        return false;
    }
    let (Some(year), Some(month), Some(day)) = (d4(0), d2(5), d2(8)) else {
        return false;
    };
    let (Some(hour), Some(min), Some(sec)) = (d2(11), d2(14), d2(17)) else {
        return false;
    };
    let leap = (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400);
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return false,
    };
    if day < 1 || day > max_day || hour > 23 || min > 59 || sec > 60 {
        return false;
    }
    let mut i = 19;
    if b.get(i) == Some(&b'.') {
        i += 1;
        let frac_start = i;
        while b.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        if i == frac_start {
            return false;
        }
    }
    match b.get(i) {
        Some(b'Z' | b'z') => i + 1 == b.len(),
        Some(b'+' | b'-') => {
            if i + 6 != b.len() || b[i + 3] != b':' {
                return false;
            }
            let (Some(oh), Some(om)) = (d2(i + 1), d2(i + 4)) else {
                return false;
            };
            oh <= 23 && om <= 59
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::is_rfc3339;

    #[test]
    fn rfc3339_vectors() {
        for ok in [
            "2026-12-26T02:28:00Z",
            "2024-02-29t23:59:59.123456+08:00",
            "2000-02-29 00:00:00-05:30",
            "2026-12-31T23:59:60z",
        ] {
            assert!(is_rfc3339(ok), "should accept {ok}");
        }
        for bad in [
            "",
            "2026-12-26",
            "2025-02-29T00:00:00Z",
            "1900-02-29T00:00:00Z",
            "2026-13-01T00:00:00Z",
            "2026-01-01T24:00:00Z",
            "2026-01-01T00:00:00",
            "2026-01-01T00:00:00.Z",
            "2026-01-01T00:00:00+24:00",
            "2026-01-01T00:00:00Zextra",
        ] {
            assert!(!is_rfc3339(bad), "should reject {bad}");
        }
    }
}
