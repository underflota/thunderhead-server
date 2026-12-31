//! todod's HTTP API, used by the apps and the REPL (and handy with curl).
//! `http.rs` is the server under it.
//!
//! Every endpoint except `/health` and `/v1/pair` needs
//! `Authorization: Bearer <token>`: a paired device's own token, or the owner
//! token in `api_token_file`, which the REPL uses.
//!
//! `api/openapi.yaml` describes every endpoint; the tests hold this file to it
//! (`spec.rs`). Within `/v1`, fields and endpoints are only ever added: apps and
//! servers aren't updated together.
//!
//! A request that changes something may carry an `Idempotency-Key`: sent
//! again with the same key, it returns the first answer and does nothing. A
//! watch often loses the reply to a request that worked.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use hyper::Method;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thunderhead::db::{Db, Filter};
use thunderhead::devices::{Device, PushAddress};
use thunderhead::groceries::{Department, Place};
use thunderhead::query::param;
use thunderhead::{clock, edit};
use url::Url;

use crate::agent::Question;
use crate::alerts::{self, Hub};
use crate::groceries::{Groceries, TooManyItems};
use crate::ollama::Ollama;
use crate::push;
use crate::speech::{self, Whisper};
use crate::worker::Chat;
use crate::{devices, sync};

/// The version in every path.
const VERSION: u32 = 1;

/// Every endpoint, as in `api/openapi.yaml`; anything else is refused. The
/// first three are answered in `http.rs`.
pub const ROUTES: &[(&str, &str)] = &[
    ("GET", "/health"),
    ("POST", "/v1/pair"),
    ("GET", "/v1/alerts/stream"),
    ("GET", "/v1/config"),
    ("GET", "/v1/status"),
    ("GET", "/v1/sync"),
    ("POST", "/v1/chat"),
    ("POST", "/v1/say"),
    ("GET", "/v1/tasks"),
    ("POST", "/v1/tasks"),
    ("PATCH", "/v1/tasks/{id}"),
    ("DELETE", "/v1/tasks/{id}"),
    ("POST", "/v1/tasks/{id}/complete"),
    ("DELETE", "/v1/tasks/{id}/history"),
    ("POST", "/v1/groceries"),
    ("POST", "/v1/groceries/place"),
    ("GET", "/v1/groceries/stores"),
    ("POST", "/v1/alerts/dismissed"),
    ("POST", "/v1/devices"),
    ("PUT", "/v1/devices/me/push"),
    ("DELETE", "/v1/devices/me"),
];

/// The entry in `ROUTES` for a request.
pub fn route(method: &str, path: &str) -> Option<&'static (&'static str, &'static str)> {
    ROUTES.iter().find(|(m, pattern)| {
        let (mut want, mut got) = (pattern.split('/'), path.split('/'));
        *m == method
            && loop {
                match (want.next(), got.next()) {
                    (None, None) => break true,
                    (Some(w), Some(g)) if w == g || w == "{id}" => {}
                    _ => break false,
                }
            }
    })
}

/// What went wrong, for a program: these names never change, and the message
/// beside them may.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Code {
    BadRequest,
    /// No token, or not one of ours.
    Unauthorized,
    /// A good token, but not for this.
    Forbidden,
    #[allow(clippy::enum_variant_names)]
    WrongCode,
    NotFound,
    /// The task isn't as the client last saw it.
    Changed,
    TooManyDevices,
    TooLong,
    TooSlow,
    /// A recording with no words in it.
    NoWords,
    TooManyRequests,
    Internal,
    /// The model, or Whisper, didn't do its part.
    ModelFailed,
    /// Kroger didn't answer.
    StoresFailed,
    /// This server doesn't have that feature (`/v1/config`).
    NotSetUp,
    Busy,
}

pub fn error(status: u16, code: Code, message: impl Into<String>) -> Answer {
    (status, json!({"error": message.into(), "code": code}))
}

/// Doesn't say whether a code is waiting, or which part was wrong.
pub const NOT_PAIRED: &str =
    "That code isn't right, or has expired. Run `todod pair-device` for a new one.";

/// The HTTP status and JSON body of a reply.
pub type Answer = (u16, Value);

pub struct Api {
    /// None if there is no model.
    pub chat: Option<Arc<dyn Chat>>,
    pub db_path: String,
    /// Hash of the owner token.
    pub owner: String,
    pub hub: Arc<Hub>,
    /// None if there is no model.
    pub ollama: Option<Arc<Ollama>>,
    /// None if speech recognition isn't set up.
    pub speech: Option<Whisper>,
    /// None if it is off, or its settings are wrong.
    pub groceries: Option<Groceries>,
    /// Whether pushes to the apps are set up.
    pub notifications: bool,
    /// Whether an app may name a push relay without https, for testing.
    pub http_relays: bool,
    pub started: String,
    pub recent: Recent,
}

/// Who sent a request.
#[derive(Debug)]
#[allow(clippy::large_enum_variant)] // there is one per request
pub enum Caller {
    /// Holds the owner token: the REPL.
    Owner,
    Device(Device),
}

pub struct Call {
    pub method: Method,
    pub path: String,
    pub query: String,
    pub body: Vec<u8>,
    pub key: Option<String>,
}

/// A request that wasn't carried out, and what to tell the client.
struct Refusal(u16, Code, String);

impl From<edit::Error> for Refusal {
    fn from(e: edit::Error) -> Self {
        let code = match &e {
            edit::Error::NotFound => Code::NotFound,
            edit::Error::Invalid(_) => Code::BadRequest,
            edit::Error::Conflict => Code::Changed,
            edit::Error::Other(_) => Code::Internal,
        };
        let (status, message) = e.status();
        Refusal(status, code, message)
    }
}

impl From<anyhow::Error> for Refusal {
    fn from(e: anyhow::Error) -> Self {
        Refusal(500, Code::Internal, format!("{e:#}"))
    }
}

