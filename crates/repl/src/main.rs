//! repl: a terminal client for todod. Type requests in plain English; overdue
//! alerts appear above the prompt.
//!
//! All the work (the model, the database, the alert rules) happens in todod,
//! locally or on the home server; this program only talks HTTP to it, so it
//! starts instantly and can run on another machine on the network.

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use rustyline::error::ReadlineError;
use rustyline::{DefaultEditor, ExternalPrinter};
use serde::Deserialize;
use serde_json::{Value, json};
use thunderhead::alerts::Alert;
use thunderhead::config::{expand_home, read_secret};
use thunderhead::db::Task;

const USAGE: &str = "usage: repl [--config PATH] [--server URL] [-v] [-e \"request\"] [--no-alerts]

  --config PATH  config file (default: ./todo.toml, else built-in defaults)
  --server URL   todod's address (overrides [client] server)
  -e REQUEST     send one request and exit (no alerts)
  --no-alerts    don't show overdue reminders
  -v             show timings

Overdue tasks are announced as they come due (every minute by default; see
[alerts.repl] in todo.toml) until they are done or rescheduled.
Commands: /list open tasks, /all everything, /status todod's health,
/help, /quit (or Ctrl-D). Arrow keys edit and browse history; Ctrl-R searches.";

#[derive(Deserialize)]
struct ReplConfig {
    client: ClientConfig,
}

#[derive(Deserialize)]
struct ClientConfig {
    server: String,
    token_file: String,
}

struct Client {
    http: ureq::Agent,
    server: String,
    token: String,
}

impl Client {
    fn get(&self, path: &str) -> Result<Value> {
        self.send(self.http.get(&format!("{}/v1{path}", self.server)), None)
    }

    fn post(&self, path: &str, body: Value) -> Result<Value> {
        self.send(
            self.http.post(&format!("{}/v1{path}", self.server)),
            Some(body),
        )
    }

    /// Whether todod speaks this program's version of the API.
    fn check(&self) -> Result<()> {
        let config = self.get("/config").map_err(|e| {
            if e.to_string().ends_with("(404)") {
                anyhow!("the todod at {} is too old for this REPL", self.server)
            } else {
                e
            }
        })?;
        if config["features"]["chat"].is_null() {
            eprintln!("(This server has no model to talk to; /list, /all and /status work.)");
        }
        Ok(())
    }

    fn send(&self, req: ureq::Request, body: Option<Value>) -> Result<Value> {
        let req = req.set("Authorization", &format!("Bearer {}", self.token));
        let resp = match body {
            Some(b) => req.send_json(b),
            None => req.call(),
        };
        match resp {
            Ok(r) => Ok(r.into_json()?),
            Err(ureq::Error::Status(401, _)) => {
                bail!("todod rejected the API token: the token file here must match the server's")
            }
            Err(ureq::Error::Status(code, r)) => {
                let v: Value = r.into_json().unwrap_or_default();
                bail!("todod: {} ({code})", v["error"].as_str().unwrap_or("error"))
            }
            Err(ureq::Error::Transport(_)) => bail!(
                "can't reach todod at {}: is it running (scripts/todo-agent status)? \
                 On another machine, are you on the home network?",
                self.server
            ),
        }
    }
}

fn main() {
    if let Err(e) = real_main() {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

fn real_main() -> Result<()> {
    let mut config_path = None;
    let mut server = None;
    let mut verbose = false;
    let mut alerts_on = true;
    let mut once = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--config" => config_path = args.next(),
            "--server" => server = args.next(),
            "-v" | "--verbose" => verbose = true,
            "--no-alerts" => alerts_on = false,
            "-e" => once = args.next(),
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            other => bail!("unknown argument {other:?}\n\n{USAGE}"),
        }
    }
    let (config, _): (ReplConfig, _) = thunderhead::config::load(config_path.as_deref())?;
    let token_path = expand_home(&config.client.token_file);
    let token = read_secret(&token_path).with_context(|| {
        format!(
            "no API token at {}: start todod once to create it (or copy it from the server)",
            token_path.display()
        )
    })?;
    let client = Client {
        http: ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(5))
            // A request waits for the model (and any queued requests).
            .timeout_read(Duration::from_secs(300))
            .build(),
        server: server
            .unwrap_or(config.client.server)
            .trim_end_matches('/')
            .to_string(),
        token,
    };

    client.check()?;
    if let Some(request) = once {
        return run(&client, &request, verbose);
    }

    print_tasks(&client, "open")?;
    println!(
        "Type a request (e.g. \"remind me tomorrow morning to call the dentist\"), /help for commands."
    );
    let mut editor = DefaultEditor::new()?;
    let history = history_path();
    let _ = editor.load_history(&history); // missing on first run
    if alerts_on {
        // The external printer draws above the prompt without mangling a
        // half-typed line; without a terminal (piped input) plain stdout is fine.
        let print: Printer = match editor.create_external_printer() {
            Ok(mut printer) => Box::new(move |msg| {
                let _ = printer.print(msg);
            }),
            Err(_) => Box::new(|msg| print!("{msg}")),
        };
        spawn_alert_stream(&client, print)?;
    }
    loop {
        let line = match editor.readline("\n> ") {
            Ok(line) => line,
            Err(ReadlineError::Interrupted) => continue, // Ctrl-C clears the line
            Err(ReadlineError::Eof) => break,            // Ctrl-D quits
            Err(e) => return Err(e.into()),
        };
        let line = line.trim();
        if !line.is_empty() {
            editor.add_history_entry(line)?;
            // Save every entry so history survives a crash.
            if let Err(e) = editor.save_history(&history) {
                eprintln!(
                    "warning: could not save history to {}: {e}",
                    history.display()
                );
            }
        }
        let result = match line {
            "" => Ok(()),
            "/quit" | "/exit" => break,
            "/list" => print_tasks(&client, "open"),
            "/all" => print_tasks(&client, "all"),
            "/status" => print_status(&client),
            "/help" => {
                println!("{USAGE}");
                Ok(())
            }
            request => run(&client, request, verbose),
        };
        if let Err(e) = result {
            eprintln!("error: {e:#}");
        }
    }
    Ok(())
}

