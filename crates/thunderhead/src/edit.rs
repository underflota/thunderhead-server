//! Creating and changing tasks on behalf of a client that sends JSON: the
//! calendar's page, and the apps through todod.
//!
//! Nothing a client sends is trusted: titles, dates and repeat rules are
//! checked. Finishing or moving an occurrence says which one it means, and is
//! refused as a `Conflict` if the task has changed since. Finishing, repeating
//! and deleting go through `db` and `recur`, so a task ticked off in a client
//! behaves exactly like one finished from chat.

use anyhow::anyhow;
use chrono::{Datelike, Duration, NaiveDateTime};
use serde::{Deserialize, Deserializer, Serialize};

use crate::category::Category;
use crate::clock;
use crate::db::{Db, Filter, Outcome, Task};
use crate::recur::{Freq, Rule};
use crate::timeparse::FORMAT;

const MAX_TITLE: usize = 500;
const MAX_INTERVAL: u32 = 999;

#[derive(Debug)]
pub enum Error {
    NotFound,
    Invalid(String),
    /// The task changed since the client last read it.
    Conflict,
    Other(anyhow::Error),
}

impl Error {
    /// The HTTP status and message for a client.
    pub fn status(&self) -> (u16, String) {
        match self {
            Error::NotFound => (404, "That task no longer exists.".into()),
            Error::Invalid(m) => (400, m.clone()),
            Error::Conflict => (409, "That task changed in the meantime. Try again.".into()),
            Error::Other(e) => (500, format!("{e:#}")),
        }
    }
}

