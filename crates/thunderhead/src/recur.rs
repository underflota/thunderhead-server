//! Repeating tasks: turning "every wednesday at 6pm" into a rule, and the
//! rule into dates.
//!
//! A repeating task is one row whose `due_at` is its current occurrence. When
//! the occurrence is done, skipped or missed it rolls forward to the next one
//! (see `Db::finish` and `Db::roll_missed`), so alerts, replies and buttons
//! keep working unchanged.
//!
//! Like `timeparse`, this is deterministic: the model copies the user's words
//! and this module decides what they mean. Rules are stored as a small subset
//! of iCalendar RRULE syntax plus the first occurrence's date
//! (`FREQ=WEEKLY;INTERVAL=1;BYDAY=WE;BYHOUR=18;BYMINUTE=0;DTSTART=2026-12-16`),
//! readable in the database and easy to export later.

use std::fmt;
use std::str::FromStr;

use chrono::{Datelike, Duration, NaiveDate, NaiveDateTime, NaiveTime, Weekday};

use crate::timeparse::{self, JUST_PASSED_MINUTES, Word, normalize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Freq {
    #[default]
    Daily,
    Weekly,
    Monthly,
    Yearly,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    pub freq: Freq,
    /// Every `interval` days/weeks/months/years ("every other" = 2).
    pub interval: u32,
    /// Weekly: which weekdays, Monday first.
    pub days: Vec<Weekday>,
    /// Monthly/yearly: day of the month; -1 is the last day. Days past the
    /// end of a short month fall on its last day (the 31st → Feb 28).
    pub month_day: Option<i32>,
    /// Yearly: the month.
    pub month: Option<u32>,
    pub time: NaiveTime,
    /// The first occurrence's date: nothing happens before it, and
    /// "every other" counts from it.
    pub start: NaiveDate,
}

/// How far ahead to look for the next occurrence before giving up.
const SEARCH_DAYS: i64 = 366 * 12;

impl Rule {
    /// Whether the rule has an occurrence on day `d`.
    pub fn matches(&self, d: NaiveDate) -> bool {
        if d < self.start {
            return false;
        }
        let n = self.interval.max(1) as i64;
        match self.freq {
            Freq::Daily => (d - self.start).num_days() % n == 0,
            Freq::Weekly => {
                let weeks = (monday_of(d) - monday_of(self.start)).num_days() / 7;
                self.days.contains(&d.weekday()) && weeks % n == 0
            }
            Freq::Monthly => {
                let months = (d.year() - self.start.year()) as i64 * 12 + d.month() as i64
                    - self.start.month() as i64;
                let day = self.month_day.unwrap_or(self.start.day() as i32);
                months % n == 0 && d.day() == effective_day(d.year(), d.month(), day)
            }
            Freq::Yearly => {
                let month = self.month.unwrap_or(self.start.month());
                let day = self.month_day.unwrap_or(self.start.day() as i32);
                (d.year() - self.start.year()) as i64 % n == 0
                    && d.month() == month
                    && d.day() == effective_day(d.year(), month, day)
            }
        }
    }

    /// The first occurrence strictly after `t`.
    pub fn next_after(&self, t: NaiveDateTime) -> Option<NaiveDateTime> {
        let mut d = t.date().max(self.start);
        let end = d + Duration::days(SEARCH_DAYS * self.interval.max(1) as i64);
        while d <= end {
            if self.matches(d) && d.and_time(self.time) > t {
                return Some(d.and_time(self.time));
            }
            d = d.succ_opt()?;
        }
        None
    }

    /// Occurrences after `after`, up to and including `until`, at most `max`.
    pub fn occurrences(
        &self,
        after: NaiveDateTime,
        until: NaiveDateTime,
        max: usize,
    ) -> Vec<NaiveDateTime> {
        let mut out = Vec::new();
        let mut t = after;
        while out.len() < max {
            match self.next_after(t) {
                Some(n) if n <= until => {
                    out.push(n);
                    t = n;
                }
                _ => break,
            }
        }
        out
    }

    /// Moves the whole series so that its occurrence `source` lands on
    /// `target`. Returns the new rule and the new current due time: `due`
    /// shifted by the same amount, so occurrences between it and `source`
    /// aren't dropped.
    pub fn shifted(
        &self,
        due: NaiveDateTime,
        source: NaiveDateTime,
        target: NaiveDateTime,
    ) -> Option<(Rule, NaiveDateTime)> {
        let mut rule = self.clone();
        rule.time = target.time();
        let delta = target.date() - source.date();
        rule.start = match self.freq {
            Freq::Daily => due.date().checked_add_signed(delta)?,
            Freq::Weekly => {
                rule.days = match self.days[..] {
                    // Also right if this occurrence had been moved off its day.
                    [_] => vec![target.weekday()],
                    _ => self.days.iter().map(|d| add_days(*d, delta)).collect(),
                };
                rule.days.sort_by_key(|d| d.num_days_from_monday());
                due.date().checked_add_signed(delta)?
            }
            Freq::Monthly | Freq::Yearly => {
                let t = target.date();
                let stays_last =
                    self.month_day == Some(-1) && t.day() == days_in_month(t.year(), t.month());
                let day = if stays_last { -1 } else { t.day() as i32 };
                rule.month_day = Some(day);
                if self.freq == Freq::Yearly {
                    rule.month = Some(t.month());
                }
                let index = |d: NaiveDate| d.year() * 12 + d.month0() as i32;
                let i = index(due.date()) + index(t) - index(source.date());
                let (y, m) = (i.div_euclid(12), i.rem_euclid(12) as u32 + 1);
                NaiveDate::from_ymd_opt(y, m, effective_day(y, m, day))?
            }
        };
        // Moving the current occurrence puts it exactly where asked, even if
        // it had been moved off the schedule before.
        let new_due = if source == due {
            target
        } else {
            rule.next_after(rule.start.and_time(rule.time) - Duration::minutes(1))?
        };
        Some((rule, new_due))
    }

    /// "every Wed at 18:00", for lists and replies.
    pub fn describe(&self) -> String {
        let n = self.interval.max(1);
        let every = |one: &str, many: &str| match n {
            1 => format!("every {one}"),
            2 => format!("every other {one}"),
            _ => format!("every {n} {many}"),
        };
        let day_name = |d: i32| {
            if d == -1 {
                "the last day".to_string()
            } else {
                format!("the {}", ordinal(d))
            }
        };
        let what = match self.freq {
            Freq::Daily => every("day", "days"),
            Freq::Weekly => {
                let days = describe_days(&self.days);
                match n {
                    1 => format!("every {days}"),
                    2 => format!("every other {days}"),
                    _ => format!("every {n} weeks on {days}"),
                }
            }
            Freq::Monthly => format!(
                "{} on {}",
                every("month", "months"),
                day_name(self.month_day.unwrap_or(self.start.day() as i32))
            ),
            Freq::Yearly => {
                let month = self.month.unwrap_or(self.start.month());
                let day = self.month_day.unwrap_or(self.start.day() as i32);
                let month_name = NaiveDate::from_ymd_opt(2000, month, 1)
                    .map(|d| d.format("%b").to_string())
                    .unwrap_or_default();
                let day = if day == -1 {
                    format!("the last day of {month_name}")
                } else {
                    format!("{month_name} {day}")
                };
                format!("{} on {day}", every("year", "years"))
            }
        };
        format!("{what} at {}", self.time.format("%H:%M"))
    }

    /// The same schedule, ignoring when it was created: for checking whether
    /// two phrases mean the same thing.
    pub fn same_schedule(&self, other: &Rule) -> bool {
        Rule {
            start: other.start,
            ..self.clone()
        } == *other
    }
}

impl fmt::Display for Rule {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let freq = match self.freq {
            Freq::Daily => "DAILY",
            Freq::Weekly => "WEEKLY",
            Freq::Monthly => "MONTHLY",
            Freq::Yearly => "YEARLY",
        };
        write!(f, "FREQ={freq};INTERVAL={}", self.interval)?;
        if !self.days.is_empty() {
            let days: Vec<&str> = self.days.iter().map(|d| ical_day(*d)).collect();
            write!(f, ";BYDAY={}", days.join(","))?;
        }
        if let Some(m) = self.month {
            write!(f, ";BYMONTH={m}")?;
        }
        if let Some(d) = self.month_day {
            write!(f, ";BYMONTHDAY={d}")?;
        }
        write!(
            f,
            ";BYHOUR={};BYMINUTE={};DTSTART={}",
            self.time.format("%-H"),
            self.time.format("%-M"),
            self.start
        )
    }
}

