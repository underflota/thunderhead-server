//! calendar: the web calendar over the task database.
//!
//! The page (`static/`) is compiled into the binary. It reads and edits
//! through `/api` (`store.rs` and `thunderhead::edit`), and subscribes to
//! `/events` (Server-Sent Events): each connection polls SQLite's
//! `data_version`, which changes whenever another connection commits, and
//! tells the page to reload its data. It first sends the page's version, so a
//! tab left open across an upgrade reloads itself.
//!
//! There is no login. Listens on [calendar] bind: localhost by default, every
//! interface when installed by scripts/deploy.sh. Editing is on only when
//! nobody else can connect, unless [calendar] allow_edits says otherwise;
//! while it's off the database is only ever opened read-only.

mod store;

use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{Read, Write};
use std::net::IpAddr;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::json;
use thunderhead::clock::TimeConfig;
use thunderhead::config::DatabaseConfig;
use thunderhead::db::Db;
use thunderhead::edit::{self, Error};
use thunderhead::query::param;
use tiny_http::{Header, Method, Request, Response, Server};

/// Everything the page is made of: (path, content type, body).
macro_rules! assets {
    ($($path:literal: $mime:literal),* $(,)?) => {
        &[$(($path, $mime, include_bytes!(concat!("../static", $path)))),*]
    };
}
const ASSETS: &[(&str, &str, &[u8])] = assets! {
    "/index.html": "text/html; charset=utf-8",
    "/app.css": "text/css; charset=utf-8",
    "/app.js": "text/javascript; charset=utf-8",
    "/clouds-far.svg": "image/svg+xml",
    "/clouds-mid.svg": "image/svg+xml",
    "/clouds-near.svg": "image/svg+xml",
    "/hills.svg": "image/svg+xml",
    "/house.svg": "image/svg+xml",
    "/rain-back.svg": "image/svg+xml",
    "/rain-front.svg": "image/svg+xml",
    "/thunderhead.svg": "image/svg+xml",
    "/tree.svg": "image/svg+xml",
    "/fonts/fraunces-soft.woff2": "font/woff2",
    "/fonts/nunito-latin.woff2": "font/woff2",
    "/fonts/nunito-latin-ext.woff2": "font/woff2",
};
/// Replaced in the page by `page_version()`.
const VERSION_SLOT: &str = "{{PAGE_VERSION}}";
/// Task text is user data: this backs up the page's own escaping.
const CSP: &str = "default-src 'self'; style-src 'self' 'unsafe-inline'; \
                   img-src 'self' data:; frame-ancestors 'none'";
const MAX_BODY: u64 = 256 * 1024;
const POLL: Duration = Duration::from_millis(300);
/// Comment lines keep proxies from closing the stream and reveal dead clients.
const KEEPALIVE: Duration = Duration::from_secs(15);

const USAGE: &str = "usage: calendar [--config PATH] [--db PATH] [--bind ADDR] [--port PORT]

  --config PATH  config file (default: ./todo.toml, else built-in defaults)
  --db PATH      SQLite file written by todod (overrides [database] path)
  --bind ADDR    address to listen on (overrides [calendar] bind)
  --port PORT    port to serve on (overrides [calendar] port)";

/// The calendar's view of `todo.toml`.
#[derive(Deserialize)]
struct CalendarConfig {
    database: DatabaseConfig,
    calendar: ServerConfig,
    time: Option<TimeConfig>,
}

#[derive(Deserialize)]
struct ServerConfig {
    #[serde(default = "localhost")]
    bind: String,
    port: u16,
    /// Unset: only while `bind` is this machine alone.
    allow_edits: Option<bool>,
}

fn localhost() -> String {
    "127.0.0.1".into()
}

