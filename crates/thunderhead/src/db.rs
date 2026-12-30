//! SQLite bookkeeping for tasks. Times are stored as local "YYYY-MM-DD HH:MM"
//! strings, which sort correctly as text. A repeating task is one row whose
//! `due_at` is its current occurrence; finishing it rolls `due_at` forward
//! (see `recur.rs`) and records the occurrence in `task_history`.
//! Bookkeeping for push channels (send log, small state values) lives in
//! `channels.rs`.

use anyhow::{Context, Result, bail};
use chrono::{NaiveDate, NaiveDateTime};
use std::collections::HashMap;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};

use crate::category::Category;
use crate::recur::Rule;
use crate::timeparse::FORMAT;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Task {
    pub id: i64,
    pub title: String,
    pub notes: Option<String>,
    pub due_at: Option<String>,
    pub status: String,
    pub created_at: String,
    /// The repeat rule (`recur::Rule` as text), for repeating tasks.
    #[serde(default)]
    pub repeat: Option<String>,
    /// When the row last changed (not necessarily when it was completed).
    #[serde(default)]
    pub updated_at: String,
    #[serde(default)]
    pub category: Category,
}

impl Task {
    /// The repeat rule, if the task repeats.
    pub fn rule(&self) -> Option<Rule> {
        self.repeat.as_deref()?.parse().ok()
    }

    /// "every Wed at 18:00", if the task repeats.
    pub fn repeat_text(&self) -> Option<String> {
        self.rule().map(|r| r.describe())
    }
}

/// What became of one occurrence of a repeating task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Done,
    Skipped,
    Missed,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Done => "done",
            Outcome::Skipped => "skipped",
            Outcome::Missed => "missed",
        }
    }
}

/// The result of `Db::finish`.
#[derive(Debug, Clone)]
pub struct Finished {
    /// The task afterwards: done, or (repeating) open at its next occurrence.
    pub task: Task,
    /// The due time that was finished.
    pub occurrence: Option<String>,
    /// For a repeating task, the next due time.
    pub next: Option<String>,
}

/// One past occurrence of a repeating task.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Occurrence {
    pub due_at: String,
    pub outcome: String,
    /// When the outcome was recorded.
    #[serde(default)]
    pub at: String,
}

const TASK_COLUMNS: &str =
    "id, title, notes, due_at, status, created_at, repeat, updated_at, category";

#[derive(Default)]
pub struct Filter {
    /// "open", "done", or None for all.
    pub status: Option<String>,
    pub day: Option<NaiveDate>,
    pub search: Option<String>,
    pub category: Option<Category>,
}

pub struct Db {
    pub(crate) conn: Connection,
}

impl Db {
    pub fn open(path: &str) -> Result<Self> {
        let conn = Connection::open(path).with_context(|| format!("opening {path}"))?;
        // Other connections (the calendar, todod's own threads) read and write
        // concurrently; wait out their brief locks.
        conn.busy_timeout(Duration::from_secs(2))?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS tasks (
                id         INTEGER PRIMARY KEY AUTOINCREMENT,
                title      TEXT NOT NULL,
                notes      TEXT,
                due_at     TEXT,
                status     TEXT NOT NULL DEFAULT 'open' CHECK (status IN ('open', 'done')),
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS tasks_due ON tasks (due_at);
            CREATE TABLE IF NOT EXISTS task_history (
                task_id INTEGER NOT NULL,
                due_at  TEXT NOT NULL,
                outcome TEXT NOT NULL CHECK (outcome IN ('done', 'skipped', 'missed')),
                at      TEXT NOT NULL,
                PRIMARY KEY (task_id, due_at)
            );",
        )?;
        // Databases from before repeating tasks.
        let has_repeat = conn
            .prepare("SELECT 1 FROM pragma_table_info('tasks') WHERE name = 'repeat'")?
            .exists([])?;
        if !has_repeat {
            conn.execute_batch("ALTER TABLE tasks ADD COLUMN repeat TEXT")?;
        }
        // And from before there were types.
        let has_category = conn
            .prepare("SELECT 1 FROM pragma_table_info('tasks') WHERE name = 'category'")?
            .exists([])?;
        if !has_category {
            conn.execute_batch("ALTER TABLE tasks ADD COLUMN category TEXT NOT NULL DEFAULT ''")?;
        }
        crate::channels::create_tables(&conn)?;
        crate::devices::create_tables(&conn)?;
        crate::groceries::create_tables(&conn)?;
        Ok(Self { conn })
    }