impl FromStr for Rule {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        let mut freq = None;
        let mut interval = 1;
        let mut days = Vec::new();
        let (mut month, mut month_day, mut hour, mut minute, mut start) = (None, None, 9, 0, None);
        let bad = || format!("bad repeat rule {s:?}");
        for part in s.split(';') {
            let (k, v) = part.split_once('=').ok_or_else(bad)?;
            match k {
                "FREQ" => {
                    freq = Some(match v {
                        "DAILY" => Freq::Daily,
                        "WEEKLY" => Freq::Weekly,
                        "MONTHLY" => Freq::Monthly,
                        "YEARLY" => Freq::Yearly,
                        _ => return Err(bad()),
                    })
                }
                "INTERVAL" => interval = v.parse().map_err(|_| bad())?,
                "BYDAY" => {
                    days = v
                        .split(',')
                        .map(|d| from_ical_day(d).ok_or_else(bad))
                        .collect::<Result<_, _>>()?
                }
                "BYMONTH" => month = Some(v.parse().map_err(|_| bad())?),
                "BYMONTHDAY" => month_day = Some(v.parse().map_err(|_| bad())?),
                "BYHOUR" => hour = v.parse().map_err(|_| bad())?,
                "BYMINUTE" => minute = v.parse().map_err(|_| bad())?,
                "DTSTART" => start = Some(v.parse().map_err(|_| bad())?),
                _ => {} // unknown parts are ignored
            }
        }
        Ok(Rule {
            freq: freq.ok_or_else(bad)?,
            interval,
            days,
            month_day,
            month,
            time: NaiveTime::from_hms_opt(hour, minute, 0).ok_or_else(bad)?,
            start: start.ok_or_else(bad)?,
        })
    }
}