fn main() -> Result<()> {
    let mut config_path = None;
    let mut db_override = None;
    let mut port_override = None;
    let mut bind_override = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--config" => config_path = args.next(),
            "--db" => db_override = args.next(),
            "--bind" => bind_override = args.next(),
            "--port" => port_override = Some(args.next().unwrap_or_default().parse()?),
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            other => bail!("unknown argument {other:?}\n\n{USAGE}"),
        }
    }

    let (config, _): (CalendarConfig, _) = thunderhead::config::load(config_path.as_deref())?;
    let db_path = db_override.unwrap_or(config.database.path);
    let port: u16 = port_override.unwrap_or(config.calendar.port);
    let bind = bind_override.unwrap_or(config.calendar.bind);
    // "Now" decides what is overdue.
    if let Some(time) = &config.time {
        thunderhead::clock::set_zone(&time.zone)?;
    }

    Db::open_read_only(&db_path)?; // fail fast on a missing or bad file
    let server = Server::http((bind.as_str(), port))
        .map_err(|e| anyhow!("can't listen on {bind}:{port}: {e}"))?;
    let private = is_loopback(&bind);
    let can_edit = config.calendar.allow_edits.unwrap_or(private);
    println!(
        "calendar: http://{bind}:{port}  ({} {db_path})",
        if can_edit {
            "editing"
        } else {
            "read-only, watching"
        }
    );
    if can_edit && !private {
        println!("calendar: warning: anyone who can reach {bind}:{port} can edit tasks (no login)");
    }

    let app = Arc::new(App {
        db_path,
        can_edit,
        private,
    });
    for request in server.incoming_requests() {
        let app = app.clone();
        thread::spawn(move || {
            if let Err(e) = app.handle(request) {
                eprintln!("request failed: {e:#}");
            }
        });
    }
    Ok(())
}

struct App {
    db_path: String,
    can_edit: bool,
    /// Listening on this machine only.
    private: bool,
}

impl App {
    fn handle(&self, mut request: Request) -> Result<()> {
        let url = request.url().to_string();
        let (path, query) = url.split_once('?').unwrap_or((&url, ""));
        if let Some(api) = path.strip_prefix("/api/") {
            let (status, body) = match self.api(&mut request, api, query) {
                Ok(body) => (200, body),
                Err(e) => {
                    if let Error::Other(e) = &e {
                        eprintln!("{} {path}: {e:#}", request.method());
                    }
                    let (status, message) = e.status();
                    (status, json!({ "error": message }).to_string())
                }
            };
            return Ok(request.respond(
                Response::from_string(body)
                    .with_status_code(status)
                    .with_header(header("Content-Type", "application/json"))
                    .with_header(header("Cache-Control", "no-store"))
                    .with_header(header("X-Content-Type-Options", "nosniff")),
            )?);
        }
        match path {
            "/events" => stream_events(request, &self.db_path),
            // "/&static" is the page with its animations off.
            "/" | "/&static" => respond_asset(request, "/index.html"),
            _ => respond_asset(request, path),
        }
    }

    /// Answers an API request with JSON.
    fn api(&self, request: &mut Request, path: &str, query: &str) -> edit::Result<String> {
        let method = request.method().clone();
        let parts: Vec<&str> = path.split('/').collect();
        if method == Method::Get {
            let db = Db::open_read_only(&self.db_path)?;
            return match parts[..] {
                ["dashboard"] => reply(&store::dashboard(&db, self.can_edit)?),
                ["events"] => {
                    let date = |k| param(query, k).and_then(|v| v.parse().ok());
                    let (Some(from), Some(to)) = (date("from"), date("to")) else {
                        return Err(Error::Invalid("from and to must be dates.".into()));
                    };
                    reply(&store::events(&db, from, to)?)
                }
                ["search"] => reply(&store::search(&db, &param(query, "q").unwrap_or_default())?),
                ["tasks", id] => reply(&store::detail(&db, parse_id(id)?)?),
                _ => Err(Error::NotFound),
            };
        }

        self.check_edit(request)?;
        let db = Db::open(&self.db_path)?;
        match (method, &parts[..]) {
            (Method::Post, ["tasks"]) => reply(&edit::create(&db, body(request)?)?),
            (Method::Patch, ["tasks", id]) => {
                reply(&edit::patch(&db, parse_id(id)?, body(request)?)?)
            }
            (Method::Delete, ["tasks", id]) => reply(&edit::delete(&db, parse_id(id)?)?),
            (Method::Post, ["tasks", id, "move"]) => {
                reply(&edit::move_task(&db, parse_id(id)?, body(request)?)?)
            }
            (Method::Post, ["tasks", id, "complete"]) => {
                reply(&edit::finish(&db, parse_id(id)?, body(request)?)?)
            }
            (Method::Put, ["tasks", id, "history"]) => {
                reply(&edit::correct(&db, parse_id(id)?, body(request)?)?)
            }
            (Method::Delete, ["tasks", id, "history"]) => {
                let due_at = param(query, "due_at");
                reply(&edit::forget(&db, parse_id(id)?, due_at.as_deref())?)
            }
            _ => Err(Error::NotFound),
        }
    }