type Outcome = std::result::Result<Value, Refusal>;

fn refuse<T>(
    status: u16,
    code: Code,
    message: impl Into<String>,
) -> std::result::Result<T, Refusal> {
    Err(Refusal(status, code, message.into()))
}

#[derive(Deserialize)]
struct ChatBody {
    #[serde(default)]
    text: String,
    /// The chosen answer to a question in an earlier reply.
    #[serde(default)]
    answer: Option<ChosenAnswer>,
    /// The owner may name a conversation; a phone and its watch share one.
    #[serde(default)]
    session: Option<String>,
    /// Treat the message as a reply to this task's alert.
    #[serde(default)]
    focus_task: Option<i64>,
}

#[derive(Deserialize)]
struct ChosenAnswer {
    question: String,
    value: String,
}

#[derive(Deserialize)]
struct PairBody {
    code: String,
    #[serde(default)]
    name: String,
}

#[derive(Deserialize)]
struct NewDevice {
    #[serde(default)]
    name: String,
}

#[derive(Deserialize)]
struct Dismissed {
    task_id: i64,
    due_at: String,
}

#[derive(Deserialize)]
struct Shopping {
    text: String,
    #[serde(default)]
    store: Option<String>,
}

#[derive(Deserialize)]
struct WhereItIs {
    item: String,
    #[serde(default)]
    aisle: Option<u32>,
    #[serde(default)]
    department: Option<Department>,
    #[serde(default)]
    store: Option<String>,
}

/// It becomes part of an address at Kroger, so nothing else may get through.
fn check_store(id: Option<&str>) -> std::result::Result<Option<&str>, Refusal> {
    match id {
        Some(id)
            if !(1..=20).contains(&id.len()) || !id.bytes().all(|b| b.is_ascii_alphanumeric()) =>
        {
            refuse(400, Code::BadRequest, "That isn't a store's id.")
        }
        id => Ok(id),
    }
}

#[derive(Deserialize)]
struct PushBody {
    token: String,
    environment: String,
    relay: String,
    key: String,
}

impl Api {
    /// Whose token this is, if anyone's.
    pub fn caller(&self, token: &str) -> Result<Option<Caller>> {
        // Comparing hashes: how long it takes says nothing about the token.
        let hash = devices::hash(token);
        if hash == self.owner {
            return Ok(Some(Caller::Owner));
        }
        let device = Db::open_read_only(&self.db_path)?.device_by_token(&hash)?;
        if let Some(d) = &device {
            Db::open(&self.db_path)?.touch_device(d)?;
        }
        Ok(device.map(Caller::Device))
    }

    /// Whether someone let in earlier still may be: a device can be removed
    /// while it is connected.
    pub fn still_allowed(&self, caller: &Caller) -> bool {
        let Caller::Device(d) = caller else {
            return true;
        };
        Db::open_read_only(&self.db_path)
            .and_then(|db| db.devices())
            .is_ok_and(|all| all.iter().any(|x| x.id == d.id))
    }

    pub fn current_alerts(&self) -> Result<Vec<thunderhead::alerts::Alert>> {
        alerts::current(&Db::open_read_only(&self.db_path)?)
    }

    /// Whether `todod pair-device` is waiting for a phone.
    pub fn pairing(&self) -> bool {
        Db::open_read_only(&self.db_path)
            .and_then(|db| devices::pairing(&db, clock::now()))
            .unwrap_or(false)
    }

    pub fn pair(&self, body: &[u8]) -> Answer {
        finish(
            "POST /v1/pair",
            (|| {
                let b: PairBody = parse(body)?;
                let db = Db::open(&self.db_path)?;
                match devices::claim(&db, &b.code, &b.name, clock::now())? {
                    Some(new) => Ok(new_device(new)),
                    None => refuse(403, Code::WrongCode, NOT_PAIRED),
                }
            })(),
        )
    }

    /// Carries out a request, or returns the answer it got the first time.
    pub fn answer(&self, caller: &Caller, call: &Call) -> Answer {
        let name = format!("{} {}", call.method, call.path);
        let run = || finish(&name, self.dispatch(caller, call));
        match &call.key {
            Some(key) if call.method != Method::GET => {
                if key.len() > MAX_KEY {
                    return finish(
                        &name,
                        refuse(400, Code::BadRequest, "That Idempotency-Key is too long."),
                    );
                }
                let who = match caller {
                    Caller::Owner => "owner".to_string(),
                    Caller::Device(d) => d.channel(),
                };
                self.recent.once(format!("{who} {name} {key}"), run)
            }
            _ => run(),
        }
    }

