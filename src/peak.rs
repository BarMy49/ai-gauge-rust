//! Peak and off-peak pricing hours of metered APIs.
//!
//! Only DeepSeek prices by time of day: OpenAI and Anthropic charge the same
//! rate around the clock, so they have no schedule here. The schedule is read
//! from DeepSeek's own pricing page once a day and kept in
//! `deepseek-peak.json`, so a change on their side reaches the app without a
//! new release. When the page can't be read or no longer says what we expect,
//! the last schedule read is used, and before any was read the built-in one.
use crate::{diag, tr};
use chrono::{
    DateTime, Datelike, Duration as Span, FixedOffset, Local, NaiveDate, NaiveTime, TimeZone,
    Timelike, Utc, Weekday,
};
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        OnceLock, RwLock,
    },
    time::{Duration, Instant},
};

pub const PRICING_PAGE: &str = "https://api-docs.deepseek.com/quick_start/pricing/";
const CACHE_FILE: &str = "deepseek-peak.json";
const RECHECK: Duration = Duration::from_secs(24 * 3600);
const RETRY: Duration = Duration::from_secs(3600);
const DAY: u32 = 24 * 60;

/// When peak prices apply, in the time zone the provider publishes them in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Schedule {
    /// Offset of the published times from UTC, in minutes (Beijing: 480).
    pub offset_minutes: i32,
    /// Peak windows as minutes after midnight, start inclusive, end
    /// exclusive. An end before the start runs past midnight.
    pub windows: Vec<(u32, u32)>,
    /// Days with peak hours, Monday first, in the published time zone.
    pub days: [bool; 7],
    /// How many times the off-peak price is charged at peak, when stated.
    pub factor: Option<u32>,
    /// Whether the provider's public holidays are off-peak all day.
    pub holidays_off_peak: bool,
}

impl Schedule {
    /// DeepSeek's schedule as published in December 2026: 01:00-04:00 and
    /// 06:00-10:00 UTC (09:00-12:00 and 14:00-18:00 Beijing time), Monday to
    /// Friday, at twice the off-peak price.
    pub fn deepseek_builtin() -> Self {
        Self {
            offset_minutes: 0,
            windows: vec![(60, 240), (360, 600)],
            days: [true, true, true, true, true, false, false],
            factor: Some(2),
            holidays_off_peak: true,
        }
    }
    fn zone(&self) -> FixedOffset {
        FixedOffset::east_opt(self.offset_minutes * 60).unwrap_or(FixedOffset::east_opt(0).unwrap())
    }
    fn in_window(&self, day: Weekday, minute: u32) -> bool {
        let on = |d: Weekday| self.days[d.num_days_from_monday() as usize];
        self.windows.iter().any(|&(start, end)| {
            if start < end {
                on(day) && minute >= start && minute < end
            } else {
                // Runs past midnight: the evening part belongs to `day`, the
                // morning part to the day before.
                (on(day) && minute >= start) || (on(day.pred()) && minute < end)
            }
        })
    }
    pub fn is_peak(&self, at: DateTime<Utc>) -> bool {
        let t = at.with_timezone(&self.zone());
        self.in_window(t.weekday(), t.hour() * 60 + t.minute())
    }
    /// Every moment, from a day before `from` to eight days after, when a
    /// window starts or ends.
    fn boundaries(&self, from: DateTime<Utc>) -> Vec<DateTime<Utc>> {
        let zone = self.zone();
        let today = from.with_timezone(&zone).date_naive();
        let mut out = vec![];
        for d in -1..=8 {
            let date = today + Span::days(d);
            for &(start, end) in &self.windows {
                for m in [start, end] {
                    if let Some(t) = at_minute(&zone, date, m) {
                        out.push(t);
                    }
                }
            }
        }
        out.sort();
        out.dedup();
        out
    }
    /// The first moment after `now` when peak turns into off-peak or back.
    pub fn next_change(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let peak = self.is_peak(now);
        self.boundaries(now)
            .into_iter()
            .filter(|&b| b > now)
            .find(|&b| self.is_peak(b) != peak)
    }
    /// The peak periods of the week that holds `now`, in the zone `local`,
    /// grouped by weekday (Monday first) as minutes after local midnight.
    pub fn week_in<Z: TimeZone>(&self, now: DateTime<Utc>, local: &Z) -> [Vec<(u32, u32)>; 7] {
        let mut week: [Vec<(u32, u32)>; 7] = Default::default();
        let today = now.with_timezone(local).date_naive();
        let monday = today - Span::days(today.weekday().num_days_from_monday() as i64);
        for (i, day) in week.iter_mut().enumerate() {
            let date = monday + Span::days(i as i64);
            let (Some(start), Some(end)) = (
                local_midnight(local, date),
                local_midnight(local, date + Span::days(1)),
            ) else {
                continue;
            };
            // Walk the day from one boundary to the next; each stretch is
            // either all peak or all off-peak.
            let mut cuts: Vec<_> = self
                .boundaries(start)
                .into_iter()
                .filter(|&b| b > start && b < end)
                .collect();
            cuts.insert(0, start);
            cuts.push(end);
            for pair in cuts.windows(2) {
                if self.is_peak(pair[0]) {
                    let a = minute_of(local, pair[0], date);
                    let b = minute_of(local, pair[1], date);
                    match day.last_mut() {
                        Some(last) if last.1 == a => last.1 = b,
                        _ => day.push((a, b)),
                    }
                }
            }
        }
        week
    }
}

