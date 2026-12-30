//! Notifications on iPhones and watches, behind a trait so the scheduler can
//! be tested with a fake.
//!
//! Only the app's developer can push to the app, so todod hands each note to
//! the relay that the app named. The note is encrypted with a key only that
//! device has: the relay and Apple can't read it.

use std::io::Read;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Result, anyhow, bail};
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Nonce};
use hmac::{Hmac, Mac};
use rand::RngCore;
use serde_json::{Value, json};
use sha2::Sha256;
use thunderhead::category::Category;
use thunderhead::db::Db;
use thunderhead::devices::{Device, PushAddress};

use crate::config::random_token;

/// Sealed and in base64 this is under the 3900 characters the relay takes,
/// which is what fits in Apple's 4 KB.
const MAX_NOTE: usize = 2800;

/// One notification.
#[derive(Debug, Clone, PartialEq)]
pub struct Note {
    pub title: String,
    pub body: String,
    /// Overdue tasks, shown on the app's icon.
    pub badge: usize,
    /// Which buttons it has: the apps define what each category offers.
    pub category: Option<&'static str>,
    /// The type of task, whose icon the apps show with it.
    pub icon: Option<Category>,
    /// The task and occurrence it's about, sent back by its buttons.
    pub task: Option<(i64, String)>,
    /// A later note with the same id replaces this one.
    pub id: String,
    /// How long Apple keeps trying if the device is offline.
    pub keep: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Sent {
    Ok,
    /// The app is no longer there: the address should be forgotten.
    Gone,
}

pub trait Push: Send + Sync {
    /// Sends a note to a device at `to`.
    fn send(&self, device: &Device, to: &PushAddress, note: &Note) -> Result<Sent>;

    /// Asks the app on a device to remove its notifications of these tasks
    /// (id, due time). Nothing is shown. Apple may delay it, or drop it.
    fn clear(&self, device: &Device, to: &PushAddress, tasks: &[(i64, String)]) -> Result<Sent>;
}

/// More than fit in one push are sent in several.
pub const MAX_CLEARS: usize = 40;
/// How long a request to clear is worth delivering. Opening the app clears too.
pub const KEEP_CLEAR: Duration = Duration::from_secs(3 * 3600);

pub struct Relay {
    http: ureq::Agent,
    id_secret: String,
}

impl Relay {
    pub fn new(db: &Db) -> Result<Self> {
        const SECRET: &str = "push.id_secret";
        let id_secret = match db.get_state(SECRET)? {
            Some(secret) => secret,
            None => {
                let secret = random_token();
                db.set_state(SECRET, &secret)?;
                secret
            }
        };
        let http = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(15)) // the relay gives Apple 10
            .redirects(0)
            .build();
        Ok(Self { http, id_secret })
    }

    /// The same for a phone and its watch, or both would alert; and hashed,
    /// since the plain one says which task it is and when it's due.
    fn hidden(&self, id: &str) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(self.id_secret.as_bytes())
            .expect("a key of any length will do");
        mac.update(id.as_bytes());
        hex(&mac.finalize().into_bytes()[..16])
    }

    fn post(&self, to: &PushAddress, body: Value) -> Result<Sent> {
        let url = format!("{}/v1/push", to.relay);
        let answer = match self.http.post(&url).send_json(body) {
            Ok(r) | Err(ureq::Error::Status(_, r)) => r,
            Err(e) => bail!("can't reach the push relay: {e}"),
        };
        let status = answer.status();
        if status == 200 {
            return Ok(Sent::Ok);
        }
        match (status, code(answer).as_str()) {
            (410, "gone") => Ok(Sent::Gone),
            (_, code) => bail!("the push relay refused it: {status} {code}"),
        }
    }
}

/// The `code` in a relay's refusal. It goes in the log, so nothing else that
/// whoever runs the relay may have put there does.
fn code(r: ureq::Response) -> String {
    let mut text = String::new();
    let _ = r.into_reader().take(1000).read_to_string(&mut text);
    let v: Value = serde_json::from_str(&text).unwrap_or_default();
    let code = v["code"].as_str().unwrap_or_default().chars();
    code.filter(|c| c.is_ascii_lowercase() || *c == '_')
        .take(40)
        .collect()
}

