//! One day or week at a glance. Used for "what do I have today?" and "this
//! week?", and for the morning's and Sunday evening's summaries, so that they
//! always agree.
//!
//! Like alerts, this is derived from the database each time. "Done today"
//! means tasks *due* today that are finished, not everything ticked off today.

use anyhow::Result;
use chrono::{Duration, NaiveDate, NaiveDateTime, NaiveTime};

use crate::alerts::{ago, overdue};
use crate::category::Category;
use crate::db::{Db, Filter, Task};
use crate::timeparse::FORMAT;

#[derive(Debug)]
pub struct Agenda {
    now: NaiveDateTime,
    /// Open and due later today, soonest first.
    pub ahead: Vec<Task>,
    /// Open and past due, oldest first (from today or before).
    pub overdue: Vec<Task>,
    /// Due today and finished: the task, its due time, "done" or "skipped".
    pub over: Vec<(Task, String, String)>,
    pub undated: Vec<Task>,
}

impl Agenda {
    pub fn today(db: &Db, now: NaiveDateTime) -> Result<Agenda> {
        let today = now.date();
        let on = |status: &str, day| {
            db.list(&Filter {
                status: Some(status.into()),
                day,
                ..Default::default()
            })
        };
        let overdue: Vec<Task> = overdue(db, now)?.into_iter().map(|o| o.task).collect();

        let mut ahead = on("open", Some(today))?;
        ahead.retain(|t| !overdue.iter().any(|o| o.id == t.id));
        // Yesterday's daily task may still be open with today's yet to come.
        ahead.extend(db.repeats_on(today)?);
        let now_key = now.format(FORMAT).to_string();
        ahead.retain(|t| t.due_at.as_ref().is_some_and(|d| *d > now_key));
        ahead.sort_by(|a, b| a.due_at.cmp(&b.due_at));

        // Repeating tasks record finished occurrences; one-off tasks are
        // simply marked done.
        let prefix = today.to_string();
        let mut over = Vec::new();
        for (id, past) in db.history()? {
            for o in past {
                if o.due_at.starts_with(&prefix) && o.outcome != "missed" {
                    over.push((db.get(id)?, o.due_at, o.outcome));
                }
            }
        }
        for t in on("done", Some(today))? {
            if !over.iter().any(|(o, ..)| o.id == t.id) {
                let due = t.due_at.clone().unwrap_or_default();
                over.push((t, due, "done".into()));
            }
        }
        over.sort_by(|a, b| (&a.1, a.0.id).cmp(&(&b.1, b.0.id)));

        let mut undated = on("open", None)?;
        undated.retain(|t| t.due_at.is_none());
        Ok(Agenda {
            now,
            ahead,
            overdue,
            over,
            undated,
        })
    }

    /// Only the tasks of one type.
    pub fn only(mut self, category: Category) -> Self {
        let fits = |t: &Task| t.category == category;
        for tasks in [&mut self.ahead, &mut self.overdue, &mut self.undated] {
            tasks.retain(fits);
        }
        self.over.retain(|(t, ..)| fits(t));
        self
    }

    /// Open tasks this lists for today (to come and overdue).
    pub fn open_count(&self) -> usize {
        self.ahead.len() + self.overdue.len()
    }

    /// The answer to "what do I have today?" / "what's left today?".
    pub fn text(&self) -> String {
        let mut sections = Vec::new();
        if self.ahead.is_empty() {
            sections.push("Nothing more due today.".to_string());
        } else {
            let lines = self.ahead.iter().map(|t| {
                let due = t.due_at.as_deref().unwrap_or_default();
                format!("{} {}", clock(due), name(t))
            });
            sections.push(section("Still to come today", lines));
        }
        if !self.overdue.is_empty() {
            let lines = self.overdue.iter().map(|t| {
                let due = t.due_at.as_deref().unwrap_or_default();
                format!("{} — due {}", name(t), when(due, self.now))
            });
            sections.push(section("Overdue", lines));
        }
        if !self.over.is_empty() {
            let lines = self
                .over
                .iter()
                .map(|(t, due, outcome)| format!("{} {} — {outcome}", clock(due), name(t)));
            sections.push(section("Finished", lines));
        }
        sections.join("\n\n")
    }

