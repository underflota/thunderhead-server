//! todod: the todo-agent daemon.
//!
//! Owns the task database and the LLM agent (via Ollama), checks for overdue
//! tasks every minute, notifies the apps, and serves them and the REPL over
//! HTTP. See docs/design.md.

/// A timestamped line on stderr (journald or the log file captures it).
#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => {
        eprintln!("{} {}", thunderhead::clock::now().format("%Y-%m-%d %H:%M:%S"), format!($($arg)*))
    };
}

mod agent;
mod alerts;
mod api;
mod config;
mod devices;
mod groceries;
mod http;
mod kroger;
mod ollama;
mod push;
#[cfg(test)]
mod spec;
mod speech;
mod sync;
mod tools;
mod tune;
mod worker;

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use thunderhead::clock;
use thunderhead::db::Db;

use crate::agent::Agent;
use crate::alerts::{AppSide, Hub, Scheduler, Times};
use crate::api::Api;
use crate::config::Config;
use crate::groceries::Groceries;
use crate::ollama::Ollama;
use crate::push::Relay;
use crate::speech::Whisper;
use crate::tools::ToolServer;
use crate::worker::{Chat, Worker};

const USAGE: &str = "usage: todod [run] [OPTIONS]      run the daemon (foreground; Ctrl-C stops it)
       todod pair-device          allow an iPhone and its watch (todod must be running)
       todod devices              list paired phones and watches
       todod unpair-device ID     remove one (and the watch a phone added)
       todod groceries            sort the grocery list on standard input
       todod stores ZIP           list Kroger stores near a ZIP code, for [groceries] store
       todod tune [--apply]       pick the best model for this machine (see todod tune -h)

options:
  --config PATH   config file (default: ./todo.toml, else built-in defaults)
  --db PATH       SQLite file (overrides [database] path)
  --bind ADDR     API address (overrides [daemon] bind), e.g. 127.0.0.1:8090
  -v              log model timings and tool results";

/// How long a stop waits for an in-flight agent request.
const STOP_GRACE: Duration = Duration::from_secs(25);

struct Args {
    command: String,
    target: Option<String>,
    config: Option<String>,
    db: Option<String>,
    bind: Option<String>,
    verbose: bool,
}

fn parse_args() -> Result<Option<Args>> {
    let mut a = Args {
        command: "run".into(),
        target: None,
        config: None,
        db: None,
        bind: None,
        verbose: false,
    };
    let mut args = std::env::args().skip(1);
    let mut positional = Vec::new();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--config" => a.config = args.next(),
            "--db" => a.db = args.next(),
            "--bind" => a.bind = args.next(),
            "-v" | "--verbose" => a.verbose = true,
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(None);
            }
            s if s.starts_with('-') => bail!("unknown option {s:?}\n\n{USAGE}"),
            s => positional.push(s.to_string()),
        }
    }
    let mut positional = positional.into_iter();
    if let Some(c) = positional.next() {
        a.command = c;
    }
    a.target = positional.next();
    Ok(Some(a))
}

fn main() {
    if let Err(e) = real_main() {
        eprintln!("todod: {e:#}");
        std::process::exit(1);
    }
}

fn real_main() -> Result<()> {
    // `tune` has its own options.
    if std::env::args().nth(1).as_deref() == Some("tune") {
        return tune::main(std::env::args().skip(2));
    }
    let Some(args) = parse_args()? else {
        return Ok(());
    };
    let (mut config, source): (Config, _) = thunderhead::config::load(args.config.as_deref())?;
    clock::set_zone(&config.time.zone)?;
    if let Some(db) = &args.db {
        config.database.path = db.clone();
    }
    if let Some(bind) = &args.bind {
        config.daemon.bind = bind.clone();
    }
    match args.command.as_str() {
        "run" => run(config, &source, &args),
        "pair-device" => devices::pair(&config),
        "devices" => devices::list(&config),
        "unpair-device" => {
            let usage = || anyhow!("usage: todod unpair-device ID (see `todod devices`)");
            devices::unpair(&config, args.target.as_deref().ok_or_else(usage)?)
        }
        "groceries" => groceries::sort_stdin(&config),
        "stores" => {
            let usage = || anyhow!("usage: todod stores ZIP");
            groceries::print_stores(&config, args.target.as_deref().ok_or_else(usage)?)
        }
        other => bail!("unknown command {other:?}\n\n{USAGE}"),
    }
}

