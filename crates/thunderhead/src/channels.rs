//! Bookkeeping for channels that push, such as the apps' notifications.
//!
//! Whether a task *should* alert is still derived from the tasks table
//! (`alerts::overdue`). This module only remembers what was *sent*, so a
//! channel can rate-limit pushes and survive restarts without re-sending a
//! burst.
//!
//! A `channel` is a string such as `"app:3"` (one per device).

use anyhow::Result;
use chrono::NaiveDateTime;
use rusqlite::{Connection, OptionalExtension, params};

use crate::db::Db;
use crate::timeparse::FORMAT;

pub(crate) fn create_tables(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS alert_log (
            task_id          INTEGER NOT NULL,
            due_at           TEXT NOT NULL,
            channel          TEXT NOT NULL,
            title            TEXT NOT NULL,
            last_point       INTEGER NOT NULL, -- cadence point of the latest push
            last_edit_minute INTEGER NOT NULL, -- minutes overdue at the latest push
            pushes           INTEGER NOT NULL DEFAULT 1,
            active           INTEGER NOT NULL DEFAULT 1, -- 0 once resolved
            updated_at       TEXT NOT NULL,
            clear_owed       INTEGER NOT NULL DEFAULT 0, -- 1 until the device is told to remove it
            PRIMARY KEY (task_id, due_at, channel)
        );
        CREATE TABLE IF NOT EXISTS state (
            key   TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );",
    )?;
    // Databases from before devices were told to clear notifications.
    let has_clear = conn
        .prepare("SELECT 1 FROM pragma_table_info('alert_log') WHERE name = 'clear_owed'")?
        .exists([])?;
    if !has_clear {
        conn.execute_batch(
            "ALTER TABLE alert_log ADD COLUMN clear_owed INTEGER NOT NULL DEFAULT 0",
        )?;
    }
    Ok(())
}

/// One row of the send log.
#[derive(Debug, Clone, PartialEq)]
pub struct SentAlert {
    pub task_id: i64,
    pub due_at: String,
    pub last_point: i64,
}

fn now() -> String {
    crate::clock::now().format(FORMAT).to_string()
}

impl Db {
    /// The send-log entry for this alert series, if anything was sent.
    pub fn sent_alert(
        &self,
        task_id: i64,
        due_at: &str,
        channel: &str,
    ) -> Result<Option<SentAlert>> {
        Ok(self
            .conn
            .query_row(
                "SELECT task_id, due_at, last_point
                 FROM alert_log WHERE task_id = ?1 AND due_at = ?2 AND channel = ?3",
                params![task_id, due_at, channel],
                row_to_sent,
            )
            .optional()?)
    }

    /// Records a push for an alert series.
    pub fn record_push(
        &self,
        task_id: i64,
        due_at: &str,
        channel: &str,
        title: &str,
        point: i64,
        minutes: i64,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO alert_log (task_id, due_at, channel, title, last_point,
                                    last_edit_minute, pushes, active, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, 1, ?7)
             ON CONFLICT (task_id, due_at, channel) DO UPDATE SET
                title = ?4, last_point = ?5, last_edit_minute = ?6,
                pushes = pushes + 1, active = 1, clear_owed = 0, updated_at = ?7",
            params![task_id, due_at, channel, title, point, minutes, now()],
        )?;
        Ok(())
    }

    /// Alert series on `channel` that have not been marked resolved.
    pub fn active_alerts(&self, channel: &str) -> Result<Vec<SentAlert>> {
        let mut stmt = self.conn.prepare(
            "SELECT task_id, due_at, last_point
             FROM alert_log WHERE channel = ?1 AND active = 1",
        )?;
        let rows = stmt.query_map([channel], row_to_sent)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Marks an alert series finished (done, moved or deleted). The device
    /// still has to be told to remove its notification.
    pub fn resolve_alert(&self, task_id: i64, due_at: &str, channel: &str) -> Result<()> {
        self.finish_alert(task_id, due_at, channel, true)
    }

    /// Like `resolve_alert`, for the device that finished the task: it has
    /// removed the notification itself.
    pub fn settle_alert(&self, task_id: i64, due_at: &str, channel: &str) -> Result<()> {
        self.finish_alert(task_id, due_at, channel, false)
    }

    fn finish_alert(&self, task_id: i64, due_at: &str, channel: &str, clear: bool) -> Result<()> {
        self.conn.execute(
            "UPDATE alert_log SET active = 0, clear_owed = ?4, updated_at = ?5
             WHERE task_id = ?1 AND due_at = ?2 AND channel = ?3",
            params![task_id, due_at, channel, clear, now()],
        )?;
        Ok(())
    }

    /// A notification was swiped away on `channel`: the other devices should
    /// remove theirs. The task stays open, and its next push still comes.
    pub fn dismiss_alert(&self, task_id: i64, due_at: &str, channel: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE alert_log SET clear_owed = 1, updated_at = ?4
             WHERE task_id = ?1 AND due_at = ?2 AND channel != ?3 AND active = 1",
            params![task_id, due_at, channel, now()],
        )?;
        Ok(())
    }

    /// Notifications `channel` should remove: (task, due time), oldest first.
    /// Those owed since before `since` are too old to matter.
    pub fn clears_owed(&self, channel: &str, since: NaiveDateTime) -> Result<Vec<(i64, String)>> {
        let mut stmt = self.conn.prepare(
            "SELECT task_id, due_at FROM alert_log
             WHERE channel = ?1 AND clear_owed = 1 AND updated_at >= ?2
             ORDER BY updated_at, task_id",
        )?;
        let since = since.format(FORMAT).to_string();
        let rows = stmt.query_map([channel, &since], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// `channel` was told to remove this one.
    pub fn clear_sent(&self, task_id: i64, due_at: &str, channel: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE alert_log SET clear_owed = 0
             WHERE task_id = ?1 AND due_at = ?2 AND channel = ?3",
            params![task_id, due_at, channel],
        )?;
        Ok(())
    }

    pub fn get_state(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM state WHERE key = ?1", [key], |r| {
                r.get(0)
            })
            .optional()?)
    }

    pub fn set_state(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO state (key, value) VALUES (?1, ?2)",
            params![key, value],
        )?;
        Ok(())
    }
}

