//! What the page shows, worked out from the shared `Db`. Its edits are in
//! `thunderhead::edit`.

use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::{Datelike, Duration, NaiveDate, NaiveDateTime};
use serde::Serialize;
use thunderhead::clock;
use thunderhead::db::{Db, Filter, Occurrence, Task};
use thunderhead::edit::{Result, due_of, get, invalid, text};
use thunderhead::timeparse::FORMAT;

/// The largest date range one request may cover.
const MAX_RANGE_DAYS: i64 = 800;
const SEARCH_LIMIT: usize = 40;
/// How much of a task's history and future the editor lists.
const DETAIL_HISTORY: usize = 12;
const DETAIL_UPCOMING: usize = 4;

/// One thing to draw.
#[derive(Clone, Debug, Serialize)]
pub struct Event {
    /// `task_id@due_at`.
    pub key: String,
    pub task_id: i64,
    pub title: String,
    pub notes: Option<String>,
    pub start: Option<String>,
    /// `single`: a one-off task. `next`: a repeating task's current
    /// occurrence. `projected`: a later one, worked out from the rule.
    /// `history`: a past one.
    pub kind: &'static str,
    /// `open`, `done`, `skipped` or `missed`.
    pub state: String,
    pub overdue: bool,
    pub repeat: Option<String>,
}

impl Event {
    fn new(t: &Task, start: Option<String>, kind: &'static str, state: &str) -> Self {
        Event {
            key: format!("{}@{}", t.id, start.as_deref().unwrap_or("none")),
            task_id: t.id,
            title: t.title.clone(),
            notes: t.notes.clone(),
            start,
            kind,
            state: state.into(),
            overdue: false,
            repeat: t.repeat.clone(),
        }
    }

    /// The task itself, at its due time.
    fn current(t: &Task, now: &str) -> Self {
        let kind = if t.repeat.is_some() { "next" } else { "single" };
        Event {
            overdue: is_overdue(t, now),
            ..Event::new(t, t.due_at.clone(), kind, &t.status)
        }
    }
}

fn is_overdue(t: &Task, now: &str) -> bool {
    t.status == "open" && t.due_at.as_deref().is_some_and(|d| d < now)
}

/// Everything read from the database for one request.
struct Snapshot {
    tasks: Vec<Task>,
    history: HashMap<i64, Vec<Occurrence>>,
    now: NaiveDateTime,
}

impl Snapshot {
    fn read(db: &Db, now: NaiveDateTime) -> Result<Self> {
        Ok(Snapshot {
            tasks: db.list(&Filter::default())?,
            history: db.history()?,
            now,
        })
    }

    /// Every event from `from` to `to`, both included.
    fn events(&self, from: NaiveDate, to: NaiveDate) -> Vec<Event> {
        let now = text(self.now);
        let (lo, hi) = (format!("{from} 00:00"), format!("{to} 23:59"));
        let shown = |d: &str| lo.as_str() <= d && d <= hi.as_str();
        let end = to.and_hms_opt(23, 59, 0).expect("a valid time");
        let mut out = Vec::new();
        for t in &self.tasks {
            if t.due_at.as_deref().is_some_and(shown) {
                out.push(Event::current(t, &now));
            }
            if let ("open", Some(rule), Some(due)) = (t.status.as_str(), t.rule(), due_of(t)) {
                // Start just before the range rather than at a distant due date.
                let after = due.max(from.and_time(Default::default()) - Duration::minutes(1));
                out.extend(
                    rule.occurrences(after, end, usize::MAX)
                        .into_iter()
                        .map(|d| Event::new(t, Some(text(d)), "projected", "open")),
                );
            }
        }
        let seen: HashSet<String> = out.iter().map(|e| e.key.clone()).collect();
        for t in &self.tasks {
            for h in self.history.get(&t.id).into_iter().flatten() {
                let e = Event::new(t, Some(h.due_at.clone()), "history", &h.outcome);
                if shown(&h.due_at) && !seen.contains(&e.key) {
                    out.push(e);
                }
            }
        }
        out.sort_by(|a, b| (&a.start, &a.title).cmp(&(&b.start, &b.title)));
        out
    }
}