    /// Opens an existing database without write access (for the viewer).
    pub fn open_read_only(path: &str) -> Result<Self> {
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| format!("opening {path} (start todod once to create it)"))?;
        conn.busy_timeout(Duration::from_secs(2))?;
        Ok(Self { conn })
    }

    /// Changes whenever *another* connection commits, so polling it is a cheap
    /// way to notice writes from another process or thread.
    pub fn data_version(&self) -> Result<i64> {
        Ok(self
            .conn
            .query_row("PRAGMA data_version", [], |r| r.get(0))?)
    }

    /// Runs `f` as one transaction: every write in it happens, or none does,
    /// and nothing else can write between its reads and its writes.
    pub fn atomically<T, E: From<anyhow::Error>>(
        &self,
        f: impl FnOnce(&Self) -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E> {
        let run = |sql: &str| self.conn.execute_batch(sql).map_err(anyhow::Error::from);
        run("BEGIN IMMEDIATE")?;
        let result = f(self).and_then(|v| Ok(run("COMMIT").map(|()| v)?));
        if result.is_err() {
            let _ = run("ROLLBACK");
        }
        result
    }

    pub fn add(&self, title: &str, due_at: Option<&str>, notes: Option<&str>) -> Result<Task> {
        let now = timestamp();
        self.conn.execute(
            "INSERT INTO tasks (title, notes, due_at, status, created_at, updated_at)
             VALUES (?1, ?2, ?3, 'open', ?4, ?4)",
            params![title, notes, due_at, now],
        )?;
        self.get(self.conn.last_insert_rowid())
    }

    pub fn get(&self, id: i64) -> Result<Task> {
        self.conn
            .query_row(
                &format!("SELECT {TASK_COLUMNS} FROM tasks WHERE id = ?1"),
                [id],
                row_to_task,
            )
            .optional()?
            .with_context(|| format!("no task with id {id}"))
    }

    pub fn list(&self, f: &Filter) -> Result<Vec<Task>> {
        let mut sql = format!("SELECT {TASK_COLUMNS} FROM tasks WHERE 1 = 1");
        let mut args: Vec<String> = Vec::new();
        if let Some(status) = &f.status {
            args.push(status.clone());
            sql += &format!(" AND status = ?{}", args.len());
        }
        if let Some(day) = f.day {
            args.push(format!("{day} 00:00"));
            sql += &format!(" AND due_at >= ?{}", args.len());
            args.push(format!("{} 00:00", day.succ_opt().unwrap()));
            sql += &format!(" AND due_at < ?{}", args.len());
        }
        if let Some(q) = &f.search {
            args.push(format!("%{q}%"));
            sql += &format!(" AND (title LIKE ?{0} OR notes LIKE ?{0})", args.len());
        }
        sql += " ORDER BY due_at IS NULL, due_at, id";

        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(args.iter()), row_to_task)?;
        let mut tasks: Vec<Task> = rows.collect::<rusqlite::Result<_>>()?;
        tasks.retain(|t| f.category.is_none_or(|c| t.category == c));
        Ok(tasks)
    }

    /// Writes every mutable field of `task` back to the row.
    pub fn save(&self, task: &Task) -> Result<Task> {
        if !matches!(task.status.as_str(), "open" | "done") {
            bail!("status must be 'open' or 'done'");
        }
        let n = self.conn.execute(
            "UPDATE tasks SET title = ?2, notes = ?3, due_at = ?4, status = ?5, updated_at = ?6,
                              repeat = ?7, category = ?8
             WHERE id = ?1",
            params![
                task.id,
                task.title,
                task.notes,
                task.due_at,
                task.status,
                timestamp(),
                task.repeat,
                task.category.key()
            ],
        )?;
        if n == 0 {
            bail!("no task with id {}", task.id);
        }
        self.get(task.id)
    }

    pub fn delete(&self, id: i64) -> Result<Task> {
        let task = self.get(id)?;
        self.conn.execute("DELETE FROM tasks WHERE id = ?1", [id])?;
        self.conn
            .execute("DELETE FROM task_history WHERE task_id = ?1", [id])?;
        Ok(task)
    }

    /// Open repeating tasks with a later occurrence on `day`, each with that
    /// occurrence as its due time. (The current one is an ordinary due date.)
    pub fn repeats_on(&self, day: NaiveDate) -> Result<Vec<Task>> {
        let start = day.and_time(chrono::NaiveTime::MIN) - chrono::Duration::seconds(1);
        let mut out = Vec::new();
        for mut t in self.list(&Filter {
            status: Some("open".into()),
            ..Default::default()
        })? {
            let due = t
                .due_at
                .as_deref()
                .and_then(|d| NaiveDateTime::parse_from_str(d, FORMAT).ok());
            if let (Some(rule), Some(due)) = (t.rule(), due)
                && let Some(n) = rule.next_after(due.max(start))
                && n.date() == day
            {
                t.due_at = Some(n.format(FORMAT).to_string());
                out.push(t);
            }
        }
        Ok(out)
    }

    /// Finishes a task's current occurrence. A one-off task becomes done
    /// (skipping one is an error); a repeating one records the occurrence
    /// and moves to its next time after both the occurrence and `now`, so
    /// doing Wednesday's task early or late still leads to next Wednesday.
    pub fn finish(&self, id: i64, outcome: Outcome, now: NaiveDateTime) -> Result<Finished> {
        let mut task = self.get(id)?;
        if task.status != "open" {
            bail!("#{id} {} is already done", task.title);
        }
        let occurrence = task.due_at.clone();
        let Some(rule) = task.rule() else {
            if outcome == Outcome::Skipped {
                bail!(
                    "#{id} {} doesn't repeat, so there's no next time to skip to; move it or delete it instead",
                    task.title
                );
            }
            task.status = "done".into();
            let task = self.save(&task)?;
            return Ok(Finished {
                task,
                occurrence,
                next: None,
            });
        };
        let due = occurrence
            .as_deref()
            .and_then(|d| NaiveDateTime::parse_from_str(d, FORMAT).ok())
            .unwrap_or(now);
        self.record_occurrence(id, &due.format(FORMAT).to_string(), outcome)?;
        let next = rule.next_after(due.max(now));
        match next {
            Some(n) => task.due_at = Some(n.format(FORMAT).to_string()),
            None => task.status = "done".into(),
        }
        let task = self.save(&task)?;
        Ok(Finished {
            next: next.and(task.due_at.clone()),
            task,
            occurrence,
        })
    }

    /// Repeating tasks still open when their next occurrence arrives: the
    /// old occurrence is recorded as missed and the task moves to the latest
    /// occurrence that has arrived (so it alerts afresh). Returns each moved
    /// task (afterwards) with its old due time.
    pub fn roll_missed(&self, now: NaiveDateTime) -> Result<Vec<(Task, String)>> {
        let now_key = now.format(FORMAT).to_string();
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {TASK_COLUMNS} FROM tasks
             WHERE status = 'open' AND repeat IS NOT NULL AND due_at <= ?1"
        ))?;
        let due: Vec<Task> = stmt
            .query_map([&now_key], row_to_task)?
            .collect::<rusqlite::Result<_>>()?;
        let mut moved = Vec::new();
        for mut task in due {
            let (Some(rule), Some(old)) = (task.rule(), task.due_at.clone()) else {
                continue;
            };
            let Ok(mut t) = NaiveDateTime::parse_from_str(&old, FORMAT) else {
                continue;
            };
            let mut passed = vec![t];
            while let Some(n) = rule.next_after(t)
                && n <= now
                && passed.len() < 1000
            {
                passed.push(n);
                t = n;
            }
            let Some((current, missed)) = passed.split_last() else {
                continue;
            };
            if missed.is_empty() {
                continue; // the current occurrence is still the latest
            }
            for m in missed.iter().rev().take(50) {
                self.record_occurrence(task.id, &m.format(FORMAT).to_string(), Outcome::Missed)?;
            }
            task.due_at = Some(current.format(FORMAT).to_string());
            moved.push((self.save(&task)?, old));
        }
        Ok(moved)
    }

    fn record_occurrence(&self, id: i64, due_at: &str, outcome: Outcome) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO task_history (task_id, due_at, outcome, at)
             VALUES (?1, ?2, ?3, ?4)",
            params![id, due_at, outcome.as_str(), timestamp()],
        )?;
        Ok(())
    }

    /// Corrects what became of a past occurrence. False if it isn't recorded.
    pub fn correct_outcome(&self, id: i64, due_at: &str, outcome: Outcome) -> Result<bool> {
        Ok(self.conn.execute(
            "UPDATE task_history SET outcome = ?3, at = ?4 WHERE task_id = ?1 AND due_at = ?2",
            params![id, due_at, outcome.as_str(), timestamp()],
        )? > 0)
    }

    /// Forgets a past occurrence. False if it wasn't recorded.
    pub fn forget_occurrence(&self, id: i64, due_at: &str) -> Result<bool> {
        Ok(self.conn.execute(
            "DELETE FROM task_history WHERE task_id = ?1 AND due_at = ?2",
            params![id, due_at],
        )? > 0)
    }

    /// What became of one occurrence ("done", "skipped", "missed"), if recorded.
    #[cfg(test)]
    fn outcome_of(&self, id: i64, due_at: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT outcome FROM task_history WHERE task_id = ?1 AND due_at = ?2",
                params![id, due_at],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Past occurrences of every repeating task, oldest first.
    pub fn history(&self) -> Result<HashMap<i64, Vec<Occurrence>>> {
        let mut stmt = self
            .conn
            .prepare("SELECT task_id, due_at, outcome, at FROM task_history ORDER BY due_at")?;
        let mut out: HashMap<i64, Vec<Occurrence>> = HashMap::new();
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                Occurrence {
                    due_at: r.get(1)?,
                    outcome: r.get(2)?,
                    at: r.get(3)?,
                },
            ))
        })?;
        for row in rows {
            let (id, occ) = row?;
            out.entry(id).or_default().push(occ);
        }
        Ok(out)
    }
}

