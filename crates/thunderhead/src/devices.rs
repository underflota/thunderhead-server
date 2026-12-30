//! Phones and watches allowed to use todod's API.
//!
//! Each has its own token, so one can be removed without touching the others.
//! Only a token's hash is stored: a copy of the database lets nobody in.

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::Serialize;

use crate::db::Db;
use crate::timeparse::FORMAT;

pub(crate) fn create_tables(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS devices (
            id         INTEGER PRIMARY KEY AUTOINCREMENT, -- names a channel, so never reused
            name       TEXT NOT NULL,
            kind       TEXT NOT NULL CHECK (kind IN ('phone', 'watch')),
            token_hash TEXT NOT NULL UNIQUE,
            added_by   INTEGER,          -- the phone that added this watch
            push_token TEXT,             -- its address at Apple's push service
            push_env   TEXT CHECK (push_env IN ('sandbox', 'production')),
            paired_at  TEXT NOT NULL,
            last_used  TEXT NOT NULL,
            push_relay TEXT,
            push_key   TEXT
        );",
    )?;
    // Databases from before pushes went through a relay.
    let has_relay = conn
        .prepare("SELECT 1 FROM pragma_table_info('devices') WHERE name = 'push_relay'")?
        .exists([])?;
    if !has_relay {
        conn.execute_batch(
            "ALTER TABLE devices ADD COLUMN push_relay TEXT;
             ALTER TABLE devices ADD COLUMN push_key TEXT;",
        )?;
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Device {
    pub id: i64,
    pub name: String,
    /// "phone" or "watch".
    pub kind: String,
    #[serde(skip)]
    pub push: Option<PushAddress>,
    /// The phone that added this watch.
    #[serde(skip)]
    pub added_by: Option<i64>,
    pub paired_at: String,
    pub last_used: String,
}

/// Where this device's notifications go, all as its app said.
#[derive(Clone, PartialEq)]
pub struct PushAddress {
    /// The device's address at Apple.
    pub token: String,
    /// "sandbox" for a build run from Xcode, "production" for TestFlight.
    pub env: String,
    /// The push relay's address: "https://push.example.com".
    pub relay: String,
    /// What notes for it are encrypted with, in base64.
    pub key: String,
}

/// Without the address and the key, so that they can't end up in a log.
impl std::fmt::Debug for PushAddress {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "PushAddress({}, {})", self.env, self.relay)
    }
}

impl Device {
    /// The device's alert channel.
    pub fn channel(&self) -> String {
        channel(self.id)
    }

    /// Its conversation with the model. A watch shares its phone's, so that
    /// "move it to friday" works on either.
    pub fn conversation(&self) -> String {
        channel(self.added_by.unwrap_or(self.id))
    }
}

fn channel(id: i64) -> String {
    format!("app:{id}")
}

const COLUMNS: &str = "id, name, kind, push_token, push_env, paired_at, last_used, added_by, \
                       push_relay, push_key";

impl Db {
    pub fn add_device(
        &self,
        name: &str,
        kind: &str,
        token_hash: &str,
        added_by: Option<i64>,
    ) -> Result<Device> {
        self.conn.execute(
            "INSERT INTO devices (name, kind, token_hash, added_by, paired_at, last_used)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
            params![name, kind, token_hash, added_by, now()],
        )?;
        Ok(self.conn.query_row(
            &format!("SELECT {COLUMNS} FROM devices WHERE id = ?1"),
            [self.conn.last_insert_rowid()],
            row_to_device,
        )?)
    }

    pub fn devices(&self) -> Result<Vec<Device>> {
        let mut stmt = self
            .conn
            .prepare(&format!("SELECT {COLUMNS} FROM devices ORDER BY id"))?;
        let rows = stmt.query_map([], row_to_device)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn device_by_token(&self, token_hash: &str) -> Result<Option<Device>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {COLUMNS} FROM devices WHERE token_hash = ?1"),
                [token_hash],
                row_to_device,
            )
            .optional()?)
    }

    /// Removes a device and any it added: a lost phone must not leave behind
    /// a watch it let in. Returns those removed.
    pub fn remove_device(&self, id: i64) -> Result<Vec<Device>> {
        self.atomically(|db| {
            let mut stmt = db.conn.prepare(&format!(
                "DELETE FROM devices WHERE id = ?1 OR added_by = ?1 RETURNING {COLUMNS}"
            ))?;
            let gone: Vec<Device> = stmt
                .query_map([id], row_to_device)
                .and_then(Iterator::collect)?;
            for d in &gone {
                db.conn
                    .execute("DELETE FROM alert_log WHERE channel = ?1", [d.channel()])?;
            }
            Ok(gone)
        })
    }

    /// Notes that a device was seen, to the hour: this runs on every request,
    /// and each write wakes everything that watches the database.
    pub fn touch_device(&self, d: &Device) -> Result<()> {
        let now = now();
        if now.get(..13) != d.last_used.get(..13) {
            self.conn.execute(
                "UPDATE devices SET last_used = ?2 WHERE id = ?1",
                params![d.id, now],
            )?;
        }
        Ok(())
    }

    /// Sets where a device's notifications go. The address belongs to the app
    /// on that device, so it is taken from any earlier pairing that had it.
    pub fn set_push_address(&self, id: i64, to: &PushAddress) -> Result<()> {
        self.atomically(|db| {
            db.clear_push_address_except(&to.token, id)?;
            db.conn.execute(
                "UPDATE devices SET push_token = ?2, push_env = ?3, push_relay = ?4, push_key = ?5
                 WHERE id = ?1",
                params![id, to.token, to.env, to.relay, to.key],
            )?;
            Ok(())
        })
    }

    /// Forgets an address Apple says is no longer in use.
    pub fn clear_push_address(&self, token: &str) -> Result<()> {
        self.clear_push_address_except(token, -1)
    }

    fn clear_push_address_except(&self, token: &str, id: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE devices
             SET push_token = NULL, push_env = NULL, push_relay = NULL, push_key = NULL
             WHERE push_token = ?1 AND id != ?2",
            params![token, id],
        )?;
        Ok(())
    }
}