/// What a phrase says about repeating.
#[derive(Debug, Clone, PartialEq)]
pub enum Repeat {
    /// No repeat words at all.
    None,
    /// A schedule, with its first occurrence (at or after now, give or take a
    /// few minutes: "every day at 10:43" said at 10:43 starts today).
    Rule(Rule, NaiveDateTime),
    /// Repeat words this module can't turn into a rule ("every hour").
    Unsupported(String),
}

/// Reads a repeat phrase. The phrase may be a whole sentence ("remind me
/// every wednesday at 6pm to roll the trash cans down"): only the repeat
/// words, a time and a "starting …" date are used.
pub fn parse(expr: &str, now: NaiveDateTime) -> Repeat {
    let toks = normalize(expr);
    let Some(mut head) = find_head(&toks) else {
        return Repeat::None;
    };
    if let Some(err) = head.unsupported {
        return Repeat::Unsupported(err);
    }

    // "starting monday", "beginning jan 5", "from next week"
    let starts_at = toks
        .iter()
        .position(|t| matches!(t.as_str(), "starting" | "beginning" | "from"))
        .and_then(|i| timeparse::resolve_day(&toks[i + 1..].join(" "), now).ok());
    let start = starts_at.unwrap_or(now.date()).max(now.date());
    // Words before "starting" describe the rule; words after it the start.
    let rule_toks = match toks
        .iter()
        .position(|t| matches!(t.as_str(), "starting" | "beginning"))
    {
        Some(i) => &toks[..i],
        None => &toks[..],
    };

    match head.freq {
        Freq::Weekly if head.days.is_empty() => {
            // "every other week on tuesday"; else the start's weekday.
            head.days = rule_toks.iter().filter_map(|t| any_weekday(t)).collect();
            if head.days.is_empty() {
                head.days.push(start.weekday());
            }
        }
        Freq::Monthly => {
            let words = &timeparse::words(expr)[..rule_toks.len()];
            head.month_day = head.month_day.or_else(|| day_of_month(rule_toks, words));
            // Not today's date instead: it would look as if it had worked.
            if head.month_day.is_none() && names_a_day(rule_toks, words) {
                return Repeat::Unsupported(
                    "for a monthly task, give the day as a number, like \"on the 15th of every month\", or say \"the last day\""
                        .into(),
                );
            }
        }
        Freq::Yearly => {
            if head.month.is_none()
                && let Some((m, d)) = month_and_day(rule_toks)
            {
                head.month = Some(m);
                head.month_day = Some(d);
            }
        }
        _ => {}
    }
    head.days.sort_by_key(|d| d.num_days_from_monday());
    head.days.dedup();

    let time = timeparse::time_of_day(&rule_toks.join(" "), now)
        .unwrap_or_else(|| NaiveTime::from_hms_opt(9, 0, 0).unwrap());
    let mut rule = Rule {
        freq: head.freq,
        interval: head.interval,
        days: head.days,
        month_day: head.month_day,
        month: head.month,
        time,
        start,
    };
    // A yearly or monthly rule with no day falls on the start's date; pin it
    // so the rule doesn't change meaning when `start` moves.
    if matches!(rule.freq, Freq::Monthly | Freq::Yearly) && rule.month_day.is_none() {
        rule.month_day = Some(start.day() as i32);
    }
    if rule.freq == Freq::Yearly && rule.month.is_none() {
        rule.month = Some(start.month());
    }

    // First occurrence, ignoring "every other" so it is the soonest match;
    // then count the interval from there.
    let earliest = if starts_at.is_some_and(|d| d > now.date()) {
        start.and_hms_opt(0, 0, 0).unwrap() - Duration::minutes(1)
    } else {
        now - Duration::minutes(JUST_PASSED_MINUTES) - Duration::seconds(1)
    };
    let every_time = Rule {
        interval: 1,
        ..rule.clone()
    };
    let Some(first) = every_time.next_after(earliest) else {
        return Repeat::Unsupported(format!("{expr:?} never happens"));
    };
    rule.start = first.date();
    Repeat::Rule(rule, first)
}

