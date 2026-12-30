//! Deterministic natural-language date/time resolution.
//!
//! Small LLMs are unreliable at calendar arithmetic, so the model passes the
//! user's phrase ("tomorrow morning", "next friday at 3pm", "in 2 hours") to
//! the tool server and this module turns it into a concrete local timestamp.

use chrono::{Datelike, Duration, Months, NaiveDate, NaiveDateTime, NaiveTime, Timelike, Weekday};

pub const FORMAT: &str = "%Y-%m-%d %H:%M";

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Period {
    Morning,
    Noon,
    Afternoon,
    Evening,
    Night,
}

impl Period {
    fn default_time(self) -> NaiveTime {
        let h = match self {
            Period::Morning => 9,
            Period::Noon => 12,
            Period::Afternoon => 14,
            Period::Evening => 18,
            Period::Night => 20,
        };
        NaiveTime::from_hms_opt(h, 0, 0).unwrap()
    }

    fn is_pm(self) -> bool {
        matches!(self, Period::Afternoon | Period::Evening | Period::Night)
    }
}

struct Clock {
    hour: u32,
    minute: u32,
    /// Some(true) = pm, Some(false) = am, None = unspecified.
    pm: Option<bool>,
    /// Written like a 24-hour time ("09:00").
    zero_padded: bool,
}

/// How the user named the day, where that can be unclear.
#[derive(Clone, Copy, PartialEq)]
enum Named {
    Weekday {
        day: Weekday,
        next: bool,
        this: bool,
    },
    Today,
    Tonight,
}

#[derive(Default)]
struct Parsed {
    date: Option<NaiveDate>,
    /// Set when `date` came from a weekday name, "today" or "tonight".
    named: Option<Named>,
    /// A calendar date was given ("dec 25"), which settles any day name.
    exact_date: bool,
    /// `date` came from a day alone ("the 14th"): the next one there is.
    day_of_month: Option<u32>,
    clock: Option<Clock>,
    period: Option<Period>,
    offset: Option<Duration>,
    /// "for 2 hours" ("snooze it for 2 hours"): an offset only if nothing
    /// else in the phrase gives a time, since "study for 2 hours tomorrow"
    /// is about a duration, not a due time.
    soft_offset: Option<Duration>,
}

/// How far in the past a bare clock time may be and still mean today.
pub(crate) const JUST_PASSED_MINUTES: i64 = 5;

/// Resolve a phrase to a concrete local datetime, relative to `now`.
pub fn resolve(expr: &str, now: NaiveDateTime) -> Result<NaiveDateTime, String> {
    if let Some(dt) = parse_iso(expr.trim()) {
        return Ok(dt);
    }
    let mut p = parse(expr, now);
    if p.offset.is_none() && p.date.is_none() && p.clock.is_none() && p.period.is_none() {
        p.offset = p.soft_offset;
    }

    if let Some(offset) = p.offset {
        let target = now + offset;
        // "in 3 days at 5pm" keeps the explicit time; "in 2 hours" does not.
        if offset >= Duration::days(1) && (p.clock.is_some() || p.period.is_some()) {
            return Ok(target.date().and_time(pick_time(&p)));
        }
        return Ok(target);
    }

    match (p.date, p.clock.is_some() || p.period.is_some()) {
        (None, false) => Err(format!("could not understand a date or time in {expr:?}")),
        (Some(date), has_time) => {
            let at = date.and_time(pick_time(&p));
            // "on the 14th at 9am" on the afternoon of the 14th.
            if let Some(day) = p.day_of_month.filter(|_| passed(at, now)) {
                let later = next_day_of_month(now.date() + Duration::days(1), day);
                return Ok(later.unwrap_or(date).and_time(at.time()));
            }
            // "friday at 9am" on a Friday afternoon is next week's.
            let is_past_weekday = has_time
                && passed(at, now)
                && !p.exact_date
                && matches!(p.named, Some(Named::Weekday { this: false, .. }));
            Ok(if is_past_weekday {
                at + Duration::days(7)
            } else {
                at
            })
        }
        (None, true) => {
            // Time only: the next time the clock shows it, except that a
            // time a few minutes ago ("at 10:43" typed at 10:43:05, or
            // delayed by a slow model) means today, not this time tomorrow.
            let candidate = now.date().and_time(pick_time(&p));
            Ok(if passed(candidate, now) {
                candidate + Duration::days(1)
            } else {
                candidate
            })
        }
    }
}

/// Whether a time is over, allowing for one just typed.
pub fn passed(at: NaiveDateTime, now: NaiveDateTime) -> bool {
    at < now - Duration::minutes(JUST_PASSED_MINUTES)
}

/// A phrase with more than one sensible meaning.
#[derive(Debug, Clone, PartialEq)]
pub struct Unclear {
    /// The question for the user, e.g. "Which Friday do you mean?".
    pub ask: String,
    /// What it could mean, soonest first (never empty).
    pub choices: Vec<Choice>,
    /// Only the day is unclear, so it matters even when no time is wanted
    /// ("what do I have next friday?").
    pub which_day: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Choice {
    pub at: NaiveDateTime,
    /// Words that pick this choice in an answer ("this", "tomorrow").
    pub words: &'static [&'static str],
}

