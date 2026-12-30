//! todod's view of `todo.toml`, plus where its secrets come from.

use std::path::PathBuf;

use anyhow::{Context, Result};
use chrono::{NaiveTime, Weekday};
use serde::Deserialize;
use thunderhead::alerts::{Cadence, QuietHours};
use thunderhead::clock::TimeConfig;
use thunderhead::config::{DatabaseConfig, expand_home, read_secret};
use thunderhead::groceries::Department;

#[derive(Debug, Deserialize)]
pub struct Config {
    pub database: DatabaseConfig,
    pub time: TimeConfig,
    pub daemon: DaemonConfig,
    pub llm: LlmConfig,
    #[serde(default)]
    pub speech: SpeechConfig,
    pub agent: AgentConfig,
    #[serde(default)]
    pub push: PushConfig,
    pub alerts: AlertsConfig,
    pub groceries: GroceriesConfig,
}

#[derive(Debug, Deserialize)]
pub struct DaemonConfig {
    /// Address for the HTTP API, e.g. "127.0.0.1:8090" (local) or a LAN address.
    pub bind: String,
    /// Bearer token for the API; created on first start if missing.
    pub api_token_file: String,
    /// The address phones use, shown by `todod pair-device`. May be empty.
    #[serde(default)]
    pub public_url: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LlmConfig {
    /// Ollama base URL; keep it on localhost. Empty = no model: no chat, speech
    /// or grocery lists.
    pub url: String,
    pub model: String,
    pub num_ctx: usize,
    /// Cap on generated tokens per model turn (Ollama's num_predict).
    pub max_tokens: usize,
    /// Ollama's num_gpu: -1 lets Ollama decide; 0 forces CPU (to mimic a
    /// GPU-less server while developing on a Mac).
    #[serde(default = "default_num_gpu")]
    pub num_gpu: i64,
    /// Give up on a single model call after this long.
    pub timeout_secs: u64,
}

impl LlmConfig {
    pub fn is_on(&self) -> bool {
        !self.url.trim().is_empty()
    }
}

fn yes() -> bool {
    true
}

fn default_num_gpu() -> i64 {
    -1
}

/// Speech recognition, for recordings from the watch.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct SpeechConfig {
    /// whisper.cpp's server; keep it on localhost. Empty = no speech.
    pub url: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AgentConfig {
    /// Model turns per request before giving up (one tool round-trip each).
    pub max_steps: usize,
    /// Earlier exchanges kept per conversation, so follow-ups work. When
    /// exceeded, all but the latest are dropped at once (see agent.rs).
    pub history_turns: usize,
    /// A conversation idle this long starts fresh.
    pub idle_reset_minutes: u64,
    /// "18:00": when a task is due if the user gave no time. Empty = no date.
    #[serde(default)]
    pub default_due: String,
}

impl AgentConfig {
    pub fn default_due(&self) -> Result<Option<NaiveTime>> {
        time_setting("default_due", &self.default_due)
    }
}

/// A setting like "07:30"; empty means off.
fn time_setting(name: &str, value: &str) -> Result<Option<NaiveTime>> {
    let s = value.trim();
    if s.is_empty() {
        return Ok(None);
    }
    NaiveTime::parse_from_str(s, "%H:%M")
        .map(Some)
        .with_context(|| format!("{name} must look like \"07:30\", got {s:?}"))
}

/// Notifications for the apps.
#[derive(Debug, Clone, Deserialize)]
pub struct PushConfig {
    #[serde(default = "yes")]
    pub enabled: bool,
    /// Lets an app name a relay without https, to try one on this machine.
    #[serde(default)]
    pub allow_http: bool,
}

impl Default for PushConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            allow_http: false,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct AlertsConfig {
    pub app: Schedule,
    pub repl: Cadence,
    #[serde(default)]
    pub events: EventsConfig,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct EventsConfig {
    /// How many minutes ahead to announce an event.
    pub before: Vec<i64>,
}

/// When a channel that reaches a phone may push.
#[derive(Debug, Clone, Deserialize)]
pub struct Schedule {
    #[serde(flatten)]
    pub cadence: Cadence,
    /// "22:00-08:00"; pushes are held until it ends. Empty = none.
    pub quiet_hours: String,
    /// "07:30": when to send the day's summary. Empty = never.
    #[serde(default)]
    pub summary_at: String,
    /// "sun 18:00": when to send the week's. Empty = never.
    #[serde(default)]
    pub week_summary_at: String,
}

impl Schedule {
    pub fn quiet(&self) -> Result<Option<QuietHours>> {
        QuietHours::parse(&self.quiet_hours)
    }