impl Push for Relay {
    fn send(&self, device: &Device, to: &PushAddress, note: &Note) -> Result<Sent> {
        let body = json!({
            "token": to.token,
            "environment": to.env,
            "app": device.kind,
            "kind": "alert",
            "id": self.hidden(&note.id),
            "expires_in": note.keep.as_secs(),
            "sealed": seal(&to.key, &note_json(note))?,
        });
        self.post(to, body)
    }

    fn clear(&self, device: &Device, to: &PushAddress, tasks: &[(i64, String)]) -> Result<Sent> {
        let body = json!({
            "token": to.token,
            "environment": to.env,
            "app": device.kind,
            "kind": "background",
            "expires_in": KEEP_CLEAR.as_secs(),
            "sealed": seal(&to.key, &clear_json(tasks, unix_time()))?,
        });
        self.post(to, body)
    }
}

/// Encrypts a note for the device with this key (32 bytes in base64). The
/// result is base64 of a random nonce, the text and its tag, which is what
/// CryptoKit calls a sealed box's `combined`.
fn seal(key: &str, note: &str) -> Result<String> {
    let mut nonce = [0u8; 12];
    rand::rng().fill_bytes(&mut nonce);
    let key = read_key(key).ok_or_else(|| anyhow!("the device's key is not a key"))?;
    let text = ChaCha20Poly1305::new(&key.into())
        .encrypt(&Nonce::from(nonce), note.as_bytes())
        .map_err(|_| anyhow!("can't encrypt the note"))?;
    Ok(BASE64_STANDARD.encode([&nonce[..], &text].concat()))
}

pub fn read_key(key: &str) -> Option<[u8; 32]> {
    BASE64_STANDARD.decode(key).ok()?.try_into().ok()
}

/// What the device finds inside, shortened if needed.
fn note_json(note: &Note) -> String {
    let mut title = cut(&note.title, 400).to_string();
    let mut body = note.body.clone();
    loop {
        let mut v = json!({"title": title, "body": body, "badge": note.badge});
        if let Some(c) = note.category {
            v["category"] = json!(c);
        }
        if let Some(icon) = note.icon {
            v["icon"] = json!(icon);
        }
        if let Some((id, due_at)) = &note.task {
            v["task_id"] = json!(id);
            v["due_at"] = json!(due_at);
        }
        let text = v.to_string();
        if text.len() <= MAX_NOTE {
            return text;
        }
        // Escaping makes the size hard to predict, so go by the result.
        let longer = if body.len() > title.len() {
            &mut body
        } else {
            &mut title
        };
        *longer = format!("{}…", cut(longer, longer.len() * 3 / 4));
    }
}

/// The note that has the app remove notifications. `at` lets it spare one
/// that arrived after this was sent, since Apple may hold this back.
fn clear_json(tasks: &[(i64, String)], at: u64) -> String {
    let tasks: Vec<Value> = tasks
        .iter()
        .map(|(id, due_at)| json!({"task_id": id, "due_at": due_at}))
        .collect();
    json!({"clear": tasks, "at": at}).to_string()
}