/// Whether to ask what a phrase means instead of taking `resolve`'s reading:
///
/// * "next friday" while this week's Friday is still ahead;
/// * a weekday that is today ("friday", on a Friday);
/// * "today" or "tonight" at a time that has passed, or with no time once the
///   default one has passed;
/// * "at 9" once 9am has passed: this evening, or tomorrow morning?
pub fn unclear(expr: &str, now: NaiveDateTime) -> Option<Unclear> {
    if parse_iso(expr.trim()).is_some() {
        return None;
    }
    let p = parse(expr, now);
    if p.offset.is_some() || p.exact_date || p.day_of_month.is_some() {
        return None;
    }
    let today = now.date();
    let has_time = p.clock.is_some() || p.period.is_some();
    let time = pick_time(&p);
    let week = Duration::days(7);
    let choice = |at, words| Choice { at, words };
    let question = |ask: String, choices: Vec<Choice>, which_day| {
        (!choices.is_empty()).then_some(Unclear {
            ask,
            choices,
            which_day,
        })
    };
    // Later today, for a day given without a time.
    let later_today = |evening: bool| {
        // An hour from now, rounded up to a quarter.
        let minutes = (now.hour() * 60 + now.minute() + 60).div_ceil(15) * 15;
        let hour = today.and_time(NaiveTime::MIN) + Duration::minutes(minutes as i64);
        let six = today.and_time(Period::Evening.default_time());
        let mut out = Vec::new();
        if hour.date() == today {
            out.push(choice(hour, &["hour"][..]));
        }
        if evening && six > hour + Duration::minutes(30) {
            out.push(choice(six, &["evening", "tonight"]));
        }
        out
    };

    match (p.named, p.date) {
        (Some(Named::Weekday { day, next, this }), Some(date)) => {
            let at = date.and_time(time);
            let name = weekday_name(day);
            if next {
                // Weeks start on Monday: on a Saturday, "next friday" can
                // only be the coming one.
                let left_this_week = 6 - today.weekday().num_days_from_monday() as i64;
                let ahead = (date - today).num_days();
                if !(1..=left_this_week).contains(&ahead) {
                    return None;
                }
                let choices = vec![
                    choice(at, &["this", "coming"]),
                    choice(at + week, &["next", "following"]),
                ];
                return question(format!("Which {name} do you mean?"), choices, true);
            }
            if date != today || this {
                return None;
            }
            let mut choices = match (has_time, passed(at, now)) {
                (_, false) => vec![choice(at, &["today", "this"][..])],
                (true, true) => return None, // next week's: see `resolve`
                (false, true) => later_today(true),
            };
            choices.push(choice(at + week, &["next", "following"]));
            question(format!("Today, or {name} next week?"), choices, false)
        }
        (Some(named @ (Named::Today | Named::Tonight)), Some(date)) => {
            let at = date.and_time(time);
            if !passed(at, now) {
                return None;
            }
            let tomorrow = choice(at + Duration::days(1), &["tomorrow"]);
            let Some(clock) = &p.clock else {
                let mut choices = later_today(named == Named::Today);
                choices.push(tomorrow);
                return question("When do you mean?".into(), choices, false);
            };
            let mut choices = Vec::new();
            let evening = at + Duration::hours(12);
            if clock.pm.is_none() && !clock.zero_padded && at.hour() < 12 && evening > now {
                choices.push(choice(evening, &["pm", "evening", "tonight"]));
            }
            choices.push(tomorrow);
            let ask = format!(
                "{} today has already passed. When do you mean?",
                at.format("%H:%M")
            );
            question(ask, choices, false)
        }
        (_, None) => {
            let clock = p.clock.as_ref()?;
            let morning = today.and_time(time);
            let evening = morning + Duration::hours(12);
            let could_be_either = clock.pm.is_none()
                && !clock.zero_padded
                && p.period.is_none()
                && (8..=11).contains(&clock.hour);
            if !could_be_either || !passed(morning, now) || evening <= now {
                return None;
            }
            let choices = vec![
                choice(evening, &["pm", "evening", "tonight", "today"]),
                choice(morning + Duration::days(1), &["am", "morning", "tomorrow"]),
            ];
            question("This evening or tomorrow morning?".into(), choices, false)
        }
        _ => None,
    }
}

/// What a reply to an `Unclear` question means.
#[derive(Debug, Clone, PartialEq)]
pub enum Answer {
    Picked(NaiveDateTime),
    /// It's about time, but has several meanings itself.
    Unclear(Unclear),
    /// It's about time, but doesn't settle the question: ask again.
    AskAgain,
    /// Something else: a new request.
    Other,
}

/// Reads a reply to a question: words for one of the choices ("the first
/// one", "tomorrow", "the 25th") or a different time ("friday at 3pm").
pub fn answer(question: &Unclear, text: &str, now: NaiveDateTime) -> Answer {
    const YES: &[&str] = &["y", "yes", "yeah", "yep", "sure", "ok", "okay"];
    const ORDINALS: &[&str] = &["first", "second", "last", "one"];
    let toks = normalize(text);
    let choices = &question.choices;
    let words = |c: &Choice, t: &String| c.words.contains(&t.as_str());
    let about_time = |t: &String| {
        is_time_word(t)
            || YES.contains(&t.as_str())
            || ORDINALS.contains(&t.as_str())
            || choices.iter().any(|c| words(c, t))
    };
    if toks.is_empty() || !toks.iter().all(about_time) {
        return Answer::Other;
    }
    if toks.iter().all(|t| YES.contains(&t.as_str())) {
        return match &choices[..] {
            [only] => Answer::Picked(only.at),
            _ => Answer::AskAgain,
        };
    }
    let p = parse(text, now);
    if p.clock.is_none() && p.offset.is_none() && !p.exact_date && p.day_of_month.is_none() {
        let has = |w: &str| toks.iter().any(|t| t == w);
        let nth = if has("first") {
            choices.first()
        } else if has("second") {
            choices.get(1)
        } else if has("last") {
            choices.last()
        } else {
            None
        };
        if let Some(c) = nth {
            return Answer::Picked(c.at);
        }
        // Every word that belongs to some choice, and any part of the day,
        // must fit the one picked: "tomorrow evening" isn't "tomorrow morning".
        let telling: Vec<&String> = toks
            .iter()
            .filter(|t| period(t).is_some() || choices.iter().any(|c| words(c, t)))
            .collect();
        let mut fits = choices
            .iter()
            .filter(|c| !telling.is_empty() && telling.iter().all(|t| words(c, t)));
        if let (Some(c), None) = (fits.next(), fits.next()) {
            return Answer::Picked(c.at);
        }
        // "the 25th"
        if question.which_day {
            let mut on = choices
                .iter()
                .filter(|c| toks.iter().any(|t| *t == c.at.day().to_string()));
            if let (Some(c), None) = (on.next(), on.next()) {
                return Answer::Picked(c.at);
            }
        }
    }
    // A bare "9" is a time here.
    let text = match &toks[..] {
        [n] if n.parse::<u32>().is_ok() || hour_word(n).is_some() => format!("at {n}"),
        _ => text.to_string(),
    };
    let p = parse(&text, now);
    if question.which_day && p.date.is_none() && p.offset.is_none() {
        return Answer::AskAgain;
    }
    if let Some(u) = unclear(&text, now) {
        return Answer::Unclear(u);
    }
    let Ok(at) = resolve(&text, now) else {
        return Answer::AskAgain;
    };
    // Another day, without a time, keeps the time asked for.
    let time = choices[0].at.time();
    let day_only = p.offset.is_none() && p.clock.is_none() && p.period.is_none();
    if day_only && choices.iter().all(|c| c.at.time() == time) {
        return Answer::Picked(at.date().and_time(time));
    }
    Answer::Picked(at)
}