fn now() -> String {
    crate::clock::now().format(FORMAT).to_string()
}

fn row_to_device(r: &Row) -> rusqlite::Result<Device> {
    // All or nothing: one from before the relay waits for its app's update.
    let push = match (r.get(3)?, r.get(4)?, r.get(8)?, r.get(9)?) {
        (Some(token), Some(env), Some(relay), Some(key)) => Some(PushAddress {
            token,
            env,
            relay,
            key,
        }),
        _ => None,
    };
    Ok(Device {
        id: r.get(0)?,
        name: r.get(1)?,
        kind: r.get(2)?,
        push,
        paired_at: r.get(5)?,
        last_used: r.get(6)?,
        added_by: r.get(7)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn address(token: &str) -> PushAddress {
        PushAddress {
            token: token.into(),
            env: "sandbox".into(),
            relay: "https://push.example.com".into(),
            key: "k".into(),
        }
    }

    #[test]
    fn removing_a_phone_removes_its_watch() {
        let db = Db::open(":memory:").unwrap();
        let phone = db.add_device("Phone", "phone", "h1", None).unwrap();
        let watch = db
            .add_device("Watch", "watch", "h2", Some(phone.id))
            .unwrap();
        let other = db.add_device("iPad", "phone", "h3", None).unwrap();
        assert_eq!(watch.conversation(), phone.conversation());
        assert_ne!(watch.channel(), phone.channel());
        assert_ne!(other.conversation(), phone.conversation());
        db.record_push(1, "2026-12-14 09:00", &watch.channel(), "x", 0, 0)
            .unwrap();

        assert_eq!(db.device_by_token("h2").unwrap(), Some(watch.clone()));
        assert_eq!(db.remove_device(phone.id).unwrap().len(), 2);
        assert_eq!(db.device_by_token("h2").unwrap(), None);
        assert!(db.active_alerts(&watch.channel()).unwrap().is_empty());
        assert_eq!(db.devices().unwrap(), [other]);
        assert!(db.add_device("New", "phone", "h4", None).unwrap().id > 3);
    }

    #[test]
    fn a_push_address_belongs_to_one_device() {
        let db = Db::open(":memory:").unwrap();
        let old = db.add_device("Phone", "phone", "h1", None).unwrap();
        let new = db.add_device("Phone", "phone", "h2", None).unwrap();
        db.set_push_address(old.id, &address("aa")).unwrap();
        db.set_push_address(new.id, &address("aa")).unwrap();
        let push =
            |db: &Db| -> Vec<_> { db.devices().unwrap().into_iter().map(|d| d.push).collect() };
        assert_eq!(push(&db), [None, Some(address("aa"))]);
        db.clear_push_address("aa").unwrap();
        assert_eq!(push(&db), [None, None]);
    }

    #[test]
    fn devices_from_before_the_relay_wait_for_their_app() {
        let conn = Connection::open_in_memory().unwrap();
        create_tables(&conn).unwrap();
        conn.execute_batch(
            "ALTER TABLE devices DROP COLUMN push_relay;
             ALTER TABLE devices DROP COLUMN push_key;
             INSERT INTO devices VALUES (1, 'Phone', 'phone', 'h', NULL, 'aa', 'sandbox', '', '');",
        )
        .unwrap();
        for _ in 0..2 {
            create_tables(&conn).unwrap();
        }
        let sql = format!("SELECT {COLUMNS} FROM devices");
        let d = conn.query_row(&sql, [], row_to_device).unwrap();
        assert_eq!((d.name.as_str(), d.push), ("Phone", None));
    }
}
