//! Which tasks need alerting right now, what to say about them, and when a
//! channel should push a new notification.
//!
//! Alert state is derived, never stored: a task alerts exactly while it is
//! open, has a due time, and that time has arrived. Completing, deleting, or
//! moving it into the future therefore stops its alerts with no bookkeeping,
//! and reopening it (or moving it into the past) starts them again. Every
//! interface calls this rather than re-deriving the rule.
//!
//! Events are also announced ahead of time (`upcoming`), with the same state in
//! the same place: their minutes are negative.
//!
//! The text is plain; interfaces add their own styling based on `tier`.

use anyhow::{Result, bail};
use chrono::{Duration, NaiveDateTime, NaiveTime};
use serde::{Deserialize, Serialize};

use crate::category::Category;
use crate::db::{Db, Filter, Task};
use crate::timeparse::FORMAT;

#[derive(Debug, Clone)]
pub struct Overdue {
    pub task: Task,
    /// Whole minutes since the due time; 0 means "due this minute", and less
    /// that it is still to come.
    pub minutes: i64,
}

/// Open tasks whose due time is at or before `now`, most overdue first.
pub fn overdue(db: &Db, now: NaiveDateTime) -> Result<Vec<Overdue>> {
    let mut tasks = open(db, now, None)?;
    tasks.retain(|o| o.minutes >= 0);
    Ok(tasks)
}

/// Open events still to come, soonest first. They are not overdue: nothing
/// counts them as such, and `early_point` says when to mention them.
pub fn upcoming(db: &Db, now: NaiveDateTime) -> Result<Vec<Overdue>> {
    let mut tasks = open(db, now, Some(Category::Events))?;
    tasks.retain(|o| o.minutes < 0);
    Ok(tasks)
}

fn open(db: &Db, now: NaiveDateTime, category: Option<Category>) -> Result<Vec<Overdue>> {
    let open = db.list(&Filter {
        status: Some("open".into()),
        category,
        ..Default::default()
    })?;
    let mut due: Vec<Overdue> = open
        .into_iter()
        .filter_map(|task| {
            let at = NaiveDateTime::parse_from_str(task.due_at.as_deref()?, FORMAT).ok()?;
            // Rounded down, before the due time too.
            let minutes = (now - at).num_seconds().div_euclid(60);
            Some(Overdue { task, minutes })
        })
        .collect();
    due.sort_by_key(|o| std::cmp::Reverse(o.minutes));
    Ok(due)
}

/// An alert ready to show: what any interface needs to render it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Alert {
    pub task_id: i64,
    pub title: String,
    pub due_at: String,
    pub minutes: i64,
    /// 0 (gentle) to 3 (alarm); interfaces map it to colour or emphasis.
    pub tier: u8,
    /// "⏰ #3 Walk Jax · due 13:00 · 2h 6m late"
    pub headline: String,
    /// The snarky sentence.
    pub message: String,
    /// A repeating task (the apps add a Skip button).
    #[serde(default)]
    pub repeats: bool,
    /// Which icon the apps show.
    #[serde(default)]
    pub category: Category,
    /// When the task was last changed, for `early_point`.
    #[serde(skip)]
    pub changed_at: String,
}

impl Alert {
    pub fn new(o: &Overdue) -> Self {
        let t = &o.task;
        let due_at = t.due_at.clone().unwrap_or_default();
        let due = due_at.get(11..).unwrap_or_default();
        if o.minutes < 0 {
            let when = coming_up(&due_at, o.minutes);
            return Alert {
                task_id: t.id,
                title: t.title.clone(),
                headline: format!("🗓️ #{} {}", t.id, t.title),
                due_at,
                minutes: o.minutes,
                tier: 0,
                message: format!("Coming up {when}"),
                repeats: t.repeat.is_some(),
                category: t.category,
                changed_at: t.updated_at.clone(),
            };
        }
        let late = if o.minutes == 0 {
            "due now".to_string()
        } else {
            format!("{} late", ago(o.minutes))
        };
        let (tier, message) = message(&t.title, o.minutes);
        Alert {
            task_id: t.id,
            title: t.title.clone(),
            headline: format!("⏰ #{} {} · due {due} · {late}", t.id, t.title),
            due_at,
            minutes: o.minutes,
            tier,
            message,
            repeats: t.repeat.is_some(),
            category: t.category,
            changed_at: t.updated_at.clone(),
        }
    }