    /// The morning's notification.
    pub fn summary(&self) -> Summary {
        let day = self.now.format("%A");
        let mut lines = overdue_line(&self.overdue);
        let time = |t: &Task| clock(t.due_at.as_deref().unwrap_or_default()).to_string();
        lines.extend(by_type(
            &self.ahead,
            |t| t.category,
            |t| format!("{} {}", time(t), t.title),
        ));
        if self.ahead.is_empty() {
            lines.push("Nothing more due today.".into());
        }
        if !self.undated.is_empty() {
            lines.push(format!("No date: {}", self.undated.len()));
        }
        Summary {
            title: format!("☀️ {day}: {}", count(self.ahead.len(), self.overdue.len())),
            body: lines.join("\n"),
        }
    }
}

/// A notification with many tasks in it, grouped by type.
#[derive(Debug, PartialEq)]
pub struct Summary {
    pub title: String,
    pub body: String,
}

/// Monday to Sunday, or what is left of it.
#[derive(Debug)]
pub struct Week {
    title: &'static str,
    /// Only for the week we are in.
    pub overdue: Vec<Task>,
    /// Tasks, and when each is due that week. Soonest first.
    pub ahead: Vec<(Task, Vec<NaiveDateTime>)>,
}

impl Week {
    pub fn starting(db: &Db, monday: NaiveDate, now: NaiveDateTime) -> Result<Week> {
        let this = monday <= now.date();
        let end = monday.and_time(NaiveTime::MIN) + Duration::days(7) - Duration::minutes(1);
        // The last moment that is too early.
        let before = (monday.and_time(NaiveTime::MIN) - Duration::minutes(1)).max(now);
        let mut ahead = Vec::new();
        for t in db.list(&Filter {
            status: Some("open".into()),
            ..Default::default()
        })? {
            let due = t.due_at.as_deref();
            let Some(due) = due.and_then(|d| NaiveDateTime::parse_from_str(d, FORMAT).ok()) else {
                continue;
            };
            let mut times: Vec<NaiveDateTime> = [due]
                .into_iter()
                .filter(|d| *d > before && *d <= end)
                .collect();
            if let Some(rule) = t.rule() {
                times.extend(rule.occurrences(due.max(before), end, 7));
            }
            if !times.is_empty() {
                ahead.push((t, times));
            }
        }
        ahead.sort_by_key(|(t, times)| (times[0], t.id));
        let overdue = if this { overdue(db, now)? } else { Vec::new() };
        Ok(Week {
            title: if this { "This week" } else { "Next week" },
            overdue: overdue.into_iter().map(|o| o.task).collect(),
            ahead,
        })
    }

    /// Only the tasks of one type.
    pub fn only(mut self, category: Category) -> Self {
        self.overdue.retain(|t| t.category == category);
        self.ahead.retain(|(t, _)| t.category == category);
        self
    }

    pub fn open_count(&self) -> usize {
        self.ahead.len() + self.overdue.len()
    }

    fn title(&self) -> String {
        format!(
            "{}: {}",
            self.title,
            count(self.ahead.len(), self.overdue.len())
        )
    }

    /// The answer to "what do I have this week?", with the numbers and times
    /// needed to change something.
    pub fn text(&self, now: NaiveDateTime) -> String {
        let mut sections = vec![self.title()];
        if !self.overdue.is_empty() {
            let lines = self.overdue.iter().map(|t| {
                let due = t.due_at.as_deref().unwrap_or_default();
                format!("{} — due {}", name(t), when(due, now))
            });
            sections.push(section("⚠️ Overdue", lines));
        }
        for c in Category::ALL {
            let mut lines = self
                .ahead
                .iter()
                .filter(|(t, _)| t.category == c)
                .map(|(t, times)| {
                    let days = if is_daily(t) {
                        "Daily".into()
                    } else {
                        days(times)
                    };
                    format!("{days} {} {}", times[0].format("%H:%M"), name(t))
                })
                .peekable();
            if lines.peek().is_some() {
                sections.push(section(&format!("{} {}", c.emoji(), c.name()), lines));
            }
        }
        sections.join("\n\n")
    }

