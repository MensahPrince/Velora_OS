//! The time, as the bar shows it.

const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

/// The day and the time, `seconds` after 1970 began in Greenwich, where it's
/// `zone` minutes later.
pub fn text(seconds: i64, zone: i32, twelve_hours: bool) -> String {
    const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    let minutes = seconds.div_euclid(60) + zone as i64;
    let (days, minutes) = (minutes.div_euclid(1440), minutes.rem_euclid(1440));
    let (_, month, day) = date(days);
    format!("{} {day} {}  {}", DAYS[days.rem_euclid(7) as usize], MONTHS[month], time(minutes, twelve_hours))
}

/// `minutes` after midnight.
fn time(minutes: i64, twelve_hours: bool) -> String {
    let (hour, minute) = (minutes / 60, minutes % 60);
    if twelve_hours {
        format!("{}:{minute:02} {}", (hour + 11) % 12 + 1, if hour < 12 { "AM" } else { "PM" })
    } else {
        format!("{hour:02}:{minute:02}")
    }
}

/// When something was, as one would say it `now`.
pub fn when(seconds: i64, now: i64, zone: i32, twelve_hours: bool) -> String {
    let here = |seconds: i64| {
        let minutes = seconds.div_euclid(60).saturating_add(zone as i64);
        (minutes.div_euclid(1440), minutes.rem_euclid(1440))
    };
    let ((days, minutes), (today, _)) = (here(seconds), here(now));
    let (year, month, day) = date(days);
    match today - days {
        0 => format!("Today, {}", time(minutes, twelve_hours)),
        1 => "Yesterday".into(),
        _ if year == date(today).0 => format!("{day} {}", MONTHS[month]),
        _ => format!("{day} {} {year}", MONTHS[month]),
    }
}

/// The time as programs write it for each other: 2026-12-25T14:05:00.
pub fn stamp(seconds: i64) -> String {
    let (days, second) = (seconds.div_euclid(86_400), seconds.rem_euclid(86_400));
    let (year, month, day) = date(days);
    format!("{year:04}-{:02}-{day:02}T{:02}:{:02}:{:02}", month + 1, second / 3600, second / 60 % 60, second % 60)
}

/// And back.
pub fn seconds(stamp: &str) -> Option<i64> {
    let parts: Vec<i64> = stamp.trim().split(['-', 'T', ':']).map(|part| part.parse().ok()).collect::<Option<_>>()?;
    let [year, month, day, hour, minute, second] = parts[..] else { return None };
    if !(1..=9999).contains(&year) || !(1..=12).contains(&month) || !(1..=31).contains(&day) || !(0..24).contains(&hour) || !(0..60).contains(&minute) || !(0..=60).contains(&second) {
        return None;
    }
    // (Years begin in March again.)
    let (year, month) = if month > 2 { (year, month - 3) } else { (year - 1, month + 9) };
    let days = 365 * year + year.div_euclid(4) - year.div_euclid(100) + year.div_euclid(400) + (153 * month + 2) / 5 + day - 1 - 719_468;
    Some(days * 86_400 + hour * 3600 + minute * 60 + second)
}

/// The year, the month, from 0, and the day in it.
fn date(days: i64) -> (i64, usize, i64) {
    // In years that begin in March, a leap day comes last; and all repeats
    // after 400 years, which have 146,097 days.
    let (round, day) = ((days + 719_468).div_euclid(146_097), (days + 719_468).rem_euclid(146_097));
    let year = (day - day / 1460 + day / 36_524 - day / 146_096) / 365;
    let day = day - (365 * year + year / 4 - year / 100);
    // The months from March on have 31, 30, 31, 30 and 31 days, and again.
    let month = (5 * day + 2) / 153;
    (round * 400 + year + (month >= 10) as i64, ((month + 2) % 12) as usize, day - (153 * month + 2) / 5 + 1)
}

/// A time zone's name.
pub fn zone(minutes: i32) -> String {
    let (sign, far) = (if minutes < 0 { '-' } else { '+' }, minutes.abs());
    if far % 60 == 0 { format!("UTC{sign}{}", far / 60) } else { format!("UTC{sign}{}:{:02}", far / 60, far % 60) }
}

#[test]
fn days_and_times() {
    assert_eq!(text(0, 0, false), "Thu 1 Jan  00:00");
    assert_eq!(text(1_798_207_500, 0, false), "Fri 25 Dec  14:05");
    assert_eq!(text(1_798_207_500, 0, true), "Fri 25 Dec  2:05 PM");
    assert_eq!(text(1_798_207_500, 600, true), "Sat 26 Dec  12:05 AM");
    assert_eq!(text(951_782_399, 0, false), "Mon 28 Feb  23:59");
    assert_eq!(text(951_782_400, 0, false), "Tue 29 Feb  00:00");
    assert_eq!(text(951_868_800, -60, true), "Tue 29 Feb  11:00 PM");
    assert_eq!([0, -210, 345].map(zone), ["UTC+0", "UTC-3:30", "UTC+5:45"]);
}

#[test]
fn files_times() {
    const NOW: i64 = 1_798_207_500;
    let when = |before: i64| when(NOW - before, NOW, 0, false);
    assert_eq!([0, 50_700, 50_701, 86_400 * 2, 86_400 * 400, -86_400].map(when), ["Today, 14:05", "Today, 00:00", "Yesterday", "23 Dec", "20 Nov 2025", "26 Dec"]);
    assert_eq!(stamp(NOW), "2026-12-25T14:05:00");
    assert_eq!([0, 951_782_400, 951_868_799, 1_709_164_800].map(stamp), ["1970-01-01T00:00:00", "2000-02-29T00:00:00", "2000-02-29T23:59:59", "2024-02-29T00:00:00"]);
    for some in (-60_000_000_000i64..250_000_000_000).step_by(86_399 * 97) {
        assert_eq!(seconds(&stamp(some)), Some(some), "{}", stamp(some));
    }
    assert_eq!(["", "2026", "2026-13-01T00:00:00", "a-b-cTd:e:f", "2026-01-01T00:00:00:00"].map(seconds), [None; 5]);
}