fn is_time_word(t: &str) -> bool {
    const WORDS: &[&str] = &[
        "at", "on", "in", "an", "a", "half", "the", "this", "next", "coming", "after", "of", "am",
        "pm", "oclock", "today", "tonight", "later", "from", "now", "it", "make", "no", "actually",
        "i", "mean", "meant", "please",
    ];
    WORDS.contains(&t)
        || is_tomorrow(t)
        || weekday(t).is_some()
        || month(t).is_some()
        || period(t).is_some()
        || unit(t).is_some()
        || t.starts_with(|c: char| c.is_ascii_digit())
        || word_ordinal(t).is_some()
        || hour_word(t).is_some()
}

fn weekday_name(day: Weekday) -> &'static str {
    match day {
        Weekday::Mon => "Monday",
        Weekday::Tue => "Tuesday",
        Weekday::Wed => "Wednesday",
        Weekday::Thu => "Thursday",
        Weekday::Fri => "Friday",
        Weekday::Sat => "Saturday",
        Weekday::Sun => "Sunday",
    }
}

/// Whether a phrase asks for no date: "someday", "whenever", "no date".
pub fn undated(expr: &str) -> bool {
    const WORDS: &[&str] = &["someday", "sometime", "whenever", "eventually", "undated"];
    const PAIRS: &[&str] = &[
        "some day",
        "some time",
        "no date",
        "no time",
        "no deadline",
        "no due",
        "no rush",
    ];
    let words = words(expr);
    words.iter().any(|w| WORDS.contains(&w.text.as_str()))
        || words
            .windows(2)
            .any(|w| PAIRS.contains(&format!("{} {}", w[0].text, w[1].text).as_str()))
}

/// When a task given no time is due: `end_of_day` today, or tomorrow if that
/// is less than two hours away or past.
pub fn end_of_day(end_of_day: NaiveTime, now: NaiveDateTime) -> NaiveDateTime {
    let today = now.date().and_time(end_of_day);
    if today - now > Duration::hours(2) {
        today
    } else {
        today + Duration::days(1)
    }
}

/// The Monday of a whole week that a phrase asks about: "what do I have this
/// week?". `None` if it names a day ("tuesday next week") or no week.
pub fn week(expr: &str, now: NaiveDateTime) -> Option<NaiveDate> {
    let words = words(expr);
    if words.iter().any(|w| weekday(&w.text).is_some()) {
        return None;
    }
    let i = words.iter().position(|w| w.text == "week")?;
    let this = now.date() - Duration::days(now.weekday().num_days_from_monday().into());
    match words[i.checked_sub(1)?].text.as_str() {
        "this" | "the" | "my" => Some(this),
        "next" | "coming" | "following" => Some(this + Duration::days(7)),
        _ => None, // "in a week", "every week"
    }
}

/// Resolve a phrase to a calendar day (used for "what's due tomorrow?").
pub fn resolve_day(expr: &str, now: NaiveDateTime) -> Result<NaiveDate, String> {
    let trimmed = expr.trim();
    if let Ok(d) = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
        return Ok(d);
    }
    // Today counts here, however late it is.
    let p = parse(trimmed, now);
    if let (Some(_), Some(date), None) = (p.day_of_month, p.date, p.offset) {
        return Ok(date);
    }
    resolve(trimmed, now).map(|dt| dt.date())
}

/// The time, if a phrase gives only a time of day ("7pm", "at noon") and
/// no date or offset.
pub fn time_only(expr: &str, now: NaiveDateTime) -> Option<NaiveTime> {
    if parse_iso(expr.trim()).is_some() {
        return None;
    }
    let p = parse(expr, now);
    (p.date.is_none() && p.offset.is_none() && p.soft_offset.is_none())
        .then(|| time_of_day(expr, now))
        .flatten()
}

/// The time of day a phrase mentions ("at 6pm", "evening"), if any.
pub(crate) fn time_of_day(expr: &str, now: NaiveDateTime) -> Option<NaiveTime> {
    let p = parse(expr, now);
    (p.clock.is_some() || p.period.is_some()).then(|| pick_time(&p))
}

fn pick_time(p: &Parsed) -> NaiveTime {
    let Some(c) = &p.clock else {
        return p
            .period
            .map_or(Period::Morning.default_time(), Period::default_time);
    };
    let mut hour = c.hour;
    match c.pm {
        Some(true) if hour < 12 => hour += 12,
        Some(false) if hour == 12 => hour = 0,
        Some(_) => {}
        None => {
            let pm_period = p.period.is_some_and(Period::is_pm);
            // "at 3" with no am/pm almost always means 3pm.
            if hour < 12 && (pm_period || (1..=7).contains(&hour)) {
                hour += 12;
            }
        }
    }
    NaiveTime::from_hms_opt(hour % 24, c.minute, 0).unwrap()
}

fn parse_iso(s: &str) -> Option<NaiveDateTime> {
    for fmt in [
        FORMAT,
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M:%S",
    ] {
        if let Ok(dt) = NaiveDateTime::parse_from_str(s, fmt) {
            return Some(dt);
        }
    }
    None
}

pub(crate) fn normalize(expr: &str) -> Vec<String> {
    words(expr)
        .iter()
        .map(|w| strip_ordinal(&w.text).to_string())
        .collect()
}

/// A word as written ("14th"), and whether a comma or the like follows it.
pub(crate) struct Word {
    text: String,
    ends: bool,
}

