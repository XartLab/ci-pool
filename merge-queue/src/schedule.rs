//! Clock time for freezes and merge schedules: time zones, the instants a person writes, and the
//! window a merge schedule is open in (days of the week, hours of the day, a span of time).
//!
//! Everything here is a pure function of a time passed in (seconds since the epoch) and a zone held
//! as data: nothing reads the clock, the environment or the time zone files of the machine. The
//! rules of every zone come from the IANA database that `jiff` carries inside the binary (the host
//! is Windows, which has no tzdata of its own), so any IANA name is accepted and a zone's history
//! is what the database says, not a table kept here. A rule that changes in the world reaches the
//! pool with the next `jiff-tzdb` (`cargo update -p jiff-tzdb`) and a new build.
use jiff::{
    Timestamp,
    civil::{Date, DateTime},
    tz::{Offset, TimeZone, TimeZoneDatabase},
};

/// A time zone, held as data: a zone of the IANA database with its whole history of rules, or a
/// fixed offset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Zone(TimeZone);

impl Zone {
    pub const UTC: Zone = Zone(TimeZone::UTC);

    /// `UTC`, any IANA name in any case (`Europe/Paris`, `Africa/Cairo`, `America/Argentina/Salta`),
    /// or a fixed offset (`+05:30`, `-0800`, `+2`, `UTC+8`, `GMT-03:30`).
    pub fn parse(name: &str) -> Result<Zone, String> {
        let n = name.trim();
        if n.is_empty() || n.eq_ignore_ascii_case("z") {
            return Ok(Zone::UTC);
        }
        if let Ok(tz) = TimeZoneDatabase::bundled().get(n) {
            if !tz.is_unknown() {
                return Ok(Zone(tz));
            }
        }
        let off = ["UTC", "GMT", "utc", "gmt"].iter().find_map(|p| n.strip_prefix(p)).unwrap_or(n);
        if let Some(min) = fixed_offset(off) {
            return Zone::fixed(min);
        }
        Err(format!("unknown time zone `{n}`: write a zone of the IANA database such as `Europe/Paris` (`ci-pool queue zones` prints them all), or a fixed offset such as `+05:30`"))
    }

    /// A zone that is the same offset at every instant, in minutes east of UTC.
    pub fn fixed(minutes: i32) -> Result<Zone, String> {
        Offset::from_seconds(minutes * 60).map(|o| Zone(TimeZone::fixed(o))).map_err(|e| format!("`{minutes}` minutes is not an offset: {e}"))
    }

    /// Seconds to add to UTC to get the wall clock at that instant.
    pub fn offset_secs(&self, utc: i64) -> i64 {
        i64::from(self.0.to_offset(timestamp(utc)).seconds())
    }
}

/// The instant `t` seconds after the epoch; one beyond the years that can be written (-9999 to
/// 9999) is the first or the last of those.
fn timestamp(t: i64) -> Timestamp {
    let (first, last) = (Timestamp::MIN.as_second(), Timestamp::MAX.as_second());
    Timestamp::from_second(t.clamp(first, last)).unwrap_or(Timestamp::UNIX_EPOCH)
}

/// `2026-12-24T18:00:00Z`.
pub fn rfc3339(t: u64) -> String {
    timestamp(i64::try_from(t).unwrap_or(i64::MAX)).to_string()
}

/// Every zone name the database carries (aliases included, such as `Asia/Calcutta`), sorted, for
/// `ci-pool queue zones`.
pub fn zone_names() -> Vec<String> {
    let mut names: Vec<String> = TimeZoneDatabase::bundled().available().map(|n| n.as_str().to_string()).collect();
    names.sort();
    names.dedup();
    names
}

fn fixed_offset(s: &str) -> Option<i32> {
    let (sign, rest) = match s.chars().next()? {
        '+' => (1, &s[1..]),
        '-' => (-1, &s[1..]),
        _ => return None,
    };
    // Only ASCII digits and a colon can follow, so every cut below is on a character boundary.
    if rest.is_empty() || rest.len() > 5 || !rest.bytes().all(|b| b.is_ascii_digit() || b == b':') {
        return None;
    }
    let (h, m) = match rest.split_once(':') {
        Some((h, m)) => (h, m),
        None if rest.len() == 4 => rest.split_at(2),
        None => (rest, "0"),
    };
    let (h, m): (i32, i32) = (h.parse().ok()?, m.parse().ok()?);
    (h <= 14 && m < 60).then_some(sign * (h * 60 + m))
}

/// The wall clock at an instant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Local {
    pub year: i64,
    pub month: i64,
    pub day: i64,
    pub hour: i64,
    pub minute: i64,
    pub second: i64,
    /// 0 = Monday ... 6 = Sunday.
    pub weekday: u8,
}

pub fn local(zone: &Zone, utc: u64) -> Local {
    let t = zone.0.to_datetime(timestamp(i64::try_from(utc).unwrap_or(i64::MAX)));
    Local {
        year: t.year().into(),
        month: t.month().into(),
        day: t.day().into(),
        hour: t.hour().into(),
        minute: t.minute().into(),
        second: t.second().into(),
        weekday: t.weekday().to_monday_zero_offset() as u8,
    }
}