pub fn events(db: &Db, from: NaiveDate, to: NaiveDate) -> Result<Vec<Event>> {
    let years = 1970..=2200;
    if to < from
        || (to - from).num_days() > MAX_RANGE_DAYS
        || !years.contains(&from.year())
        || !years.contains(&to.year())
    {
        return invalid(format!(
            "The date range must be 0 to {MAX_RANGE_DAYS} days."
        ));
    }
    Ok(Snapshot::read(db, clock::now())?.events(from, to))
}

#[derive(Serialize)]
pub struct Stats {
    pub overdue: usize,
    pub today_open: usize,
    pub today_total: usize,
    pub next7: usize,
    /// Percent of what came due in the last 30 days that got done, and the
    /// same for the 30 days before that.
    pub rate30: Option<u32>,
    pub rate_prev30: Option<u32>,
    /// Tasks done per week for the last 12 weeks, oldest first.
    pub trend: Vec<u32>,
}

#[derive(Serialize)]
pub struct Dashboard {
    pub now: String,
    pub today: String,
    /// Whether the page may edit (see `[calendar] allow_edits`).
    pub can_edit: bool,
    pub stats: Stats,
    /// Open today, from now on.
    pub upcoming_today: Vec<Event>,
    /// Every overdue task, newest first.
    pub outstanding: Vec<Event>,
}

pub fn dashboard(db: &Db, can_edit: bool) -> Result<Dashboard> {
    dashboard_at(db, clock::now(), can_edit)
}

fn dashboard_at(db: &Db, now: NaiveDateTime, can_edit: bool) -> Result<Dashboard> {
    let snap = Snapshot::read(db, now)?;
    let now = text(now);
    let today = snap.now.date();

    let mut outstanding: Vec<Event> = snap
        .tasks
        .iter()
        .filter(|t| is_overdue(t, &now))
        .map(|t| Event::current(t, &now))
        .collect();
    outstanding.sort_by(|a, b| b.start.cmp(&a.start));

    let today_events = snap.events(today, today);
    let next7 = snap.events(today + Duration::days(1), today + Duration::days(7));
    let open = |events: &[Event]| events.iter().filter(|e| e.state == "open").count();

    // Everything that has come due: one-off tasks and past occurrences.
    let one_offs = snap
        .tasks
        .iter()
        .filter(|t| t.repeat.is_none())
        .filter_map(|t| Some((t.due_at.as_deref()?, t.status == "done")));
    let past = snap
        .history
        .values()
        .flatten()
        .map(|h| (h.due_at.as_str(), h.outcome == "done"));
    let mut trend = vec![0; 12];
    let mut months = [(0u32, 0u32); 2]; // (done, all) for the last 30 days, and before
    for (due, done) in one_offs.chain(past) {
        let Ok(at) = NaiveDateTime::parse_from_str(due, FORMAT) else {
            continue;
        };
        if due >= now.as_str() {
            continue;
        }
        let age = (today - at.date()).num_days() as usize;
        if done && age < 84 {
            trend[11 - age / 7] += 1;
        }
        if let Some((d, all)) = months.get_mut(age / 30) {
            *d += done as u32;
            *all += 1;
        }
    }
    let rate = |(done, all): (u32, u32)| {
        (all > 0).then(|| (f64::from(done) / f64::from(all) * 100.0).round() as u32)
    };

    Ok(Dashboard {
        stats: Stats {
            overdue: outstanding.len(),
            today_open: open(&today_events),
            today_total: today_events.len(),
            next7: open(&next7),
            rate30: rate(months[0]),
            rate_prev30: rate(months[1]),
            trend,
        },
        today: today.to_string(),
        can_edit,
        upcoming_today: today_events
            .into_iter()
            .filter(|e| e.state == "open" && e.start.as_deref() >= Some(now.as_str()))
            .collect(),
        outstanding,
        now,
    })
}

/// Tasks whose title or notes contain `q`: open ones first, then title
/// matches, then the latest due.
pub fn search(db: &Db, q: &str) -> Result<Vec<Event>> {
    let q = q.trim().to_lowercase();
    if q.is_empty() {
        return Ok(Vec::new());
    }
    let has = |s: &str| s.to_lowercase().contains(&q);
    let mut found = db.list(&Filter::default())?;
    found.retain(|t| has(&t.title) || t.notes.as_deref().is_some_and(has));
    found.sort_by_cached_key(|t| {
        (
            t.status == "done",
            !has(&t.title),
            std::cmp::Reverse(t.due_at.clone()),
        )
    });
    let now = text(clock::now());
    Ok(found
        .iter()
        .take(SEARCH_LIMIT)
        .map(|t| Event::current(t, &now))
        .collect())
}