fn row_to_task(row: &Row) -> rusqlite::Result<Task> {
    Ok(Task {
        id: row.get(0)?,
        title: row.get(1)?,
        notes: row.get(2)?,
        due_at: row.get(3)?,
        status: row.get(4)?,
        created_at: row.get(5)?,
        repeat: row.get(6)?,
        updated_at: row.get(7)?,
        category: Category::parse(&row.get::<_, String>(8)?).unwrap_or_default(),
    })
}

pub(crate) fn timestamp() -> String {
    crate::clock::now().format(FORMAT).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crud_round_trip() {
        let db = Db::open(":memory:").unwrap();
        let a = db
            .add("call the dentist", Some("2026-12-14 09:00"), None)
            .unwrap();
        db.add("buy milk", None, Some("oat")).unwrap();
        db.add("pay rent", Some("2026-12-15 09:00"), None).unwrap();

        let day = NaiveDate::from_ymd_opt(2026, 12, 14).unwrap();
        let on_day = db
            .list(&Filter {
                day: Some(day),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(on_day.len(), 1);
        assert_eq!(on_day[0].id, a.id);

        let mut t = db.get(a.id).unwrap();
        t.status = "done".into();
        db.save(&t).unwrap();
        let open = db
            .list(&Filter {
                status: Some("open".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(open.len(), 2);

        let found = db
            .list(&Filter {
                search: Some("oat".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(found[0].title, "buy milk");

        db.delete(a.id).unwrap();
        assert!(db.get(a.id).is_err());
    }

    #[test]
    fn a_failed_transaction_changes_nothing() {
        let db = Db::open(":memory:").unwrap();
        let r: Result<()> = db.atomically(|db| {
            db.add("x", None, None)?;
            bail!("no")
        });
        assert!(r.is_err());
        assert!(db.list(&Filter::default()).unwrap().is_empty());
        let t: Result<Task> = db.atomically(|db| db.add("y", None, None));
        assert_eq!(db.get(t.unwrap().id).unwrap().title, "y");
    }

    #[test]
    fn past_occurrences_can_be_corrected_and_forgotten() {
        let db = Db::open(":memory:").unwrap();
        let t = weekly_trash(&db);
        db.finish(t.id, Outcome::Skipped, at("2026-12-16 19:00"))
            .unwrap();
        let due = "2026-12-16 18:00";
        assert!(db.correct_outcome(t.id, due, Outcome::Done).unwrap());
        assert_eq!(db.outcome_of(t.id, due).unwrap().as_deref(), Some("done"));
        assert!(db.forget_occurrence(t.id, due).unwrap());
        assert!(!db.correct_outcome(t.id, due, Outcome::Done).unwrap());
    }

    fn at(s: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(s, FORMAT).unwrap()
    }

    fn weekly_trash(db: &Db) -> Task {
        let mut t = db
            .add("Roll the trash cans down", Some("2026-12-16 18:00"), None)
            .unwrap();
        t.repeat =
            Some("FREQ=WEEKLY;INTERVAL=1;BYDAY=WE;BYHOUR=18;BYMINUTE=0;DTSTART=2026-12-16".into());
        db.save(&t).unwrap()
    }

    #[test]
    fn repeating_tasks_roll_forward() {
        let db = Db::open(":memory:").unwrap();
        let t = weekly_trash(&db);
        assert_eq!(t.repeat_text().unwrap(), "every Wed at 18:00");

        // Done late (Thursday): next Wednesday.
        let f = db
            .finish(t.id, Outcome::Done, at("2026-12-17 08:00"))
            .unwrap();
        assert_eq!(f.occurrence.as_deref(), Some("2026-12-16 18:00"));
        assert_eq!(f.next.as_deref(), Some("2026-12-23 18:00"));
        assert_eq!(f.task.status, "open");
        // Done early: still the one after this occurrence.
        let f = db
            .finish(t.id, Outcome::Done, at("2026-12-23 12:00"))
            .unwrap();
        assert_eq!(f.next.as_deref(), Some("2026-12-30 18:00"));
        // Snoozed to Thursday, then skipped: back on Wednesday.
        let mut t = f.task;
        t.due_at = Some("2026-12-31 09:00".into());
        db.save(&t).unwrap();
        let f = db
            .finish(t.id, Outcome::Skipped, at("2026-12-30 19:00"))
            .unwrap();
        assert_eq!(f.next.as_deref(), Some("2027-01-06 18:00"));

        assert_eq!(
            db.outcome_of(t.id, "2026-12-16 18:00").unwrap().as_deref(),
            Some("done")
        );
        assert_eq!(
            db.outcome_of(t.id, "2026-12-31 09:00").unwrap().as_deref(),
            Some("skipped")
        );
        assert_eq!(db.history().unwrap()[&t.id].len(), 3);

        db.delete(t.id).unwrap();
        assert!(db.history().unwrap().is_empty());
    }

    #[test]
    fn one_off_tasks_finish_and_cannot_be_skipped() {
        let db = Db::open(":memory:").unwrap();
        let t = db.add("Buy milk", Some("2026-12-16 18:00"), None).unwrap();
        assert!(
            db.finish(t.id, Outcome::Skipped, at("2026-12-16 18:00"))
                .is_err()
        );
        let f = db
            .finish(t.id, Outcome::Done, at("2026-12-16 18:00"))
            .unwrap();
        assert_eq!((f.task.status.as_str(), f.next), ("done", None));
        assert!(
            db.finish(t.id, Outcome::Done, at("2026-12-16 18:00"))
                .is_err()
        );
    }

    #[test]
    fn missed_occurrences_roll_when_the_next_arrives() {
        let db = Db::open(":memory:").unwrap();
        let t = weekly_trash(&db);
        // Overdue, but next Wednesday hasn't come: it stays (and nags).
        assert!(db.roll_missed(at("2026-12-23 17:59")).unwrap().is_empty());
        // Two Wednesdays later: both earlier ones missed, the latest is due.
        let moved = db.roll_missed(at("2026-12-30 18:00")).unwrap();
        assert_eq!(moved.len(), 1);
        assert_eq!(moved[0].1, "2026-12-16 18:00");
        assert_eq!(moved[0].0.due_at.as_deref(), Some("2026-12-30 18:00"));
        assert_eq!(
            db.outcome_of(t.id, "2026-12-23 18:00").unwrap().as_deref(),
            Some("missed")
        );
        assert!(db.roll_missed(at("2026-12-30 18:00")).unwrap().is_empty());
    }

    #[test]
    fn old_databases_gain_new_columns() {
        let path = std::env::temp_dir().join(format!("todo-agent-old-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE tasks (id INTEGER PRIMARY KEY AUTOINCREMENT, title TEXT NOT NULL,
             notes TEXT, due_at TEXT, status TEXT NOT NULL DEFAULT 'open', created_at TEXT NOT NULL,
             updated_at TEXT NOT NULL);
             INSERT INTO tasks (title, status, created_at, updated_at)
             VALUES ('old', 'open', '2026-01-01 00:00', '2026-01-01 00:00');",
        )
        .unwrap();
        drop(conn);
        let db = Db::open(path.to_str().unwrap()).unwrap();
        assert_eq!(db.get(1).unwrap().repeat, None);
        assert_eq!(db.get(1).unwrap().category, Category::Other);
        drop(db);
        Db::open(path.to_str().unwrap()).unwrap(); // and again: no-op
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn data_version_sees_other_connections() {
        let path = std::env::temp_dir().join(format!("todo-agent-test-{}.db", std::process::id()));
        let path = path.to_str().unwrap();
        let writer = Db::open(path).unwrap();
        let reader = Db::open_read_only(path).unwrap();
        let before = reader.data_version().unwrap();
        writer.add("x", None, None).unwrap();
        assert_ne!(reader.data_version().unwrap(), before);
        assert!(
            reader.add("y", None, None).is_err(),
            "viewer must not write"
        );
        std::fs::remove_file(path).ok();
    }
}