fn row_to_sent(r: &rusqlite::Row) -> rusqlite::Result<SentAlert> {
    Ok(SentAlert {
        task_id: r.get(0)?,
        due_at: r.get(1)?,
        last_point: r.get(2)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn send_log_round_trip() {
        let db = Db::open(":memory:").unwrap();
        let (due, ch) = ("2026-12-14 09:00", "app:1");
        assert!(db.sent_alert(1, due, ch).unwrap().is_none());
        db.record_push(1, due, ch, "Walk Jax", 0, 0).unwrap();
        db.record_push(1, due, ch, "Walk Jax", 10, 10).unwrap();
        let sent = db.sent_alert(1, due, ch).unwrap().unwrap();
        assert_eq!(sent.last_point, 10);
        assert!(db.sent_alert(1, due, "app:2").unwrap().is_none());

        assert_eq!(db.active_alerts(ch).unwrap(), [sent]);
        db.resolve_alert(1, due, ch).unwrap();
        assert!(db.active_alerts(ch).unwrap().is_empty());
    }

    /// Databases from when there was a Telegram bot have an extra column and
    /// two extra tables, which are left alone.
    #[test]
    fn older_databases_still_work() {
        let db = Db::open(":memory:").unwrap();
        db.conn
            .execute_batch("ALTER TABLE alert_log ADD COLUMN message_id INTEGER")
            .unwrap();
        db.record_push(1, "2026-12-14 09:00", "app:1", "Walk Jax", 10, 12)
            .unwrap();
        assert_eq!(db.active_alerts("app:1").unwrap()[0].last_point, 10);
    }

    #[test]
    fn older_databases_gain_the_clear_column() {
        let conn = Connection::open_in_memory().unwrap();
        create_tables(&conn).unwrap();
        conn.execute_batch(
            "ALTER TABLE alert_log DROP COLUMN clear_owed;
             INSERT INTO alert_log VALUES (1, '2026-12-14 09:00', 'app:1', 'x', 0, 0, 1, 1, '');",
        )
        .unwrap();
        for _ in 0..2 {
            create_tables(&conn).unwrap();
        }
        let owed: i64 = conn
            .query_row("SELECT clear_owed FROM alert_log", [], |r| r.get(0))
            .unwrap();
        assert_eq!(owed, 0);
    }

    #[test]
    fn a_swipe_is_passed_on_until_the_next_push() {
        let db = Db::open(":memory:").unwrap();
        let due = "2026-12-14 09:00";
        for ch in ["app:1", "app:2"] {
            db.record_push(1, due, ch, "Walk Jax", 0, 0).unwrap();
        }
        let long_ago = NaiveDateTime::default();
        let owed = |ch: &str| db.clears_owed(ch, long_ago).unwrap();
        db.dismiss_alert(1, due, "app:1").unwrap();
        assert!(owed("app:1").is_empty(), "it did the swiping");
        assert_eq!(owed("app:2"), [(1, due.to_string())]);
        assert_eq!(db.active_alerts("app:2").unwrap().len(), 1, "still open");
        let later = crate::clock::now() + chrono::Duration::hours(1);
        assert!(
            db.clears_owed("app:2", later).unwrap().is_empty(),
            "too old"
        );
        // A new notification mustn't be removed for the old one's sake.
        db.record_push(1, due, "app:2", "Walk Jax", 10, 10).unwrap();
        assert!(owed("app:2").is_empty());
    }

    #[test]
    fn state_is_replaced() {
        let db = Db::open(":memory:").unwrap();
        assert_eq!(db.get_state("k").unwrap(), None);
        db.set_state("k", "1").unwrap();
        db.set_state("k", "2").unwrap();
        assert_eq!(db.get_state("k").unwrap().as_deref(), Some("2"));
    }
}