impl From<anyhow::Error> for Error {
    fn from(e: anyhow::Error) -> Self {
        Error::Other(e)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

pub fn invalid<T>(msg: impl Into<String>) -> Result<T> {
    Err(Error::Invalid(msg.into()))
}

pub fn text(t: NaiveDateTime) -> String {
    t.format(FORMAT).to_string()
}

fn parse_due(s: &str) -> Result<NaiveDateTime> {
    match NaiveDateTime::parse_from_str(s.trim(), FORMAT) {
        Ok(d) if (1970..=2200).contains(&d.year()) => Ok(d),
        Ok(_) => invalid("That date is out of range."),
        Err(_) => invalid(format!("{s:?} is not a YYYY-MM-DD HH:MM date.")),
    }
}

pub fn due_of(t: &Task) -> Option<NaiveDateTime> {
    NaiveDateTime::parse_from_str(t.due_at.as_deref()?, FORMAT).ok()
}

pub fn get(db: &Db, id: i64) -> Result<Task> {
    db.list(&Filter::default())?
        .into_iter()
        .find(|t| t.id == id)
        .ok_or(Error::NotFound)
}

fn clean_title(s: &str) -> Result<String> {
    match s.trim() {
        "" => invalid("A task needs a name."),
        t if t.chars().count() > MAX_TITLE => invalid("That name is too long."),
        t => Ok(t.into()),
    }
}

fn clean_notes(notes: Option<String>) -> Option<String> {
    notes.filter(|n| !n.trim().is_empty())
}

/// `Rule` trusts what it reads from the database; this doesn't trust a client.
fn clean_repeat(s: &str) -> Result<Rule> {
    let rule: Rule = s.parse().map_err(Error::Invalid)?;
    let ok = (1..=MAX_INTERVAL).contains(&rule.interval)
        && (1970..=2200).contains(&rule.start.year())
        && rule.month.is_none_or(|m| (1..=12).contains(&m))
        && rule
            .month_day
            .is_none_or(|d| d == -1 || (1..=31).contains(&d))
        && (rule.freq != Freq::Weekly || !rule.days.is_empty());
    if ok {
        Ok(rule)
    } else {
        invalid(format!("Bad repeat rule {s:?}."))
    }
}

fn clean_category(s: &str) -> Result<Category> {
    Category::parse(s).ok_or_else(|| Error::Invalid(format!("There is no type {s:?}.")))
}

/// A repeating task always has a due time: this one if none is given.
fn first_due(rule: &Rule) -> Result<String> {
    let today = clock::now().date().and_time(Default::default());
    rule.next_after(today - Duration::minutes(1))
        .map(text)
        .ok_or_else(|| Error::Invalid("That repeat never happens.".into()))
}

#[derive(Deserialize)]
pub struct NewTask {
    title: String,
    notes: Option<String>,
    due_at: Option<String>,
    repeat: Option<String>,
    category: Option<String>,
}

pub fn create(db: &Db, new: NewTask) -> Result<Task> {
    let title = clean_title(&new.title)?;
    let notes = clean_notes(new.notes);
    let rule = new.repeat.as_deref().map(clean_repeat).transpose()?;
    let category = new.category.as_deref().map(clean_category).transpose()?;
    let due = match (new.due_at, &rule) {
        (Some(d), _) => Some(text(parse_due(&d)?)),
        (None, Some(rule)) => Some(first_due(rule)?),
        (None, None) => None,
    };
    db.atomically(|db| {
        let mut task = db.add(&title, due.as_deref(), notes.as_deref())?;
        task.repeat = rule.map(|r| r.to_string());
        task.category = category.unwrap_or_default();
        Ok(db.save(&task)?)
    })
}

/// Tells a missing field (leave it alone) from an explicit null (clear it).
fn nullable<'de, D: Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<Option<String>>, D::Error> {
    Option::deserialize(d).map(Some)
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Patch {
    title: Option<String>,
    #[serde(deserialize_with = "nullable")]
    notes: Option<Option<String>>,
    #[serde(deserialize_with = "nullable")]
    due_at: Option<Option<String>>,
    status: Option<String>,
    #[serde(deserialize_with = "nullable")]
    repeat: Option<Option<String>>,
    category: Option<String>,
}

pub fn patch(db: &Db, id: i64, p: Patch) -> Result<Task> {
    db.atomically(|db| {
        let mut t = get(db, id)?;
        if let Some(title) = p.title {
            t.title = clean_title(&title)?;
        }
        if let Some(notes) = p.notes {
            t.notes = clean_notes(notes);
        }
        if let Some(status) = p.status {
            if !matches!(status.as_str(), "open" | "done") {
                return invalid("A task is either open or done.");
            }
            t.status = status;
        }
        if let Some(category) = p.category {
            t.category = clean_category(&category)?;
        }
        if let Some(repeat) = p.repeat {
            t.repeat = match repeat {
                Some(r) => Some(clean_repeat(&r)?.to_string()),
                None => None,
            };
        }
        if let Some(due) = p.due_at {
            t.due_at = match due {
                Some(d) => Some(text(parse_due(&d)?)),
                None => None,
            };
        }
        if let (None, Some(rule)) = (&t.due_at, t.rule()) {
            t.due_at = Some(first_due(&rule)?);
        }
        Ok(db.save(&t)?)
    })
}

pub fn delete(db: &Db, id: i64) -> Result<()> {
    // todod notices, and marks any alert it sent as deleted.
    db.atomically(|db| {
        get(db, id)?;
        db.delete(id)?;
        Ok(())
    })
}

/// A task before and after an edit, so the client can offer Undo.
#[derive(Debug, Serialize)]
pub struct Change {
    pub before: Task,
    pub after: Task,
}

#[derive(Deserialize)]
pub struct Move {
    /// The due time of the occurrence being moved, as the client knows it.
    from: Option<String>,
    to: String,
    /// `this` changes only the due time; `series` also rewrites the rule.
    scope: String,
}

pub fn move_task(db: &Db, id: i64, m: Move) -> Result<Change> {
    let to = parse_due(&m.to)?;
    db.atomically(|db| {
        let before = get(db, id)?;
        let mut t = before.clone();
        match m.scope.as_str() {
            "this" => {
                if t.due_at != m.from {
                    return Err(Error::Conflict);
                }
                t.due_at = Some(text(to));
            }
            "series" => {
                let (Some(rule), Some(due), Some(from)) = (t.rule(), due_of(&t), &m.from) else {
                    return invalid("Only a repeating task has a series to move.");
                };
                let (rule, due) = rule
                    .shifted(due, parse_due(from)?, to)
                    .ok_or_else(|| Error::Invalid("The series can't move there.".into()))?;
                t.repeat = Some(rule.to_string());
                t.due_at = Some(text(due));
            }
            _ => return invalid("scope must be \"this\" or \"series\"."),
        }
        let after = db.save(&t)?;
        Ok(Change { before, after })
    })
}

fn outcome(s: &str) -> Result<Outcome> {
    match s {
        "done" => Ok(Outcome::Done),
        "skipped" => Ok(Outcome::Skipped),
        "missed" => Ok(Outcome::Missed),
        _ => invalid("The outcome must be done, skipped or missed."),
    }
}

#[derive(Deserialize)]
pub struct Finish {
    due_at: Option<String>,
    outcome: String,
}

/// Finishes the task's current occurrence, as chat does.
pub fn finish(db: &Db, id: i64, f: Finish) -> Result<Change> {
    finish_at(db, id, f, clock::now())
}

fn finish_at(db: &Db, id: i64, f: Finish, now: NaiveDateTime) -> Result<Change> {
    let outcome = outcome(&f.outcome)?;
    db.atomically(|db| {
        let before = get(db, id)?;
        if before.due_at != f.due_at || before.status != "open" {
            return Err(Error::Conflict);
        }
        match outcome {
            Outcome::Missed => return invalid("Only the scheduler marks a task missed."),
            Outcome::Skipped if before.repeat.is_none() => {
                return invalid("Only a repeating task can be skipped.");
            }
            _ => {}
        }
        let after = db.finish(id, outcome, now)?.task;
        Ok(Change { before, after })
    })
}

#[derive(Deserialize)]
pub struct Correction {
    due_at: String,
    outcome: String,
}

pub fn correct(db: &Db, id: i64, c: Correction) -> Result<()> {
    match db.correct_outcome(id, &c.due_at, outcome(&c.outcome)?)? {
        true => Ok(()),
        false => Err(Error::NotFound),
    }
}

pub fn forget(db: &Db, id: i64, due_at: Option<&str>) -> Result<()> {
    let due_at = due_at.ok_or_else(|| anyhow!("missing due_at"))?;
    db.forget_occurrence(id, due_at)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MOM: &str = "FREQ=WEEKLY;INTERVAL=1;BYDAY=SU;BYHOUR=17;BYMINUTE=30;DTSTART=2026-12-20";

    fn at(s: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(s, FORMAT).unwrap()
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

    fn json<T: for<'a> Deserialize<'a>>(s: &str) -> T {
        serde_json::from_str(s).unwrap()
    }

    fn done(due: &str) -> Finish {
        Finish {
            due_at: Some(due.into()),
            outcome: "done".into(),
        }
    }

    fn moved(from: &str, to: &str, scope: &str) -> Move {
        Move {
            from: Some(from.into()),
            to: to.into(),
            scope: scope.into(),
        }
    }

    #[test]
    fn finishing_rolls_a_repeating_task_forward() {
        let db = db();
        // Two weeks late: on to the next one still ahead, not to one in the past.
        let late = at("2027-01-08 09:00");
        let c = finish_at(&db, 2, done("2026-12-27 17:30"), late).unwrap();
        assert_eq!(c.after.due_at.as_deref(), Some("2027-01-10 17:30"));
        let history = &db.history().unwrap()[&2];
        assert!(history.len() == 2 && history.iter().all(|h| h.outcome == "done"));

        let c = finish_at(&db, 1, done("2026-12-24 10:00"), late).unwrap();
        assert_eq!(c.after.status, "done");
    }

    #[test]
    fn an_edit_to_something_that_changed_meanwhile_is_refused() {
        let db = db();
        let old = "2020-01-01 00:00";
        assert!(matches!(finish(&db, 2, done(old)), Err(Error::Conflict)));
        assert!(matches!(
            move_task(&db, 1, moved(old, "2026-12-25 10:00", "this")),
            Err(Error::Conflict)
        ));
        assert_eq!(
            db.get(1).unwrap().due_at.as_deref(),
            Some("2026-12-24 10:00")
        );
        assert!(matches!(delete(&db, 99), Err(Error::NotFound)));
    }

    #[test]
    fn moving_one_or_the_whole_series() {
        let db = db();
        let c = move_task(
            &db,
            2,
            moved("2026-12-27 17:30", "2026-12-28 09:00", "this"),
        )
        .unwrap();
        assert_eq!(c.after.repeat.as_deref(), Some(MOM));

        let db = self::db();
        let c = move_task(
            &db,
            2,
            moved("2027-01-03 17:30", "2027-01-05 18:00", "series"),
        )
        .unwrap();
        assert!(c.after.repeat.unwrap().contains("BYDAY=TU;BYHOUR=18;"));
        assert_eq!(c.after.due_at.as_deref(), Some("2026-12-29 18:00"));
        assert!(
            move_task(
                &db,
                1,
                moved("2026-12-24 10:00", "2026-12-25 10:00", "series")
            )
            .is_err()
        );
    }

    #[test]
    fn a_patch_tells_missing_from_null_and_checks_values() {
        let db = db();
        let t = patch(&db, 1, json(r#"{"due_at": null}"#)).unwrap();
        assert_eq!((t.due_at, t.title.as_str()), (None, "One-off"));
        for bad in [
            r#"{"title": "  "}"#,
            r#"{"status": "maybe"}"#,
            r#"{"due_at": "tomorrow"}"#,
            r#"{"due_at": "9999-01-01 00:00"}"#,
            r#"{"repeat": "nonsense"}"#,
            r#"{"repeat": "FREQ=DAILY;INTERVAL=0;DTSTART=2026-12-20"}"#,
            r#"{"repeat": "FREQ=YEARLY;BYMONTH=13;DTSTART=2026-12-20"}"#,
            r#"{"repeat": "FREQ=WEEKLY;DTSTART=2026-12-20"}"#,
            r#"{"category": "chores"}"#,
        ] {
            assert!(
                matches!(patch(&db, 1, json(bad)), Err(Error::Invalid(_))),
                "{bad}"
            );
        }
        assert_eq!(db.get(1).unwrap().title, "One-off");
    }

    #[test]
    fn a_task_has_a_type() {
        let db = db();
        assert_eq!(db.get(1).unwrap().category, Category::Other);
        let t = patch(&db, 1, json(r#"{"category": "house"}"#)).unwrap();
        assert_eq!(t.category, Category::House);
        let t = patch(&db, 1, json(r#"{"title": "Trash"}"#)).unwrap();
        assert_eq!(t.category, Category::House);
        let new = json(r#"{"title": "Dentist", "category": "events"}"#);
        assert_eq!(create(&db, new).unwrap().category, Category::Events);
        let old_app = json(r#"{"title": "Post letter"}"#);
        assert_eq!(create(&db, old_app).unwrap().category, Category::Other);
        assert!(create(&db, json(r#"{"title": "x", "category": "fun"}"#)).is_err());
    }

    #[test]
    fn a_new_repeating_task_gets_a_due_time() {
        let db = db();
        let new = format!(r#"{{"title": " Call Dad ", "notes": " ", "repeat": "{MOM}"}}"#);
        let t = create(&db, json(&new)).unwrap();
        assert_eq!((t.title.as_str(), &t.notes), ("Call Dad", &None));
        assert!(t.due_at.unwrap().ends_with("17:30"));
        assert_eq!(t.repeat.as_deref(), Some(MOM));
    }
}
