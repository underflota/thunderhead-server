//! One thread owns the agent; everyone else sends it requests.
//!
//! Ollama runs one request at a time anyway, and the agent's conversations
//! are mutable state, so serializing here is both simplest and correct. HTTP
//! handlers block on the reply.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::thread;

use anyhow::{Result, anyhow};

use crate::agent::{Agent, Reply};

struct Job {
    session: String,
    text: String,
    focus: Option<i64>,
    reply: Sender<Result<Reply>>,
}

#[derive(Clone)]
pub struct Worker {
    tx: Sender<Job>,
    busy: Arc<AtomicBool>,
}

/// Anything that can answer a chat message (the worker, or a stub in tests).
pub trait Chat: Send + Sync {
    /// `focus` is the task the message is about, when the app says so (a reply
    /// to a reminder).
    fn chat(&self, session: &str, text: &str, focus: Option<i64>) -> Result<Reply>;

    /// True while a request (or the warm-up) is being processed.
    fn busy(&self) -> bool {
        false
    }
}

impl Worker {
    /// Starts the agent thread. It warms the model up first; requests that
    /// arrive meanwhile wait in the queue.
    pub fn spawn(mut agent: Agent) -> Result<Worker> {
        let (tx, rx) = channel::<Job>();
        let busy = Arc::new(AtomicBool::new(true));
        let b = busy.clone();
        thread::Builder::new().name("agent".into()).spawn(move || {
            if let Err(e) = agent.warm_up() {
                log!("model warm-up failed: {e:#} (requests will retry)");
            }
            b.store(false, Ordering::SeqCst);
            for job in rx {
                b.store(true, Ordering::SeqCst);
                log!("[{}] > {}", job.session, job.text);
                let result = agent.handle(&job.session, &job.text, job.focus);
                match &result {
                    Ok(r) => {
                        for c in &r.calls {
                            log!("[{}]   ⚙ {}({})", job.session, c.name, c.args);
                        }
                        log!("[{}] < {}", job.session, r.text.replace('\n', " | "));
                    }
                    Err(e) => log!("[{}] error: {e:#}", job.session),
                }
                let _ = job.reply.send(result);
                b.store(false, Ordering::SeqCst);
            }
        })?;
        Ok(Worker { tx, busy })
    }
}

impl Chat for Worker {
    fn busy(&self) -> bool {
        self.busy.load(Ordering::SeqCst)
    }

    fn chat(&self, session: &str, text: &str, focus: Option<i64>) -> Result<Reply> {
        let (reply, rx) = channel();
        self.tx
            .send(Job {
                session: session.to_string(),
                text: text.to_string(),
                focus,
                reply,
            })
            .map_err(|_| anyhow!("the agent thread has stopped"))?;
        rx.recv()
            .map_err(|_| anyhow!("the agent thread has stopped"))?
    }
}