/// What the repeat words themselves say.
#[derive(Default)]
struct Head {
    freq: Freq,
    interval: u32,
    days: Vec<Weekday>,
    month_day: Option<i32>,
    month: Option<u32>,
    unsupported: Option<String>,
}

/// Finds the repeat words: "every …"/"each …", "daily"/"weekly"/…, or plural
/// weekdays ("on tuesdays").
fn find_head(toks: &[String]) -> Option<Head> {
    let tok = |i: usize| toks.get(i).map(String::as_str).unwrap_or("");
    for i in 0..toks.len() {
        let t = tok(i);
        if t == "everyday" {
            return Some(head(Freq::Daily, 1));
        }
        if t == "every" || t == "each" {
            if let Some(h) = after_every(&toks[i + 1..]) {
                return Some(h);
            }
            continue;
        }
        // "daily", "weekly"…: only as an adverb ("take pills daily", "daily
        // at 8"), not an adjective ("the daily report", "monthly bills").
        let adverb = matches!(
            tok(i + 1),
            "" | "at"
                | "on"
                | "to"
                | "starting"
                | "beginning"
                | "from"
                | "in"
                | "around"
                | "by"
                | "before"
                | "after"
                | "please"
        ) || timeparse::period(tok(i + 1)).is_some();
        let freq = match t {
            "daily" | "nightly" => Some((Freq::Daily, 1)),
            "weekly" => Some((Freq::Weekly, 1)),
            "biweekly" | "bi-weekly" | "fortnightly" => Some((Freq::Weekly, 2)),
            "monthly" => Some((Freq::Monthly, 1)),
            "yearly" | "annually" => Some((Freq::Yearly, 1)),
            _ => None,
        };
        if let Some((freq, n)) = freq
            && adverb
        {
            return Some(head(freq, n));
        }
    }
    // "on tuesdays", "mondays and thursdays", "on weekdays"
    let mut days: Vec<Weekday> = Vec::new();
    for t in toks {
        match t.as_str() {
            "weekdays" => days.extend(WEEKDAYS),
            "weekends" => days.extend(WEEKEND),
            t => days.extend(t.strip_suffix('s').and_then(timeparse::weekday)),
        }
    }
    (!days.is_empty()).then(|| Head {
        days,
        ..head(Freq::Weekly, 1)
    })
}

const WEEKDAYS: [Weekday; 5] = [
    Weekday::Mon,
    Weekday::Tue,
    Weekday::Wed,
    Weekday::Thu,
    Weekday::Fri,
];
const WEEKEND: [Weekday; 2] = [Weekday::Sat, Weekday::Sun];

fn head(freq: Freq, interval: u32) -> Head {
    Head {
        freq,
        interval,
        ..Default::default()
    }
}