fn at_minute(zone: &FixedOffset, date: NaiveDate, minute: u32) -> Option<DateTime<Utc>> {
    let t = date.and_hms_opt(0, 0, 0)? + Span::minutes(minute as i64);
    zone.from_local_datetime(&t)
        .single()
        .map(|t| t.with_timezone(&Utc))
}
fn local_midnight<Z: TimeZone>(zone: &Z, date: NaiveDate) -> Option<DateTime<Utc>> {
    zone.from_local_datetime(&date.and_time(NaiveTime::MIN))
        .earliest()
        .map(|t| t.with_timezone(&Utc))
}
/// Minutes from the local midnight of `date` to `t` (1440 for the next midnight).
fn minute_of<Z: TimeZone>(zone: &Z, t: DateTime<Utc>, date: NaiveDate) -> u32 {
    let l = t.with_timezone(zone);
    if l.date_naive() > date {
        DAY
    } else {
        l.hour() * 60 + l.minute()
    }
}

/// Reads the schedule from the text of DeepSeek's pricing page (HTML or
/// Markdown). The page says, for example: "Peak hours are 01:00 - 04:00 and
/// 06:00 - 10:00 UTC, Monday through Friday, excluding Chinese public
/// holidays." Returns `None` when the sentence isn't there or doesn't read
/// as expected, rather than guessing.
pub fn parse(page: &str) -> Option<Schedule> {
    let text = plain_text(page);
    let lower = text.to_lowercase();
    let at = peak_sentence(&lower)?;
    let sentence = sentence_from(&lower[at..]);
    let windows = time_ranges(sentence);
    if windows.is_empty() || windows.len() > 8 {
        return None;
    }
    let offset_minutes = zone_offset(sentence)?;
    let days = weekdays(sentence)?;
    let factor = if lower.contains("half of the peak") || lower.contains("half the peak") {
        Some(2)
    } else {
        None
    };
    Some(Schedule {
        offset_minutes,
        windows,
        days,
        factor,
        holidays_off_peak: sentence.contains("holiday"),
    })
}