    /// Whether it announces an event, rather than nags.
    pub fn is_early(&self) -> bool {
        self.minutes < 0
    }
}

/// "in 1 hour, at 19:00", "tomorrow at 19:00".
fn coming_up(due_at: &str, minutes: i64) -> String {
    let Ok(due) = NaiveDateTime::parse_from_str(due_at, FORMAT) else {
        return format!("at {due_at}");
    };
    let time = due.format("%H:%M");
    let today = (due + Duration::minutes(minutes)).date();
    match (-minutes, (due.date() - today).num_days()) {
        (60, _) => format!("in 1 hour, at {time}"),
        (..180, _) => format!("in {}, at {time}", ago(-minutes)),
        (_, 0) => format!("today at {time}"),
        (_, 1) => format!("tomorrow at {time}"),
        _ => format!("{}", due.format("%a, %b %-d, at %H:%M")),
    }
}

/// Which announcement of an event is the latest one due by now, as (negative)
/// minutes from its start. `before` has how many minutes ahead they go out.
///
/// One that would fall in quiet hours goes out just before those begin: after
/// them could be too late. One whose time had passed when the event was added,
/// or last changed, is not made up for.
pub fn early_point(a: &Alert, before: &[i64], quiet: Option<QuietHours>) -> Option<i64> {
    let due = NaiveDateTime::parse_from_str(&a.due_at, FORMAT).ok()?;
    let now = due + Duration::minutes(a.minutes);
    before
        .iter()
        .filter_map(|&b| {
            let at = due - Duration::minutes(b);
            let at = quiet.map_or(at, |q| q.avoid(at));
            let known = a.changed_at < at.format(FORMAT).to_string();
            (b > 0 && at <= now && known).then_some(-b)
        })
        .max()
}

/// Picks a message for how overdue the task is. Messages rotate minute by
/// minute within a band so repeated reminders don't say the same thing.
pub fn message(title: &str, minutes: i64) -> (u8, String) {
    let t = format!("\"{title}\"");
    let late = ago(minutes);
    let n = minutes + 1; // one reminder per minute, counting the first
    let days = minutes / 1440;
    let (tier, options): (u8, Vec<String>) = match minutes {
        0 => (
            0,
            vec![format!("It's time: {t}."), format!("{t} is due right now.")],
        ),
        1..5 => (
            0,
            vec![
                format!("Friendly reminder: {t} was due {late} ago."),
                format!("{t} is waiting for you."),
                format!("Just checking in on {t}."),
            ],
        ),
        5..15 => (
            0,
            vec![
                format!("Still not done: {t}. Just saying."),
                format!("{t} is starting to feel ignored."),
                format!("Psst. {t}. Still here. (Done? Say so. Not today? Reschedule it.)"),
            ],
        ),
        15..60 => (
            1,
            vec![
                format!("{t}, {late} overdue. Bold strategy."),
                format!("I'll keep mentioning {t} until it's done. I have nothing but time."),
                format!("{t}? Anyone? Anyone?"),
                format!("Reminder #{n} about {t}. Yes, I'm counting."),
            ],
        ),
        60..180 => (
            2,
            vec![
                format!("{t} is {late} late. At this point it's a lifestyle choice."),
                format!("{t}, {late} overdue. I'm not mad, just disappointed."),
                format!("Reminder #{n} about {t}. I could do this all day. Literally."),
            ],
        ),
        180..720 => (
            2,
            vec![
                format!("{t}: {late} overdue. I've started drafting its eulogy."),
                format!(
                    "I've now reminded you {n} times about {t}. This is fine. Everything is fine."
                ),
                format!("Productivity tip: {t} works better when you actually do it."),
            ],
        ),
        720..1440 => (
            3,
            vec![
                format!("{t} was due {late} ago. It has seen things. It has aged."),
                format!("{t} has been overdue long enough to have opinions about you."),
                format!(
                    "Reminder #{n}: {t}. You can move it to tomorrow, you know. I'd stop. Probably."
                ),
            ],
        ),
        _ => (
            3,
            vec![
                format!("{t} is {late} overdue. Archaeologists have been notified."),
                format!(
                    "Day {} of reminding you about {t}. My resolve is unbroken.",
                    days + 1
                ),
                format!("{t} has been overdue so long it now qualifies as a family tradition."),
                format!("Reminder #{n} about {t}. Historians will study this."),
            ],
        ),
    };
    (
        tier,
        options[minutes.max(0) as usize % options.len()].clone(),
    )
}