/// The words after "every": "other day", "3 weeks", "monday and thursday",
/// "weekday", "month", "evening", "dec 25".
fn after_every(rest: &[String]) -> Option<Head> {
    let w = |i: usize| rest.get(i).map(String::as_str).unwrap_or("");
    let (interval, mut j) = match w(0) {
        "other" | "second" => (2, 1),
        n => match number(n) {
            Some(n) if n >= 1 => (n, 1),
            _ => (1, 0),
        },
    };
    let unit = w(j);
    let h = |freq| Some(head(freq, interval));
    match unit {
        "day" | "days" => h(Freq::Daily),
        "week" | "weeks" => h(Freq::Weekly),
        "month" | "months" => h(Freq::Monthly),
        "year" | "years" => h(Freq::Yearly),
        "weekday" | "weekdays" => Some(Head {
            days: WEEKDAYS.to_vec(),
            ..head(Freq::Weekly, interval)
        }),
        "weekend" | "weekends" => Some(Head {
            days: WEEKEND.to_vec(),
            ..head(Freq::Weekly, interval)
        }),
        "morning" | "afternoon" | "evening" | "night" | "noon" | "lunchtime" => h(Freq::Daily),
        "hour" | "hours" | "minute" | "minutes" | "min" | "mins" => Some(Head {
            unsupported: Some(
                "repeating more often than once a day isn't supported; try \"every day at 9am and 5pm\" as two tasks"
                    .into(),
            ),
            ..Default::default()
        }),
        _ => {
            // "every monday and thursday", "every mon, wed and fri"
            let mut days = Vec::new();
            while let Some(d) = any_weekday(w(j)) {
                days.push(d);
                j += 1;
                if matches!(w(j), "and" | "or" | "&") {
                    j += 1;
                }
            }
            if !days.is_empty() {
                return Some(Head {
                    days,
                    ..head(Freq::Weekly, interval)
                });
            }
            // "every dec 25", "every 25th of december"
            if let Some((month, day)) = month_and_day(&rest[j..])
                && interval == 1
            {
                return Some(Head {
                    month: Some(month),
                    month_day: Some(day),
                    ..head(Freq::Yearly, 1)
                });
            }
            None
        }
    }
}

/// "monday" or "mondays".
fn any_weekday(t: &str) -> Option<Weekday> {
    timeparse::weekday(t).or_else(|| t.strip_suffix('s').and_then(timeparse::weekday))
}

fn number(t: &str) -> Option<u32> {
    Some(match t {
        "one" => 1,
        "two" => 2,
        "three" => 3,
        "four" => 4,
        "five" => 5,
        "six" => 6,
        "seven" => 7,
        "eight" => 8,
        "nine" => 9,
        "ten" => 10,
        "twelve" => 12,
        _ => t.parse().ok().filter(|n| (1..=99).contains(n))?,
    })
}

/// Whether a monthly phrase says on which day, in words `day_of_month` can't
/// read: "the first monday of every month", "the middle of each month".
fn names_a_day(toks: &[String], words: &[Word]) -> bool {
    let of_every = |w: &[String]| w[0] == "of" && matches!(w[1].as_str(), "every" | "each");
    toks.windows(2).any(of_every)
        || (0..toks.len()).any(|i| {
            let after = match timeparse::ordinal(words, i) {
                Some((_, used)) => i + used,
                None if toks[i] == "last" => i + 1,
                None => return false,
            };
            toks.get(after).is_some_and(|t| any_weekday(t).is_some())
        })
}

/// "on the 15th", "the first of every month", "last day of the month".
/// `words` are `toks` as written.
fn day_of_month(toks: &[String], words: &[Word]) -> Option<i32> {
    let tok = |i: usize| toks.get(i).map(String::as_str).unwrap_or("");
    for i in 0..toks.len() {
        if tok(i) == "last" && tok(i + 1) == "day" {
            return Some(-1);
        }
        // "on the first", "the twenty-first", "the first day"
        if i > 0
            && matches!(tok(i - 1), "the" | "on")
            && let Some((day, used)) = timeparse::ordinal(words, i)
        {
            let next = i + used;
            if timeparse::stands_alone(words, next)
                || (tok(next) == "day" && matches!(tok(next + 1), "" | "of" | "at"))
            {
                return Some(day as i32);
            }
            if any_weekday(tok(next)).is_some() {
                return None;
            }
        }
        if i > 0
            && matches!(tok(i - 1), "the" | "on")
            && let Ok(d) = tok(i).parse::<i32>()
            && (1..=31).contains(&d)
            && !matches!(tok(i + 1), "am" | "pm" | "day" | "days" | "week" | "weeks")
        {
            return Some(d);
        }
    }
    None
}

/// "march 3", "3 march", "the 3rd of march".
fn month_and_day(toks: &[String]) -> Option<(u32, i32)> {
    let tok = |i: usize| toks.get(i).map(String::as_str).unwrap_or("");
    let day = |t: &str| t.parse::<i32>().ok().filter(|d| (1..=31).contains(d));
    for i in 0..toks.len() {
        if let Some(m) = timeparse::month(tok(i)) {
            if let Some(d) = day(tok(i + 1)) {
                return Some((m, d));
            }
            if i >= 1
                && let Some(d) = day(tok(i - 1))
            {
                return Some((m, d));
            }
            if i >= 2
                && tok(i - 1) == "of"
                && let Some(d) = day(tok(i - 2))
            {
                return Some((m, d));
            }
        }
    }
    None
}