/// The words of a phrase; `normalize` gives the same ones without "th".
pub(crate) fn words(expr: &str) -> Vec<Word> {
    let lower = expr
        .to_lowercase()
        .replace("a.m.", "am")
        .replace("p.m.", "pm")
        .replace("o'clock", "oclock")
        .replace("o’clock", "oclock");
    let mut out: Vec<Word> = Vec::new();
    for chunk in lower.split_whitespace() {
        let before = out.len();
        out.extend(
            chunk
                .split(|c: char| !(c.is_alphanumeric() || c == ':' || c == '-'))
                .filter(|t| !t.is_empty())
                .map(|t| Word {
                    text: t.into(),
                    ends: false,
                }),
        );
        if out.len() > before && chunk.ends_with([',', '.', ';', '!', '?', ')']) {
            out.last_mut().unwrap().ends = true;
        }
    }
    out
}

/// "first" to "ninth", "tenth", … "thirtieth".
fn word_ordinal(t: &str) -> Option<u32> {
    const WORDS: [&str; 20] = [
        "first",
        "second",
        "third",
        "fourth",
        "fifth",
        "sixth",
        "seventh",
        "eighth",
        "ninth",
        "tenth",
        "eleventh",
        "twelfth",
        "thirteenth",
        "fourteenth",
        "fifteenth",
        "sixteenth",
        "seventeenth",
        "eighteenth",
        "nineteenth",
        "twentieth",
    ];
    if t == "thirtieth" {
        return Some(30);
    }
    if let Some((tens, ones)) = t.split_once('-') {
        return tens_and_ones(tens, ones);
    }
    WORDS.iter().position(|w| *w == t).map(|i| i as u32 + 1)
}

fn tens_and_ones(tens: &str, ones: &str) -> Option<u32> {
    let ones = word_ordinal(ones).filter(|n| *n < 10)?;
    match tens {
        "twenty" => Some(20 + ones),
        "thirty" if ones == 1 => Some(31),
        _ => None,
    }
}

/// An ordinal at `i` that could be a day ("14th", "twenty first"), and how
/// many words it takes.
pub(crate) fn ordinal(words: &[Word], i: usize) -> Option<(u32, usize)> {
    let text = |i: usize| words.get(i).map_or("", |w| w.text.as_str());
    let t = text(i);
    let stripped = strip_ordinal(t);
    if stripped != t {
        let day = stripped.parse().ok().filter(|d| (1..=31).contains(d))?;
        return Some((day, 1));
    }
    tens_and_ones(t, text(i + 1))
        .map(|d| (d, 2))
        .or_else(|| word_ordinal(t).map(|d| (d, 1)))
}

/// Whether an ordinal just before `i` stands alone, so that it can be a day:
/// not "the 3rd floor" or "the first draft".
pub(crate) fn stands_alone(words: &[Word], i: usize) -> bool {
    let text = |i: usize| words.get(i).map_or("", |w| w.text.as_str());
    let next = text(i);
    if words[i - 1].ends || next.is_empty() {
        return true;
    }
    if next == "of" {
        // "of next month", "of every month", "of january"
        let skip = matches!(text(i + 1), "the" | "this" | "next" | "every" | "each") as usize;
        let what = text(i + 1 + skip);
        return what.starts_with("month") || month(what).is_some();
    }
    const AFTER: &[&str] = &[
        "at",
        "by",
        "in",
        "on",
        "and",
        "to",
        "for",
        "from",
        "before",
        "after",
        "around",
        "until",
        "every",
        "each",
        "starting",
        "beginning",
        "please",
        "instead",
        "this",
        "next",
    ];
    AFTER.contains(&next)
        || period(next).is_some()
        || next.starts_with(|c: char| c.is_ascii_digit()) && ordinal(words, i).is_none()
}

/// A day of the month at `i` without the month's name ("the 14th", "the first
/// of next month"), its date, and how many words it takes. "First" has other
/// meanings, so words need more around them than "14th" does.
fn lone_day(words: &[Word], i: usize, today: NaiveDate) -> Option<(u32, NaiveDate, usize)> {
    const BEFORE: &[&str] = &[
        "on", "by", "until", "till", "to", "before", "after", "from", "for",
    ];
    let text = |i: usize| words.get(i).map_or("", |w| w.text.as_str());
    let (day, used) = ordinal(words, i)?;
    let end = i + used;
    if !stands_alone(words, end) {
        return None;
    }
    let before = |n: usize| i.checked_sub(n).map_or("", text);
    let of = text(end) == "of";
    let written = text(i).starts_with(|c: char| c.is_ascii_digit());
    let fits = if written {
        i == 0 || before(1) == "the" || BEFORE.contains(&before(1)) || weekday(before(1)).is_some()
    } else {
        before(1) == "the" && (of || BEFORE.contains(&before(2)))
    };
    if !fits {
        return None;
    }
    if of && text(end + 1) == "next" {
        let start = today.with_day(1)?.checked_add_months(Months::new(1))?;
        return Some((day, start.with_day(day)?, used + 3));
    }
    Some((day, next_day_of_month(today, day)?, used))
}

/// The first such day from `from` on; months without a 31st are passed over.
fn next_day_of_month(from: NaiveDate, day: u32) -> Option<NaiveDate> {
    (0..12)
        .filter_map(|n| {
            from.with_day(1)?
                .checked_add_months(Months::new(n))?
                .with_day(day)
        })
        .find(|d| *d >= from)
}

/// "20th" -> "20", leaves everything else alone.
fn strip_ordinal(t: &str) -> &str {
    for suf in ["st", "nd", "rd", "th"] {
        if let Some(num) = t.strip_suffix(suf)
            && !num.is_empty()
            && num.chars().all(|c| c.is_ascii_digit())
        {
            return num;
        }
    }
    t
}