/// The instant at which a zone's wall clock shows this date and time. The clock does not always
/// show a time once: where it goes back an hour, a time shows twice and the first is meant (the
/// one before the change); where it jumps forward, a time never shows and it is read with the
/// offset from before the jump, so it lands as many minutes after the jump as it was written past
/// it (02:30 on a day the clock goes from 02:00 to 03:00 is 03:30). This is the `compatible`
/// reading of the database library, the one of JavaScript's Temporal and of most calendars.
pub fn to_utc(zone: &Zone, y: i64, mo: i64, d: i64, h: i64, mi: i64, s: i64) -> Result<u64, String> {
    let bad = || format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02} is not a date and time");
    let part = |v: i64| i8::try_from(v).map_err(|_| bad());
    let wall = DateTime::new(i16::try_from(y).map_err(|_| bad())?, part(mo)?, part(d)?, part(h)?, part(mi)?, part(s)?, 0).map_err(|_| bad())?;
    let at = zone.0.to_ambiguous_timestamp(wall).compatible().map_err(|_| bad())?;
    u64::try_from(at.as_second()).map_err(|_| "that time is before 1970".to_string())
}

const DAYS: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];

fn day_of(s: &str) -> Result<u8, String> {
    const FULL: [&str; 7] = ["monday", "tuesday", "wednesday", "thursday", "friday", "saturday", "sunday"];
    let l = s.trim().to_ascii_lowercase();
    DAYS.iter().position(|d| l == *d).or_else(|| FULL.iter().position(|d| l == *d)).map(|i| i as u8).ok_or_else(|| format!("`{}` is not a day: write Mon, Tue, Wed, Thu, Fri, Sat or Sun, or a range such as Mon-Fri", s.trim()))
}

/// The days of the week as a set (bit 0 is Monday, bit 6 Sunday) from entries such as `Mon`,
/// `Mon-Fri` and `Fri-Mon` (a range that ends before it starts goes over the weekend).
pub fn parse_days(entries: &[&str]) -> Result<u8, String> {
    if entries.is_empty() {
        return Err("`days` is empty: name the days (`Mon-Fri`), or leave `days` out for every day".into());
    }
    let mut set = 0u8;
    for e in entries {
        let (a, b) = match e.split_once('-') {
            Some((a, b)) => (day_of(a)?, day_of(b)?),
            None => (day_of(e)?, day_of(e)?),
        };
        let mut d = a;
        loop {
            set |= 1 << d;
            if d == b {
                break;
            }
            d = (d + 1) % 7;
        }
    }
    Ok(set)
}

/// `HH:MM` as minutes into the day; `24:00` only where `end` says it may be written.
fn minute_of(s: &str, end: bool) -> Result<u16, String> {
    let s = s.trim();
    let bad = || format!("`{s}` is not a time: write HH:MM");
    let (h, m) = s.split_once(':').ok_or_else(bad)?;
    let digits = |v: &str| !v.is_empty() && v.len() <= 2 && v.bytes().all(|b| b.is_ascii_digit());
    if !digits(h) || !digits(m) {
        return Err(bad());
    }
    let (h, m): (u16, u16) = (h.parse().map_err(|_| bad())?, m.parse().map_err(|_| bad())?);
    if m > 59 || h > 24 || (h == 24 && (m != 0 || !end)) {
        return Err(format!("`{s}` is not a time of day{}", if h == 24 { " (24:00 is allowed only as the end of the hours)" } else { "" }));
    }
    Ok(h * 60 + m)
}

/// `09:00-17:00`: minutes into the day, start included, end not. The end may come before the start
/// (`22:00-02:00`): the hours then run over midnight. An end of `00:00` or `24:00` is the end of
/// the day.
pub fn parse_hours(text: &str) -> Result<(u16, u16), String> {
    let t = text.trim();
    let (a, b) = t.split_once('-').ok_or_else(|| format!("`{t}` is not a range of hours: write HH:MM-HH:MM"))?;
    let (start, mut end) = (minute_of(a, false)?, minute_of(b, true)?);
    if end == 0 {
        end = 1440;
    }
    if start == end {
        return Err(format!("`{t}` starts and ends at the same time, an empty window: leave `hours` out for the whole day"));
    }
    Ok((start, end))
}

/// When a merge window is open: some days of the week, some hours of the day, and a span of time
/// (`starts` included, `ends` not), all read in one zone; every part that is given must hold.
/// The hours that run over midnight belong to the day they start on. Every end is excluded:
/// `09:00-17:00` holds at 16:59:59 and not at 17:00:00. A window starts at the first moment the
/// clock shows its start and ends at the first moment it shows its end, so a start or an end that
/// the clock skips (the jump of a change to summer time) is read as `to_utc` reads it, and one it
/// shows twice is the first showing.
///
/// Pure: what is open at an instant, and the next instant it opens, are arithmetic on the days
/// around that instant, not a search minute by minute.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Window {
    days: u8,
    hours: Option<(u16, u16)>,
    zone: Zone,
    starts: Option<i64>,
    ends: Option<i64>,
}

