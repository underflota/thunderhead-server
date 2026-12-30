//! The HTTP server under the API: connections, limits and streaming.
//!
//! It is built to face the internet. Nobody gets anything but a short refusal
//! without a token, and refusing costs next to nothing: the request's body is
//! not read, let alone stored. (tiny_http, which the calendar still uses,
//! reserves as much memory as a request *claims* its body needs, so a single
//! request from a stranger could stop the program.)

use std::convert::Infallible;
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use http_body_util::{BodyExt, Channel, Either, Full, Limited};
use hyper::body::{Body as _, Bytes, Incoming};
use hyper::header::{AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use serde_json::{Value, json};
use thunderhead::alerts::Alert;
use tokio::runtime::{Handle, Runtime};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::timeout;

use crate::api::{self, Answer, Api, Call, Caller, Code};

const MAX_CONNECTIONS: usize = 256;
/// Requests from allowed clients at once; a chat holds its place until the
/// model has answered.
const MAX_REQUESTS: usize = 32;
const MAX_STREAMS: usize = 8;
/// Requests without a valid token answered properly per minute, whoever they
/// come from (behind a tunnel they all come from one address). This never
/// affects clients with a token.
const REFUSALS_PER_MINUTE: u32 = 60;

const MAX_BODY: usize = 64 * 1024;
/// A recording: 30 seconds of it take 960 kB.
const MAX_RECORDING: usize = 1024 * 1024;
const MAX_PAIR_BODY: usize = 1024;
const MAX_HEADERS: usize = 16 * 1024;
/// How long a client may take over its headers (or sit idle), its body, or
/// accepting a piece of a stream.
const PATIENCE: Duration = Duration::from_secs(10);
/// The same for a recording, which a watch may have to send over a weak signal.
const RECORDING_PATIENCE: Duration = Duration::from_secs(30);
/// Comment lines on the alert stream reveal dead clients.
const KEEPALIVE: Duration = Duration::from_secs(15);

/// Added on the way by whatever passes requests on from the internet: Tailscale
/// Funnel (which removes any copy the client sent), or a proxy such as Caddy.
/// (Forging one on the home network only loses rights.)
const PASSED_ON: [&str; 4] = [
    "Tailscale-Funnel-Request",
    "Forwarded",
    "X-Forwarded-For",
    "X-Real-IP",
];

type Body = Either<Full<Bytes>, Channel<Bytes>>;

struct Limits {
    requests: Arc<Semaphore>,
    streams: Arc<Semaphore>,
    refusals: PerMinute,
}

/// Serves until `stop` is set. Requests still running finish on `runtime`.
pub fn serve(
    runtime: &Runtime,
    listener: TcpListener,
    api: Arc<Api>,
    stop: Arc<AtomicBool>,
) -> Result<()> {
    listener.set_nonblocking(true)?;
    let limits = Arc::new(Limits {
        requests: Arc::new(Semaphore::new(MAX_REQUESTS)),
        streams: Arc::new(Semaphore::new(MAX_STREAMS)),
        refusals: PerMinute::new(REFUSALS_PER_MINUTE),
    });
    let connections = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    runtime.block_on(async {
        let listener = tokio::net::TcpListener::from_std(listener)?;
        while !stop.load(Ordering::SeqCst) {
            let stream = match timeout(Duration::from_millis(250), listener.accept()).await {
                Err(_) => continue, // time to look at `stop`
                Ok(Ok((stream, _))) => stream,
                Ok(Err(e)) => {
                    // Usually out of file descriptors: give some time to close.
                    log!("api: {e}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            };
            let Ok(place) = connections.clone().try_acquire_owned() else {
                continue; // full: hang up
            };
            let (api, limits) = (api.clone(), limits.clone());
            tokio::spawn(async move {
                let service = service_fn(move |req| {
                    let (api, limits) = (api.clone(), limits.clone());
                    async move { Ok::<_, Infallible>(handle(api, limits, req).await) }
                });
                // Errors here are clients that went away or talked nonsense.
                let _ = http1::Builder::new()
                    .timer(TokioTimer::new())
                    .header_read_timeout(PATIENCE)
                    .max_buf_size(MAX_HEADERS)
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
                drop(place);
            });
        }
        Ok(())
    })
}

async fn handle(api: Arc<Api>, limits: Arc<Limits>, req: Request<Incoming>) -> Response<Body> {
    let path = req.uri().path().to_string();
    if path == "/health" {
        return reply((200, json!({"ok": true})));
    }
    let token = req
        .headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok()?.strip_prefix("Bearer "))
        .map(|t| t.trim().to_string());
    let caller = match token {
        None => None,
        Some(token) => {
            let api = api.clone();
            match blocking(move || api.caller(&token)).await {
                Some(Ok(caller)) => caller,
                Some(Err(e)) => {
                    log!("api: checking a token failed: {e:#}");
                    return error(500, Code::Internal, "something went wrong");
                }
                None => return error(500, Code::Internal, "something went wrong"),
            }
        }
    };
    let caller = match caller {
        // Only the REPL uses it, at home, where it crosses the network
        // unencrypted: overhearing it there mustn't open the door from outside.
        Some(Caller::Owner) if PASSED_ON.iter().any(|h| req.headers().contains_key(*h)) => {
            log!("api: refused the owner token from outside");
            None
        }
        caller => caller,
    };
    let Some(caller) = caller else {
        return stranger(api, &limits, req, &path).await;
    };

    if (req.method(), path.as_str()) == (&Method::GET, "/v1/alerts/stream") {
        return match limits.streams.clone().try_acquire_owned() {
            Ok(place) => stream_alerts(api, caller, place),
            Err(_) => error(503, Code::Busy, "too many alert streams"),
        };
    }
    let Ok(place) = limits.requests.clone().try_acquire_owned() else {
        return error(503, Code::Busy, "too busy; try again");
    };
    let (max, patience) = match (req.method(), path.as_str()) {
        (&Method::POST, "/v1/say") => (MAX_RECORDING, RECORDING_PATIENCE),
        _ => (MAX_BODY, PATIENCE),
    };
    let call = Call {
        method: req.method().clone(),
        query: req.uri().query().unwrap_or_default().to_string(),
        key: req
            .headers()
            .get("Idempotency-Key")
            .and_then(|v| v.to_str().ok().map(String::from)),
        path,
        body: match read_body(req.into_body(), max, patience).await {
            Ok(body) => body,
            Err(refusal) => return refusal,
        },
    };
    let answer = blocking(move || {
        let answer = api.answer(&caller, &call);
        drop(place);
        answer
    });
    match answer.await {
        Some(answer) => reply(answer),
        None => error(500, Code::Internal, "something went wrong"),
    }
}

/// Someone without a valid token: they may pair, if a code is waiting.
async fn stranger(
    api: Arc<Api>,
    limits: &Limits,
    req: Request<Incoming>,
    path: &str,
) -> Response<Body> {
    if !limits.refusals.allow() {
        return error(
            429,
            Code::TooManyRequests,
            "too many requests; try again in a minute",
        );
    }
    if (req.method(), path) != (&Method::POST, "/v1/pair") {
        return error(
            401,
            Code::Unauthorized,
            "unauthorized: wrong or missing API token",
        );
    }
    let waiting = {
        let api = api.clone();
        blocking(move || api.pairing()).await
    };
    if waiting != Some(true) {
        return error(403, Code::WrongCode, api::NOT_PAIRED);
    }
    match read_body(req.into_body(), MAX_PAIR_BODY, PATIENCE).await {
        Ok(body) => match blocking(move || api.pair(&body)).await {
            Some(answer) => reply(answer),
            None => error(500, Code::Internal, "something went wrong"),
        },
        Err(refusal) => refusal,
    }
}

/// Runs code that waits (for the database or the model) off the async threads.
/// `None` if it panicked.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    tokio::task::spawn_blocking(f).await.ok()
}

async fn read_body(
    body: Incoming,
    max: usize,
    patience: Duration,
) -> std::result::Result<Vec<u8>, Response<Body>> {
    let too_long = || error(413, Code::TooLong, "that request is too long");
    if body.size_hint().lower() > max as u64 {
        return Err(too_long()); // it says so itself: don't wait for it
    }
    match timeout(patience, Limited::new(body, max).collect()).await {
        Ok(Ok(all)) => Ok(all.to_bytes().to_vec()),
        Ok(Err(e)) if e.is::<http_body_util::LengthLimitError>() => Err(too_long()),
        Ok(Err(_)) => Err(error(400, Code::BadRequest, "the request was cut off")),
        Err(_) => Err(error(
            408,
            Code::TooSlow,
            "the request took too long to arrive",
        )),
    }
}

/// Sends the current alerts, then each new one as the scheduler publishes it,
/// until the client goes away or is removed.
fn stream_alerts(api: Arc<Api>, caller: Caller, place: OwnedSemaphorePermit) -> Response<Body> {
    let rx = api.hub.subscribe(); // before reading current, so nothing slips between
    let (mut out, body) = Channel::new(4);
    let runtime = Handle::current();
    tokio::task::spawn_blocking(move || {
        let _place = place;
        let mut send = |text: String| {
            let sent = timeout(PATIENCE, out.send_data(Bytes::from(text)));
            matches!(runtime.block_on(sent), Ok(Ok(())))
        };
        let current = api.current_alerts().unwrap_or_else(|e| {
            log!("api: reading alerts failed: {e:#}");
            Vec::new()
        });
        for a in &current {
            if !send(event(a)) {
                return;
            }
        }
        // Say something at once, so the client knows it's connected.
        if !send(": connected\n\n".into()) {
            return;
        }
        loop {
            let text = match rx.recv_timeout(KEEPALIVE) {
                Ok(a) => event(&a),
                Err(RecvTimeoutError::Timeout) => ": keepalive\n\n".into(),
                Err(RecvTimeoutError::Disconnected) => return,
            };
            if !api.still_allowed(&caller) || !send(text) {
                return;
            }
        }
    });
    Response::builder()
        .header(CONTENT_TYPE, "text/event-stream")
        .header(CACHE_CONTROL, "no-cache")
        .body(Either::Right(body))
        .expect("valid headers")
}

fn event(a: &Alert) -> String {
    format!("data: {}\n\n", json!(a))
}

fn error(status: u16, code: Code, message: &str) -> Response<Body> {
    reply(api::error(status, code, message))
}

fn reply((status, body): Answer) -> Response<Body> {
    let text = match body {
        Value::Null => "{}".to_string(),
        body => body.to_string(),
    };
    Response::builder()
        .status(StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR))
        .header(CONTENT_TYPE, "application/json")
        .header(CACHE_CONTROL, "no-store")
        .body(Either::Left(Full::new(Bytes::from(text))))
        .expect("valid headers")
}

/// Allows so many events in each minute.
struct PerMinute {
    max: u32,
    window: Mutex<(Instant, u32)>,
}

impl PerMinute {
    fn new(max: u32) -> Self {
        Self {
            max,
            window: Mutex::new((Instant::now(), 0)),
        }
    }

    fn allow(&self) -> bool {
        let mut w = self.window.lock().unwrap();
        if w.0.elapsed() >= Duration::from_secs(60) {
            *w = (Instant::now(), 0);
        }
        w.1 = w.1.saturating_add(1);
        if w.1 == self.max + 1 {
            log!("api: refusing requests without a token for a minute: too many");
        }
        w.1 <= self.max
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpStream;

    /// A running server, stopped when dropped.
    struct Running {
        addr: std::net::SocketAddr,
        stop: Arc<AtomicBool>,
        api: crate::api::tests::Fixture,
    }

    impl Drop for Running {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
        }
    }

    fn start() -> Running {
        let api = crate::api::tests::fixture();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let (a, s) = (api.api.clone(), stop.clone());
        std::thread::spawn(move || serve(&Runtime::new().unwrap(), listener, a, s).unwrap());
        Running { addr, stop, api }
    }

    /// Sends raw text and returns the status and everything that came back.
    fn raw(addr: std::net::SocketAddr, text: &str) -> (u16, String) {
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s.write_all(text.as_bytes()).unwrap();
        let mut out = String::new();
        let _ = s.read_to_string(&mut out);
        let status = out.get(9..12).and_then(|s| s.parse().ok()).unwrap_or(0);
        (status, out)
    }

    fn get(path: &str, token: &str) -> String {
        format!(
            "GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nAuthorization: Bearer {token}\r\n\r\n"
        )
    }

    #[test]
    fn a_huge_claimed_body_is_refused_unread() {
        let s = start();
        for length in ["4611686018427387904", "99999999999999999999999", "70000"] {
            let head = |auth: &str| {
                format!(
                    "POST /v1/chat HTTP/1.1\r\nHost: x\r\n{auth}Content-Length: {length}\r\n\r\n"
                )
            };
            assert!(matches!(raw(s.addr, &head("")).0, 400 | 401), "{length}");
            let known = format!("Authorization: Bearer {}\r\n", s.api.owner);
            assert!(
                matches!(raw(s.addr, &head(&known)).0, 400 | 413),
                "{length}"
            );
        }
        assert_eq!(raw(s.addr, &get("/health", "")).0, 200);
    }

    #[test]
    fn only_a_recording_may_be_big_and_only_from_a_known_device() {
        let s = start();
        let post = |path: &str, auth: &str, length: usize, body: &str| {
            let head = format!(
                "POST {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n{auth}Content-Length: {length}\r\n\r\n{body}"
            );
            raw(s.addr, &head).0
        };
        let known = format!("Authorization: Bearer {}\r\n", s.api.owner);
        let body = "x".repeat(960_044);
        assert_eq!(
            post("/v1/say", &known, body.len(), &body),
            503,
            "let through"
        );
        assert_eq!(post("/v1/say", &known, MAX_RECORDING + 1, ""), 413);
        assert_eq!(post("/v1/say", "", body.len(), ""), 401);
        assert_eq!(post("/v1/chat", &known, body.len(), ""), 413);
    }

    #[test]
    fn strangers_are_limited_and_clients_are_not() {
        let s = start();
        let refused: Vec<u16> = (0..REFUSALS_PER_MINUTE + 5)
            .map(|_| raw(s.addr, &get("/v1/tasks", "wrong")).0)
            .collect();
        assert_eq!(refused[0], 401);
        assert_eq!(refused.last(), Some(&429));
        assert_eq!(raw(s.addr, &get("/v1/tasks", &s.api.owner)).0, 200);
        let (status, health) = raw(s.addr, &get("/health", ""));
        assert_eq!(status, 200);
        assert!(health.ends_with(r#"{"ok":true}"#), "nothing else: {health}");
    }

    #[test]
    fn what_is_answered_here_is_as_in_the_spec() {
        let s = start();
        let ask = |text: &str| -> (u16, Value) {
            let (status, all) = raw(s.addr, text);
            let body = all.split_once("\r\n\r\n").unwrap().1;
            (status, serde_json::from_str(body).unwrap())
        };
        let pair = |code: &str| {
            let body = json!({"code": code, "name": "Phone"}).to_string();
            ask(&format!(
                "POST /v1/pair HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ))
        };
        crate::spec::check_named("Health", &ask(&get("/health", "")).1);
        // Only `/health` has no version, for strangers and clients alike.
        for (path, token, status, code) in [
            ("/v1/sync", "wrong", 401, "unauthorized"),
            ("/v1/config", "", 401, "unauthorized"),
            ("/sync", &s.api.owner, 404, "not_found"),
            ("/v2/sync", &s.api.owner, 404, "not_found"),
        ] {
            let (got, answer) = ask(&get(path, token));
            assert_eq!((got, &answer["code"]), (status, &json!(code)), "{path}");
            crate::spec::check_named("Error", &answer);
        }
        let (status, answer) = pair("ABCDEFGH");
        assert_eq!((status, &answer["code"]), (403, &json!("wrong_code")));
        crate::spec::check_named("Error", &answer);

        let later = thunderhead::clock::now() + chrono::Duration::minutes(5);
        let waiting = format!("ABCDEFGH 0 {}", later.format("%Y-%m-%d %H:%M"));
        s.api.db.set_state("app.pair", &waiting).unwrap();
        let (status, answer) = pair("abcd-efgh");
        assert_eq!(status, 200, "{answer}");
        crate::spec::check_named("NewDevice", &answer);
        let token = answer["token"].as_str().unwrap();
        assert_eq!(ask(&get("/v1/config", token)).0, 200);

        s.api
            .db
            .add("Late", Some("2026-12-14 09:00"), None)
            .unwrap();
        let alert = json!(s.api.api.current_alerts().unwrap()[0]);
        crate::spec::check_named("Alert", &alert);
    }

    #[test]
    fn the_owner_token_only_works_at_home() {
        let s = start();
        let phone = crate::devices::add(&s.api.db, "x", "phone", None);
        let phone = phone.unwrap().unwrap().0;
        for header in PASSED_ON {
            let passed_on = |token: &str| {
                let header = format!("\r\n{}: x\r\n\r\n", header.to_lowercase());
                raw(
                    s.addr,
                    &get("/v1/tasks", token).replace("\r\n\r\n", &header),
                )
                .0
            };
            assert_eq!(passed_on(&s.api.owner), 401, "{header}");
            assert_eq!(passed_on(&phone), 200, "{header}");
        }
        assert_eq!(raw(s.addr, &get("/v1/tasks", &s.api.owner)).0, 200);
    }

    #[test]
    fn a_removed_device_loses_its_open_stream() {
        let s = start();
        let phone = crate::devices::add(&s.api.db, "x", "phone", None);
        let (token, device) = phone.unwrap().unwrap();
        let mut c = TcpStream::connect(s.addr).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        c.write_all(get("/v1/alerts/stream", &token).as_bytes())
            .unwrap();
        let mut seen = String::new();
        let mut buf = [0; 4096];
        while !seen.contains(": connected") {
            let n = c.read(&mut buf).unwrap();
            assert!(n > 0, "{seen}");
            seen += &String::from_utf8_lossy(&buf[..n]);
        }
        s.api.db.remove_device(device.id).unwrap();
        let task = s.api.db.add("Secret", Some("2026-12-14 09:00"), None);
        let now = thunderhead::clock::now();
        task.unwrap();
        let late = &thunderhead::alerts::overdue(&s.api.db, now).unwrap()[0];
        s.api.api.hub.publish(&Alert::new(late));
        let mut rest = String::new();
        c.read_to_string(&mut rest).unwrap(); // returns: it was closed
        assert!(!rest.contains("Secret"), "{rest}");
    }

    #[test]
    fn alerts_are_streamed() {
        let s = start();
        s.api
            .db
            .add("Walk Jax", Some("2026-12-14 09:00"), None)
            .unwrap();
        let mut c = TcpStream::connect(s.addr).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        c.write_all(get("/v1/alerts/stream", &s.api.owner).as_bytes())
            .unwrap();
        let mut seen = String::new();
        let mut buf = [0; 4096];
        while !seen.contains(": connected") {
            let n = c.read(&mut buf).unwrap();
            assert!(n > 0, "{seen}");
            seen += &String::from_utf8_lossy(&buf[..n]);
        }
        assert!(
            seen.contains("data: {") && seen.contains("Walk Jax"),
            "{seen}"
        );
    }
}