    fn dispatch(&self, caller: &Caller, call: &Call) -> Outcome {
        let open = || Db::open(&self.db_path);
        let body = &call.body;
        if route(call.method.as_str(), &call.path).is_none() {
            return refuse(404, Code::NotFound, "There is no such endpoint.");
        }
        let parts: Vec<&str> = call.path.split('/').skip(2).collect(); // after "/v1"
        match (call.method.as_str(), &parts[..]) {
            ("GET", ["config"]) => Ok(self.config()),
            ("GET", ["status"]) => Ok(self.status()?),
            ("GET", ["sync"]) => Ok(sync::sync(&open()?, clock::now())?),
            ("POST", ["chat"]) => self.chat(caller, parse(body)?),
            ("POST", ["say"]) => self.say(caller, body),
            ("GET", ["tasks"]) => {
                let status = param(&call.query, "status").unwrap_or("open".into());
                let tasks = open()?.list(&Filter {
                    status: (status != "all").then_some(status),
                    ..Default::default()
                })?;
                Ok(json!({"tasks": tasks}))
            }
            ("POST", ["tasks"]) => value(edit::create(&open()?, parse(body)?)?),
            ("PATCH", ["tasks", id]) => value(edit::patch(&open()?, task_id(id)?, parse(body)?)?),
            ("DELETE", ["tasks", id]) => value(edit::delete(&open()?, task_id(id)?)?),
            ("POST", ["tasks", id, "complete"]) => {
                let db = open()?;
                let change = edit::finish(&db, task_id(id)?, parse(body)?)?;
                if let (Caller::Device(d), Some(due_at)) = (caller, &change.before.due_at) {
                    db.settle_alert(change.before.id, due_at, &d.channel())?;
                }
                value(change)
            }
            ("POST", ["groceries"]) => {
                let b: Shopping = parse(body)?;
                if b.text.trim().is_empty() {
                    return refuse(400, Code::BadRequest, "text is missing.");
                }
                let store = check_store(b.store.as_deref())?;
                let groceries = self.groceries()?;
                match groceries.sort(&open()?, &b.text, store) {
                    Err(e) if e.is::<TooManyItems>() => {
                        refuse(400, Code::BadRequest, format!("{e}"))
                    }
                    list => value(list?),
                }
            }
            ("POST", ["groceries", "place"]) => {
                let b: WhereItIs = parse(body)?;
                if b.item.trim().is_empty() {
                    return refuse(400, Code::BadRequest, "item is missing.");
                }
                let place = b
                    .aisle
                    .map(Place::Aisle)
                    .or(b.department.map(Place::Department));
                let store = check_store(b.store.as_deref())?;
                self.groceries()?.correct(&open()?, &b.item, place, store)?;
                Ok(Value::Null)
            }
            ("GET", ["groceries", "stores"]) => {
                let degrees = |name, most: f64| {
                    let n: Option<f64> = param(&call.query, name).and_then(|v| v.parse().ok());
                    n.filter(|n| n.abs() <= most) // not NaN either
                };
                let (Some(lat), Some(lon)) = (degrees("lat", 90.0), degrees("lon", 180.0)) else {
                    return refuse(400, Code::BadRequest, "lat and lon must be in degrees.");
                };
                match self.groceries()?.stores_near(lat, lon) {
                    Some(Ok(stores)) => Ok(json!({"stores": stores})),
                    Some(Err(e)) => {
                        log!("groceries: {e:#}");
                        refuse(502, Code::StoresFailed, "Kroger couldn't be reached.")
                    }
                    None => refuse(
                        503,
                        Code::NotSetUp,
                        "This server isn't set up to look for stores.",
                    ),
                }
            }
            ("POST", ["alerts", "dismissed"]) => {
                let d = device(caller)?;
                let b: Dismissed = parse(body)?;
                open()?.dismiss_alert(b.task_id, &b.due_at, &d.channel())?;
                Ok(Value::Null)
            }
            ("DELETE", ["tasks", id, "history"]) => {
                let Some(due_at) = param(&call.query, "due_at") else {
                    return refuse(400, Code::BadRequest, "due_at is missing.");
                };
                value(edit::forget(&open()?, task_id(id)?, Some(&due_at))?)
            }
            ("POST", ["devices"]) => {
                let Caller::Device(phone) = caller else {
                    return refuse(
                        403,
                        Code::Forbidden,
                        "Only a paired phone can add its watch.",
                    );
                };
                if phone.kind != "phone" {
                    return refuse(
                        403,
                        Code::Forbidden,
                        "Only a paired phone can add its watch.",
                    );
                }
                let b: NewDevice = parse(body)?;
                match devices::add(&open()?, &b.name, "watch", Some(phone.id))? {
                    Some(new) => Ok(new_device(new)),
                    None => refuse(
                        409,
                        Code::TooManyDevices,
                        "Too many devices are paired. Remove one first.",
                    ),
                }
            }
            ("PUT", ["devices", "me", "push"]) => {
                let d = device(caller)?;
                if !self.notifications {
                    return refuse(
                        503,
                        Code::NotSetUp,
                        "This server doesn't send notifications.",
                    );
                }
                let to = push_address(parse(body)?, self.http_relays)?;
                open()?.set_push_address(d.id, &to)?;
                Ok(Value::Null)
            }
            ("DELETE", ["devices", "me"]) => {
                let d = device(caller)?;
                open()?.remove_device(d.id)?;
                log!("api: \"{}\" unpaired itself", d.name);
                Ok(Value::Null)
            }
            _ => refuse(500, Code::Internal, "This endpoint has no code."),
        }
    }

    fn groceries(&self) -> std::result::Result<&Groceries, Refusal> {
        match &self.groceries {
            Some(g) => Ok(g),
            None => refuse(
                503,
                Code::NotSetUp,
                "This server isn't set up for grocery lists.",
            ),
        }
    }

    /// What this server is set up for. `status` says whether it works just now.
    fn config(&self) -> Value {
        let mut features = json!({});
        if self.chat.is_some() {
            features["chat"] = json!({});
            // A recording is answered like a chat message.
            if self.speech.is_some() {
                features["speech"] = json!({"max_seconds": speech::MAX_SECONDS});
            }
        }
        if let Some(g) = &self.groceries {
            features["groceries"] = json!({"aisles": g.has_aisles(), "stores": g.has_stores()});
        }
        if self.notifications {
            features["notifications"] = json!({});
        }
        json!({
            "api": VERSION,
            "server": {"name": "todod", "version": env!("CARGO_PKG_VERSION")},
            "time_zone": clock::zone_name(),
            "features": features,
        })
    }

    fn chat(&self, caller: &Caller, b: ChatBody) -> Outcome {
        let Some(chat) = &self.chat else {
            return refuse(503, Code::NotSetUp, "This server has no model to talk to.");
        };
        let session = match (caller, b.session.as_deref()) {
            (Caller::Device(d), _) => d.conversation(),
            // The owner's conversations are never an app's.
            (_, Some(s)) if !s.is_empty() && !s.contains(':') => s.to_string(),
            _ => "repl".to_string(),
        };
        let text = match &b.answer {
            Some(a) => Question::button_message(&a.question, &a.value),
            None if b.text.trim().is_empty() => {
                return refuse(400, Code::BadRequest, "text is missing.");
            }
            None => b.text,
        };
        match chat.chat(&session, &text, b.focus_task) {
            Ok(reply) => value(reply),
            Err(e) => refuse(502, Code::ModelFailed, format!("{e:#}")),
        }
    }