impl Window {
    pub fn new(days: Option<u8>, hours: Option<(u16, u16)>, zone: Zone, starts: Option<u64>, ends: Option<u64>) -> Window {
        let at = |t: Option<u64>| t.map(|t| i64::try_from(t).unwrap_or(i64::MAX));
        Window { days: days.unwrap_or(0b111_1111), hours, zone, starts: at(starts), ends: at(ends) }
    }

    /// The instant of local day `d` at `minute` of the day (1440 is the next midnight).
    fn at(&self, d: Date, minute: u16) -> Option<i64> {
        let wall = if minute >= 1440 { d.tomorrow().ok()?.at(0, 0, 0, 0) } else { d.at((minute / 60) as i8, (minute % 60) as i8, 0, 0) };
        Some(self.zone.0.to_ambiguous_timestamp(wall).compatible().ok()?.as_second())
    }

    /// The part of the window that starts on local day `d`, as the instants it runs from and to.
    fn span_on(&self, d: Date) -> Option<(i64, i64)> {
        if self.days >> d.weekday().to_monday_zero_offset() & 1 == 0 {
            return None;
        }
        let (s, e) = match self.hours {
            None => (0, 1440),
            Some((s, e)) if s < e => (s, e),
            Some((s, e)) => (s, 1440 + e),
        };
        let lo = self.at(d, s)?;
        let hi = if e > 1440 { self.at(d.tomorrow().ok()?, e - 1440)? } else { self.at(d, e)? };
        (lo < hi).then_some((lo, hi))
    }

    /// Whether the window is open at this instant.
    pub fn holds(&self, utc: u64) -> bool {
        let t = i64::try_from(utc).unwrap_or(i64::MAX);
        if self.starts.is_some_and(|s| t < s) || self.ends.is_some_and(|e| t >= e) {
            return false;
        }
        let today = self.zone.0.to_datetime(timestamp(t)).date();
        // The day before may have started the hours that are still running; the day after, a start
        // that the zone's change of offset has moved back.
        [today.yesterday().ok(), Some(today), today.tomorrow().ok()].into_iter().flatten().filter_map(|d| self.span_on(d)).any(|(lo, hi)| lo <= t && t < hi)
    }

    /// The first instant at or after `from` at which the window is open: `from` itself when it is.
    /// None when it does not open again (its span is over, or no day of it is a day of the window).
    pub fn next_open(&self, from: u64) -> Option<u64> {
        let mut t = i64::try_from(from).ok()?;
        if let Some(s) = self.starts {
            t = t.max(s);
        }
        if self.ends.is_some_and(|e| t >= e) {
            return None;
        }
        let mut d = self.zone.0.to_datetime(timestamp(t)).date().yesterday().ok()?;
        // Any week has a day of the window, so a window with days opens within ten days.
        for _ in 0..10 {
            if let Some((lo, hi)) = self.span_on(d)
                && hi > t
            {
                let open = lo.max(t);
                return if self.ends.is_some_and(|e| open >= e) { None } else { u64::try_from(open).ok() };
            }
            d = d.tomorrow().ok()?;
        }
        None
    }

    /// Whether the window opens at all: a span whose days and hours never meet is a mistake.
    pub fn can_open(&self) -> bool {
        self.next_open(self.starts.and_then(|s| u64::try_from(s).ok()).unwrap_or(0)).is_some()
    }
}