/// At most `max` bytes of `s`, without splitting a character.
fn cut(s: &str, max: usize) -> &str {
    &s[..s.floor_char_boundary(max)]
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unix_time() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
pub mod fake {
    //! Records what would have been sent.

    use std::sync::Mutex;

    use super::*;

    #[derive(Default)]
    pub struct FakePush {
        pub sent: Mutex<Vec<(String, Note)>>,
        /// (address, tasks to clear).
        pub cleared: Mutex<Vec<(String, Vec<i64>)>>,
        /// Addresses nobody is at.
        pub gone: Mutex<Vec<String>>,
        /// Addresses that can't be reached for now.
        pub down: Mutex<Vec<String>>,
    }

    impl FakePush {
        /// (address, note) for everything sent since the last call.
        pub fn take(&self) -> Vec<(String, Note)> {
            std::mem::take(&mut self.sent.lock().unwrap())
        }

        /// The same for requests to clear.
        pub fn take_cleared(&self) -> Vec<(String, Vec<i64>)> {
            std::mem::take(&mut self.cleared.lock().unwrap())
        }

        fn reach(&self, to: &PushAddress) -> Result<Sent> {
            if self.down.lock().unwrap().contains(&to.token) {
                bail!("can't reach the relay");
            }
            let gone = self.gone.lock().unwrap().contains(&to.token);
            Ok(if gone { Sent::Gone } else { Sent::Ok })
        }
    }

    impl Push for FakePush {
        fn send(&self, _: &Device, to: &PushAddress, note: &Note) -> Result<Sent> {
            let sent = self.reach(to)?;
            if sent == Sent::Ok {
                let note = (to.token.clone(), note.clone());
                self.sent.lock().unwrap().push(note);
            }
            Ok(sent)
        }

        fn clear(&self, _: &Device, to: &PushAddress, tasks: &[(i64, String)]) -> Result<Sent> {
            let sent = self.reach(to)?;
            if sent == Sent::Ok {
                let ids = tasks.iter().map(|(id, _)| *id).collect();
                self.cleared.lock().unwrap().push((to.token.clone(), ids));
            }
            Ok(sent)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::thread;

    use super::*;

    const KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";

    fn note(title: &str, body: &str) -> Note {
        Note {
            title: title.into(),
            body: body.into(),
            badge: 2,
            category: Some("TASK"),
            icon: Some(Category::House),
            task: Some((3, "2026-12-14 09:00".into())),
            id: "t3".into(),
            keep: Duration::from_secs(60),
        }
    }

    fn open(key: &str, sealed: &str) -> Option<Value> {
        let sealed = BASE64_STANDARD.decode(sealed).unwrap();
        let (nonce, text) = sealed.split_at(12);
        let nonce: [u8; 12] = nonce.try_into().unwrap();
        let plain = ChaCha20Poly1305::new(&read_key(key).unwrap().into())
            .decrypt(&Nonce::from(nonce), text)
            .ok()?;
        Some(serde_json::from_slice(&plain).unwrap())
    }

    /// A relay that gives these answers in turn, and what it was sent.
    fn relay(answers: Vec<(u16, &'static str)>) -> (String, thread::JoinHandle<Vec<Value>>) {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.server_addr());
        let got = thread::spawn(move || {
            let answer = |(status, text): (u16, &str)| {
                let mut r = server.recv().unwrap();
                assert_eq!(r.url(), "/v1/push");
                let body = serde_json::from_reader(r.as_reader()).unwrap();
                let there = "Location: /elsewhere".parse::<tiny_http::Header>().unwrap();
                let reply = tiny_http::Response::from_string(text).with_status_code(status);
                r.respond(reply.with_header(there)).unwrap();
                body
            };
            answers.into_iter().map(answer).collect()
        });
        (url, got)
    }

    fn at(relay: &str) -> PushAddress {
        PushAddress {
            token: "ab".repeat(32),
            env: "production".into(),
            relay: relay.into(),
            key: KEY.into(),
        }
    }

    #[test]
    fn the_relay_gets_nothing_it_could_read() {
        let db = Db::open(":memory:").unwrap();
        let phone = db.add_device("Phone", "phone", "h1", None).unwrap();
        let watch = db.add_device("Watch", "watch", "h2", None).unwrap();
        let (url, got) = relay(vec![(200, "{}"); 3]);
        let push = Relay::new(&db).unwrap();
        let n = note("Walk Jax", "Now.");
        assert_eq!(push.send(&phone, &at(&url), &n).unwrap(), Sent::Ok);
        // After a restart, too.
        let push = Relay::new(&db).unwrap();
        assert_eq!(push.send(&watch, &at(&url), &n).unwrap(), Sent::Ok);
        let tasks = [(3, "2026-12-14 09:00".to_string())];
        assert_eq!(push.clear(&phone, &at(&url), &tasks).unwrap(), Sent::Ok);
        let got = got.join().unwrap();
        let (first, second, clear) = (&got[0], &got[1], &got[2]);
        assert_eq!(
            (&first["app"], &second["app"]),
            (&json!("phone"), &json!("watch"))
        );
        assert_eq!(
            (&first["kind"], &first["expires_in"]),
            (&json!("alert"), &json!(60))
        );
        assert_eq!(first["id"], second["id"], "or both devices would alert");
        assert_eq!(first["id"].as_str().unwrap().len(), 32);
        assert_ne!(first["sealed"], second["sealed"]);
        let all = first.to_string();
        assert!(
            !all.contains("Jax") && !all.contains("t3") && !all.contains(KEY),
            "{all}"
        );
        let opened = open(KEY, first["sealed"].as_str().unwrap()).unwrap();
        assert_eq!(opened["title"], "Walk Jax");
        assert_eq!(
            (&clear["kind"], &clear["id"]),
            (&json!("background"), &Value::Null)
        );
        let opened = open(KEY, clear["sealed"].as_str().unwrap()).unwrap();
        assert_eq!(
            opened["clear"],
            json!([{"task_id": 3, "due_at": "2026-12-14 09:00"}])
        );
    }

    #[test]
    fn a_relays_refusals_are_told_apart() {
        let db = Db::open(":memory:").unwrap();
        let phone = db.add_device("Phone", "phone", "h1", None).unwrap();
        let (url, got) = relay(vec![
            (410, r#"{"code": "gone"}"#),
            (410, "a web server without a relay"),
            (
                429,
                "{\"code\": \"too_many_requests\", \"error\": \"a\\nb\"}",
            ),
            (307, "{}"),
        ]);
        let push = Relay::new(&db).unwrap();
        let send = || push.send(&phone, &at(&url), &note("x", "x"));
        assert_eq!(send().unwrap(), Sent::Gone);
        assert!(send().is_err(), "mustn't forget the address");
        let e = send().unwrap_err().to_string();
        assert_eq!(e, "the push relay refused it: 429 too_many_requests");
        let e = send().unwrap_err().to_string();
        assert!(e.contains("307"), "not followed: {e}");
        got.join().unwrap();
    }

    #[test]
    fn notes_carry_the_task_and_always_fit() {
        let v: Value = serde_json::from_str(&note_json(&note("Walk Jax", "Now."))).unwrap();
        assert_eq!(
            v,
            json!({"title": "Walk Jax", "body": "Now.", "badge": 2, "category": "TASK",
                   "icon": "house", "task_id": 3, "due_at": "2026-12-14 09:00"})
        );
        let longest = |note: &str| {
            assert!(note.len() <= MAX_NOTE, "{}", note.len());
            assert!(seal(KEY, note).unwrap().len() <= 3900);
        };
        for piece in ["a", "\"", "\u{1}", "🐕"] {
            let long = piece.repeat(5000);
            longest(&note_json(&note(&long, &long)));
        }
        let task = (i64::MAX, "2026-12-14 09:00".to_string());
        longest(&clear_json(&vec![task; MAX_CLEARS], unix_time()));
        longest(&"x".repeat(MAX_NOTE));
    }

    /// Sealed by CryptoKit. The apps' tests open the same ones.
    #[test]
    fn the_shared_examples_open() {
        let file = concat!(env!("CARGO_MANIFEST_DIR"), "/../../api/sealed-notes.json");
        let all: Value = serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap();
        let key = all["key"].as_str().unwrap();
        for example in all["notes"].as_array().unwrap() {
            let sealed = example["sealed"].as_str().unwrap();
            crate::spec::check_named("Note", &example["note"]);
            assert_eq!(open(key, sealed).as_ref(), Some(&example["note"]));
            assert_eq!(open(KEY, sealed), None, "with another key");
            let changed = sealed.replacen(&sealed[20..21], "/", 1);
            assert_eq!(open(key, &changed), None, "changed on the way");
        }
    }
}