/// Day `day` of a month, clamped to the month's length; -1 is the last day.
fn effective_day(year: i32, month: u32, day: i32) -> u32 {
    let last = days_in_month(year, month);
    if day < 1 {
        last
    } else {
        (day as u32).min(last)
    }
}

fn days_in_month(year: i32, month: u32) -> u32 {
    let (y, m) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    NaiveDate::from_ymd_opt(y, m, 1)
        .and_then(|d| d.pred_opt())
        .map_or(28, |d| d.day())
}

fn add_days(d: Weekday, delta: Duration) -> Weekday {
    (0..delta.num_days().rem_euclid(7)).fold(d, |d, _| d.succ())
}

fn monday_of(d: NaiveDate) -> NaiveDate {
    d - Duration::days(d.weekday().num_days_from_monday() as i64)
}

fn describe_days(days: &[Weekday]) -> String {
    if days == WEEKDAYS {
        return "weekday".into();
    }
    if days == [Weekday::Sat, Weekday::Sun] {
        return "Sat and Sun".into();
    }
    let names: Vec<String> = days.iter().map(|d| d.to_string()).collect();
    match names.as_slice() {
        [] => "week".into(),
        [one] => one.clone(),
        [init @ .., last] => format!("{} and {last}", init.join(", ")),
    }
}

fn ordinal(n: i32) -> String {
    let suffix = match (n % 10, n % 100) {
        (1, 11) | (2, 12) | (3, 13) => "th",
        (1, _) => "st",
        (2, _) => "nd",
        (3, _) => "rd",
        _ => "th",
    };
    format!("{n}{suffix}")
}

fn ical_day(d: Weekday) -> &'static str {
    match d {
        Weekday::Mon => "MO",
        Weekday::Tue => "TU",
        Weekday::Wed => "WE",
        Weekday::Thu => "TH",
        Weekday::Fri => "FR",
        Weekday::Sat => "SA",
        Weekday::Sun => "SU",
    }
}