    /// A spoken message: one request, so that the job is finished even if a
    /// watch drops the connection halfway.
    fn say(&self, caller: &Caller, wav: &[u8]) -> Outcome {
        let (Some(whisper), Some(_)) = (&self.speech, &self.chat) else {
            return refuse(503, Code::NotSetUp, "This server isn't set up for speech.");
        };
        if speech::seconds(wav).is_none() {
            return refuse(
                400,
                Code::BadRequest,
                "That isn't a 16 kHz, mono, 16-bit WAV recording.",
            );
        }
        let titles: Vec<String> = Db::open_read_only(&self.db_path)?
            .list(&Filter {
                status: Some("open".into()),
                ..Default::default()
            })?
            .into_iter()
            .map(|t| t.title)
            .collect();
        let heard = match whisper.transcribe(wav, &titles) {
            Ok(Some(heard)) => heard,
            Ok(None) => return refuse(422, Code::NoWords, "I didn't hear any words."),
            Err(e) => return refuse(502, Code::ModelFailed, format!("{e:#}")),
        };
        let mut reply = self.chat(
            caller,
            ChatBody {
                text: heard.clone(),
                answer: None,
                session: None,
                focus_task: None,
            },
        )?;
        reply["heard"] = json!(heard);
        Ok(reply)
    }

    fn status(&self) -> Result<Value> {
        let db = Db::open_read_only(&self.db_path)?;
        let open = db
            .list(&Filter {
                status: Some("open".into()),
                ..Default::default()
            })?
            .len();
        let overdue = thunderhead::alerts::overdue(&db, clock::now())?.len();
        let ollama = match self.ollama.as_ref().map(|o| o.check()) {
            None => "off".to_string(),
            Some(Ok(())) => "ok".to_string(),
            Some(Err(e)) => format!("{e:#}"),
        };
        let speech = match self.speech.as_ref().map(Whisper::check) {
            None => "off".to_string(),
            Some(Ok(())) => "ok".to_string(),
            Some(Err(e)) => format!("{e:#}"),
        };
        Ok(json!({
            "version": env!("CARGO_PKG_VERSION"),
            "started": self.started,
            "time_zone": clock::zone_name(),
            "now": clock::now().format("%Y-%m-%d %H:%M:%S").to_string(),
            "database": self.db_path,
            "model": self.ollama.as_ref().map(|o| &o.config.model),
            "ollama": ollama,
            "speech": speech,
            "agent_busy": self.chat.as_ref().is_some_and(|c| c.busy()),
            "devices": db.devices()?.len(),
            "notifications": self.notifications,
            "open_tasks": open,
            "overdue_tasks": overdue,
        }))
    }
}

fn finish(name: &str, outcome: Outcome) -> Answer {
    match outcome {
        Ok(v) => (200, v),
        Err(Refusal(status, code, message)) => {
            if status >= 500 {
                log!("api: {name}: {message}");
            }
            error(status, code, message)
        }
    }
}

fn value(v: impl Serialize) -> Outcome {
    Ok(serde_json::to_value(v).map_err(anyhow::Error::from)?)
}

fn parse<T: DeserializeOwned>(body: &[u8]) -> std::result::Result<T, Refusal> {
    serde_json::from_slice(body)
        .map_err(|e| Refusal(400, Code::BadRequest, format!("bad JSON: {e}")))
}

fn task_id(s: &str) -> std::result::Result<i64, Refusal> {
    s.parse().map_err(|_| edit::Error::NotFound.into())
}

fn device(caller: &Caller) -> std::result::Result<&Device, Refusal> {
    match caller {
        Caller::Device(d) => Ok(d),
        Caller::Owner => refuse(403, Code::Forbidden, "Only a paired device can do that."),
    }
}

fn new_device((token, d): (String, Device)) -> Value {
    log!("api: paired \"{}\" ({}, device {})", d.name, d.kind, d.id);
    json!({"token": token, "device": d})
}

fn push_address(b: PushBody, http: bool) -> std::result::Result<PushAddress, Refusal> {
    // It becomes part of a URL. Apple doesn't fix its length.
    let hex = b.token.bytes().all(|c| c.is_ascii_hexdigit());
    if !hex || !(32..=400).contains(&b.token.len()) {
        return refuse(
            400,
            Code::BadRequest,
            "token must be the device token in hex.",
        );
    }
    if !matches!(b.environment.as_str(), "sandbox" | "production") {
        return refuse(
            400,
            Code::BadRequest,
            "environment must be sandbox or production.",
        );
    }
    let Some(relay) = relay_address(&b.relay, http) else {
        return refuse(
            400,
            Code::BadRequest,
            "relay must be an https address without a path.",
        );
    };
    if push::read_key(&b.key).is_none() {
        return refuse(400, Code::BadRequest, "key must be 32 bytes in base64.");
    }
    Ok(PushAddress {
        token: b.token.to_lowercase(),
        env: b.environment,
        relay,
        key: b.key,
    })
}

/// "https://host" or "https://host:port", if it is one and nothing more:
/// todod will send requests there.
fn relay_address(text: &str, http: bool) -> Option<String> {
    let url = Url::parse(text).ok()?;
    let good = url.scheme() == "https" || (http && url.scheme() == "http");
    let origin = url.origin().ascii_serialization();
    // Anything else in it (a path, a name, a query) would show here.
    (good && url.as_str().strip_suffix('/') == Some(&origin)).then_some(origin)
}

