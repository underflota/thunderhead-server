//! Letting phones and watches in: `todod pair-device`, and the commands to
//! list and remove them.
//!
//! `pair-device` leaves a one-time code in the database. The phone sends it
//! to `POST /pair` and gets a token of its own; a paired phone then gets one
//! for its watch, which has no comfortable way to type a code.

use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chrono::NaiveDateTime;
use sha2::{Digest, Sha256};
use thunderhead::clock;
use thunderhead::db::Db;
use thunderhead::devices::Device;
use thunderhead::timeparse::FORMAT;

use crate::config::{Config, random_token};

/// "CODE TRIES EXPIRES" while a code is waiting to be used.
const PAIR_KEY: &str = "app.pair";
const CODE_MINUTES: i64 = 10;
/// Wrong codes before the right one stops working too.
const MAX_TRIES: u32 = 5;
/// More than one person needs, and few enough that a stolen token can't fill
/// the database with new ones.
const MAX_DEVICES: usize = 20;
const MAX_NAME: usize = 60;

pub fn hash(token: &str) -> String {
    let digest = Sha256::digest(token.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// A code that's easy to type: no 0/O or 1/I.
pub fn pairing_code() -> String {
    use rand::Rng;
    const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let mut rng = rand::rng();
    (0..8)
        .map(|_| ALPHABET[rng.random_range(0..ALPHABET.len())] as char)
        .collect()
}

/// Adds a device and returns its token, which is not kept.
pub fn add(db: &Db, name: &str, kind: &str, by: Option<i64>) -> Result<Option<(String, Device)>> {
    if db.devices()?.len() >= MAX_DEVICES {
        return Ok(None);
    }
    let name: String = name
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_NAME)
        .collect();
    let name = match name.trim() {
        "" => kind,
        n => n,
    };
    let token = random_token();
    let device = db.add_device(name, kind, &hash(&token), by)?;
    Ok(Some((token, device)))
}

fn start_pairing(db: &Db, now: NaiveDateTime) -> Result<(String, NaiveDateTime)> {
    let code = pairing_code();
    let expires = now + chrono::Duration::minutes(CODE_MINUTES);
    db.set_state(PAIR_KEY, &format!("{code} 0 {}", expires.format(FORMAT)))?;
    Ok((code, expires))
}

/// Whether a code is waiting: if not, `/pair` needn't even read its request.
pub fn pairing(db: &Db, now: NaiveDateTime) -> Result<bool> {
    Ok(waiting(db, now)?.is_some())
}

fn waiting(db: &Db, now: NaiveDateTime) -> Result<Option<(String, u32, String)>> {
    let Some(state) = db.get_state(PAIR_KEY)? else {
        return Ok(None);
    };
    let mut parts = state.splitn(3, ' ');
    let (Some(code), Some(tries), Some(expires)) = (parts.next(), parts.next(), parts.next())
    else {
        return Ok(None);
    };
    let tries = tries.parse().unwrap_or(MAX_TRIES);
    let live = tries < MAX_TRIES && now.format(FORMAT).to_string().as_str() < expires;
    Ok(live.then(|| (code.into(), tries, expires.into())))
}

/// Swaps the code for a token, once. `None` if it's wrong, used or expired.
pub fn claim(
    db: &Db,
    said: &str,
    name: &str,
    now: NaiveDateTime,
) -> Result<Option<(String, Device)>> {
    let said: String = said
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect::<String>()
        .to_uppercase();
    db.atomically(|db| {
        let Some((code, tries, expires)) = waiting(db, now)? else {
            return Ok(None);
        };
        if said != code {
            db.set_state(PAIR_KEY, &format!("{code} {} {expires}", tries + 1))?;
            log!("api: wrong pairing code ({} of {MAX_TRIES})", tries + 1);
            return Ok(None);
        }
        db.set_state(PAIR_KEY, "")?;
        add(db, name, "phone", None)
    })
}

/// `todod pair-device`: shows a code, then waits for a phone to use it.
pub fn pair(config: &Config) -> Result<()> {
    crate::check_running(config)?;
    let db = Db::open(&config.database.path)?;
    if db.devices()?.len() >= MAX_DEVICES {
        bail!("{MAX_DEVICES} devices are paired already; remove one with `todod unpair-device ID`");
    }
    let known: Vec<i64> = db.devices()?.iter().map(|d| d.id).collect();
    let (code, expires) = start_pairing(&db, clock::now())?;
    println!("In the app, enter:\n");
    let url = config.daemon.public_url.trim();
    if url.is_empty() {
        println!("    Server  this machine's address ([daemon] public_url isn't set)");
    } else {
        println!("    Server  {url}");
    }
    println!("    Code    {}-{}", &code[..4], &code[4..]);
    println!(
        "\nThe code works once and expires at {}. Waiting...",
        expires.format("%H:%M")
    );
    while pairing(&db, clock::now())? {
        thread::sleep(Duration::from_secs(1));
    }
    match db.devices()?.iter().find(|d| !known.contains(&d.id)) {
        Some(d) => {
            println!("\nPaired \"{}\" (device {}).", d.name, d.id);
            Ok(())
        }
        None => bail!("not paired: the code expired, or was entered wrongly {MAX_TRIES} times"),
    }
}

pub fn list(config: &Config) -> Result<()> {
    let devices = Db::open(&config.database.path)?.devices()?;
    if devices.is_empty() {
        println!("No devices yet. Run `todod pair-device`.");
    }
    for d in devices {
        let push = match &d.push {
            Some(a) if a.env == "sandbox" => "notifications on (sandbox)",
            Some(_) => "notifications on",
            None => "no notifications",
        };
        println!(
            "{}  {}  ({}, paired {}, last used {}, {push})",
            d.id, d.name, d.kind, d.paired_at, d.last_used
        );
    }
    Ok(())
}

pub fn unpair(config: &Config, id: &str) -> Result<()> {
    let id = id.parse().context("ID must be a number")?;
    let gone = Db::open(&config.database.path)?.remove_device(id)?;
    if gone.is_empty() {
        println!("There is no device {id} (see `todod devices`).");
    }
    for d in gone {
        println!("Removed \"{}\" ({}).", d.name, d.kind);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(s, FORMAT).unwrap()
    }

    #[test]
    fn a_code_works_once() {
        let db = Db::open(":memory:").unwrap();
        let now = at("2026-12-25 10:00");
        assert!(claim(&db, "", "x", now).unwrap().is_none(), "no code yet");
        let (code, _) = start_pairing(&db, now).unwrap();
        let typed = format!(" {}-{} ", code[..4].to_lowercase(), &code[4..]);
        let (token, device) = claim(&db, &typed, " My\nphone ", now).unwrap().unwrap();
        assert_eq!(
            (device.name.as_str(), device.kind.as_str()),
            ("Myphone", "phone")
        );
        assert_eq!(db.device_by_token(&hash(&token)).unwrap(), Some(device));
        assert!(claim(&db, &code, "x", now).unwrap().is_none());
    }

    #[test]
    fn a_code_dies_after_five_wrong_tries_or_ten_minutes() {
        let db = Db::open(":memory:").unwrap();
        let now = at("2026-12-25 10:00");
        let (code, _) = start_pairing(&db, now).unwrap();
        for _ in 0..MAX_TRIES {
            assert!(pairing(&db, now).unwrap());
            assert!(claim(&db, "WRONG", "x", now).unwrap().is_none());
        }
        assert!(claim(&db, &code, "x", now).unwrap().is_none());

        let (code, _) = start_pairing(&db, now).unwrap();
        let late = at("2026-12-25 10:10");
        assert!(claim(&db, &code, "x", late).unwrap().is_none());
        assert!(db.devices().unwrap().is_empty());
    }

    #[test]
    fn there_is_a_limit_on_devices() {
        let db = Db::open(":memory:").unwrap();
        for _ in 0..MAX_DEVICES {
            assert!(add(&db, "", "watch", None).unwrap().is_some());
        }
        assert!(add(&db, "", "watch", None).unwrap().is_none());
    }
}