    pub fn summary(&self) -> Result<Option<NaiveTime>> {
        time_setting("summary_at", &self.summary_at)
    }

    pub fn week_summary(&self) -> Result<Option<(Weekday, NaiveTime)>> {
        let s = self.week_summary_at.trim();
        if s.is_empty() {
            return Ok(None);
        }
        let parsed = s.split_once(' ').and_then(|(day, time)| {
            let time = NaiveTime::parse_from_str(time.trim(), "%H:%M").ok()?;
            Some((day.parse().ok()?, time))
        });
        parsed
            .map(Some)
            .with_context(|| format!("week_summary_at must look like \"sun 18:00\", got {s:?}"))
    }
}

/// Sorting a grocery list.
#[derive(Debug, Clone, Deserialize)]
pub struct GroceriesConfig {
    #[serde(default = "yes")]
    pub enabled: bool,
    /// The store's locationId at Kroger (`todod stores ZIP`). Empty = no aisles.
    pub store: String,
    /// The walk through the store: departments, and "aisles".
    pub order: Vec<String>,
    /// Names that head a list of things to buy elsewhere.
    pub other_stores: Vec<String>,
    /// From developer.kroger.com. Empty = no aisles.
    pub kroger_client_id: String,
    pub kroger_secret_file: String,
}

impl GroceriesConfig {
    pub fn check(&self) -> Result<()> {
        for name in &self.order {
            let known = name == "aisles" || Department::ALL.iter().any(|d| d.key() == name);
            anyhow::ensure!(known, "[groceries] order has an unknown part {name:?}");
        }
        Ok(())
    }

    /// When in the walk a part comes; ones left out come last.
    pub fn step(&self, part: &str) -> usize {
        let at = self.order.iter().position(|p| p == part);
        at.unwrap_or(self.order.len())
    }

    pub fn kroger_secret(&self) -> Result<String> {
        read_secret(&expand_home(&self.kroger_secret_file))
    }
}

/// Where a secret was found, for log lines.
pub struct Secret {
    pub value: String,
    pub source: String,
}

/// systemd's LoadCredential puts files in $CREDENTIALS_DIRECTORY; prefer those.
fn credential(name: &str) -> Option<PathBuf> {
    let dir = std::env::var_os("CREDENTIALS_DIRECTORY")?;
    let p = PathBuf::from(dir).join(name);
    p.exists().then_some(p)
}

impl Config {
    /// The API token: a systemd credential, else `api_token_file`, which is
    /// created with a fresh random token (mode 0600) if it doesn't exist.
    pub fn api_token(&self) -> Result<Secret> {
        if let Some(p) = credential("api_token") {
            return Ok(Secret {
                value: read_secret(&p)?,
                source: p.display().to_string(),
            });
        }
        let path = expand_home(&self.daemon.api_token_file);
        if !path.exists() {
            create_secret_file(&path, &random_token())?;
            eprintln!("todod: created a new API token in {}", path.display());
        }
        Ok(Secret {
            value: read_secret(&path)?,
            source: path.display().to_string(),
        })
    }
}

pub fn random_token() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Writes a new secret file readable only by its owner.
fn create_secret_file(path: &std::path::Path, value: &str) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("creating {}", path.display()))?;
    writeln!(f, "{value}")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_is_complete() {
        let c: Config = toml::from_str(thunderhead::config::DEFAULT_CONFIG).unwrap();
        assert_eq!(c.time.zone, "", "the machine's own");
        assert!(c.llm.is_on() && c.push.enabled && c.groceries.enabled);
        let app = &c.alerts.app;
        assert!(app.cadence.push_at.contains(&0));
        assert!(app.quiet().unwrap().is_some());
        assert!(app.summary().unwrap().is_some());
        assert_eq!(app.week_summary().unwrap().unwrap().0, Weekday::Sun);
        assert!(c.agent.default_due().unwrap().is_some());
        c.groceries.check().unwrap();
        assert_eq!(c.groceries.order.len(), Department::ALL.len() + 1);
    }

    #[test]
    fn tokens_are_random_hex() {
        let (a, b) = (random_token(), random_token());
        assert_eq!(a.len(), 64);
        assert_ne!(a, b);
    }
}