/// Where "peak hours are" starts, skipping "off-peak hours are".
fn peak_sentence(lower: &str) -> Option<usize> {
    let mut from = 0;
    while let Some(p) = ["peak hours are", "peak hours:"]
        .iter()
        .filter_map(|n| lower[from..].find(n))
        .min()
    {
        let at = from + p;
        let before = lower[..at].trim_end();
        if !(before.ends_with("off-") || before.ends_with("off")) {
            return Some(at);
        }
        from = at + 1;
    }
    None
}
/// Page text without tags and with the common entities decoded.
fn plain_text(page: &str) -> String {
    let mut out = String::with_capacity(page.len());
    let mut tag = false;
    for c in page.chars() {
        match c {
            '<' => tag = true,
            '>' if tag => {
                tag = false;
                out.push(' ');
            }
            _ if !tag => out.push(c),
            _ => {}
        }
    }
    let out = out
        .replace("&nbsp;", " ")
        .replace("&#160;", " ")
        .replace("&ndash;", "-")
        .replace("&mdash;", "-")
        .replace("&#8211;", "-")
        .replace("&amp;", "&")
        .replace(['\u{a0}', '\u{202f}'], " ")
        .replace(['–', '—', '~', '～', '−'], "-");
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}
/// Up to the end of the sentence: a full stop that isn't inside a number.
fn sentence_from(s: &str) -> &str {
    let b = s.as_bytes();
    for i in 0..b.len().min(600) {
        if b[i] == b'.'
            && !(i > 0 && b[i - 1].is_ascii_digit() && b.get(i + 1).is_some_and(u8::is_ascii_digit))
        {
            return &s[..i];
        }
    }
    &s[..s.len().min(600)]
}
/// Every "HH:MM - HH:MM" (or "to") in the text, as minutes after midnight.
fn time_ranges(s: &str) -> Vec<(u32, u32)> {
    let b = s.as_bytes();
    let mut times = vec![];
    let mut i = 0;
    while i < b.len() {
        if let Some((m, len)) = clock_at(b, i) {
            times.push((i, i + len, m));
            i += len;
        } else {
            i += 1;
        }
    }
    let mut out = vec![];
    let mut k = 0;
    while k + 1 < times.len() {
        let (_, end_a, a) = times[k];
        let (start_b, _, b2) = times[k + 1];
        let between = s[end_a..start_b].trim();
        if matches!(between, "-" | "to" | "until") {
            // Equal ends only make sense as a whole day ("00:00-24:00").
            if a != b2 || a == 0 {
                out.push((a, b2));
            }
            k += 2;
        } else {
            k += 1;
        }
    }
    out
}
/// "H:MM" or "HH:MM" starting at `i`, not inside a longer number.
fn clock_at(b: &[u8], i: usize) -> Option<(u32, usize)> {
    if i > 0 && (b[i - 1].is_ascii_digit() || b[i - 1] == b':') {
        return None;
    }
    let digits = b[i..].iter().take_while(|c| c.is_ascii_digit()).count();
    if !(1..=2).contains(&digits) || b.get(i + digits) != Some(&b':') {
        return None;
    }
    let m0 = i + digits + 1;
    if !(b.get(m0).is_some_and(u8::is_ascii_digit) && b.get(m0 + 1).is_some_and(u8::is_ascii_digit))
        || b.get(m0 + 2).is_some_and(u8::is_ascii_digit)
    {
        return None;
    }
    let h: u32 = std::str::from_utf8(&b[i..i + digits]).ok()?.parse().ok()?;
    let m: u32 = std::str::from_utf8(&b[m0..m0 + 2]).ok()?.parse().ok()?;
    (h <= 24 && m < 60 && h * 60 + m <= DAY).then_some(((h * 60 + m) % DAY, digits + 3))
}
/// The time zone the times are given in, as minutes east of UTC.
fn zone_offset(s: &str) -> Option<i32> {
    if s.contains("beijing") || s.contains("china standard time") {
        return Some(480);
    }
    for tag in ["utc", "gmt"] {
        let mut rest = s;
        while let Some(p) = rest.find(tag) {
            let after = &rest[p + tag.len()..];
            let sign = match after.chars().next() {
                Some('+') => 1,
                Some('-') => -1,
                _ => return Some(0),
            };
            let num: String = after[1..]
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == ':')
                .collect();
            let mut parts = num.split(':');
            let h: i32 = parts.next()?.parse().ok()?;
            let m: i32 = parts.next().map(|m| m.parse().unwrap_or(0)).unwrap_or(0);
            if h <= 14 && m < 60 {
                return Some(sign * (h * 60 + m));
            }
            rest = after;
        }
    }
    None
}
fn weekdays(s: &str) -> Option<[bool; 7]> {
    const NAMES: [&str; 7] = [
        "monday",
        "tuesday",
        "wednesday",
        "thursday",
        "friday",
        "saturday",
        "sunday",
    ];
    if s.contains("every day") || s.contains("daily") || s.contains("all week") {
        return Some([true; 7]);
    }
    if s.contains("weekdays") || s.contains("working days") {
        return Some([true, true, true, true, true, false, false]);
    }
    for joiner in [" through ", " to ", " - ", "-"] {
        for (a, first) in NAMES.iter().enumerate() {
            for (b, last) in NAMES.iter().enumerate() {
                if s.contains(&format!("{first}{joiner}{last}")) {
                    let mut days = [false; 7];
                    let mut d = a;
                    loop {
                        days[d] = true;
                        if d == b {
                            break;
                        }
                        d = (d + 1) % 7;
                    }
                    return Some(days);
                }
            }
        }
    }
    None
}