/// "3 min", "2h 5m", "1 day 4h", "12 days".
pub fn ago(minutes: i64) -> String {
    let (d, h, m) = (minutes / 1440, minutes % 1440 / 60, minutes % 60);
    match (d, h) {
        (0, 0) => format!("{m} min"),
        (0, _) => format!("{h}h {m}m"),
        (1, 0) => "1 day".into(),
        (1, _) => format!("1 day {h}h"),
        (_, _) if d < 7 && h > 0 => format!("{d} days {h}h"),
        _ => format!("{d} days"),
    }
}

/// When a channel pushes a new notification, in minutes after the due time:
/// at each `push_at`, then every `then_every` after the last of them
/// (0 = never again). `[0, 10, 30, 60]` + 180 pushes at 0, 10, 30, 60, 240, 420…
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct Cadence {
    pub push_at: Vec<i64>,
    #[serde(default)]
    pub then_every: i64,
}

impl Cadence {
    /// The most recent push point at or before `minutes`, if any. A channel
    /// that has not yet pushed for this point owes one push; this is also how
    /// a restart catches up with a single message instead of a burst.
    pub fn last_point(&self, minutes: i64) -> Option<i64> {
        let last_fixed = self.push_at.iter().copied().filter(|&p| p <= minutes).max();
        let tail_start = self.push_at.iter().copied().max()?;
        if self.then_every > 0 && minutes > tail_start {
            let k = (minutes - tail_start) / self.then_every;
            if k > 0 {
                return Some(tail_start + k * self.then_every);
            }
        }
        last_fixed
    }

    /// True exactly at a push point.
    pub fn is_push(&self, minutes: i64) -> bool {
        self.last_point(minutes) == Some(minutes)
    }
}

/// A daily window like "22:00-08:00" during which nothing is pushed.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QuietHours {
    start: NaiveTime,
    end: NaiveTime,
}

impl QuietHours {
    /// Parses "HH:MM-HH:MM"; an empty string means no quiet hours.
    pub fn parse(s: &str) -> Result<Option<Self>> {
        let s = s.trim();
        if s.is_empty() {
            return Ok(None);
        }
        let Some((a, b)) = s.split_once('-') else {
            bail!("quiet_hours must look like \"22:00-08:00\", got {s:?}");
        };
        let t = |x: &str| {
            NaiveTime::parse_from_str(x.trim(), "%H:%M")
                .map_err(|_| anyhow::anyhow!("bad time {x:?} in quiet_hours {s:?}"))
        };
        Ok(Some(QuietHours {
            start: t(a)?,
            end: t(b)?,
        }))
    }

    /// `t`, or the last minute before these hours if it falls in them.
    fn avoid(&self, t: NaiveDateTime) -> NaiveDateTime {
        if !self.contains(t) {
            return t;
        }
        let began = t.date().and_time(self.start);
        let began = if began > t {
            began - Duration::days(1)
        } else {
            began
        };
        began - Duration::minutes(1)
    }