    /// Refuses edits when they're off, and edits another website makes
    /// through the user's browser. (With no login, being able to connect is
    /// the only credential, and the browser has it.)
    fn check_edit(&self, request: &Request) -> edit::Result<()> {
        let refuse = |m: &str| Err(Error::Invalid(m.into()));
        if !self.can_edit {
            return refuse("This calendar is read-only.");
        }
        let get = |name: &'static str| {
            let h = request.headers().iter().find(|h| h.field.equiv(name))?;
            Some(h.value.as_str())
        };
        let host = get("Host").unwrap_or_default();
        // A site can point its own name at 127.0.0.1; ours is never its name.
        if self.private && !is_loopback(host_name(host)) {
            return refuse("Edits must come from this machine.");
        }
        if get("Origin").is_some_and(|o| o.split_once("://").map(|(_, h)| h) != Some(host)) {
            return refuse("Edits must come from the calendar's own page.");
        }
        // Browsers send this cross-site only after asking, and we never agree.
        let is_json = get("Content-Type").is_some_and(|t| t.starts_with("application/json"));
        if *request.method() == Method::Post && !is_json {
            return refuse("Expected JSON.");
        }
        Ok(())
    }
}

/// "localhost:8080" → "localhost", "[::1]:8080" → "::1".
fn host_name(host: &str) -> &str {
    match host.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or_default(),
        None => host.split(':').next().unwrap_or_default(),
    }
}

fn is_loopback(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn parse_id(s: &str) -> edit::Result<i64> {
    s.parse().map_err(|_| Error::NotFound)
}

fn reply(value: &impl Serialize) -> edit::Result<String> {
    Ok(serde_json::to_string(value).map_err(anyhow::Error::from)?)
}

fn body<T: DeserializeOwned>(request: &mut Request) -> edit::Result<T> {
    serde_json::from_reader(request.as_reader().take(MAX_BODY))
        .map_err(|e| Error::Invalid(format!("Bad request: {e}")))
}

fn respond_asset(request: Request, path: &str) -> Result<()> {
    let Some((_, mime, body)) = ASSETS.iter().find(|(p, ..)| *p == path) else {
        return Ok(request.respond(Response::from_string("not found").with_status_code(404))?);
    };
    let body = match path {
        "/index.html" => page().into_bytes(),
        _ => body.to_vec(),
    };
    Ok(request.respond(
        Response::from_data(body)
            .with_header(header("Content-Type", mime))
            .with_header(header("Cache-Control", "no-cache"))
            .with_header(header("Content-Security-Policy", CSP))
            .with_header(header("X-Content-Type-Options", "nosniff")),
    )?)
}

/// Identifies the page this binary serves; changes whenever any part of it does.
fn page_version() -> String {
    let mut h = DefaultHasher::new();
    ASSETS.hash(&mut h);
    format!("{:016x}", h.finish())
}

/// The page, knowing its own version.
fn page() -> String {
    let (.., html) = ASSETS[0];
    String::from_utf8_lossy(html).replace(VERSION_SLOT, &page_version())
}

/// Holds the connection open and says so on connect and after every change. Returns when the browser goes away (the write fails).
fn stream_events(request: Request, db_path: &str) -> Result<()> {
    let db = Db::open_read_only(db_path)?;
    let mut out = request.into_writer();
    out.write_all(
        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n",
    )?;

    write!(out, "event: version\ndata: {}\n\n", page_version())?;

    let mut seen = None;
    let mut last_write = Instant::now();
    loop {
        let version = db.data_version()?;
        if seen != Some(version) {
            seen = Some(version);
            write!(out, "data: {version}\n\n")?;
            out.flush()?;
            last_write = Instant::now();
        } else if last_write.elapsed() > KEEPALIVE {
            out.write_all(b": keepalive\n\n")?;
            out.flush()?;
            last_write = Instant::now();
        }
        thread::sleep(POLL);
    }
}

fn header(name: &str, value: &str) -> Header {
    Header::from_bytes(name, value).expect("static header is valid")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_page_knows_its_version() {
        let html = String::from_utf8_lossy(ASSETS[0].2);
        assert_eq!(
            (ASSETS[0].0, html.matches(VERSION_SLOT).count()),
            ("/index.html", 1)
        );
        assert!(page().contains(&page_version()));
    }

    #[test]
    fn only_this_machine_counts_as_private() {
        for host in [
            "localhost:8080",
            "127.0.0.1:8080",
            "[::1]:8080",
            "localhost",
        ] {
            assert!(is_loopback(host_name(host)), "{host}");
        }
        for host in [
            "0.0.0.0",
            "192.168.1.5:8080",
            "localhost.evil.com",
            "evil.com:8080",
            "",
        ] {
            assert!(!is_loopback(host_name(host)), "{host}");
        }
    }
}