/// Where the schedule in use came from.
#[derive(Clone, Debug, PartialEq)]
pub enum Origin {
    BuiltIn,
    Page(DateTime<Utc>),
}

#[derive(Serialize, Deserialize)]
struct Cached {
    schedule: Schedule,
    checked: DateTime<Utc>,
}

struct State {
    schedule: Schedule,
    origin: Origin,
    attempt: Option<Instant>,
}
fn state() -> &'static RwLock<State> {
    static STATE: OnceLock<RwLock<State>> = OnceLock::new();
    STATE.get_or_init(|| {
        RwLock::new(State {
            schedule: Schedule::deepseek_builtin(),
            origin: Origin::BuiltIn,
            attempt: None,
        })
    })
}
static IN_FLIGHT: AtomicBool = AtomicBool::new(false);

/// The DeepSeek schedule in use and where it came from.
pub fn current() -> (Schedule, Origin) {
    let st = state().read().unwrap();
    (st.schedule.clone(), st.origin.clone())
}

/// Loads the schedule saved by an earlier run.
pub fn load(root: &Path) {
    let Ok(bytes) = std::fs::read(root.join(CACHE_FILE)) else {
        return;
    };
    if let Ok(c) = serde_json::from_slice::<Cached>(&bytes) {
        if !c.schedule.windows.is_empty() {
            let mut st = state().write().unwrap();
            st.schedule = c.schedule;
            st.origin = Origin::Page(c.checked);
        }
    }
}

/// Reads DeepSeek's pricing page again in the background when the schedule
/// is more than a day old. Cheap to call often.
pub fn refresh_if_due(root: &Path) {
    {
        let st = state().read().unwrap();
        let fresh = match st.origin {
            Origin::Page(t) => (Utc::now() - t).to_std().is_ok_and(|age| age < RECHECK),
            Origin::BuiltIn => false,
        };
        if fresh || st.attempt.is_some_and(|a| a.elapsed() < RETRY) {
            return;
        }
    }
    if IN_FLIGHT.swap(true, Ordering::SeqCst) {
        return;
    }
    state().write().unwrap().attempt = Some(Instant::now());
    let root: PathBuf = root.to_owned();
    std::thread::spawn(move || {
        if let Err(e) = refresh(&root) {
            diag::log(
                &root,
                &format!(
                    "{} DeepSeek peak hours: {e}. Using the last known schedule.",
                    Local::now().format("%Y-%m-%d %H:%M:%S")
                ),
            );
        }
        IN_FLIGHT.store(false, Ordering::SeqCst);
    });
}
fn refresh(root: &Path) -> anyhow::Result<()> {
    // The docs site may move the page within itself; never follow it elsewhere.
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(20))
        .connect_timeout(Duration::from_secs(8))
        .redirect(reqwest::redirect::Policy::custom(|a| {
            if a.previous().len() < 5 && a.url().host_str() == Some("api-docs.deepseek.com") {
                a.follow()
            } else {
                a.stop()
            }
        }))
        .user_agent(concat!("AI-Gauge/", env!("CARGO_PKG_VERSION")))
        .build()?;
    let r = client
        .get(PRICING_PAGE)
        .header("accept", "text/html")
        .send()?;
    anyhow::ensure!(
        r.status().is_success(),
        "pricing page answered HTTP {}",
        r.status().as_u16()
    );
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut std::io::Read::take(r, 4 * 1024 * 1024), &mut bytes)?;
    let page = String::from_utf8_lossy(&bytes);
    let schedule = parse(&page).ok_or_else(|| {
        anyhow::anyhow!("the pricing page no longer states peak hours in a known way")
    })?;
    let checked = Utc::now();
    let _ = std::fs::write(
        root.join(CACHE_FILE),
        serde_json::to_vec_pretty(&Cached {
            schedule: schedule.clone(),
            checked,
        })?,
    );
    let mut st = state().write().unwrap();
    st.schedule = schedule;
    st.origin = Origin::Page(checked);
    Ok(())
}