fn parse(expr: &str, now: NaiveDateTime) -> Parsed {
    let toks = normalize(expr);
    let words = words(expr); // the same ones, as written
    let today = now.date();
    let mut p = Parsed::default();
    let tok = |i: usize| toks.get(i).map(String::as_str).unwrap_or("");

    let mut i = 0;
    while i < toks.len() {
        let t = tok(i);
        // The last day mentioned counts: "from the 14th to friday".
        let other_day = matches!(t, "today" | "tonight" | "next")
            || t == "day" && tok(i + 1) == "after"
            || is_tomorrow(t)
            || weekday(t).is_some_and(|w| p.date.is_none_or(|d| d.weekday() != w));

        // "in 2 hours", "in an hour", "in half an hour"
        if t == "in"
            && let Some((d, used)) = parse_offset(&toks[i + 1..])
        {
            p.offset = Some(p.offset.unwrap_or_default() + d);
            i += 1 + used;
            continue;
        }
        // "2 hours from now", "30 minutes later"
        if let Some((d, used)) = parse_offset(&toks[i..])
            && (tok(i + used) == "later" || (tok(i + used) == "from" && tok(i + used + 1) == "now"))
        {
            p.offset = Some(p.offset.unwrap_or_default() + d);
            i += used + if tok(i + used) == "later" { 1 } else { 2 };
            continue;
        }
        // "for 2 hours"
        if t == "for"
            && let Some((d, used)) = parse_offset(&toks[i + 1..])
        {
            p.soft_offset = Some(d);
            i += 1 + used;
            continue;
        }
        // "the 14th of january", "january the 14th"
        if let Some((day, used)) = ordinal(&words, i) {
            let of = (tok(i + used) == "of") as usize;
            let named = month(tok(i + used + of))
                .map(|m| (m, used + of + 1))
                .or_else(|| {
                    (i > 1 && tok(i - 1) == "the")
                        .then(|| month(tok(i - 2)))
                        .flatten()
                        .map(|m| (m, used))
                });
            if let Some((month, used)) = named {
                let year = tok(i + used).parse::<i32>().ok().filter(|y| *y > 1900);
                p.date = month_day(today, month, day, year);
                p.exact_date = true;
                p.day_of_month = None;
                i += used + year.is_some() as usize;
                continue;
            }
        }
        if let Some((day, date, used)) = lone_day(&words, i, today).filter(|_| !p.exact_date) {
            (p.date, p.named, p.day_of_month) = (Some(date), None, Some(day));
            i += used;
            continue;
        }
        if other_day {
            p.day_of_month = None;
        } else if weekday(t).is_some() && p.day_of_month.is_some() {
            i += 1; // "on the 14th, friday"
            continue;
        }
        if t == "day" && tok(i + 1) == "after" && is_tomorrow(tok(i + 2)) {
            p.date = Some(today + Duration::days(2));
            p.named = None;
            i += 3;
            continue;
        }
        if t == "next" && tok(i + 1) == "week" {
            p.date = Some(today + Duration::days(7));
            p.named = None;
            i += 2;
            continue;
        }
        if t == "next" && tok(i + 1) == "month" {
            p.date = today.checked_add_months(Months::new(1));
            p.named = None;
            i += 2;
            continue;
        }
        if t == "today" {
            p.date = Some(today);
            p.named = Some(Named::Today);
        } else if t == "tonight" {
            p.date = Some(today);
            p.named = Some(Named::Tonight);
            p.period = Some(Period::Night);
        } else if is_tomorrow(t) {
            p.date = Some(today + Duration::days(1));
            p.named = None;
        } else if let Some(wd) = weekday(t) {
            let before = if i > 0 { tok(i - 1) } else { "" };
            let next = before == "next";
            p.date = Some(next_weekday(today, wd, next));
            p.named = Some(Named::Weekday {
                day: wd,
                next,
                this: before == "this",
            });
        } else if let Some(month) = month(t) {
            // "dec 20", "december 20 2027"
            if let Some(day) = tok(i + 1)
                .parse::<u32>()
                .ok()
                .filter(|d| (1..=31).contains(d))
            {
                let year = tok(i + 2).parse::<i32>().ok().filter(|y| *y > 1900);
                p.date = month_day(today, month, day, year);
                p.exact_date = true;
                p.day_of_month = None;
                i += if year.is_some() { 3 } else { 2 };
                continue;
            }
        } else if let Some(month) = month(tok(i + 1)).filter(|_| t.parse::<u32>().is_ok()) {
            // "20 dec", "20 december 2027"
            let day: u32 = t.parse().unwrap();
            let year = tok(i + 2).parse::<i32>().ok().filter(|y| *y > 1900);
            p.date = month_day(today, month, day, year);
            p.exact_date = true;
            i += if year.is_some() { 3 } else { 2 };
            continue;
        } else if let Ok(d) = NaiveDate::parse_from_str(t, "%Y-%m-%d") {
            p.date = Some(d);
            p.exact_date = true;
        } else if let Some(period) = period(t) {
            p.period = Some(period);
            if t == "midnight" {
                p.clock = Some(Clock {
                    hour: 0,
                    minute: 0,
                    pm: Some(false),
                    zero_padded: false,
                });
            }
        } else if let Some((clock, used)) = spoken_clock(&words, i) {
            p.clock = Some(clock);
            i += used;
            continue;
        } else if words[i].text != t {
            // "3rd" is not a time.
        } else if let Some((clock, used)) = parse_clock(
            t,
            tok(i + 1),
            (i > 0 && tok(i - 1) == "at")
                || tok(i + 1) == "tonight"
                || period(tok(i + 1)).is_some()
                || period(tok(i + 2)).is_some(),
        ) {
            p.clock = Some(clock);
            i += used;
            continue;
        }
        i += 1;
    }
    p
}

fn is_tomorrow(t: &str) -> bool {
    matches!(
        t,
        "tomorrow" | "tmrw" | "tmr" | "tomorow" | "tommorow" | "tommorrow"
    )
}

pub(crate) fn weekday(t: &str) -> Option<Weekday> {
    Some(match t {
        "monday" | "mon" => Weekday::Mon,
        "tuesday" | "tue" | "tues" => Weekday::Tue,
        "wednesday" | "wed" => Weekday::Wed,
        "thursday" | "thu" | "thur" | "thurs" => Weekday::Thu,
        "friday" | "fri" => Weekday::Fri,
        "saturday" | "sat" => Weekday::Sat,
        "sunday" | "sun" => Weekday::Sun,
        _ => return None,
    })
}

/// Upcoming occurrence of `wd`. Today counts unless the user said "next".
fn next_weekday(today: NaiveDate, wd: Weekday, explicit_next: bool) -> NaiveDate {
    let mut ahead = (wd.num_days_from_monday() as i64
        - today.weekday().num_days_from_monday() as i64)
        .rem_euclid(7);
    if ahead == 0 && explicit_next {
        ahead = 7;
    }
    today + Duration::days(ahead)
}

