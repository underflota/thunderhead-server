//! The one source of "now".
//!
//! Times are stored as wall-clock strings with no zone (design.md §9.6), so
//! every process must agree on which wall clock that is. Rather than trusting
//! the host's zone (a server might be on UTC), each program calls `set_zone`
//! with `[time] zone` from `todo.toml` at startup, and everything else calls
//! `now()`.

use std::sync::OnceLock;

use anyhow::{Result, anyhow};
use chrono::{Local, NaiveDateTime, Utc};
use chrono_tz::Tz;
use serde::Deserialize;

static ZONE: OnceLock<Tz> = OnceLock::new();

#[derive(Debug, Clone, Deserialize)]
pub struct TimeConfig {
    /// IANA zone name, e.g. "America/New_York". Empty means the host's zone.
    #[serde(default)]
    pub zone: String,
}

/// Fixes the zone for this process. Call once, before anything asks the time.
/// An empty name means the host's zone, looked up by name so that clients can
/// be told which it is.
pub fn set_zone(name: &str) -> Result<()> {
    if name.is_empty() {
        let host = iana_time_zone::get_timezone().ok();
        let tz = host.and_then(|n| n.parse().ok()).ok_or_else(|| {
            anyhow!(
                "can't tell this machine's time zone; set [time] zone, e.g. \"America/New_York\""
            )
        })?;
        let _ = ZONE.set(tz);
        return Ok(());
    }
    let tz: Tz = name
        .parse()
        .map_err(|_| anyhow!("unknown time zone {name:?} (expected e.g. \"America/New_York\")"))?;
    ZONE.set(tz).map_err(|_| anyhow!("time zone already set"))?;
    Ok(())
}

/// The zone in effect.
pub fn zone_name() -> String {
    match ZONE.get() {
        Some(tz) => tz.name().to_string(),
        None => "host local time".to_string(), // `set_zone` was never called,
    }
}

/// Current wall-clock time in the configured zone.
pub fn now() -> NaiveDateTime {
    match ZONE.get() {
        Some(tz) => Utc::now().with_timezone(tz).naive_local(),
        None => Local::now().naive_local(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_unknown_zones() {
        assert!(set_zone("Mars/Olympus").is_err());
        assert!(set_zone("").is_ok());
    }
}