fn from_ical_day(s: &str) -> Option<Weekday> {
    Some(match s {
        "MO" => Weekday::Mon,
        "TU" => Weekday::Tue,
        "WE" => Weekday::Wed,
        "TH" => Weekday::Thu,
        "FR" => Weekday::Fri,
        "SA" => Weekday::Sat,
        "SU" => Weekday::Sun,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_time_in_words() {
        let now = NaiveDateTime::parse_from_str("2026-12-13 10:55", "%Y-%m-%d %H:%M").unwrap();
        let Repeat::Rule(rule, _) = parse("every wednesday at six to roll the trash down", now)
        else {
            panic!("no rule");
        };
        assert_eq!(rule.describe(), "every Wed at 18:00");
    }
    use crate::timeparse::FORMAT;

    /// Monday 2026-12-14 10:55.
    fn now() -> NaiveDateTime {
        at("2026-12-14 10:55")
    }

    fn at(s: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(s, FORMAT).unwrap()
    }

    fn rule(phrase: &str) -> (Rule, String) {
        match parse(phrase, now()) {
            Repeat::Rule(r, first) => (r, first.format(FORMAT).to_string()),
            other => panic!("{phrase:?} gave {other:?}"),
        }
    }

    /// Description, then the first three occurrences.
    fn check(phrase: &str, describe: &str, dates: [&str; 3]) {
        let (r, first) = rule(phrase);
        assert_eq!(r.describe(), describe, "{phrase}");
        let second = r.next_after(at(&first)).unwrap();
        let third = r.next_after(second).unwrap();
        assert_eq!(
            [
                first,
                second.format(FORMAT).to_string(),
                third.format(FORMAT).to_string()
            ],
            dates.map(String::from),
            "{phrase}"
        );
        // And it survives the database.
        assert_eq!(r.to_string().parse::<Rule>().unwrap(), r);
    }

    #[test]
    fn weekly() {
        check(
            "remind me every wednesday at 6pm to roll the trash cans down to the curb",
            "every Wed at 18:00",
            ["2026-12-16 18:00", "2026-12-23 18:00", "2026-12-30 18:00"],
        );
        check(
            "every mon and thu at 7:30am",
            "every Mon and Thu at 07:30",
            ["2026-12-17 07:30", "2026-12-21 07:30", "2026-12-24 07:30"],
        );
        check(
            "every mon, wed and fri",
            "every Mon, Wed and Fri at 09:00",
            ["2026-12-16 09:00", "2026-12-18 09:00", "2026-12-21 09:00"],
        );
        check(
            "water the plants on tuesdays",
            "every Tue at 09:00",
            ["2026-12-15 09:00", "2026-12-22 09:00", "2026-12-29 09:00"],
        );
        check(
            "every other friday at 5pm",
            "every other Fri at 17:00",
            ["2026-12-18 17:00", "2027-01-01 17:00", "2027-01-15 17:00"],
        );
        check(
            "every 2 weeks on sunday",
            "every other Sun at 09:00",
            ["2026-12-20 09:00", "2027-01-03 09:00", "2027-01-17 09:00"],
        );
        check(
            "every weekday at 8",
            "every weekday at 08:00",
            ["2026-12-15 08:00", "2026-12-16 08:00", "2026-12-17 08:00"],
        );
        check(
            "every weekend morning",
            "every Sat and Sun at 09:00",
            ["2026-12-19 09:00", "2026-12-20 09:00", "2026-12-26 09:00"],
        );
        // "every week" falls on today's weekday; today's 9am has passed.
        check(
            "weekly",
            "every Mon at 09:00",
            ["2026-12-21 09:00", "2026-12-28 09:00", "2027-01-04 09:00"],
        );
    }

    #[test]
    fn daily() {
        check(
            "take my pills every day at 9pm",
            "every day at 21:00",
            ["2026-12-14 21:00", "2026-12-15 21:00", "2026-12-16 21:00"],
        );
        check(
            "every evening",
            "every day at 18:00",
            ["2026-12-14 18:00", "2026-12-15 18:00", "2026-12-16 18:00"],
        );
        // 9am has passed, so the first is tomorrow and the count starts there.
        check(
            "every 3 days",
            "every 3 days at 09:00",
            ["2026-12-15 09:00", "2026-12-18 09:00", "2026-12-21 09:00"],
        );
        check(
            "remind me daily at 10:53am to stretch",
            "every day at 10:53",
            ["2026-12-14 10:53", "2026-12-15 10:53", "2026-12-16 10:53"],
        );
    }

    #[test]
    fn monthly_and_yearly() {
        check(
            "pay rent on the 1st of every month",
            "every month on the 1st at 09:00",
            ["2027-01-01 09:00", "2027-02-01 09:00", "2027-03-01 09:00"],
        );
        for first in [
            "Pay rent on the first of every month.",
            "every month on the first",
            "on the first day of every month",
            "monthly on the first, pay rent",
        ] {
            check(
                first,
                "every month on the 1st at 09:00",
                ["2027-01-01 09:00", "2027-02-01 09:00", "2027-03-01 09:00"],
            );
        }
        check(
            "on the twenty-first of each month at 5pm",
            "every month on the 21st at 17:00",
            ["2026-12-21 17:00", "2027-01-21 17:00", "2027-02-21 17:00"],
        );
        // An ordinal about something else.
        check(
            "send the first invoice every month",
            "every month on the 14th at 09:00",
            ["2027-01-14 09:00", "2027-02-14 09:00", "2027-03-14 09:00"],
        );
        check(
            "every month on the 31st",
            "every month on the 31st at 09:00",
            ["2026-12-31 09:00", "2027-01-31 09:00", "2027-02-28 09:00"],
        );
        check(
            "last day of every month at 5pm",
            "every month on the last day at 17:00",
            ["2026-12-31 17:00", "2027-01-31 17:00", "2027-02-28 17:00"],
        );
        check(
            "every 3 months on the 15th",
            "every 3 months on the 15th at 09:00",
            ["2026-12-15 09:00", "2027-03-15 09:00", "2027-06-15 09:00"],
        );
        check(
            "every year on march 3",
            "every year on Mar 3 at 09:00",
            ["2027-03-03 09:00", "2028-03-03 09:00", "2029-03-03 09:00"],
        );
        check(
            "every dec 25th at 8am",
            "every year on Dec 25 at 08:00",
            ["2026-12-25 08:00", "2027-12-25 08:00", "2028-12-25 08:00"],
        );
        check(
            "every year on feb 29",
            "every year on Feb 29 at 09:00",
            ["2027-02-28 09:00", "2028-02-29 09:00", "2029-02-28 09:00"],
        );
    }

    #[test]
    fn starting() {
        check(
            "every wednesday at 6pm starting next week",
            "every Wed at 18:00",
            ["2026-12-23 18:00", "2026-12-30 18:00", "2027-01-06 18:00"],
        );
        check(
            "every other monday starting jan 4",
            "every other Mon at 09:00",
            ["2027-01-04 09:00", "2027-01-18 09:00", "2027-02-01 09:00"],
        );
    }

    #[test]
    fn not_repeats() {
        for phrase in [
            "remind me tomorrow at 9 to check the daily report",
            "pay the monthly bills on friday",
            "call everyone on wednesday",
            "check every room tonight",
            "move it to 5pm",
            "",
        ] {
            assert_eq!(parse(phrase, now()), Repeat::None, "{phrase}");
        }
        for phrase in [
            "every 2 hours",
            // Not today's date instead.
            "team lunch on the first monday of every month",
            "every month on the last friday",
            "every month on the 1st monday",
            "in the middle of every month",
        ] {
            assert!(
                matches!(parse(phrase, now()), Repeat::Unsupported(_)),
                "{phrase}"
            );
        }
    }

    #[test]
    fn same_schedule_ignores_the_start() {
        let (a, _) = rule("every wednesday at 6pm");
        let (b, _) = rule("on wednesdays at 18:00");
        let (c, _) = rule("every wednesday");
        assert!(a.same_schedule(&b));
        assert!(!a.same_schedule(&c));
    }

    /// Shifts `rule` and shows the new rule and due time.
    fn shift(rule: &str, due: &str, source: &str, target: &str) -> (String, String) {
        let r: Rule = rule.parse().unwrap();
        let (r, d) = r.shifted(at(due), at(source), at(target)).unwrap();
        (r.to_string(), d.format(FORMAT).to_string())
    }

    #[test]
    fn shifting_a_series() {
        let gym = "FREQ=WEEKLY;INTERVAL=1;BYDAY=MO,WE,FR;BYHOUR=6;BYMINUTE=30;DTSTART=2026-01-19";
        let (r, due) = shift(
            gym,
            "2026-12-25 06:30",
            "2026-12-25 06:30",
            "2026-12-26 07:00",
        );
        assert_eq!(due, "2026-12-26 07:00");
        assert_eq!(
            r,
            "FREQ=WEEKLY;INTERVAL=1;BYDAY=TU,TH,SA;BYHOUR=7;BYMINUTE=0;DTSTART=2026-12-26"
        );

        // A later occurrence: the ones before it are kept.
        let mom = "FREQ=WEEKLY;INTERVAL=1;BYDAY=SU;BYHOUR=17;BYMINUTE=30;DTSTART=2025-11-23";
        let (r, due) = shift(
            mom,
            "2026-12-27 17:30",
            "2027-01-10 17:30",
            "2027-01-11 17:30",
        );
        assert_eq!(due, "2026-12-28 17:30");
        assert!(r.contains("BYDAY=MO;"), "{r}");

        // Snoozed to Tuesday first, then the series moved to Wednesday.
        let (r, due) = shift(
            mom,
            "2026-12-29 09:00",
            "2026-12-29 09:00",
            "2026-12-30 09:00",
        );
        assert_eq!(due, "2026-12-30 09:00");
        assert!(r.contains("BYDAY=WE;"), "{r}");

        // Every other week keeps its phase on the new day.
        let sprint = "FREQ=WEEKLY;INTERVAL=2;BYDAY=MO;BYHOUR=10;BYMINUTE=0;DTSTART=2026-04-27";
        let (r, due) = shift(
            sprint,
            "2027-01-04 10:00",
            "2027-01-18 10:00",
            "2027-01-19 10:00",
        );
        assert_eq!(due, "2027-01-05 10:00");
        let next = r.parse::<Rule>().unwrap().next_after(at(&due)).unwrap();
        assert_eq!(next, at("2027-01-19 10:00"));

        // "The last day" survives only a move to another month's last day.
        let last = "FREQ=MONTHLY;INTERVAL=1;BYMONTHDAY=-1;BYHOUR=16;BYMINUTE=0;DTSTART=2026-01-31";
        let due = "2026-12-31 16:00";
        assert!(
            shift(last, due, due, "2027-01-31 16:00")
                .0
                .contains("BYMONTHDAY=-1;")
        );
        assert!(
            shift(last, due, due, "2026-12-15 16:00")
                .0
                .contains("BYMONTHDAY=15;")
        );

        let (r, due) = shift(
            "FREQ=YEARLY;INTERVAL=1;BYMONTH=12;BYMONTHDAY=29;BYHOUR=9;BYMINUTE=0;DTSTART=2025-12-29",
            "2026-12-29 09:00",
            "2026-12-29 09:00",
            "2027-01-02 09:00",
        );
        assert_eq!(due, "2027-01-02 09:00");
        assert!(r.contains("BYMONTH=1;BYMONTHDAY=2;"), "{r}");
    }
}