pub(crate) fn month(t: &str) -> Option<u32> {
    const NAMES: [&str; 12] = [
        "january",
        "february",
        "march",
        "april",
        "may",
        "june",
        "july",
        "august",
        "september",
        "october",
        "november",
        "december",
    ];
    if t.len() < 3 {
        return None;
    }
    let t = if t == "sept" { "sep" } else { t };
    NAMES
        .iter()
        .position(|name| *name == t || (t.len() == 3 && name.starts_with(t)))
        .map(|idx| idx as u32 + 1)
}

/// A month/day with no year means the next time that date comes around.
fn month_day(today: NaiveDate, month: u32, day: u32, year: Option<i32>) -> Option<NaiveDate> {
    if let Some(y) = year {
        return NaiveDate::from_ymd_opt(y, month, day);
    }
    let this_year = NaiveDate::from_ymd_opt(today.year(), month, day)?;
    if this_year >= today {
        Some(this_year)
    } else {
        NaiveDate::from_ymd_opt(today.year() + 1, month, day)
    }
}

pub(crate) fn period(t: &str) -> Option<Period> {
    Some(match t {
        "morning" => Period::Morning,
        "noon" | "midday" | "lunch" | "lunchtime" => Period::Noon,
        "afternoon" => Period::Afternoon,
        "evening" => Period::Evening,
        "night" | "midnight" => Period::Night,
        _ => return None,
    })
}

/// Parses "3pm", "3:30pm", "3 pm", "15:30", and a bare "3" when the context
/// makes it a time ("at 3", "7 tonight").
/// Returns the clock and how many tokens were consumed.
fn parse_clock(t: &str, next: &str, bare_ok: bool) -> Option<(Clock, usize)> {
    let (body, mut pm, mut used) = if let Some(b) = t.strip_suffix("pm") {
        (b, Some(true), 1)
    } else if let Some(b) = t.strip_suffix("am") {
        (b, Some(false), 1)
    } else {
        (t, None, 1)
    };
    if pm.is_none() {
        match next {
            "pm" => (pm, used) = (Some(true), 2),
            "am" => (pm, used) = (Some(false), 2),
            _ => {}
        }
    }
    let (h, m) = match body.split_once(':') {
        Some((h, m)) => (h.parse::<u32>().ok()?, m.parse::<u32>().ok()?),
        None => (body.parse::<u32>().ok()?, 0),
    };
    let has_colon = body.contains(':');
    if pm.is_none() && !has_colon && !bare_ok {
        return None; // a bare number is not a time ("2 tasks")
    }
    let max_hour = if pm.is_some() { 12 } else { 23 };
    if !(0..=max_hour).contains(&h) || m > 59 || (pm.is_some() && h == 0) {
        return None;
    }
    // "oclock" after a number is filler.
    if next == "oclock" {
        used = 2;
    }
    Some((
        Clock {
            hour: h,
            minute: m,
            pm,
            zero_padded: body.starts_with('0'),
        },
        used,
    ))
}

/// "one" to "twelve".
fn hour_word(t: &str) -> Option<u32> {
    const HOURS: [&str; 12] = [
        "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten", "eleven",
        "twelve",
    ];
    HOURS.iter().position(|w| *w == t).map(|i| i as u32 + 1)
}

/// A time in words, as speech recognition may write it: "at one", "at seven
/// thirty", "one pm". Not "look at one of them" or "two tasks".
fn spoken_clock(words: &[Word], i: usize) -> Option<(Clock, usize)> {
    let text = |i: usize| words.get(i).map_or("", |w| w.text.as_str());
    let hour = hour_word(text(i))?;
    let minute = match text(i + 1) {
        "fifteen" => 15,
        "thirty" => 30,
        "forty-five" => 45,
        _ => 0,
    };
    let end = i + 1 + (minute > 0) as usize;
    let next = text(end);
    let pm = match next {
        "pm" => Some(true),
        "am" => Some(false),
        _ => None,
    };
    let said_so = pm.is_some() || next == "oclock";
    let at = i > 0 && text(i - 1) == "at";
    let over = words[end - 1].ends
        || matches!(
            next,
            "" | "on" | "in" | "to" | "and" | "for" | "every" | "this" | "next" | "please"
        )
        || matches!(next, "later" | "sharp" | "today" | "tonight")
        || is_tomorrow(next)
        || weekday(next).is_some()
        || month(next).is_some();
    if !(said_so || at && (over || minute > 0)) {
        return None;
    }
    let clock = Clock {
        hour,
        minute,
        pm,
        zero_padded: false,
    };
    Some((clock, end + said_so as usize - i))
}

fn parse_offset(rest: &[String]) -> Option<(Duration, usize)> {
    let word = |i: usize| rest.get(i).map(String::as_str).unwrap_or("");
    if word(0) == "half"
        && matches!(word(1), "an" | "a")
        && unit(word(2)) == Some(Duration::hours(1))
    {
        return Some((Duration::minutes(30), 3));
    }
    let n: i64 = match word(0) {
        "a" | "an" | "one" => 1,
        "two" => 2,
        "three" => 3,
        "four" => 4,
        "five" => 5,
        "ten" => 10,
        "fifteen" => 15,
        "twenty" => 20,
        "thirty" => 30,
        w => w.parse().ok()?,
    };
    let u = unit(word(1))?;
    Some((u * n as i32, 2))
}

