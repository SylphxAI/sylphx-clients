//! Retry-After: delay-seconds or a GMT HTTP date (IMF-fixdate).
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub(super) fn parse(value: &str) -> Option<Duration> {
    let value = value.trim();
    if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        // A syntactically valid but overflowing delay must not become a fast retry.
        return Some(Duration::from_secs(value.parse().unwrap_or(u64::MAX)));
    }
    let target = UNIX_EPOCH.checked_add(http_date(value)?)?;
    Some(target.duration_since(SystemTime::now()).unwrap_or_default())
}

fn http_date(value: &str) -> Option<Duration> {
    // Sun, 06 Nov 1994 08:49:37 GMT
    if value.len() != 29
        || !value.is_ascii()
        || &value[3..5] != ", "
        || &value[25..] != " GMT"
        || ![7, 11, 16].iter().all(|&i| value.as_bytes()[i] == b' ')
        || ![19, 22].iter().all(|&i| value.as_bytes()[i] == b':')
    {
        return None;
    }
    let number = |s: &str| {
        s.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| s.parse::<u64>().ok())
            .flatten()
    };
    let day = number(&value[5..7])?;
    let month = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ]
    .iter()
    .position(|&m| m == &value[8..11])?;
    let year = number(&value[12..16])?;
    let hour = number(&value[17..19])?;
    let minute = number(&value[20..22])?;
    let second = number(&value[23..25])?;
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let lengths = [
        31,
        28 + u64::from(leap),
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    if year < 1970
        || !(1..=lengths[month]).contains(&day)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }
    let leaps_through = |y: u64| y / 4 - y / 100 + y / 400;
    let days = (year - 1970) * 365 + leaps_through(year - 1) - leaps_through(1969)
        + lengths[..month].iter().sum::<u64>()
        + day
        - 1;
    if ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"][(days % 7) as usize] != &value[..3] {
        return None;
    }
    Some(Duration::from_secs(
        days * 86400 + hour * 3600 + minute * 60 + second,
    ))
}

#[test]
fn retry_after_formats() {
    assert_eq!(parse(" 12 "), Some(Duration::from_secs(12)));
    assert_eq!(parse("Sun, 06 Nov 1994 08:49:37 GMT"), Some(Duration::ZERO));
    assert_eq!(
        http_date("Tue, 29 Feb 2000 00:00:00 GMT"),
        Some(Duration::from_secs(951782400))
    );
    for invalid in [
        "",
        "+1",
        "1.5",
        "-1",
        "Wed, 29 Feb 2100 00:00:00 GMT",
        "Thu, 01 Jan 1970 24:00:00 GMT",
    ] {
        assert_eq!(parse(invalid), None);
    }
}