    pub fn contains(&self, now: NaiveDateTime) -> bool {
        let t = now.time();
        if self.start <= self.end {
            self.start <= t && t < self.end
        } else {
            t >= self.start || t < self.end // wraps past midnight
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(s, FORMAT).unwrap()
    }

    #[test]
    fn alerts_follow_the_rules() {
        let db = Db::open(":memory:").unwrap();
        db.add("due now", Some("2026-12-13 13:00"), None).unwrap();
        db.add("long overdue", Some("2026-12-12 09:00"), None)
            .unwrap();
        db.add("future", Some("2026-12-13 13:01"), None).unwrap();
        db.add("undated", None, None).unwrap();
        let mut done = db.add("done", Some("2026-12-13 08:00"), None).unwrap();
        done.status = "done".into();
        db.save(&done).unwrap();

        // Exactly at the due time counts (seconds into the minute too); no early warning.
        let now = at("2026-12-13 13:00") + chrono::Duration::seconds(30);
        let titles: Vec<(String, i64)> = overdue(&db, now)
            .unwrap()
            .into_iter()
            .map(|o| (o.task.title, o.minutes))
            .collect();
        assert_eq!(
            titles,
            vec![("long overdue".into(), 1680), ("due now".into(), 0)]
        );

        // Moving a task into the future silences it; moving it back revives it.
        let mut t = db.get(1).unwrap();
        t.due_at = Some("2026-12-13 14:00".into());
        db.save(&t).unwrap();
        assert_eq!(overdue(&db, now).unwrap().len(), 1);
        assert_eq!(overdue(&db, at("2026-12-13 14:00")).unwrap().len(), 3);
    }

    #[test]
    fn headline_and_text() {
        let db = Db::open(":memory:").unwrap();
        db.add("Walk Jax", Some("2026-12-13 13:00"), None).unwrap();
        let o = &overdue(&db, at("2026-12-13 15:06")).unwrap()[0];
        let a = Alert::new(o);
        assert_eq!(a.headline, "⏰ #1 Walk Jax · due 13:00 · 2h 6m late");
        assert_eq!(a.tier, 2);
        assert!(a.message.contains("Walk Jax"));
    }

    /// Every announcement of an event, as (when, text), from two days before
    /// until it starts.
    fn announced(due: &str, changed: &str, quiet: &str) -> Vec<(String, String)> {
        let quiet = QuietHours::parse(quiet).unwrap();
        let mut last = None;
        let mut out = Vec::new();
        for minutes in -3 * 1440..0 {
            let task = Task {
                due_at: Some(due.into()),
                updated_at: changed.into(),
                ..Task::default()
            };
            let a = Alert::new(&Overdue { task, minutes });
            let point = early_point(&a, &[1440, 60], quiet);
            if point > last {
                last = point;
                let now = at(due) + Duration::minutes(minutes);
                out.push((now.format("%a %H:%M").to_string(), a.message));
            }
        }
        out
    }

    #[test]
    fn events_are_announced_ahead() {
        let long_ago = "2026-12-01 09:00";
        let said = |due, changed, quiet| {
            let all = announced(due, changed, quiet);
            let all: Vec<String> = all.iter().map(|(t, m)| format!("{t} {m}")).collect();
            all.join("; ")
        };
        let night = "22:00-08:00";
        let both = "Tue 19:00 Coming up tomorrow at 19:00; Wed 18:00 Coming up in 1 hour, at 19:00";
        assert_eq!(said("2026-12-16 19:00", long_ago, night), both);
        // Not in the night, but the evening before.
        assert_eq!(
            said("2026-12-16 07:00", long_ago, night),
            "Mon 21:59 Coming up Wed, Dec 16, at 07:00; Tue 21:59 Coming up tomorrow at 07:00"
        );
        assert_eq!(
            said("2026-12-16 23:30", long_ago, night),
            "Tue 21:59 Coming up tomorrow at 23:30; Wed 21:59 Coming up in 1h 31m, at 23:30"
        );
        // Added or moved three hours ahead, and half an hour ahead.
        assert_eq!(
            said("2026-12-16 19:00", "2026-12-16 16:00", night),
            "Wed 18:00 Coming up in 1 hour, at 19:00"
        );
        assert_eq!(said("2026-12-16 19:00", "2026-12-16 18:30", night), "");
    }

    #[test]
    fn only_events_are_upcoming() {
        let db = Db::open(":memory:").unwrap();
        for (title, category) in [("Trash", Category::House), ("Dinner", Category::Events)] {
            let mut t = db.add(title, Some("2026-12-16 19:00"), None).unwrap();
            t.category = category;
            db.save(&t).unwrap();
        }
        let now = at("2026-12-16 18:00") + Duration::seconds(30);
        let soon = upcoming(&db, now).unwrap();
        assert_eq!(soon.len(), 1);
        assert_eq!((soon[0].task.id, soon[0].minutes), (2, -60));
        assert!(overdue(&db, now).unwrap().is_empty());
        assert!(upcoming(&db, at("2026-12-16 19:00")).unwrap().is_empty());
        assert_eq!(overdue(&db, at("2026-12-16 19:00")).unwrap().len(), 2);
    }

    #[test]
    fn durations() {
        assert_eq!(ago(3), "3 min");
        assert_eq!(ago(125), "2h 5m");
        assert_eq!(ago(1440), "1 day");
        assert_eq!(ago(1440 + 240), "1 day 4h");
        assert_eq!(ago(3 * 1440 + 60), "3 days 1h");
        assert_eq!(ago(12 * 1440 + 60), "12 days");
    }

    #[test]
    fn snark_escalates_and_rotates() {
        let tier = |m| message("Walk Jax", m).0;
        assert_eq!(tier(0), 0);
        assert_eq!(tier(30), 1);
        assert_eq!(tier(90), 2);
        assert_eq!(tier(2000), 3);
        // Consecutive minutes in a band say different things.
        assert_ne!(message("Walk Jax", 20).1, message("Walk Jax", 21).1);
        // Every band mentions the task.
        for m in [0, 2, 7, 20, 100, 300, 800, 5000] {
            assert!(message("Walk Jax", m).1.contains("Walk Jax"), "minute {m}");
        }
    }

    #[test]
    fn cadence_points() {
        let c = Cadence {
            push_at: vec![0, 10, 30, 60],
            then_every: 180,
        };
        let pushes: Vec<i64> = (0..500).filter(|&m| c.is_push(m)).collect();
        assert_eq!(pushes, vec![0, 10, 30, 60, 240, 420]);
        assert_eq!(c.last_point(25), Some(10));
        assert_eq!(c.last_point(239), Some(60));
        assert_eq!(c.last_point(300), Some(240));

        let every_minute = Cadence {
            push_at: vec![0],
            then_every: 1,
        };
        assert!((0..100).all(|m| every_minute.is_push(m)));

        let once = Cadence {
            push_at: vec![0],
            then_every: 0,
        };
        assert_eq!(once.last_point(500), Some(0));
        assert!(!once.is_push(5));
    }

    #[test]
    fn quiet_hours_wrap_midnight() {
        let q = QuietHours::parse("22:00-08:00").unwrap().unwrap();
        assert!(q.contains(at("2026-12-13 23:30")));
        assert!(q.contains(at("2026-12-14 07:59")));
        assert!(!q.contains(at("2026-12-14 08:00")));
        assert!(!q.contains(at("2026-12-14 12:00")));
        let day = QuietHours::parse("12:00-13:00").unwrap().unwrap();
        assert!(day.contains(at("2026-12-14 12:30")));
        assert!(QuietHours::parse("").unwrap().is_none());
        assert!(QuietHours::parse("10pm").is_err());
    }
}