fn unit(w: &str) -> Option<Duration> {
    Some(match w {
        "min" | "mins" | "minute" | "minutes" => Duration::minutes(1),
        "h" | "hr" | "hrs" | "hour" | "hours" => Duration::hours(1),
        "day" | "days" => Duration::days(1),
        "week" | "weeks" => Duration::weeks(1),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // Sunday 2026-12-13 10:55
    fn now() -> NaiveDateTime {
        NaiveDateTime::parse_from_str("2026-12-13 10:55", FORMAT).unwrap()
    }

    fn r(s: &str) -> String {
        resolve(s, now()).unwrap().format(FORMAT).to_string()
    }

    #[test]
    fn relative_days_and_periods() {
        assert_eq!(r("tomorrow morning"), "2026-12-14 09:00");
        assert_eq!(
            r("remind me tomorrow morning to call the dentist"),
            "2026-12-14 09:00"
        );
        assert_eq!(r("tomorrow"), "2026-12-14 09:00");
        assert_eq!(r("tonight"), "2026-12-13 20:00");
        assert_eq!(r("this evening"), "2026-12-13 18:00");
        assert_eq!(r("day after tomorrow at noon"), "2026-12-15 12:00");
        assert_eq!(r("next week"), "2026-12-20 09:00");
    }

    #[test]
    fn times_in_words() {
        for (said, meant) in [
            ("later today at one.", "2026-12-13 13:00"),
            ("tomorrow at nine", "2026-12-14 09:00"),
            ("at seven thirty tomorrow", "2026-12-14 19:30"),
            ("one pm tomorrow", "2026-12-14 13:00"),
            ("at eight o'clock tomorrow", "2026-12-14 08:00"),
            ("tomorrow at six to feed Jax", "2026-12-14 18:00"),
            // Not times.
            ("look at one of the houses tomorrow", "2026-12-14 09:00"),
            ("buy two tickets tomorrow", "2026-12-14 09:00"),
            ("in two hours", "2026-12-13 12:55"),
        ] {
            assert_eq!(r(said), meant, "{said}");
        }
    }

    #[test]
    fn clock_times() {
        assert_eq!(r("tomorrow at 3pm"), "2026-12-14 15:00");
        assert_eq!(r("tomorrow at 3:30 p.m."), "2026-12-14 15:30");
        assert_eq!(r("tomorrow evening at 7"), "2026-12-14 19:00");
        assert_eq!(r("at 3"), "2026-12-13 15:00");
        assert_eq!(r("7 tonight"), "2026-12-13 19:00");
        assert_eq!(
            r("remind me at 7 tonight to take out the trash"),
            "2026-12-13 19:00"
        );
        assert_eq!(r("8 tomorrow morning"), "2026-12-14 08:00");
        assert_eq!(r("15:45"), "2026-12-13 15:45");
        assert_eq!(r("at 9am"), "2026-12-14 09:00"); // already past today
        assert_eq!(r("12am tomorrow"), "2026-12-14 00:00");
        assert_eq!(r("midnight"), "2026-12-14 00:00");
    }

    #[test]
    fn weekdays_and_dates() {
        assert_eq!(r("friday"), "2026-12-18 09:00");
        assert_eq!(r("next friday 5pm"), "2026-12-18 17:00");
        assert_eq!(r("sunday at 5pm"), "2026-12-13 17:00");
        assert_eq!(r("next sunday"), "2026-12-20 09:00");
        assert_eq!(r("dec 20th at 10am"), "2026-12-20 10:00");
        assert_eq!(r("3 january"), "2027-01-03 09:00");
        assert_eq!(r("march 5 2027 afternoon"), "2027-03-05 14:00");
        assert_eq!(r("2026-12-24"), "2026-12-24 09:00");
        assert_eq!(r("2026-12-24 18:30"), "2026-12-24 18:30");
    }

    #[test]
    fn a_day_without_its_month_is_the_next_one() {
        // Now is Sunday Dec 13, 10:55.
        for (phrase, expect) in [
            ("the 14th at 10:30", "2026-12-14 10:30"),
            (
                "Move the vet appointment to the 14th at 10:30.",
                "2026-12-14 10:30",
            ),
            ("on the 5th", "2027-01-05 09:00"),
            ("14th at 3", "2026-12-14 15:00"),
            ("on the 14th in the evening", "2026-12-14 18:00"),
            ("on the 14th evening", "2026-12-14 18:00"),
            ("On the 14th, call Sam", "2026-12-14 09:00"),
            ("by the twenty-first", "2026-12-21 09:00"),
            ("on the twenty first at noon", "2026-12-21 12:00"),
            ("pay rent on the first", "2027-01-01 09:00"),
            ("the first of next month", "2027-01-01 09:00"),
            ("the 20th of next month at 5pm", "2027-01-20 17:00"),
            // Today, unless the time has passed.
            ("on the 13th at 5pm", "2026-12-13 17:00"),
            ("on the 13th at 9am", "2027-01-13 09:00"),
            // The last day mentioned counts.
            ("move it from the 14th to the 16th", "2026-12-16 09:00"),
            ("move it from the 14th to friday", "2026-12-18 09:00"),
            ("friday the 18th at 2pm", "2026-12-18 14:00"),
            ("on the 18th, friday", "2026-12-18 09:00"),
            // With its month.
            ("the 14th of january", "2027-01-14 09:00"),
            ("january the 14th at 2pm", "2027-01-14 14:00"),
            ("the first of march 2028", "2028-03-01 09:00"),
        ] {
            assert_eq!(r(phrase), expect, "{phrase}");
        }
        let at = |s| NaiveDateTime::parse_from_str(s, FORMAT).unwrap();
        let february = at("2027-02-10 08:00");
        assert_eq!(
            resolve("on the 31st", february).unwrap(),
            at("2027-03-31 09:00"),
            "february has none"
        );
        assert_eq!(
            resolve_day("what's on the 13th?", now()).unwrap(),
            now().date()
        );
        assert_eq!(unclear("on the 13th at 9am", now()), None);
    }

    #[test]
    fn other_ordinals_are_not_days() {
        for phrase in [
            "clean the 3rd floor",
            "write the first draft",
            "send the 2nd invoice",
            "the first one",
            "ask the second of them",
            "buy 14 eggs",
            "meet at 3rd street",
        ] {
            assert!(resolve(phrase, now()).is_err(), "{phrase}");
        }
        assert_eq!(r("send the 2nd invoice tomorrow"), "2026-12-14 09:00");
        assert_eq!(r("clean the 3rd floor at 5"), "2026-12-13 17:00");
    }

    #[test]
    fn offsets() {
        assert_eq!(r("in 2 hours"), "2026-12-13 12:55");
        assert_eq!(r("in half an hour"), "2026-12-13 11:25");
        assert_eq!(r("in an hour"), "2026-12-13 11:55");
        assert_eq!(r("in 3 days at 5pm"), "2026-12-16 17:00");
        assert_eq!(r("in 2 weeks"), "2026-12-27 10:55");
        assert_eq!(
            time_only("move it to 7pm", now()).map(|t| t.to_string()),
            Some("19:00:00".into())
        );
        assert_eq!(time_only("friday 7pm", now()), None);
        assert_eq!(time_only("in 2 hours", now()), None);
        assert_eq!(time_only("tonight", now()), None);
        // A bare time that just passed means today; longer ago, tomorrow.
        assert_eq!(r("at 10:55"), "2026-12-13 10:55");
        assert_eq!(r("10:52am"), "2026-12-13 10:52");
        assert_eq!(r("10:45am"), "2026-12-14 10:45");
        assert_eq!(r("10:45am today"), "2026-12-13 10:45");
        assert_eq!(r("2 hours from now"), "2026-12-13 12:55");
        assert_eq!(r("push it 30 minutes later"), "2026-12-13 11:25");
        assert_eq!(r("snooze that for 2 hours"), "2026-12-13 12:55");
        // A duration next to a real due time is just a duration.
        assert_eq!(r("study for 2 hours tomorrow at 3pm"), "2026-12-14 15:00");
    }

    /// `unclear`'s choices, or "" if the phrase is clear.
    fn choices(phrase: &str, now: &str) -> String {
        let now = NaiveDateTime::parse_from_str(now, FORMAT).unwrap();
        unclear(phrase, now).map_or(String::new(), |u| {
            let at: Vec<String> = u
                .choices
                .iter()
                .map(|c| c.at.format("%a %d %H:%M").to_string())
                .collect();
            at.join(", ")
        })
    }

    #[test]
    fn unclear_days() {
        let tue = "2026-12-22 13:05";
        for (phrase, expect) in [
            // Friday is still ahead this week; Monday isn't.
            ("next friday at 2pm", "Fri 25 14:00, Fri 01 14:00"),
            ("dentist next sunday", "Sun 27 09:00, Sun 03 09:00"),
            ("next monday", ""),
            ("next tuesday", ""),
            ("friday at 2pm", ""),
            ("this friday", ""),
            ("next friday dec 25", ""),
            ("next week", ""),
            // Today's name.
            ("tuesday at 5pm", "Tue 22 17:00, Tue 29 17:00"),
            ("tuesday", "Tue 22 14:15, Tue 22 18:00, Tue 29 09:00"),
            ("tuesday at 9am", ""),
            ("this tuesday at 5pm", ""),
        ] {
            assert_eq!(choices(phrase, tue), expect, "{phrase}");
        }
        // On a Saturday, next Friday can only be the coming one.
        assert_eq!(choices("next friday", "2026-12-26 10:00"), "");
        let at = |s| NaiveDateTime::parse_from_str(s, FORMAT).unwrap();
        assert_eq!(
            resolve("tuesday at 9am", at(tue)).unwrap(),
            at("2026-12-29 09:00")
        );
    }

    #[test]
    fn unclear_times() {
        let one = "2026-12-22 13:05";
        for (phrase, expect) in [
            ("today", "Tue 22 14:15, Tue 22 18:00, Wed 23 09:00"),
            ("today at 9", "Tue 22 21:00, Wed 23 09:00"),
            ("today at 9am", "Wed 23 09:00"),
            ("today at 09:00", "Wed 23 09:00"),
            ("today at 3", ""),
            ("today at 13:03", ""),
            ("at 9", "Tue 22 21:00, Wed 23 09:00"),
            ("at 9am", ""),
            ("at 09:30", ""),
            ("9 tonight", ""),
            ("at 3", ""),
            ("at noon", ""),
            ("tomorrow at 9", ""),
            ("in 2 hours", ""),
            ("2026-12-22 09:00", ""),
            ("call the dentist", ""),
        ] {
            assert_eq!(choices(phrase, one), expect, "{phrase}");
        }
        assert_eq!(
            choices("at 9", "2026-12-22 08:00"),
            "",
            "9am is still ahead"
        );
        assert_eq!(choices("at 9", "2026-12-22 21:30"), "", "both have passed");
        assert_eq!(choices("today", "2026-12-22 08:00"), "");
        assert_eq!(
            choices("tonight", "2026-12-22 21:00"),
            "Tue 22 22:00, Wed 23 20:00"
        );
        assert_eq!(choices("today", "2026-12-22 23:30"), "Wed 23 09:00");
    }

    #[test]
    fn answers() {
        let now = NaiveDateTime::parse_from_str("2026-12-22 13:05", FORMAT).unwrap();
        let say = |question: &str, text: &str| {
            let q = unclear(question, now).unwrap();
            match answer(&q, text, now) {
                Answer::Picked(at) => at.format("%a %d %H:%M").to_string(),
                Answer::Unclear(u) => u.ask,
                Answer::AskAgain => "again".into(),
                Answer::Other => "other".into(),
            }
        };
        for (text, expect) in [
            ("this one", "Fri 25 14:00"),
            ("the first", "Fri 25 14:00"),
            ("this friday", "Fri 25 14:00"),
            ("the 25th", "Fri 25 14:00"),
            ("next week", "Fri 01 14:00"),
            ("Jan 1st", "Fri 01 14:00"),
            ("the second one", "Fri 01 14:00"),
            // Something else entirely, keeping 14:00 unless a time is given.
            ("jan 8", "Fri 08 14:00"),
            ("tomorrow", "Wed 23 14:00"),
            ("actually tomorrow at 4pm", "Wed 23 16:00"),
            ("yes", "again"),
            ("5pm", "again"),
            ("add milk tomorrow", "other"),
            ("what's on friday?", "other"),
        ] {
            assert_eq!(say("next friday at 2pm", text), expect, "{text}");
        }
        for (text, expect) in [
            ("tonight", "Tue 22 21:00"),
            ("9pm", "Tue 22 21:00"),
            ("pm", "Tue 22 21:00"),
            ("9", "This evening or tomorrow morning?"),
            ("tomorrow", "Wed 23 09:00"),
            ("tomorrow morning", "Wed 23 09:00"),
            ("tomorrow evening", "Wed 23 18:00"),
            ("in 2 hours", "Tue 22 15:05"),
        ] {
            assert_eq!(say("at 9", text), expect, "{text}");
        }
        assert_eq!(say("today at 9am", "yes"), "Wed 23 09:00");
        assert_eq!(say("today", "this evening"), "Tue 22 18:00");
        assert_eq!(say("today", "at 4"), "Tue 22 16:00");
    }

    #[test]
    fn garbage_is_an_error() {
        assert!(resolve("call the dentist", now()).is_err());
        assert!(resolve("buy 2 apples", now()).is_err());
    }
}