/// ~/.todo_agent_history, or the working directory if $HOME is unset.
fn history_path() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default()
        .join(".todo_agent_history")
}

fn run(client: &Client, request: &str, verbose: bool) -> Result<()> {
    let t = Instant::now();
    let reply = client.post("/chat", json!({"text": request, "session": "repl"}))?;
    for call in reply["calls"].as_array().into_iter().flatten() {
        eprintln!(
            "\x1b[36m  ⚙ {}({})\x1b[0m",
            call["name"].as_str().unwrap_or("?"),
            call["args"]
        );
    }
    println!("{}", reply["text"].as_str().unwrap_or_default());
    if verbose {
        eprintln!("\x1b[2m({:.1}s)\x1b[0m", t.elapsed().as_secs_f32());
    }
    Ok(())
}

fn print_tasks(client: &Client, status: &str) -> Result<()> {
    let resp = client.get(&format!("/tasks?status={status}"))?;
    let tasks: Vec<Task> = serde_json::from_value(resp["tasks"].clone())
        .map_err(|e| anyhow!("unexpected reply from todod: {e}"))?;
    if tasks.is_empty() {
        println!("No tasks.");
    }
    for t in tasks {
        let check = if t.status == "done" { "x" } else { " " };
        let due = t.due_at.as_deref().unwrap_or("no due date");
        let repeat = t
            .repeat_text()
            .map(|r| format!("  \x1b[2m↻ {r}\x1b[0m"))
            .unwrap_or_default();
        println!("[{check}] #{:<3} {:<16}  {}{repeat}", t.id, due, t.title);
    }
    Ok(())
}

fn print_status(client: &Client) -> Result<()> {
    let s = client.get("/status")?;
    println!(
        "todod {} at {} (since {})",
        s["version"].as_str().unwrap_or("?"),
        client.server,
        s["started"].as_str().unwrap_or("?")
    );
    println!(
        "  time      {} ({})",
        s["now"].as_str().unwrap_or("?"),
        s["time_zone"].as_str().unwrap_or("?")
    );
    println!(
        "  model     {}  — Ollama: {}",
        s["model"].as_str().unwrap_or("?"),
        s["ollama"].as_str().unwrap_or("?")
    );
    println!(
        "  tasks     {} open, {} overdue",
        s["open_tasks"], s["overdue_tasks"]
    );
    Ok(())
}

/// Where alert lines go: above the prompt when interactive, stdout otherwise.
type Printer = Box<dyn FnMut(String) + Send>;

/// Follows todod's alert stream in the background, reconnecting if todod
/// restarts.
fn spawn_alert_stream(client: &Client, mut print: Printer) -> Result<()> {
    let url = format!("{}/v1/alerts/stream", client.server);
    let auth = format!("Bearer {}", client.token);
    let http = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(5))
        .timeout_read(Duration::from_secs(60)) // todod sends a keepalive every 15 s
        .build();
    thread::Builder::new()
        .name("alerts".into())
        .spawn(move || {
            let mut connected_before = false;
            let mut lost = false;
            loop {
                match http.get(&url).set("Authorization", &auth).call() {
                    Ok(resp) => {
                        if lost {
                            print("\x1b[2m(reconnected to todod)\x1b[0m\n".into());
                            lost = false;
                        }
                        connected_before = true;
                        for line in BufReader::new(resp.into_reader()).lines() {
                            let Ok(line) = line else { break };
                            if let Some(data) = line.strip_prefix("data: ")
                                && let Ok(a) = serde_json::from_str::<Alert>(data)
                            {
                                print(styled(&a) + "\n");
                            }
                        }
                    }
                    Err(ureq::Error::Status(401, _)) => {
                        print(
                            "(alerts: todod rejected the API token; not showing alerts)\n".into(),
                        );
                        return;
                    }
                    Err(_) => {}
                }
                if connected_before && !lost {
                    print(
                        "\x1b[2m(lost connection to todod; alerts paused, retrying)\x1b[0m\n"
                            .into(),
                    );
                    lost = true;
                }
                thread::sleep(Duration::from_secs(5));
            }
        })?;
    Ok(())
}

/// One coloured alert line; the colour escalates with how late it is.
fn styled(a: &Alert) -> String {
    let style = match a.tier {
        0 => "\x1b[33m",      // yellow
        1 => "\x1b[31m",      // red
        2 => "\x1b[1;31m",    // bold red
        _ => "\x1b[1;37;41m", // white on red
    };
    format!("{style}{}\x1b[0m  {}", a.headline, a.message)
}