/// Answers to recent requests that carried an `Idempotency-Key`. Kept in
/// memory: a retry across a restart of todod runs again.
#[derive(Default)]
pub struct Recent {
    answers: Mutex<HashMap<String, (Instant, Slot)>>,
}

type Slot = Arc<OnceLock<Answer>>;
const REMEMBER: Duration = Duration::from_secs(600);
/// Far more than one person's devices send in that time.
const MAX_ANSWERS: usize = 500;
const MAX_KEY: usize = 100;

impl Recent {
    /// Runs `f` unless `key` was seen lately; then returns that answer,
    /// waiting for it if the first request is still running. Failures on our
    /// side are forgotten, so trying again really does try again.
    fn once(&self, key: String, f: impl FnOnce() -> Answer) -> Answer {
        let slot = {
            let mut answers = self.answers.lock().unwrap();
            answers.retain(|_, (at, _)| at.elapsed() < REMEMBER);
            if answers.len() >= MAX_ANSWERS && !answers.contains_key(&key) {
                let oldest = answers.iter().min_by_key(|(_, (at, _))| *at);
                if let Some(oldest) = oldest.map(|(k, _)| k.clone()) {
                    answers.remove(&oldest);
                }
            }
            let fresh = || (Instant::now(), Slot::default());
            answers.entry(key.clone()).or_insert_with(fresh).1.clone()
        };
        let answer = slot.get_or_init(f).clone();
        if answer.0 >= 500 {
            let mut answers = self.answers.lock().unwrap();
            if answers
                .get(&key)
                .is_some_and(|(_, s)| Arc::ptr_eq(s, &slot))
            {
                answers.remove(&key);
            }
        }
        answer
    }
}