/// An instant written as `2026-12-24T18:00:00` (seconds and time may be left out: a date alone is
/// midnight at its start) in `zone`, unless the text carries its own offset (`Z`, `+02:00`).
pub fn parse_instant(text: &str, zone: &Zone) -> Result<u64, String> {
    let s = text.trim();
    let bad = || format!("`{s}` is not a timestamp: write 2026-12-24T18:00 (a date alone is midnight at its start; an offset may follow: Z, +02:00)");
    let (date, time_raw) = s.split_once('T').unwrap_or((s, ""));
    let (time, offset) = if let Some(t) = time_raw.strip_suffix('Z') {
        (t, Some(Zone::UTC))
    } else if let Some(i) = time_raw.find(['+', '-']) {
        let offset = fixed_offset(&time_raw[i..]).and_then(|m| Zone::fixed(m).ok());
        (&time_raw[..i], Some(offset.ok_or_else(|| format!("`{s}` ends with an offset that does not read: write +02:00"))?))
    } else {
        (time_raw, None)
    };
    let number = |v: &str| (!v.is_empty() && v.len() <= 4 && v.bytes().all(|b| b.is_ascii_digit())).then(|| v.parse::<i64>().ok()).flatten();
    let d: Vec<&str> = date.split('-').collect();
    let t: Vec<&str> = if time.is_empty() { Vec::new() } else { time.split(':').collect() };
    if d.len() != 3 || t.len() > 3 {
        return Err(bad());
    }
    let p: Vec<i64> = d.iter().chain(t.iter()).map(|v| number(v)).collect::<Option<_>>().ok_or_else(bad)?;
    let tail = |i: usize| p.get(3 + i).copied().unwrap_or(0);
    to_utc(offset.as_ref().unwrap_or(zone), p[0], p[1], p[2], tail(0), tail(1), tail(2))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(zone: &str, y: i64, mo: i64, d: i64, h: i64, mi: i64) -> u64 {
        to_utc(&Zone::parse(zone).unwrap(), y, mo, d, h, mi, 0).unwrap()
    }

    #[test]
    fn dates_round_trip_and_weekdays_are_right() {
        assert_eq!(at("UTC", 1970, 1, 1, 0, 0), 0);
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(1_797_235_200), "2026-12-14T08:00:00Z");
        assert_eq!(rfc3339(at("UTC", 2024, 2, 29, 23, 59)), "2024-02-29T23:59:00Z");
        // 2026-12-15 is a Tuesday, 2026-12-20 a Sunday.
        assert_eq!(local(&Zone::UTC, at("UTC", 2026, 12, 15, 12, 0)).weekday, 1);
        assert_eq!(local(&Zone::UTC, at("UTC", 2026, 12, 20, 12, 0)).weekday, 6);
        // Instants beyond the years that can be written do not fail.
        assert_eq!(rfc3339(u64::MAX), "9999-12-30T22:00:00Z");
    }

    #[test]
    fn zones_follow_their_daylight_saving_rule_at_the_switch() {
        let paris = Zone::parse("Europe/Paris").unwrap();
        // Spring 2026: the clocks went forward at 01:00 UTC on 29 March.
        assert_eq!(paris.offset_secs(at("UTC", 2026, 3, 29, 0, 59) as i64), 3600);
        assert_eq!(paris.offset_secs(at("UTC", 2026, 3, 29, 1, 0) as i64), 7200);
        assert_eq!(paris.offset_secs(at("UTC", 2026, 10, 25, 0, 59) as i64), 7200);
        assert_eq!(paris.offset_secs(at("UTC", 2026, 10, 25, 1, 0) as i64), 3600);
        let ny = Zone::parse("America/New_York").unwrap();
        // 2026-03-08 07:00 UTC is 02:00 local standard time: the clocks jump to 03:00.
        assert_eq!(ny.offset_secs(at("UTC", 2026, 3, 8, 6, 59) as i64), -5 * 3600);
        assert_eq!(ny.offset_secs(at("UTC", 2026, 3, 8, 7, 0) as i64), -4 * 3600);
        assert_eq!(ny.offset_secs(at("UTC", 2026, 11, 1, 5, 59) as i64), -4 * 3600);
        assert_eq!(ny.offset_secs(at("UTC", 2026, 11, 1, 6, 0) as i64), -5 * 3600);
        // Southern summer wraps the new year.
        let sydney = Zone::parse("Australia/Sydney").unwrap();
        assert_eq!(sydney.offset_secs(at("UTC", 2026, 1, 15, 0, 0) as i64), 11 * 3600);
        assert_eq!(sydney.offset_secs(at("UTC", 2026, 7, 15, 0, 0) as i64), 10 * 3600);
        assert_eq!(sydney.offset_secs(at("UTC", 2026, 10, 3, 15, 59) as i64), 10 * 3600);
        assert_eq!(sydney.offset_secs(at("UTC", 2026, 10, 3, 16, 0) as i64), 11 * 3600);
        let auckland = Zone::parse("Pacific/Auckland").unwrap();
        assert_eq!(auckland.offset_secs(at("UTC", 2026, 12, 15, 0, 0) as i64), 13 * 3600);
        assert_eq!(auckland.offset_secs(at("UTC", 2026, 6, 15, 0, 0) as i64), 12 * 3600);
        // No daylight saving: China, India.
        assert_eq!(Zone::parse("Asia/Shanghai").unwrap().offset_secs(at("UTC", 2026, 7, 1, 0, 0) as i64), 8 * 3600);
        assert_eq!(Zone::parse("Asia/Kolkata").unwrap().offset_secs(0), 19_800);
    }

    #[test]
    fn a_wall_clock_time_that_happens_twice_or_never_is_resolved() {
        let paris = Zone::parse("Europe/Paris").unwrap();
        // 02:30 on 25 October 2026 happens twice in Paris (the clock goes from 03:00 back to 02:00): the first is meant.
        assert_eq!(to_utc(&paris, 2026, 10, 25, 2, 30, 0).unwrap(), at("UTC", 2026, 10, 25, 0, 30));
        // 02:30 on 29 March 2026 never happens: it is read as the moment the clock jumps over.
        assert_eq!(to_utc(&paris, 2026, 3, 29, 2, 30, 0).unwrap(), at("UTC", 2026, 3, 29, 1, 30));
        assert_eq!(to_utc(&paris, 2026, 7, 1, 12, 0, 0).unwrap(), at("UTC", 2026, 7, 1, 10, 0));
        assert!(to_utc(&paris, 2026, 2, 30, 0, 0, 0).is_err());
        assert_eq!(local(&paris, at("UTC", 2026, 7, 1, 10, 0)).hour, 12);
    }

    #[test]
    fn fixed_offsets_and_unknown_names() {
        for (name, min) in [("+05:30", 330), ("-0800", -480), ("+2", 120), ("UTC+8", 480), ("GMT-03:30", -210)] {
            let zone = Zone::parse(name).unwrap();
            assert_eq!((zone.offset_secs(0), zone.offset_secs(at("UTC", 2026, 7, 1, 0, 0) as i64)), (min * 60, min * 60), "{name}");
        }
        assert_eq!(Zone::parse("europe/paris").unwrap(), Zone::parse("Europe/Paris").unwrap());
        assert_eq!(Zone::parse("").unwrap(), Zone::UTC);
        let e = Zone::parse("Mars/Olympus").unwrap_err();
        assert!(e.contains("unknown time zone") && e.contains("fixed offset"), "{e}");
        assert!(Zone::parse("+25:00").is_err());
        assert!(zone_names().iter().any(|n| n == "Europe/Paris"));
    }

    #[test]
    fn every_name_of_the_database_is_a_zone() {
        let names = zone_names();
        assert!(names.len() > 500, "{} names", names.len());
        for n in &names {
            assert!(Zone::parse(n).is_ok(), "{n}");
        }
        // Zones the queue's first table did not have, and one with a half-hour daylight saving.
        for n in ["Africa/Cairo", "America/Santiago", "Asia/Jerusalem", "Australia/Lord_Howe", "America/Argentina/Salta", "Pacific/Chatham", "Europe/Dublin"] {
            assert!(names.iter().any(|z| z == n) && Zone::parse(&n.to_ascii_lowercase()).is_ok(), "{n}");
        }
    }

    #[test]
    fn a_zone_the_first_table_did_not_have_follows_its_rules() {
        // Egypt brought daylight saving back in 2023: the clocks go from 00:00 to 01:00 on the last
        // Friday of April and from 24:00 back to 23:00 on the last Thursday of October.
        let cairo = Zone::parse("Africa/Cairo").unwrap();
        assert_eq!(cairo.offset_secs(at("UTC", 2026, 4, 23, 21, 59) as i64), 2 * 3600);
        assert_eq!(cairo.offset_secs(at("UTC", 2026, 4, 23, 22, 0) as i64), 3 * 3600);
        assert_eq!(cairo.offset_secs(at("UTC", 2026, 10, 29, 20, 59) as i64), 3 * 3600);
        assert_eq!(cairo.offset_secs(at("UTC", 2026, 10, 29, 21, 0) as i64), 2 * 3600);
        assert_eq!(local(&cairo, at("UTC", 2026, 7, 1, 10, 0)).hour, 13);
        // A schedule in that zone follows the same rules: 09:00 in Cairo is 07:00 UTC in summer, 07:00 in winter is 09:00 UTC.
        let s = window(Some(&["Mon-Fri"]), Some("09:00-17:00"), "Africa/Cairo");
        assert!(s.holds(at("UTC", 2026, 7, 1, 6, 0)) && !s.holds(at("UTC", 2026, 7, 1, 5, 59)));
        assert!(s.holds(at("UTC", 2026, 12, 15, 7, 0)) && !s.holds(at("UTC", 2026, 12, 15, 6, 59)));
        // Half-hour daylight saving (Lord Howe) and a zone that moved its rules lately (Santiago).
        let howe = Zone::parse("Australia/Lord_Howe").unwrap();
        assert_eq!((howe.offset_secs(at("UTC", 2026, 1, 15, 0, 0) as i64), howe.offset_secs(at("UTC", 2026, 7, 15, 0, 0) as i64)), (11 * 3600, 10 * 3600 + 1800));
        let santiago = Zone::parse("America/Santiago").unwrap();
        assert_eq!((santiago.offset_secs(at("UTC", 2026, 1, 15, 0, 0) as i64), santiago.offset_secs(at("UTC", 2026, 7, 15, 0, 0) as i64)), (-3 * 3600, -4 * 3600));
    }

    fn window(days: Option<&[&str]>, hours: Option<&str>, zone: &str) -> Window {
        Window::new(days.map(|d| parse_days(d).unwrap()), hours.map(|h| parse_hours(h).unwrap()), Zone::parse(zone).unwrap(), None, None)
    }

    #[test]
    fn a_time_the_clock_skips_or_repeats_on_a_change_day_is_read_the_same_way_everywhere() {
        // Cairo, 2026-04-24: the clock goes from 23:59:59 straight to 01:00. 00:30 does not exist.
        // It is read with the offset from before the change (+02:00), so it is 22:30 UTC, which is
        // 01:30 on the new clock: as far after the jump as it was written after the missing hour began.
        let cairo = Zone::parse("Africa/Cairo").unwrap();
        let skipped = at("UTC", 2026, 4, 23, 22, 30);
        assert_eq!(to_utc(&cairo, 2026, 4, 24, 0, 30, 0).unwrap(), skipped);
        assert_eq!(local(&cairo, skipped).hour, 1);
        // So a freeze or a span that starts there starts at that instant, no earlier and no later.
        assert_eq!(parse_instant("2026-04-24T00:30", &cairo).unwrap(), skipped);
        let span = Window::new(None, None, cairo.clone(), Some(skipped), Some(at("Africa/Cairo", 2026, 4, 24, 3, 0)));
        assert!(!span.holds(skipped - 1) && span.holds(skipped) && span.holds(at("Africa/Cairo", 2026, 4, 24, 2, 59)) && !span.holds(at("Africa/Cairo", 2026, 4, 24, 3, 0)));
        // Hours written for that day are read the same way: the first hour of the day is the hour
        // that shows 01:00 to 01:59, and it holds for exactly one hour.
        let night = window(None, Some("00:00-00:59"), "Africa/Cairo");
        let (open, shut) = (at("UTC", 2026, 4, 23, 22, 0), at("UTC", 2026, 4, 23, 22, 59));
        assert!(!night.holds(open - 1) && night.holds(open) && night.holds(shut - 1) && !night.holds(shut));
        assert_eq!(night.next_open(at("UTC", 2026, 4, 23, 12, 0)), Some(open));
        // Cairo, 2026-10-29: the clock goes from 24:00 back to 23:00, so 23:30 shows twice. The first
        // showing (the one before the change, +03:00) is meant.
        let (first, second) = (at("UTC", 2026, 10, 29, 20, 30), at("UTC", 2026, 10, 29, 21, 30));
        assert_eq!(to_utc(&cairo, 2026, 10, 29, 23, 30, 0).unwrap(), first);
        assert_eq!((local(&cairo, first).hour, local(&cairo, second).hour, local(&cairo, second).minute), (23, 23, 30));
        // A window ends at the first showing of its end: hours to 23:30 end at `first`, not at `second`.
        let late = window(None, Some("22:00-23:30"), "Africa/Cairo");
        assert!(late.holds(first - 1) && !late.holds(first) && !late.holds(second));
        // Hours that end at midnight hold through both showings of the repeated hour.
        let till_midnight = window(None, Some("22:00-24:00"), "Africa/Cairo");
        assert!(till_midnight.holds(first) && till_midnight.holds(second) && !till_midnight.holds(at("UTC", 2026, 10, 29, 22, 0)));
        // Paris, in the same words: 02:30 is skipped on 29 March and shown twice on 25 October.
        let paris = Zone::parse("Europe/Paris").unwrap();
        assert_eq!(to_utc(&paris, 2026, 3, 29, 2, 30, 0).unwrap(), at("UTC", 2026, 3, 29, 1, 30));
        assert_eq!(to_utc(&paris, 2026, 10, 25, 2, 30, 0).unwrap(), at("UTC", 2026, 10, 25, 0, 30));
    }

    #[test]
    fn hours_and_spans_end_at_the_minute_they_name_and_do_not_include_it() {
        // One rule for every end: the moment it names is the first moment outside.
        let paris = "Europe/Paris";
        let w = window(None, Some("09:00-17:00"), paris);
        assert!(!w.holds(at(paris, 2026, 12, 15, 8, 59) + 59) && w.holds(at(paris, 2026, 12, 15, 9, 0)));
        assert!(w.holds(at(paris, 2026, 12, 15, 17, 0) - 1) && !w.holds(at(paris, 2026, 12, 15, 17, 0)));
        let span = Window::new(None, None, Zone::parse(paris).unwrap(), Some(parse_instant("2026-12-24T18:00", &Zone::parse(paris).unwrap()).unwrap()), Some(parse_instant("2026-12-26T00:00", &Zone::parse(paris).unwrap()).unwrap()));
        assert!(span.holds(at(paris, 2026, 12, 24, 18, 0)) && !span.holds(at(paris, 2026, 12, 24, 17, 59) + 59));
        assert!(span.holds(at(paris, 2026, 12, 26, 0, 0) - 1) && !span.holds(at(paris, 2026, 12, 26, 0, 0)));
        // A freeze's `ends` is read the same way (see `Freeze::active`): the minute it names is free.
        assert_eq!(parse_hours("00:00-24:00").unwrap(), (0, 1440));
        assert_eq!(parse_hours("09:00-00:00").unwrap(), (540, 1440), "an end of 00:00 is the end of the day");
    }

    #[test]
    fn days_hours_and_the_zone_decide_when_a_window_is_open() {
        let w = window(Some(&["Mon-Fri"]), Some("09:00-17:00"), "Europe/Paris");
        // Tuesday 2026-12-15, winter (UTC+1): 08:00 UTC is 09:00 in Paris.
        assert!(w.holds(at("UTC", 2026, 12, 15, 8, 0)) && !w.holds(at("UTC", 2026, 12, 15, 7, 59)));
        assert!(w.holds(at("UTC", 2026, 12, 15, 15, 59)) && !w.holds(at("UTC", 2026, 12, 15, 16, 0)));
        // Saturday never does; in summer the zone is UTC+2.
        assert!(!w.holds(at("Europe/Paris", 2026, 12, 19, 10, 0)));
        assert!(w.holds(at("UTC", 2026, 7, 1, 7, 0)) && !w.holds(at("UTC", 2026, 7, 1, 6, 59)));
        // Days alone are whole days in the zone; hours alone are every day.
        let weekend = window(Some(&["SAT", "sun"]), None, "UTC");
        assert!(weekend.holds(at("UTC", 2026, 12, 19, 0, 0)) && !weekend.holds(at("UTC", 2026, 12, 18, 23, 59)) && !weekend.holds(at("UTC", 2026, 12, 21, 0, 0)));
        assert!(window(None, Some("09:00-19:00"), "UTC").holds(at("UTC", 2026, 12, 19, 18, 59)));
        // A range may wrap the weekend, a single day is allowed, a list joins entries.
        assert!(window(Some(&["Fri-Mon"]), None, "UTC").holds(at("UTC", 2026, 12, 20, 12, 0)));
        assert!(window(Some(&["Wed"]), None, "UTC").holds(at("UTC", 2026, 12, 16, 12, 0)));
        let some = window(Some(&["Mon-Tue", "Sat"]), None, "UTC");
        assert!(some.holds(at("UTC", 2026, 12, 15, 1, 0)) && !some.holds(at("UTC", 2026, 12, 16, 1, 0)) && some.holds(at("UTC", 2026, 12, 19, 1, 0)));
        // The day is the day in the zone: Sunday 23:30 in New York is Monday in UTC.
        let ny_sunday = window(Some(&["Sun"]), None, "America/New_York");
        assert!(ny_sunday.holds(at("America/New_York", 2026, 12, 20, 23, 30)) && !ny_sunday.holds(at("America/New_York", 2026, 12, 21, 0, 0)));
    }

    #[test]
    fn hours_over_midnight_belong_to_the_day_they_start_on() {
        let w = window(Some(&["Fri"]), Some("22:00-02:00"), "UTC");
        // Friday 2026-12-18 22:00 to Saturday 02:00.
        assert!(!w.holds(at("UTC", 2026, 12, 18, 21, 59)) && w.holds(at("UTC", 2026, 12, 18, 22, 0)) && w.holds(at("UTC", 2026, 12, 18, 23, 59)));
        assert!(w.holds(at("UTC", 2026, 12, 19, 0, 0)) && w.holds(at("UTC", 2026, 12, 19, 1, 59)) && !w.holds(at("UTC", 2026, 12, 19, 2, 0)));
        // Not the Thursday night, not the Saturday night; the Friday morning before 02:00 is Thursday's night's.
        assert!(!w.holds(at("UTC", 2026, 12, 17, 23, 0)) && !w.holds(at("UTC", 2026, 12, 19, 23, 0)) && !w.holds(at("UTC", 2026, 12, 18, 1, 0)));
        // Every day: the morning hours and the evening hours join over each midnight.
        let every = window(None, Some("22:00-02:00"), "UTC");
        assert!(every.holds(at("UTC", 2026, 12, 15, 1, 0)) && !every.holds(at("UTC", 2026, 12, 15, 12, 0)) && every.holds(at("UTC", 2026, 12, 15, 23, 0)));
        // Over a change of offset the night is a real hour longer or shorter, and still joins.
        let paris = window(None, Some("22:00-02:00"), "Europe/Paris");
        assert!(paris.holds(at("UTC", 2026, 3, 29, 0, 30)) && paris.holds(at("UTC", 2026, 3, 29, 23, 59)) && !paris.holds(at("UTC", 2026, 3, 29, 0, 0) + 3600 * 12));
    }

    #[test]
    fn the_next_opening_is_found_by_arithmetic_and_is_none_when_it_will_not_come() {
        let paris = Zone::parse("Europe/Paris").unwrap();
        let w = window(Some(&["Mon-Fri"]), Some("09:00-17:00"), "Europe/Paris");
        let sat_noon = at("Europe/Paris", 2026, 12, 19, 12, 0);
        assert_eq!(w.next_open(sat_noon), Some(at("Europe/Paris", 2026, 12, 21, 9, 0)));
        // Open now: now. Closed in the evening of a weekday: the next morning.
        let tue_noon = at("Europe/Paris", 2026, 12, 15, 12, 0);
        assert_eq!(w.next_open(tue_noon), Some(tue_noon));
        assert_eq!(w.next_open(at("Europe/Paris", 2026, 12, 15, 17, 0)), Some(at("Europe/Paris", 2026, 12, 16, 9, 0)));
        assert_eq!(w.next_open(at("Europe/Paris", 2026, 12, 18, 17, 0)), Some(at("Europe/Paris", 2026, 12, 21, 9, 0)));
        // Across the change to summer time the opening is still 09:00 on the wall clock.
        assert_eq!(w.next_open(at("Europe/Paris", 2026, 3, 27, 18, 0)), Some(at("Europe/Paris", 2026, 3, 30, 9, 0)));
        // Days alone: the start of the next allowed day. A window over midnight: its evening.
        assert_eq!(window(Some(&["Mon"]), None, "UTC").next_open(at("UTC", 2026, 12, 15, 12, 0)), Some(at("UTC", 2026, 12, 21, 0, 0)));
        assert_eq!(window(None, Some("22:00-02:00"), "UTC").next_open(at("UTC", 2026, 12, 15, 12, 0)), Some(at("UTC", 2026, 12, 15, 22, 0)));
        // A span: closed until it starts, and never again once it is over.
        let (from, to) = (parse_instant("2026-12-24T18:00", &paris).unwrap(), parse_instant("2026-12-26T00:00", &paris).unwrap());
        let span = Window::new(None, None, paris.clone(), Some(from), Some(to));
        assert_eq!(span.next_open(from - 86_400 * 30), Some(from));
        assert_eq!(span.next_open(from + 5), Some(from + 5));
        assert_eq!(span.next_open(to), None);
        // A span with days: the first allowed moment inside it, and none when it has none.
        let sat = Window::new(Some(parse_days(&["Sat"]).unwrap()), None, paris.clone(), Some(from), Some(to));
        assert_eq!(sat.next_open(from), Some(at("Europe/Paris", 2026, 12, 25, 0, 0)).filter(|_| false).or(None), "2026-12-24 is a Thursday and the span ends on Friday: no Saturday in it");
        assert!(!sat.can_open());
        assert!(span.can_open() && w.can_open());
        assert!(Window::new(Some(parse_days(&["Fri"]).unwrap()), None, paris, Some(from), Some(to)).can_open());
    }

    #[test]
    fn days_and_hours_that_do_not_read_say_how_to_write_them() {
        for (bad, says) in [("Someday", "not a day"), ("Mon-Funday", "not a day"), ("", "not a day")] {
            assert!(parse_days(&[bad]).unwrap_err().contains(says), "{bad}");
        }
        assert!(parse_days(&[]).unwrap_err().contains("`days` is empty"));
        assert_eq!(parse_days(&["Mon-Fri"]).unwrap(), 0b001_1111);
        assert_eq!(parse_days(&["Sat-Mon"]).unwrap(), 0b110_0001);
        for (bad, says) in [("09:00", "not a range"), ("9:00-17", "HH:MM"), ("09:00-09:00", "same time"), ("25:00-26:00", "not a time of day"), ("24:00-12:00", "only as the end"), ("09:60-17:00", "not a time of day"), ("09:00-17:00-18:00", "HH:MM"), ("\u{e9}9:00-17:00", "HH:MM"), ("09:00-\u{e9}", "HH:MM")] {
            assert!(parse_hours(bad).unwrap_err().contains(says), "{bad}: {:?}", parse_hours(bad));
        }
        assert_eq!(parse_hours(" 09:00 - 17:30 ").unwrap(), (540, 1050));
    }

    #[test]
    fn an_instant_is_read_in_the_zone_unless_it_carries_an_offset() {
        let paris = Zone::parse("Europe/Paris").unwrap();
        assert_eq!(parse_instant("2026-12-24T18:00:00", &paris).unwrap(), at("UTC", 2026, 12, 24, 17, 0));
        assert_eq!(parse_instant("2026-12-24T18:00", &paris).unwrap(), parse_instant("2026-12-24T18:00:00", &paris).unwrap());
        assert_eq!(parse_instant("2026-12-24", &paris).unwrap(), at("UTC", 2026, 12, 23, 23, 0));
        assert_eq!(parse_instant("2026-12-24T18:00:00Z", &paris).unwrap(), at("UTC", 2026, 12, 24, 18, 0));
        assert_eq!(parse_instant("2026-12-24T18:00:00+02:00", &paris).unwrap(), at("UTC", 2026, 12, 24, 16, 0));
        assert_eq!(parse_instant("2026-12-24T18:00:00-05:00", &Zone::UTC).unwrap(), at("UTC", 2026, 12, 24, 23, 0));
        assert!(parse_instant("2026-XX-24T18:00", &paris).is_err() && parse_instant("tomorrow", &paris).is_err() && parse_instant("2026-13-01", &paris).is_err());
    }

    #[test]
    fn odd_zone_and_instant_text_is_an_error_and_never_a_panic() {
        let long_name = "x".repeat(100_000);
        let long_digits = format!("+{}", "1".repeat(100_000));
        for t in ["+1\u{e9}a", "+\u{e9}", "-\u{e9}1", "+12\u{e9}", "UTC+1\u{e9}1", "GMT-\u{e9}\u{e9}\u{e9}", "\u{e9}", "\u{0}", "+", "-", "UTC+", "+::", "+1:2:3", "+\u{ff11}\u{ff12}", "+12:3\u{e9}", "+1\u{e9}\u{e9}", long_name.as_str(), long_digits.as_str()] {
            assert!(Zone::parse(t).is_err(), "{:?}", t.chars().take(20).collect::<String>());
        }
        assert_eq!(Zone::parse("").unwrap(), Zone::UTC);
        assert_eq!(Zone::parse("   ").unwrap(), Zone::UTC);
        for t in ["2026-12-24T18:00+1\u{e9}a", "2026-12-24T18:00-\u{e9}", "2026-12-24T18:00:00+12:3\u{e9}", "2026-12-2\u{e9}", "\u{e9}", "", "T", "2026-12-24T\u{e9}"] {
            assert!(parse_instant(t, &Zone::UTC).is_err(), "{t:?}");
        }
    }
}