    /// Sunday evening's notification.
    pub fn summary(&self) -> Summary {
        let mut lines = overdue_line(&self.overdue);
        lines.extend(by_type(
            &self.ahead,
            |(t, _)| t.category,
            |(t, times)| {
                if is_daily(t) {
                    format!("{} daily", t.title)
                } else {
                    format!("{} {}", days(times), t.title)
                }
            },
        ));
        if self.ahead.is_empty() {
            lines.push("Nothing planned.".into());
        }
        Summary {
            title: format!("🗓️ {}", self.title()),
            body: lines.join("\n"),
        }
    }
}

fn is_daily(t: &Task) -> bool {
    t.rule()
        .is_some_and(|r| r.describe().starts_with("every day"))
}

/// "Tue, Thu"
fn days(times: &[NaiveDateTime]) -> String {
    let days: Vec<String> = times.iter().map(|t| t.format("%a").to_string()).collect();
    days.join(", ")
}

/// "4 to do, 1 overdue"
fn count(ahead: usize, overdue: usize) -> String {
    match (ahead, overdue) {
        (0, 0) => "nothing to do".into(),
        (n, 0) => format!("{n} to do"),
        (0, o) => format!("{o} overdue"),
        (n, o) => format!("{n} to do, {o} overdue"),
    }
}

fn overdue_line(tasks: &[Task]) -> Vec<String> {
    if tasks.is_empty() {
        return Vec::new();
    }
    let titles = tasks.iter().map(|t| t.title.clone()).collect();
    vec![format!("⚠️ Overdue: {}", shorten(titles, ", "))]
}

/// A line for each type that has any: "🏠 House: 18:00 Trash · 20:00 Dishes".
fn by_type<T>(
    all: &[T],
    category: impl Fn(&T) -> Category,
    text: impl Fn(&T) -> String,
) -> Vec<String> {
    let line = |c: Category| {
        let of_type: Vec<String> = all.iter().filter(|t| category(t) == c).map(&text).collect();
        let shown = || {
            format!(
                "{} {}: {}",
                c.emoji(),
                c.name(),
                shorten(of_type.clone(), " · ")
            )
        };
        (!of_type.is_empty()).then(shown)
    };
    Category::ALL.into_iter().filter_map(line).collect()
}

/// At most three of them, then how many more: "a · b · c · +2".
fn shorten(mut items: Vec<String>, between: &str) -> String {
    const SHOWN: usize = 3;
    if items.len() > SHOWN {
        let more = items.len() - SHOWN;
        items.truncate(SHOWN);
        items.push(format!("+{more}"));
    }
    items.join(between)
}

fn section(title: &str, lines: impl Iterator<Item = String>) -> String {
    format!("{title}:\n{}", lines.collect::<Vec<_>>().join("\n"))
}

fn name(t: &Task) -> String {
    let repeats = if t.repeat.is_some() { " ↻" } else { "" };
    format!("#{} {}{repeats}", t.id, t.title)
}

/// "13:00" out of a stored due time.
fn clock(due_at: &str) -> &str {
    due_at.get(11..).unwrap_or_default()
}

/// "Fri Dec 25 14:00 (in 3 days)", so a wrong date stands out. The year is
/// added when it isn't this one.
pub fn when(due_at: &str, now: NaiveDateTime) -> String {
    let Ok(at) = NaiveDateTime::parse_from_str(due_at, FORMAT) else {
        return due_at.to_string();
    };
    let same_year = at.format("%Y").to_string() == now.format("%Y").to_string();
    let format = if same_year {
        "%a %b %-d %H:%M"
    } else {
        "%a %b %-d %Y %H:%M"
    };
    format!("{} ({})", at.format(format), relative(at, now))
}