#[cfg(test)]
pub mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use anyhow::bail;

    use super::*;
    use crate::agent::Reply;

    /// An API over a database file of its own, with a stand-in for the agent.
    pub struct Fixture {
        pub api: Arc<Api>,
        pub db: Db,
        pub owner: String,
        chat: Arc<Echo>,
        path: std::path::PathBuf,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    #[derive(Default)]
    struct Echo(Mutex<Vec<(String, String, Option<i64>)>>);

    impl Chat for Echo {
        fn chat(&self, session: &str, text: &str, focus: Option<i64>) -> Result<Reply> {
            let mut seen = self.0.lock().unwrap();
            seen.push((session.into(), text.into(), focus));
            if text == "fail" {
                bail!("no model");
            }
            Ok(Reply {
                text: format!("{} {text}", seen.len()),
                calls: vec![],
                confirm: false,
                question: None,
            })
        }
    }

    pub fn fixture() -> Fixture {
        fixture_with(None)
    }

    pub fn fixture_with(speech: Option<Whisper>) -> Fixture {
        static N: AtomicU32 = AtomicU32::new(0);
        let name = format!(
            "todod-api-{}-{}.db",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        );
        let path = std::env::temp_dir().join(name);
        let _ = std::fs::remove_file(&path);
        let db_path = path.to_string_lossy().to_string();
        let config: crate::config::Config =
            toml::from_str(thunderhead::config::DEFAULT_CONFIG).unwrap();
        let chat = Arc::new(Echo::default());
        Fixture {
            db: Db::open(&db_path).unwrap(),
            api: Arc::new(Api {
                chat: Some(chat.clone()),
                db_path,
                owner: devices::hash("owner-token"),
                hub: Default::default(),
                ollama: Some(Arc::new(Ollama::new(config.llm))),
                speech,
                groceries: Some(crate::groceries::tests::groceries(
                    "http://127.0.0.1:9",
                    false,
                )),
                notifications: true,
                http_relays: false,
                started: String::new(),
                recent: Default::default(),
            }),
            owner: "owner-token".into(),
            chat,
            path,
        }
    }

    impl Fixture {
        fn send(&self, token: &str, request: &str, body: Value, key: Option<&str>) -> Answer {
            self.send_bytes(token, request, body.to_string().into_bytes(), key)
        }

        fn send_bytes(
            &self,
            token: &str,
            request: &str,
            body: Vec<u8>,
            key: Option<&str>,
        ) -> Answer {
            let Some(caller) = self.api.caller(token).unwrap() else {
                return (401, Value::Null);
            };
            let (method, target) = request.split_once(' ').unwrap();
            let (path, query) = target.split_once('?').unwrap_or((target, ""));
            let path = format!("/v1{path}");
            let sent = body.clone();
            let call = Call {
                method: method.parse().unwrap(),
                path: path.clone(),
                query: query.into(),
                body,
                key: key.map(String::from),
            };
            let answer = self.api.answer(&caller, &call);
            // Whatever a test here does, the spec must agree with.
            crate::spec::check(method, &path, &sent, &answer);
            answer
        }

        fn phone(&self) -> String {
            devices::add(&self.db, "Phone", "phone", None)
                .unwrap()
                .unwrap()
                .0
        }
    }

    #[test]
    fn a_phone_adds_a_watch_and_takes_it_along_when_it_goes() {
        let f = fixture();
        let phone = f.phone();
        let (status, watch) = f.send(&phone, "POST /devices", json!({"name": "Watch"}), None);
        assert_eq!((status, &watch["device"]["kind"]), (200, &json!("watch")));
        let watch = watch["token"].as_str().unwrap().to_string();
        assert_eq!(f.send(&watch, "GET /sync", json!({}), None).0, 200);
        for (token, why) in [(&watch, "a watch"), (&f.owner, "the owner")] {
            let r = f.send(token, "POST /devices", json!({}), None);
            assert_eq!(r.0, 403, "{why}");
        }
        assert_eq!(
            f.send(&f.owner, "DELETE /devices/me", json!({}), None).0,
            403
        );
        assert_eq!(f.send(&phone, "DELETE /devices/me", json!({}), None).0, 200);
        for token in [&phone, &watch] {
            assert_eq!(f.send(token, "GET /sync", json!({}), None).0, 401);
        }
    }

    #[test]
    fn tasks_can_be_changed_and_a_stale_tap_is_refused() {
        let f = fixture();
        let phone = f.phone();
        let send = |request: &str, body: Value| f.send(&phone, request, body, None);
        let new = json!({"title": "Dentist", "due_at": "2027-01-05 09:00"});
        assert_eq!(send("POST /tasks", new).1["id"], 1);
        assert_eq!(
            send("PATCH /tasks/1", json!({"title": "Teeth"})).1["title"],
            "Teeth"
        );
        let done = |due: &str| json!({"due_at": due, "outcome": "done"});
        let stale = send("POST /tasks/1/complete", done("2027-01-04 09:00"));
        assert_eq!((stale.0, &stale.1["code"]), (409, &json!("changed")));
        let r = send("POST /tasks/1/complete", done("2027-01-05 09:00"));
        assert_eq!((r.0, &r.1["after"]["status"]), (200, &json!("done")));
        assert_eq!(send("DELETE /tasks/1/history", json!({})).0, 400);
        let forget = "DELETE /tasks/1/history?due_at=2027-01-05%2009:00";
        assert_eq!(send(forget, json!({})).0, 200);
        assert_eq!(send("DELETE /tasks/1", json!({})).0, 200);
        assert_eq!(send("DELETE /tasks/1", json!({})).0, 404);
        assert_eq!(send("PATCH /tasks/x", json!({})).0, 404);
        assert_eq!(send("GET /nothing", json!({})).0, 404);
        assert_eq!(send("POST /tasks", json!({"title": " "})).0, 400);
    }

    #[test]
    fn each_client_has_its_own_conversation() {
        let f = fixture();
        let phone = f.phone();
        let chat = |token: &str, body: Value| f.send(token, "POST /chat", body, None).0;
        assert_eq!(chat(&phone, json!({"text": "a", "session": "repl"})), 200);
        assert_eq!(
            chat(&f.owner, json!({"text": "b", "session": "app:1"})),
            200
        );
        assert_eq!(
            chat(
                &f.owner,
                json!({"text": "c", "session": "mine", "focus_task": 3})
            ),
            200
        );
        let answer = json!({"answer": {"question": "q1", "value": "yes"}});
        assert_eq!(chat(&phone, answer), 200);
        assert_eq!(chat(&phone, json!({"text": " "})), 400);
        assert_eq!(
            *f.chat.0.lock().unwrap(),
            [
                ("app:1".into(), "a".into(), None),
                ("repl".into(), "b".into(), None),
                ("mine".into(), "c".into(), Some(3)),
                ("app:1".into(), Question::button_message("q1", "yes"), None),
            ]
        );
    }

    #[test]
    fn a_watch_shares_its_phones_conversation() {
        let f = fixture();
        let (phone, other) = (f.phone(), f.phone());
        let r = f.send(&phone, "POST /devices", json!({"name": "Watch"}), None);
        let watch = r.1["token"].as_str().unwrap().to_string();
        for token in [&watch, &phone, &other] {
            f.send(token, "POST /chat", json!({"text": "hi"}), None);
        }
        let seen = f.chat.0.lock().unwrap();
        let sessions: Vec<&str> = seen.iter().map(|(s, ..)| s.as_str()).collect();
        assert_eq!(sessions, ["app:1", "app:1", "app:2"]);
    }

    #[test]
    fn done_and_swiped_away_are_passed_on_to_the_other_device() {
        let f = fixture();
        let (phone, watch) = (f.phone(), f.phone());
        let due = "2027-01-05 09:00";
        f.db.add("Dentist", Some(due), None).unwrap();
        for ch in ["app:1", "app:2"] {
            f.db.record_push(1, due, ch, "Dentist", 0, 0).unwrap();
        }
        let owed = |ch: &str| f.db.clears_owed(ch, Default::default()).unwrap().len();
        let body = json!({"task_id": 1, "due_at": due});
        let swiped = "POST /alerts/dismissed";
        assert_eq!(f.send(&f.owner, swiped, body.clone(), None).0, 403);
        assert_eq!(f.send(&phone, swiped, body, None).0, 200);
        assert_eq!((owed("app:1"), owed("app:2")), (0, 1));

        let done = json!({"due_at": due, "outcome": "done"});
        assert_eq!(f.send(&watch, "POST /tasks/1/complete", done, None).0, 200);
        assert_eq!(owed("app:2"), 0, "it clears its own");
        let left = f.db.active_alerts("app:1").unwrap();
        assert_eq!(left.len(), 1, "for the scheduler to clear");
        assert!(f.db.active_alerts("app:2").unwrap().is_empty());
    }

    /// A stand-in for Whisper that hears `text`, and passes on what it was sent.
    fn whisper(text: &'static str) -> (Whisper, std::sync::mpsc::Receiver<String>) {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.server_addr());
        let (tx, seen) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for mut r in server.incoming_requests() {
                let mut body = Vec::new();
                r.as_reader().read_to_end(&mut body).unwrap();
                let _ = tx.send(String::from_utf8_lossy(&body).to_string());
                let reply = json!({"text": text}).to_string();
                let _ = r.respond(tiny_http::Response::from_string(reply));
            }
        });
        let config = crate::config::SpeechConfig { url };
        (Whisper::new(&config).unwrap(), seen)
    }

    #[test]
    fn a_recording_is_heard_then_handled_like_text_and_only_once() {
        let (w, seen) = whisper(" [tapping]\n Move the vet.\n");
        let f = fixture_with(Some(w));
        f.db.add("Vet appointment", None, None).unwrap();
        let phone = f.phone();
        for _ in 0..2 {
            let wav = speech::tests::wav(2);
            let r = f.send_bytes(&phone, "POST /say", wav, Some("k"));
            assert_eq!(r.0, 200, "{}", r.1);
            assert_eq!(r.1["heard"], "Move the vet.");
            assert_eq!(r.1["text"], "1 Move the vet.");
        }
        assert!(seen.recv().unwrap().contains("Vet appointment."));
        assert!(seen.try_recv().is_err(), "transcribed once");
        assert_eq!(
            *f.chat.0.lock().unwrap(),
            [("app:1".into(), "Move the vet.".into(), None)]
        );
    }

    #[test]
    fn a_recording_without_words_never_reaches_the_model() {
        let say = |speech, body| {
            let f = fixture_with(speech);
            let status = f.send_bytes(&f.phone(), "POST /say", body, Some("k")).0;
            assert!(f.chat.0.lock().unwrap().is_empty());
            status
        };
        let wav = || speech::tests::wav(1);
        assert_eq!(say(Some(whisper(" Thank you.").0), wav()), 422);
        assert_eq!(say(Some(whisper("Hi").0), b"hello".to_vec()), 400);
        assert_eq!(say(None, wav()), 503, "not set up");
        let gone = crate::config::SpeechConfig {
            url: "http://127.0.0.1:1".into(),
        };
        assert_eq!(say(Whisper::new(&gone), wav()), 502, "not running");
    }

    #[test]
    fn a_note_comes_back_sorted() {
        let f = fixture();
        let phone = f.phone();
        // No model here, so by the note's headings and what it is told.
        let text = "Dairy\nMilk\n\nMisc\nChips\n\nProduce\nLimes";
        let place = json!({"item": "chips", "aisle": 9});
        assert_eq!(f.send(&phone, "POST /groceries/place", place, None).0, 200);
        let (status, list) = f.send(&phone, "POST /groceries", json!({"text": text}), None);
        assert_eq!(status, 200, "{list}");
        let titles: Vec<&str> = list["groups"]
            .as_array()
            .unwrap()
            .iter()
            .map(|g| g["title"].as_str().unwrap())
            .collect();
        assert_eq!(titles, ["Produce", "Aisle 9", "Dairy"]);
        let empty = json!({"text": " "});
        assert_eq!(f.send(&phone, "POST /groceries", empty, None).0, 400);
        let bad = json!({"item": "chips", "department": "moon"});
        assert_eq!(f.send(&phone, "POST /groceries/place", bad, None).0, 400);
    }

    #[test]
    fn stores_are_found_and_chosen() {
        let (address, seen) = crate::groceries::tests::server(|url, _| {
            let there = json!({"latitude": 39.8, "longitude": -89.6});
            let store = json!({"locationId": "62000002", "name": "Hilltop Market",
                "address": {"addressLine1": "80 Oak Ave"}, "geolocation": there});
            match url {
                u if u.contains("/oauth2/") => (200, json!({"access_token": "t"})),
                u if u.contains("/locations?") => (200, json!({"data": [store]})),
                u if u.contains("/locations/") => (200, json!({"data": store})),
                _ => (500, json!({})),
            }
        });
        let mut f = fixture();
        Arc::get_mut(&mut f.api).unwrap().groceries =
            Some(crate::groceries::tests::groceries(&address, true));
        let phone = f.phone();
        let send = |request: &str, body: Value| f.send(&phone, request, body, None);
        let config = send("GET /config", json!({})).1;
        assert_eq!(config["features"]["groceries"]["stores"], json!(true));

        let (status, found) = send("GET /groceries/stores?lat=39.81&lon=-89.64", json!({}));
        assert_eq!(
            (status, &found["stores"][0]["id"]),
            (200, &json!("62000002"))
        );
        let asked = seen.lock().unwrap().join(" ");
        assert!(asked.contains("filter.lat.near=39.81"), "{asked}");
        for bad in [
            "",
            "?lat=39.8",
            "?lat=91&lon=0",
            "?lat=NaN&lon=0",
            "?lat=x&lon=0",
        ] {
            let request = format!("GET /groceries/stores{bad}");
            assert_eq!(send(&request, json!({})).0, 400, "{bad}");
        }

        let place = json!({"item": "chips", "aisle": 9, "store": "62000002"});
        assert_eq!(send("POST /groceries/place", place).0, 200);
        let note = |store: &str| json!({"text": "Chips", "store": store});
        let list = send("POST /groceries", note("62000002")).1;
        assert_eq!(list["store"]["id"], "62000002");
        assert_eq!(list["groups"][0]["title"], "Aisle 9");
        for bad in ["", "../products", "6200 001", "123456789012345678901"] {
            assert_eq!(send("POST /groceries", note(bad)).0, 400, "{bad}");
            let place = json!({"item": "chips", "store": bad});
            assert_eq!(send("POST /groceries/place", place).0, 400, "{bad}");
        }
    }

    #[test]
    fn a_store_search_can_fail() {
        let mut f = fixture();
        let down = crate::groceries::tests::groceries("http://127.0.0.1:9", true);
        Arc::get_mut(&mut f.api).unwrap().groceries = Some(down);
        let r = f.send(
            &f.phone(),
            "GET /groceries/stores?lat=1&lon=1",
            json!({}),
            None,
        );
        assert_eq!((r.0, &r.1["code"]), (502, &json!("stores_failed")));
    }

    #[test]
    fn a_repeated_request_runs_once() {
        let f = fixture();
        let (phone, other) = (f.phone(), f.phone());
        let new = json!({"title": "Milk"});
        let add = |token: &str, key| f.send(token, "POST /tasks", new.clone(), key).1["id"].clone();
        assert_eq!(add(&phone, Some("k1")), 1);
        assert_eq!(add(&phone, Some("k1")), 1);
        assert_eq!(add(&phone, Some("k2")), 2);
        assert_eq!(add(&other, Some("k1")), 3, "keys belong to a device");
        assert_eq!(add(&phone, None), 4);

        // One of our failures isn't remembered.
        for _ in 0..2 {
            let r = f.send(&phone, "POST /chat", json!({"text": "fail"}), Some("k3"));
            assert_eq!(r.0, 502);
        }
        assert_eq!(f.chat.0.lock().unwrap().len(), 2);
    }

    #[test]
    fn only_so_many_answers_are_kept() {
        let recent = Recent::default();
        for i in 0..MAX_ANSWERS + 50 {
            recent.once(i.to_string(), || (200, Value::Null));
        }
        let kept = recent.answers.lock().unwrap();
        assert_eq!(kept.len(), MAX_ANSWERS);
        assert!(kept.contains_key(&(MAX_ANSWERS + 49).to_string()) && !kept.contains_key("0"));
        drop(kept);

        let f = fixture();
        let long = "k".repeat(MAX_KEY + 1);
        let r = f.send(
            &f.phone(),
            "POST /tasks",
            json!({"title": "x"}),
            Some(&long),
        );
        assert_eq!(r.0, 400);
    }

    #[test]
    fn a_retry_waits_for_the_first_request() {
        let recent = Recent::default();
        let runs = AtomicU32::new(0);
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    let answer = recent.once("k".into(), || {
                        std::thread::sleep(Duration::from_millis(50));
                        (200, json!(runs.fetch_add(1, Ordering::SeqCst)))
                    });
                    assert_eq!(answer, (200, json!(0)));
                });
            }
        });
        assert_eq!(runs.into_inner(), 1);
    }

    #[test]
    fn config_lists_what_is_set_up_and_the_rest_is_refused() {
        let all = fixture_with(Some(whisper("Hi").0));
        let (status, config) = all.send(&all.phone(), "GET /config", json!({}), None);
        assert_eq!((status, &config["api"]), (200, &json!(1)));
        let features = json!({
            "chat": {},
            "speech": {"max_seconds": 30},
            "groceries": {"aisles": false, "stores": false},
            "notifications": {},
        });
        assert_eq!(config["features"], features);

        let mut f = fixture_with(Some(whisper("Hi").0));
        let phone = f.phone();
        let api = Arc::get_mut(&mut f.api).unwrap();
        (api.chat, api.ollama, api.groceries) = (None, None, None);
        api.notifications = false;
        let send = |request: &str, body: Value| f.send(&phone, request, body, None);
        // Nothing answers a recording without a model.
        assert_eq!(send("GET /config", json!({})).1["features"], json!({}));
        let push = push_body(json!({}));
        for (request, body) in [
            ("POST /chat", json!({"text": "hi"})),
            ("POST /say", json!({})),
            ("POST /groceries", json!({"text": "Milk"})),
            ("POST /groceries/place", json!({"item": "Milk"})),
            ("GET /groceries/stores?lat=39.8&lon=-89.6", json!({})),
            ("PUT /devices/me/push", push),
        ] {
            let (status, answer) = send(request, body);
            assert_eq!(
                (status, &answer["code"]),
                (503, &json!("not_set_up")),
                "{request}"
            );
        }
        // The rest works.
        assert_eq!(send("POST /tasks", json!({"title": "Milk"})).0, 200);
        assert_eq!(send("GET /tasks?status=all", json!({})).0, 200);
        assert_eq!(send("GET /sync", json!({})).0, 200);
        let (status, answer) = send("GET /status", json!({}));
        assert_eq!((status, &answer["ollama"]), (200, &json!("off")));
    }

    #[test]
    fn every_endpoint_has_code() {
        let f = fixture();
        for (method, path) in &ROUTES[3..] {
            let path = path.trim_start_matches("/v1").replace("{id}", "1");
            let phone = f.phone(); // a new one: the last request removes it
            let (status, answer) = f.send(&phone, &format!("{method} {path}"), json!({}), None);
            assert_ne!(answer["error"], "This endpoint has no code.", "{path}");
            assert_ne!(status, 500, "{method} {path}: {answer}");
        }
    }

    #[test]
    fn a_grocery_list_can_be_too_long() {
        let f = fixture();
        let note: String = (0..201).map(|i| format!("Thing {i}\n")).collect();
        let r = f.send(&f.phone(), "POST /groceries", json!({"text": note}), None);
        assert_eq!((r.0, &r.1["code"]), (400, &json!("bad_request")));
    }

    #[test]
    fn push_addresses_are_checked() {
        let f = fixture();
        let phone = f.phone();
        let put = |change: Value| {
            let body = push_body(change);
            f.send(&phone, "PUT /devices/me/push", body, None).0
        };
        let good = "AB".repeat(32);
        assert_eq!(put(json!({"token": good})), 200);
        for bad in [
            json!({"environment": "staging"}),
            json!({"token": "../../etc"}),
            json!({"token": "abcd"}),
            json!({"key": "c2hvcnQ="}),
            json!({"key": "not base64"}),
            json!({"key": null}),
            json!({"relay": "http://push.example.com"}),
            json!({"relay": "https://push.example.com/path"}),
            json!({"relay": "https://push.example.com?a=b"}),
            json!({"relay": "https://me:secret@push.example.com"}),
            json!({"relay": "file:///etc/passwd"}),
            json!({"relay": "push.example.com"}),
        ] {
            assert_eq!(put(bad.clone()), 400, "{bad}");
        }
        let saved = f.db.devices().unwrap()[0].push.clone().unwrap();
        assert_eq!(
            (saved.token, saved.env.as_str(), saved.relay.as_str()),
            (
                good.to_lowercase(),
                "production",
                "https://push.example.com"
            )
        );
        let local = "http://127.0.0.1:8095";
        assert_eq!(relay_address(local, true).as_deref(), Some(local));
        assert_eq!(relay_address("file:///x", true), None);
    }

    fn push_body(change: Value) -> Value {
        let mut body = json!({
            "token": "ab".repeat(32),
            "environment": "production",
            "relay": "https://push.example.com",
            "key": "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=",
        });
        for (k, v) in change.as_object().unwrap() {
            body[k] = v.clone();
        }
        body
    }
}