/// What the interface shows about peak hours.
#[derive(Clone, Debug, Default)]
pub struct View {
    pub peak: bool,
    /// "Peak hours now" or "Off-peak now".
    pub state: String,
    /// What that means for the price.
    pub price: String,
    /// When it changes, in local time.
    pub until: String,
    /// Peak hours in local time.
    pub hours: String,
    /// Weekends and holidays.
    pub note: String,
    /// Where the schedule came from.
    pub source: String,
}

pub fn view(now: DateTime<Utc>) -> View {
    let (schedule, origin) = current();
    view_of(&schedule, &origin, now, &Local)
}
pub fn view_of<Z: TimeZone>(s: &Schedule, origin: &Origin, now: DateTime<Utc>, local: &Z) -> View
where
    Z::Offset: std::fmt::Display,
{
    let peak = s.is_peak(now);
    let until = s
        .next_change(now)
        .map(|t| {
            tr!(
                "peak.until",
                time = when(t, now, local),
                left = left(t - now)
            )
        })
        .unwrap_or_default();
    let offset = now.with_timezone(local).format("%:z").to_string();
    let week = s.week_in(now, local);
    let hours = tr!(
        "peak.hours",
        offset = if offset == "+00:00" {
            String::new()
        } else {
            offset
        },
        list = week_text(&week)
    );
    let weekend_free = week[5].is_empty() && week[6].is_empty();
    let mut note = vec![];
    if weekend_free {
        note.push(tr!("peak.weekends_off"));
    }
    if s.holidays_off_peak {
        note.push(tr!("peak.holidays_off"));
    }
    View {
        peak,
        state: tr!(if peak {
            "peak.now_peak"
        } else {
            "peak.now_off"
        }),
        price: match (s.factor, peak) {
            (Some(n), true) => tr!("peak.price_peak", n = n),
            (Some(n), false) => tr!("peak.price_off", n = n),
            (None, true) => tr!("peak.price_peak_unknown"),
            (None, false) => tr!("peak.price_off_unknown"),
        },
        until,
        hours,
        note: note.join(" "),
        source: match origin {
            Origin::Page(t) => tr!(
                "peak.source_page",
                time = t.with_timezone(local).format("%d.%m %H:%M")
            ),
            Origin::BuiltIn => tr!("peak.source_builtin"),
        },
    }
}
fn day_name(i: usize) -> String {
    tr!(["day.mon", "day.tue", "day.wed", "day.thu", "day.fri", "day.sat", "day.sun"][i % 7])
}
fn clock(m: u32) -> String {
    format!("{:02}:{:02}", (m / 60) % 24, m % 60)
}
fn when<Z: TimeZone>(t: DateTime<Utc>, now: DateTime<Utc>, local: &Z) -> String
where
    Z::Offset: std::fmt::Display,
{
    let lt = t.with_timezone(local);
    let ln = now.with_timezone(local);
    let time = lt.format("%H:%M").to_string();
    let days = (lt.date_naive() - ln.date_naive()).num_days();
    match days {
        0 => time,
        1 => tr!("peak.tomorrow", time = time),
        _ => format!(
            "{} {time}",
            day_name(lt.weekday().num_days_from_monday() as usize)
        ),
    }
}
fn left(d: Span) -> String {
    let mins = (d.num_seconds() + 59) / 60;
    let (days, h, m) = (mins / DAY as i64, (mins / 60) % 24, mins % 60);
    if days > 0 {
        tr!("peak.left_dh", d = days, h = h)
    } else if h > 0 && m == 0 {
        tr!("peak.left_h", h = h)
    } else if h > 0 {
        tr!("peak.left_hm", h = h, m = m)
    } else {
        tr!("peak.left_m", m = m.max(1))
    }
}
/// "Mon-Fri 02:00-05:00, 07:00-11:00": days with the same hours share a line.
/// A stretch of minutes after midnight.
type Stretch = (u32, u32);
fn week_text(week: &[Vec<Stretch>; 7]) -> String {
    let mut groups: Vec<(Vec<usize>, &[Stretch])> = vec![];
    for (i, day) in week.iter().enumerate() {
        if day.is_empty() {
            continue;
        }
        match groups.iter_mut().find(|(_, h)| *h == day) {
            Some((days, _)) => days.push(i),
            None => groups.push((vec![i], day.as_slice())),
        }
    }
    if groups.is_empty() {
        return tr!("peak.never");
    }
    groups
        .iter()
        .map(|(days, hours)| {
            let hours = hours
                .iter()
                .map(|&(a, b)| format!("{}-{}", clock(a), clock(b)))
                .collect::<Vec<_>>()
                .join(", ");
            format!("{} {hours}", day_list(days))
        })
        .collect::<Vec<_>>()
        .join("; ")
}
/// "Mon-Fri", "Mon, Wed", or "every day".
fn day_list(days: &[usize]) -> String {
    if days.len() == 7 {
        return tr!("day.every");
    }
    let mut parts = vec![];
    let mut i = 0;
    while i < days.len() {
        let mut j = i;
        while j + 1 < days.len() && days[j + 1] == days[j] + 1 {
            j += 1;
        }
        parts.push(if j - i >= 2 {
            format!("{}-{}", day_name(days[i]), day_name(days[j]))
        } else {
            (i..=j)
                .map(|k| day_name(days[k]))
                .collect::<Vec<_>>()
                .join(", ")
        });
        i = j + 1;
    }
    parts.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    fn utc(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }
    const PAGE_MD: &str = "(2) Off-peak rates are half of the peak rates. Peak hours are 01:00 - 04:00 and 06:00 - 10:00 UTC, Monday through Friday, excluding Chinese public holidays. All other hours are off-peak, including weekends and Chinese public holidays in full.";
    #[test]
    fn reads_the_pricing_page() {
        assert_eq!(parse(PAGE_MD), Some(Schedule::deepseek_builtin()));
        let html = "<p>(2) Off-peak rates are half of the peak rates. Peak hours are <strong>01:00&nbsp;–&nbsp;04:00</strong> and <strong>06:00 – 10:00</strong> UTC, Monday through Friday, excluding Chinese public holidays.</p>";
        assert_eq!(parse(html), Some(Schedule::deepseek_builtin()));
    }
    #[test]
    fn reads_other_time_zones_and_days() {
        let s =
            parse("Peak hours are 09:00-12:00 and 14:00-18:00 (UTC+8), Monday to Friday.").unwrap();
        assert_eq!(s.offset_minutes, 480);
        assert_eq!(s.windows, vec![(540, 720), (840, 1080)]);
        assert_eq!(s.factor, None);
        assert!(!s.holidays_off_peak);
        let s = parse("Peak hours are 22:30 to 02:00 Beijing time, every day.").unwrap();
        assert_eq!(s.windows, vec![(1350, 120)]);
        assert_eq!(s.days, [true; 7]);
    }
    #[test]
    fn refuses_to_guess() {
        assert_eq!(parse("Prices may vary."), None);
        // Off-peak hours are not peak hours.
        assert_eq!(parse("Off-peak hours are 16:30-00:30 UTC daily."), None);
        assert_eq!(
            parse("Off-<b>peak</b> hours are 16:30-00:30 UTC daily."),
            None
        );
        // No time zone.
        assert_eq!(
            parse("Peak hours are 01:00 - 04:00, Monday through Friday."),
            None
        );
        // No days.
        assert_eq!(parse("Peak hours are 01:00 - 04:00 UTC."), None);
    }
    #[test]
    fn peak_and_next_change() {
        let s = Schedule::deepseek_builtin();
        // Wednesday 17 December 2026.
        assert!(!s.is_peak(utc("2026-12-17T00:59:00Z")));
        assert!(s.is_peak(utc("2026-12-17T01:00:00Z")));
        assert!(!s.is_peak(utc("2026-12-17T04:00:00Z")));
        assert!(s.is_peak(utc("2026-12-17T09:59:00Z")));
        assert_eq!(
            s.next_change(utc("2026-12-17T02:00:00Z")),
            Some(utc("2026-12-17T04:00:00Z"))
        );
        // Friday evening: next peak is Monday 01:00.
        assert!(!s.is_peak(utc("2026-12-19T03:00:00Z")));
        assert_eq!(
            s.next_change(utc("2026-12-18T12:00:00Z")),
            Some(utc("2026-12-21T01:00:00Z"))
        );
    }
    #[test]
    fn midnight_windows() {
        let s = Schedule {
            offset_minutes: 0,
            windows: vec![(1380, 60)],
            days: [true, false, false, false, false, false, false],
            factor: None,
            holidays_off_peak: false,
        };
        // Monday 23:30 and Tuesday 00:30 belong to Monday's window.
        assert!(s.is_peak(utc("2026-12-14T23:30:00Z")));
        assert!(s.is_peak(utc("2026-12-15T00:30:00Z")));
        assert!(!s.is_peak(utc("2026-12-15T23:30:00Z")));
        assert!(!s.is_peak(utc("2026-12-14T00:30:00Z")));
    }
    #[test]
    fn hours_in_local_time() {
        let s = Schedule::deepseek_builtin();
        let now = utc("2026-12-17T12:00:00Z");
        let warsaw = FixedOffset::east_opt(3600).unwrap();
        let week = s.week_in(now, &warsaw);
        assert_eq!(week[0], vec![(120, 300), (420, 660)]);
        assert!(week[5].is_empty() && week[6].is_empty());
        assert_eq!(
            week_text(&week),
            format!("{}-{} 02:00-05:00, 07:00-11:00", day_name(0), day_name(4))
        );
        // US Pacific: Monday 01:00 UTC is Sunday 17:00, so the week shifts.
        let la = FixedOffset::west_opt(8 * 3600).unwrap();
        let week = s.week_in(now, &la);
        assert_eq!(week[6], vec![(1020, 1200), (1320, 1440)]);
        assert_eq!(week[0], vec![(0, 120), (1020, 1200), (1320, 1440)]);
        assert_eq!(week[4], vec![(0, 120)]);
        assert!(week[5].is_empty());
    }
    #[test]
    fn view_reads_naturally() {
        let s = Schedule::deepseek_builtin();
        let warsaw = FixedOffset::east_opt(3600).unwrap();
        let v = view_of(&s, &Origin::BuiltIn, utc("2026-12-17T02:00:00Z"), &warsaw);
        assert!(v.peak);
        assert_eq!(v.state, tr!("peak.now_peak"));
        assert_eq!(
            v.until,
            tr!(
                "peak.until",
                time = "05:00",
                left = tr!("peak.left_h", h = 2)
            )
        );
        assert!(v.hours.contains("+01:00"));
        let v = view_of(&s, &Origin::BuiltIn, utc("2026-12-18T12:00:00Z"), &warsaw);
        assert!(!v.peak);
        assert!(v.until.contains("02:00"));
    }
}
