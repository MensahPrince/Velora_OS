//! The time, as the bar shows it.

/// The day and the time, `seconds` after 1970 began in Greenwich, where it's
/// `zone` minutes later.
pub fn text(seconds: i64, zone: i32, twelve_hours: bool) -> String {
    const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let minutes = seconds.div_euclid(60) + zone as i64;
    let (days, minutes) = (minutes.div_euclid(1440), minutes.rem_euclid(1440));
    let (hour, minute) = (minutes / 60, minutes % 60);
    let (month, day) = date(days);
    let time = if twelve_hours {
        format!("{}:{minute:02} {}", (hour + 11) % 12 + 1, if hour < 12 { "AM" } else { "PM" })
    } else {
        format!("{hour:02}:{minute:02}")
    };
    format!("{} {day} {}  {time}", DAYS[days.rem_euclid(7) as usize], MONTHS[month])
}

/// The month, from 0, and the day in it.
fn date(days: i64) -> (usize, i64) {
    // In years that begin in March, a leap day comes last; and all repeats
    // after 400 years, which have 146,097 days.
    let day = (days + 719_468).rem_euclid(146_097);
    let year = (day - day / 1460 + day / 36_524 - day / 146_096) / 365;
    let day = day - (365 * year + year / 4 - year / 100);
    // The months from March on have 31, 30, 31, 30 and 31 days, and again.
    let month = (5 * day + 2) / 153;
    (((month + 2) % 12) as usize, day - (153 * month + 2) / 5 + 1)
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