/// How far away a time is: by the clock today, by calendar days otherwise
/// (9am tomorrow is "tomorrow", even at 11pm).
fn relative(at: NaiveDateTime, now: NaiveDateTime) -> String {
    match (at.date() - now.date()).num_days() {
        0 => {
            // Whole minutes, ignoring how far into this one we are.
            let minute = |t: NaiveDateTime| t.and_utc().timestamp().div_euclid(60);
            match minute(at) - minute(now) {
                0 => "now".into(),
                m if m > 0 => format!("in {}", ago(m)),
                m => format!("{} ago", ago(-m)),
            }
        }
        1 => "tomorrow".into(),
        -1 => "yesterday".into(),
        d if d > 0 => format!("in {d} days"),
        d => format!("{} days ago", -d),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Outcome;

    fn at(s: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(s, FORMAT).unwrap()
    }

    fn daily(db: &Db, title: &str, due: &str) -> i64 {
        let mut t = db.add(title, Some(due), None).unwrap();
        let (hour, start) = (&due[11..13], &due[..10]);
        t.repeat = Some(format!(
            "FREQ=DAILY;INTERVAL=1;BYHOUR={hour};BYMINUTE=0;DTSTART={start}"
        ));
        db.save(&t).unwrap().id
    }

    #[test]
    fn says_how_far_away_a_time_is() {
        let now = at("2026-12-22 11:00") + chrono::Duration::seconds(40);
        for (due, expect) in [
            ("2026-12-25 14:00", "Fri Dec 25 14:00 (in 3 days)"),
            ("2026-12-23 09:00", "Wed Dec 23 09:00 (tomorrow)"),
            ("2026-12-22 11:10", "Tue Dec 22 11:10 (in 10 min)"),
            ("2026-12-22 11:00", "Tue Dec 22 11:00 (now)"),
            ("2026-12-22 08:55", "Tue Dec 22 08:55 (2h 5m ago)"),
            ("2026-12-21 23:00", "Mon Dec 21 23:00 (yesterday)"),
            ("2027-01-02 09:00", "Sat Jan 2 2027 09:00 (in 11 days)"),
        ] {
            assert_eq!(when(due, now), expect);
        }
    }

    #[test]
    fn splits_the_day() {
        let db = Db::open(":memory:").unwrap();
        let done = db
            .add("Post letter", Some("2026-12-22 09:00"), None)
            .unwrap();
        db.finish(done.id, Outcome::Done, at("2026-12-22 09:05"))
            .unwrap();
        db.add("Call mom", Some("2026-12-21 09:00"), None).unwrap();
        db.add("Dentist", Some("2026-12-22 14:00"), None).unwrap();
        db.add("Tomorrow's", Some("2026-12-23 14:00"), None)
            .unwrap();
        db.add("Buy batteries", None, None).unwrap();
        let pills = daily(&db, "Pills", "2026-12-22 08:00");
        db.finish(pills, Outcome::Skipped, at("2026-12-22 08:10"))
            .unwrap();

        let a = Agenda::today(&db, at("2026-12-22 11:00")).unwrap();
        assert_eq!(a.open_count(), 2);
        assert_eq!(
            a.text(),
            "Still to come today:\n14:00 #3 Dentist\n\n\
             Overdue:\n#2 Call mom — due Mon Dec 21 09:00 (yesterday)\n\n\
             Finished:\n08:00 #6 Pills ↻ — skipped\n09:00 #1 Post letter — done"
        );
        let s = a.summary();
        assert_eq!(s.title, "☀️ Tuesday: 1 to do, 1 overdue");
        let body = "⚠️ Overdue: Call mom\n🔔 Other: 14:00 Dentist\nNo date: 1";
        assert_eq!(s.body, body);
    }

    #[test]
    fn an_open_daily_task_is_overdue_and_still_to_come() {
        let db = Db::open(":memory:").unwrap();
        daily(&db, "Pills", "2026-12-21 20:00");
        let text = Agenda::today(&db, at("2026-12-22 11:00")).unwrap().text();
        assert!(
            text.contains("Still to come today:\n20:00 #1 Pills"),
            "{text}"
        );
        assert!(text.contains("Overdue:\n#1 Pills"), "{text}");
    }

    /// (title, due, type)
    fn typed(db: &Db, tasks: &[(&str, &str, Category)]) {
        for (title, due, category) in tasks {
            let mut t = db.add(title, Some(due), None).unwrap();
            t.category = *category;
            db.save(&t).unwrap();
        }
    }

    #[test]
    fn the_day_is_grouped_by_type() {
        use Category::*;
        let db = Db::open(":memory:").unwrap();
        let now = at("2026-12-22 07:30");
        let s = Agenda::today(&db, now).unwrap().summary();
        assert_eq!(s.title, "☀️ Tuesday: nothing to do");
        assert_eq!(s.body, "Nothing more due today.");
        typed(
            &db,
            &[
                ("Dinner", "2026-12-22 19:00", Events),
                ("Pills", "2026-12-22 08:00", Health),
                ("Dentist", "2026-12-22 14:00", Events),
                ("Trash", "2026-12-22 18:00", House),
                ("Dishes", "2026-12-22 18:30", House),
                ("Walk Jax", "2026-12-22 09:00", House),
                ("Laundry", "2026-12-22 20:00", House),
                ("Vacuum", "2026-12-22 21:00", House),
            ],
        );
        let s = Agenda::today(&db, now).unwrap().summary();
        assert_eq!(s.title, "☀️ Tuesday: 8 to do");
        assert_eq!(
            s.body,
            "❤️ Health: 08:00 Pills\n\
             🏠 House: 09:00 Walk Jax · 18:00 Trash · 18:30 Dishes · +2\n\
             🎉 Events: 14:00 Dentist · 19:00 Dinner"
        );
    }

    /// Over New Year. Friday is January 1.
    #[test]
    fn a_week_lists_each_task_once() {
        use Category::*;
        let db = Db::open(":memory:").unwrap();
        let monday = NaiveDate::from_ymd_opt(2026, 12, 28).unwrap();
        let sunday = at("2026-12-27 18:00");
        let s = Week::starting(&db, monday, sunday).unwrap().summary();
        assert_eq!(s.title, "🗓️ Next week: nothing to do");
        assert_eq!(s.body, "Nothing planned.");

        let pills = daily(&db, "Pills", "2026-12-27 20:00");
        typed(
            &db,
            &[
                ("Concert", "2027-01-02 20:00", Events),
                ("Dentist", "2026-12-29 14:00", Events),
                ("This Sunday", "2026-12-27 19:00", Other),
                ("Late", "2027-01-03 23:59", Work),
                ("Too late", "2027-01-04 00:00", Work),
                ("Missed", "2026-12-26 09:00", Other),
            ],
        );
        let mut gym = db.add("Gym", Some("2026-12-24 07:00"), None).unwrap();
        gym.repeat = Some(
            "FREQ=WEEKLY;INTERVAL=1;BYDAY=TU,TH;BYHOUR=7;BYMINUTE=0;DTSTART=2026-12-22".into(),
        );
        db.save(&gym).unwrap();
        let week = Week::starting(&db, monday, sunday).unwrap();
        let s = week.summary();
        assert_eq!(s.title, "🗓️ Next week: 5 to do");
        assert_eq!(
            s.body,
            "💼 Work: Sun Late\n🎉 Events: Tue Dentist · Sat Concert\n\
             🔔 Other: Pills daily · Tue, Thu Gym"
        );
        // Asked about: numbers and times too.
        let text = week.only(Events).text(sunday);
        assert_eq!(
            text,
            "Next week: 2 to do\n\n🎉 Events:\nTue 14:00 #3 Dentist\nSat 20:00 #2 Concert"
        );

        // In the middle of it, only what is left, and what is overdue.
        db.finish(pills, Outcome::Done, at("2026-12-30 20:05"))
            .unwrap();
        let week = Week::starting(&db, monday, at("2026-12-31 12:00")).unwrap();
        let text = week.text(at("2026-12-31 12:00"));
        assert!(
            text.starts_with("This week: 3 to do, 4 overdue\n\n⚠️ Overdue:\n"),
            "{text}"
        );
        assert!(text.ends_with("Other:\nDaily 20:00 #1 Pills ↻"), "{text}");
    }
}