fn run(config: Config, source: &str, args: &Args) -> Result<()> {
    let started = clock::now().format("%Y-%m-%d %H:%M:%S").to_string();
    log!(
        "todod {} starting (config: {source}, time zone: {}, database: {})",
        env!("CARGO_PKG_VERSION"),
        clock::zone_name(),
        config.database.path
    );

    // SIGTERM (systemd, launchd, the control script) and Ctrl-C both set this.
    let stop = Arc::new(AtomicBool::new(false));
    for sig in [signal_hook::consts::SIGTERM, signal_hook::consts::SIGINT] {
        signal_hook::flag::register(sig, stop.clone())?;
    }

    let db_path = config.database.path.clone();
    Db::open(&db_path)?; // create tables up front
    let token = config.api_token()?;
    log!("API token from {}", token.source);

    let ollama = config
        .llm
        .is_on()
        .then(|| Arc::new(Ollama::new(config.llm.clone())));
    match &ollama {
        Some(o) => wait_for(o),
        None => log!("Chat: off (no [llm] url), and so are speech and grocery lists"),
    }

    // A recording is answered by the model.
    let speech = Whisper::new(&config.speech).filter(|_| config.llm.is_on());
    match speech.as_ref().map(Whisper::check) {
        Some(Ok(())) => log!("Speech: on ({})", config.speech.url),
        // It may still be loading its model.
        Some(Err(e)) => log!("Speech: {e:#}; recordings will fail until it answers"),
        None => log!("Speech: off"),
    }

    let worker = if config.llm.is_on() {
        let mut agent = Agent::new(
            Ollama::new(config.llm.clone()),
            ToolServer::new(Db::open(&db_path)?, &config.agent)?,
            &config.agent,
        );
        agent.verbose = args.verbose;
        Some(Worker::spawn(agent)?)
    } else {
        None
    };
    let hub = Arc::new(Hub::default());

    let app_side = if config.push.enabled {
        log!("Notifications: on, through the relay each app names");
        Some(AppSide {
            push: Arc::new(Relay::new(&Db::open(&db_path)?)?),
            times: Times::new(&config.alerts.app, &config.alerts.events.before)?,
        })
    } else {
        log!("Notifications: off ([push] enabled is false)");
        None
    };
    let notifications = app_side.is_some();

    Scheduler {
        db: Db::open(&db_path)?,
        hub: hub.clone(),
        repl: config.alerts.repl.clone(),
        before: config.alerts.events.before.clone(),
        app: app_side,
    }
    .spawn()?;

    // A mistake in these settings mustn't stop everything else.
    let groceries = match &ollama {
        Some(o) if config.groceries.enabled => match Groceries::new(&config.groceries, o.clone()) {
            Ok(g) => {
                let aisles = if g.has_aisles() {
                    "on"
                } else {
                    "off (no [groceries] store and client id)"
                };
                log!("Grocery aisles: {aisles}");
                Some(g)
            }
            Err(e) => {
                log!("WARNING: grocery lists are off: {e:#}");
                None
            }
        },
        _ => {
            log!("Grocery lists: off");
            None
        }
    };

    let listener = std::net::TcpListener::bind(&config.daemon.bind)
        .with_context(|| format!("can't listen on {}", config.daemon.bind))?;
    log!("API listening on http://{}", config.daemon.bind);
    let api = Arc::new(Api {
        chat: worker.clone().map(|w| Arc::new(w) as Arc<dyn Chat>),
        db_path,
        owner: devices::hash(&token.value),
        hub,
        ollama,
        speech,
        groceries,
        notifications,
        http_relays: config.push.allow_http,
        started,
        recent: Default::default(),
    });
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    http::serve(&runtime, listener, api, stop.clone())?; // returns once a stop signal arrives

    log!("stopping: no new requests");
    let deadline = Instant::now() + STOP_GRACE;
    let busy = || worker.as_ref().is_some_and(|w| w.busy());
    while busy() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(100));
    }
    if busy() {
        log!("stopped with a request still running");
    }
    // Let the last replies out.
    runtime.shutdown_timeout(Duration::from_millis(500));
    log!("stopped");
    // Other threads (alert streams) end with the process.
    std::process::exit(0);
}

/// Waits a little for Ollama, which may be starting too. todod runs anyway:
/// requests report the error until it's back.
fn wait_for(ollama: &Ollama) {
    let config = &ollama.config;
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match ollama.check() {
            Ok(()) => {
                log!("Ollama ok at {} (model {})", config.url, config.model);
                return;
            }
            Err(e) if Instant::now() > deadline => {
                log!("WARNING: {e:#}. Continuing; chat will fail until this is fixed.");
                return;
            }
            Err(_) => thread::sleep(Duration::from_secs(2)),
        }
    }
}

/// Pairing needs the daemon, which receives the code.
fn check_running(config: &Config) -> Result<()> {
    let up = ureq::get(&format!("http://{}/health", config.daemon.bind))
        .timeout(Duration::from_secs(3))
        .call();
    if up.is_err() {
        bail!(
            "todod isn't running at {}; start it first",
            config.daemon.bind
        );
    }
    Ok(())
}