#[derive(Serialize)]
pub struct Detail {
    #[serde(flatten)]
    pub task: Task,
    /// The latest past occurrences, newest first.
    pub history: Vec<Occurrence>,
    /// How many past occurrences were done, skipped and missed.
    pub counts: BTreeMap<String, u32>,
    pub upcoming: Vec<String>,
}

pub fn detail(db: &Db, id: i64) -> Result<Detail> {
    let task = get(db, id)?;
    let mut history = db.history()?.remove(&id).unwrap_or_default();
    let mut counts = BTreeMap::new();
    for h in &history {
        *counts.entry(h.outcome.clone()).or_default() += 1;
    }
    history.reverse();
    history.truncate(DETAIL_HISTORY);
    let upcoming = match (task.status.as_str(), task.rule(), due_of(&task)) {
        ("open", Some(rule), Some(due)) => rule
            .occurrences(due, NaiveDateTime::MAX, DETAIL_UPCOMING)
            .into_iter()
            .map(text)
            .collect(),
        _ => Vec::new(),
    };
    Ok(Detail {
        task,
        history,
        counts,
        upcoming,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use thunderhead::db::Outcome;

    const MOM: &str = "FREQ=WEEKLY;INTERVAL=1;BYDAY=SU;BYHOUR=17;BYMINUTE=30;DTSTART=2026-12-20";

    fn at(s: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(s, FORMAT).unwrap()
    }

    fn day(s: &str) -> NaiveDate {
        s.parse().unwrap()
    }

    /// #1 "One-off", due Dec 24. #2 "Call Mom", weekly, done on Dec 20 and
    /// next due Dec 27.
    fn db() -> Db {
        let db = Db::open(":memory:").unwrap();
        db.add("One-off", Some("2026-12-24 10:00"), None).unwrap();
        let mut mom = db.add("Call Mom", Some("2026-12-20 17:30"), None).unwrap();
        mom.repeat = Some(MOM.into());
        db.save(&mom).unwrap();
        db.finish(2, Outcome::Done, at("2026-12-20 18:00")).unwrap();
        db
    }

    #[test]
    fn events_are_past_current_and_future_without_duplicates() {
        let snap = Snapshot::read(&db(), at("2026-12-23 12:00")).unwrap();
        let kinds = |from, to| -> Vec<(String, &str)> {
            snap.events(day(from), day(to))
                .into_iter()
                .filter(|e| e.task_id == 2)
                .map(|e| (e.start.unwrap(), e.kind))
                .collect()
        };
        assert_eq!(
            kinds("2026-12-20", "2027-01-03"),
            [
                ("2026-12-20 17:30".into(), "history"),
                ("2026-12-27 17:30".into(), "next"),
                ("2027-01-03 17:30".into(), "projected"),
            ]
        );
        // The first and last day of a range far from the due date count too.
        assert_eq!(kinds("2027-02-07", "2027-02-14").len(), 2);
        assert!(events(&db(), day("2020-01-01"), day("2030-01-01")).is_err());
    }

    #[test]
    fn dashboard_counts() {
        let d = dashboard_at(&db(), at("2026-12-24 10:01"), true).unwrap();
        assert_eq!(d.outstanding[0].title, "One-off");
        assert_eq!((d.stats.overdue, d.stats.next7), (1, 1));
        assert_eq!(d.stats.rate30, Some(50)); // Mom done, the one-off not
        assert_eq!(d.stats.trend.iter().sum::<u32>(), 1);
        assert!(d.upcoming_today.is_empty());
        let d = dashboard_at(&db(), at("2026-12-24 10:00"), true).unwrap();
        assert_eq!(d.upcoming_today.len(), 1); // due this very minute
        assert_eq!(d.stats.overdue, 0);
    }

    #[test]
    fn search_takes_text_literally() {
        let db = db();
        assert!(search(&db, "%").unwrap().is_empty());
        assert_eq!(search(&db, "MOM").unwrap().len(), 1);
    }
}
