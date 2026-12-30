//! The agentic loop: send the conversation to the model, execute any tool
//! calls it makes, feed the results back, and repeat until the request is
//! resolved.
//!
//! Each request carries the current time and the open tasks, so the model can
//! map "I walked jax" to `#3 Walk Jax`. The model decides *which* tool to call
//! and with what arguments; code does everything that must be exact. Once a
//! tool that answers the request succeeds (add, update, complete, delete,
//! list, get-date), the loop stops and the reply is built from the tool
//! result: a small model will otherwise chain extra calls or misquote dates.
//! Tool errors go back to the model so it can retry or ask the user, and an
//! action on a task the user's words don't mention is turned into a
//! "Did you mean …?" question instead; a time with two sensible meanings
//! ("next friday") likewise becomes "Which Friday …?". See docs/design.md §4 for why each
//! guardrail exists.
//!
//! Each channel ("repl", "app:<device>") has its own conversation, so a
//! follow-up like "move it to friday" refers to that channel's last exchange.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use chrono::NaiveDateTime;
use serde::Serialize;
use serde_json::{Value, json};

use thunderhead::category::Category;
use thunderhead::recur::{self, Repeat};
use thunderhead::timeparse::{self, Answer, Unclear};

use crate::config::AgentConfig;
use crate::ollama::Ollama;
use crate::tools::{NO_REPEAT, ToolServer, content_words, same_word};

/// How many open tasks to show the model with each request (~10 tokens each).
const OPEN_TASKS_IN_PROMPT: usize = 30;
/// Tools that act on an existing task, whose `task` argument may be an "#id".
const TASK_TOOLS: &[&str] = &["update_task", "complete_task", "skip_task", "delete_task"];
/// Tools whose successful result fully answers the user.
const FINAL_TOOLS: &[&str] = &[
    "add_task",
    "update_task",
    "complete_task",
    "skip_task",
    "delete_task",
    "list_tasks",
    "get_current_datetime",
];

/// A tool call made while handling a request (shown as "⚙" lines in the REPL).
#[derive(Debug, Clone, Serialize)]
pub struct CallLog {
    pub name: String,
    pub args: Value,
}

#[derive(Debug, Clone, Serialize)]
pub struct Reply {
    pub text: String,
    pub calls: Vec<CallLog>,
    /// The reply is a "Did you mean …? Say yes" question.
    pub confirm: bool,
    /// If the reply is a question the next message answers: its suggested
    /// answers, which the apps show as buttons.
    pub question: Option<Question>,
}

impl Reply {
    fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            calls: vec![],
            confirm: false,
            question: None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Question {
    /// Identifies the question, so that a button under an old one is refused.
    pub id: String,
    pub answers: Vec<Suggestion>,
}

/// An answer to choose, shown as a button.
#[derive(Debug, Clone, Serialize)]
pub struct Suggestion {
    pub label: String,
    /// What to send back.
    pub value: String,
}

impl Question {
    /// The message that gives `answer` to question `id` from a button.
    pub fn button_message(id: &str, answer: &str) -> String {
        format!("{BUTTON}{id}:{answer}")
    }
}

/// Starts a message that came from a button rather than the keyboard.
const BUTTON: char = '\u{1}';

/// A question we asked, and the tool calls waiting for its answer.
struct Asked {
    id: String,
    calls: Vec<(String, Value)>,
    about: About,
}

enum About {
    /// "Did you mean …?" (see `needs_confirmation`), with the user's words.
    Confirm(String),
    /// "Which Friday do you mean?": the answer goes in argument `key`.
    When {
        key: &'static str,
        unclear: Unclear,
        /// What it's for, e.g. "Call the dentist".
        subjects: Vec<String>,
    },
}

impl Asked {
    fn new(calls: Vec<(String, Value)>, about: About) -> Self {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let started = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        Self {
            // The time keeps ids from repeating after a restart.
            id: format!("{started:x}.{}", COUNT.fetch_add(1, Ordering::Relaxed)),
            calls,
            about,
        }
    }

    fn question(&self, now: NaiveDateTime) -> Question {
        let choice = |label: &str, value: &str| Suggestion {
            label: label.into(),
            value: value.into(),
        };
        let answers = match &self.about {
            About::Confirm(_) => vec![choice("Yes", "yes"), choice("No", "no")],
            About::When { key, unclear, .. } => unclear
                .choices
                .iter()
                .map(|c| {
                    let answer = c.at.format(timeparse::FORMAT).to_string();
                    choice(&choice_label(c.at, *key == "day", now), &answer)
                })
                .chain([choice("Never mind", "no")])
                .collect(),
        };
        Question {
            id: self.id.clone(),
            answers,
        }
    }

    /// The text of a "when" question ("" for a confirmation, whose text is
    /// written where it is asked).
    fn when_text(&self, now: NaiveDateTime) -> String {
        let About::When {
            key,
            unclear,
            subjects,
        } = &self.about
        else {
            return String::new();
        };
        let labels: Vec<String> = unclear
            .choices
            .iter()
            .map(|c| choice_label(c.at, *key == "day", now))
            .collect();
        let choices = match &labels[..] {
            [only] => format!("Say yes for {only}, or give another time."),
            [first @ .., last] => format!("{}, or {last}?", first.join(", ")),
            [] => String::new(),
        };
        let subject = if subjects.is_empty() {
            String::new()
        } else {
            format!("{}: ", subjects.join(", "))
        };
        format!("{subject}{}\n{choices}", unclear.ask)
    }
}

/// "today 21:00", "Fri Dec 25 14:00".
fn choice_label(at: NaiveDateTime, day_only: bool, now: NaiveDateTime) -> String {
    let day = match (at.date() - now.date()).num_days() {
        0 => "today".to_string(),
        1 => "tomorrow".to_string(),
        _ => at.format("%a %b %-d").to_string(),
    };
    if day_only {
        day
    } else {
        format!("{day} {}", at.format("%H:%M"))
    }
}

#[derive(Default)]
struct Session {
    /// Earlier exchanges, each a list of chat messages, oldest first.
    turns: VecDeque<Vec<Value>>,
    /// The question the next message may answer.
    asked: Option<Asked>,
    last_used: Option<Instant>,
}

pub struct Agent {
    llm: Ollama,
    pub tools: ToolServer,
    pub verbose: bool,
    max_steps: usize,
    history_turns: usize,
    idle_reset: Duration,
    sessions: HashMap<String, Session>,
}

impl Agent {
    pub fn new(llm: Ollama, tools: ToolServer, config: &AgentConfig) -> Self {
        Self {
            llm,
            tools,
            verbose: false,
            max_steps: config.max_steps,
            history_turns: config.history_turns,
            idle_reset: Duration::from_secs(config.idle_reset_minutes * 60),
            sessions: HashMap::new(),
        }
    }

    /// Loads the model and caches the system prompt, so the first real
    /// request is fast.
    pub fn warm_up(&mut self) -> Result<()> {
        let messages = [
            system_message(),
            json!({"role": "user", "content": "hello"}),
        ];
        let out = self.llm.chat(&messages, &ToolServer::specs())?;
        log!(
            "model {} ready ({} prompt tokens, {:.1}s)",
            self.llm.config.model,
            out.prompt_tokens,
            out.elapsed.as_secs_f32()
        );
        Ok(())
    }

    /// `focus` is the id of the task the message is known to be about.
    pub fn handle(&mut self, session: &str, user: &str, focus: Option<i64>) -> Result<Reply> {
        let mut sess = self.sessions.remove(session).unwrap_or_default();
        // An old conversation is no help with a new request, and re-reading
        // it costs time: Ollama keeps only the most recent prompt cached, so
        // after another channel was used it would be re-processed. Starting
        // fresh only re-uses the (still cached) system prompt.
        if sess
            .last_used
            .is_some_and(|t| t.elapsed() > self.idle_reset)
        {
            sess.turns.clear();
            sess.asked = None;
        }
        let result = self.handle_in(&mut sess, user, focus);
        sess.last_used = Some(Instant::now());
        // Trim in one go rather than a turn at a time: dropping the oldest
        // turn changes the start of the history, so Ollama re-reads all of
        // it (~20 s on a CPU). Keeping just the last exchange means that cost
        // is small and paid only every `history_turns` requests.
        if sess.turns.len() > self.history_turns {
            let keep = sess.turns.len() - 1;
            sess.turns.drain(..keep);
        }
        self.sessions.insert(session.to_string(), sess);
        result
    }

    fn handle_in(&mut self, sess: &mut Session, user: &str, focus: Option<i64>) -> Result<Reply> {
        // Answers to our own questions are handled without the model.
        let mut user = user;
        let mut button = None;
        if let Some((id, answer)) = user.strip_prefix(BUTTON).and_then(|b| b.split_once(':')) {
            (button, user) = (Some(id), answer);
        }
        let asked = sess.asked.take();
        if button.is_some() && button != asked.as_ref().map(|q| q.id.as_str()) {
            sess.asked = asked; // a newer question may still be open
            return Ok(Reply::text("That question is out of date."));
        }
        if let Some(asked) = asked
            && let Some(reply) = self.answered(sess, asked, user)
        {
            sess.turns.push_back(vec![
                json!({"role": "user", "content": user}),
                json!({"role": "assistant", "content": reply.text}),
            ]);
            return Ok(reply);
        }

        let now = self.tools.now();
        // The model can only match "I walked jax" to "Walk Jax" if it can see
        // the list, so every request carries the open tasks.
        let open = self.tools.open_tasks(OPEN_TASKS_IN_PROMPT)?;
        let mut known_ids: HashSet<i64> = open.iter().map(|t| t.id).collect();
        let listing = if open.is_empty() {
            "none".to_string()
        } else {
            open.iter().map(brief).collect::<Vec<_>>().join("; ")
        };
        let focus = focus.and_then(|id| self.tools.task(id));
        let about = match &focus {
            Some(task) => {
                known_ids.insert(task.id);
                format!("(replying about the reminder for {})\n", brief(task))
            }
            None => String::new(),
        };
        let focus_id = focus.map(|t| t.id);
        let user_msg = json!({"role": "user", "content": format!(
            "[{}]\nOpen tasks: {listing}\n{about}{}",
            now.format("%A %Y-%m-%d %H:%M"),
            user.trim()
        )});

        let mut history: Vec<Value> = std::iter::once(system_message())
            .chain(sess.turns.iter().flatten().cloned())
            .collect();
        let mut turn = vec![user_msg];
        let mut calls_made = Vec::new();
        let mut acted = false; // a tool succeeded
        let mut before_nudge = None; // `turn`'s length before a false claim
        let specs = ToolServer::specs();

        for _ in 0..self.max_steps {
            let messages: Vec<Value> = history.iter().chain(turn.iter()).cloned().collect();
            let mut out = self.llm.chat(&messages, &specs)?;
            if self.verbose {
                log!(
                    "  model: {} prompt + {} output tokens in {:.1}s; content {:?}; calls {:?}",
                    out.prompt_tokens,
                    out.output_tokens,
                    out.elapsed.as_secs_f32(),
                    out.content,
                    out.tool_calls
                );
            }

            // The open tasks are in the prompt, so a model may answer "what's on
            // my list?" from there; lists must come from the database.
            if calls_made.is_empty()
                && out.tool_calls.is_empty()
                && parse_tool_calls(&out.content).is_empty()
                && !out.content.trim_end().ends_with('?')
                && let Some(args) = list_request(user, open.iter().map(|t| t.title.as_str()), now)
            {
                log!("  guardrail: list_tasks {args} instead of the model's own summary");
                out.content.clear();
                out.tool_calls.push(("list_tasks".into(), args));
            }

            // Native tool calls, or (if the model wrote them as text) parsed ones.
            let calls: Vec<ToolCall> = if out.tool_calls.is_empty() {
                parse_tool_calls(&out.content)
            } else {
                out.tool_calls.iter().cloned().map(Ok).collect()
            };
            // The model has seen what it needed to; keep the false claim and the
            // nudge out of the conversation.
            let nudged = before_nudge.take().map(|len| turn.truncate(len)).is_some();
            if calls.is_empty() {
                let mut text = out.content.trim().to_string();
                let claims = claims_action(&text) || (!is_question(user) && says_it_is_done(&text));
                if !acted && claims {
                    log!("  guardrail: said {text:?} but called no tool");
                    if history.len() > 1 {
                        // Often it repeats an earlier "Added …", though the
                        // task has been deleted since: try without that.
                        history.truncate(1);
                        continue;
                    }
                    if !nudged {
                        before_nudge = Some(turn.len());
                        turn.push(json!({"role": "assistant", "content": text}));
                        turn.push(json!({"role": "user", "content": NUDGE}));
                        continue;
                    }
                    text = NOTHING_DONE.into();
                }
                turn.push(json!({"role": "assistant", "content": text}));
                sess.turns.push_back(turn);
                return Ok(Reply {
                    calls: calls_made,
                    ..Reply::text(text)
                });
            }
            let ok_calls: Vec<(String, Value)> =
                calls.iter().filter_map(|c| c.clone().ok()).collect();
            turn.push(if out.tool_calls.is_empty() {
                json!({"role": "assistant", "content": out.content})
            } else {
                Ollama::assistant_message(&out.content, &ok_calls)
            });

            let mut replies = Vec::new();
            let mut resolved = true;
            for call in calls {
                let (name, result) = match call {
                    Ok((name, mut args)) => {
                        for note in ground(&name, &mut args, user, now) {
                            log!("  guardrail: {note}");
                        }
                        calls_made.push(CallLog {
                            name: name.clone(),
                            args: args.clone(),
                        });
                        let result = if let Some(id) = unknown_id(&name, &args, &known_ids) {
                            json!({"error": format!(
                                "#{id} is not in the open task list; use an id from the list or words from the title"
                            )})
                        } else if name == "delete_task"
                            && let Some(task) = self.tools.resolve_task(&args)
                            && let Some(how_often) = task.repeat_text()
                        {
                            // Deleting a series is never a guess: always ask,
                            // and point at skip for just this occurrence.
                            let due = task
                                .due_at
                                .as_deref()
                                .map(|d| format!(" ({})", short_due(d)))
                                .unwrap_or_default();
                            replies.push(format!(
                                "#{} {} repeats {how_often}. Delete the whole series? Say yes to delete it, or \"skip\" to remove just this one{due}.",
                                task.id, task.title
                            ));
                            let args = json!({"task": format!("#{}", task.id)});
                            sess.asked = Some(Asked::new(
                                vec![(name.clone(), args)],
                                About::Confirm(user.into()),
                            ));
                            json!({"needs_confirmation": format!("#{}", task.id)})
                        } else if let Some(id) =
                            self.needs_confirmation(&name, &args, user, focus_id)
                        {
                            // Don't act on a task the user's words don't mention; ask instead.
                            let task = self.tools.describe_id(id)?;
                            let verb = match name.as_str() {
                                "complete_task" => "mark it done",
                                "skip_task" => "skip it",
                                "delete_task" => "delete it",
                                _ => "change it",
                            };
                            replies.push(format!("Did you mean {task}? Say yes to {verb}."));
                            sess.asked = Some(Asked::new(
                                vec![(name.clone(), args.clone())],
                                About::Confirm(user.into()),
                            ));
                            json!({"needs_confirmation": task})
                        } else if self.ask_when(sess, &name, &args, user) {
                            json!({"needs_confirmation": "asked the user when"})
                        } else {
                            self.tools.call(&name, &args)
                        };
                        (name, result)
                    }
                    Err(e) => (String::new(), json!({"error": e})),
                };
                if self.verbose {
                    log!("  {name} → {result}");
                }
                if result.get("needs_confirmation").is_none() {
                    match reply_for(&name, &result) {
                        Some(reply) => {
                            acted = true;
                            replies.push(reply);
                        }
                        None => resolved = false,
                    }
                }
                known_ids.extend(ids_in(&result.to_string()));
                turn.push(Ollama::tool_message(&name, &result));
            }

            if resolved || sess.asked.is_some() {
                let question = sess.asked.as_ref().map(|q| q.question(now));
                replies.extend(
                    sess.asked
                        .as_ref()
                        .map(|q| q.when_text(now))
                        .filter(|t| !t.is_empty()),
                );
                let text = replies.join("\n");
                turn.push(json!({"role": "assistant", "content": text}));
                sess.turns.push_back(turn);
                return Ok(Reply {
                    text,
                    calls: calls_made,
                    confirm: is_confirm(&sess.asked),
                    question,
                });
            }
        }
        sess.turns.push_back(turn);
        Ok(Reply {
            calls: calls_made,
            ..Reply::text("Sorry, I couldn't finish that request.")
        })
    }

    /// Handles a reply to our question. `None` if it isn't an answer: then
    /// it's a new request, and the question lapses.
    fn answered(&self, sess: &mut Session, mut asked: Asked, user: &str) -> Option<Reply> {
        let now = self.tools.now();
        let said = user.trim().trim_end_matches(['.', '!']).to_lowercase();
        if matches!(
            said.as_str(),
            "n" | "no" | "nope" | "cancel" | "never mind" | "nevermind"
        ) {
            let adding = asked.calls.iter().all(|(name, _)| name == "add_task");
            return Some(Reply::text(match asked.about {
                About::When { .. } if adding => "OK, I didn't add it.",
                _ => "OK, I left it alone.",
            }));
        }
        match &mut asked.about {
            About::Confirm(words) => {
                let [(name, args)] = &mut asked.calls[..] else {
                    return None;
                };
                // "Delete the whole series? … or skip just this one": a skip
                // answer skips instead.
                let skip = name == "delete_task"
                    && ["skip", "just this", "only this", "just the", "only the"]
                        .iter()
                        .any(|w| said.starts_with(w));
                let yes = matches!(
                    said.as_str(),
                    "y" | "yes"
                        | "yeah"
                        | "yep"
                        | "yup"
                        | "sure"
                        | "ok"
                        | "okay"
                        | "correct"
                        | "do it"
                );
                if skip {
                    *name = "skip_task".into();
                } else if !yes {
                    return None;
                }
                // The right task, but perhaps still an unclear time.
                if self.ask_when(sess, name, args, words) {
                    return self.ask(sess, now);
                }
            }
            About::When { key, unclear, .. } => {
                // Buttons answer with the exact time.
                let exact = NaiveDateTime::parse_from_str(user.trim(), timeparse::FORMAT);
                let at = match exact {
                    Ok(at) => at,
                    Err(_) => match timeparse::answer(unclear, user, now) {
                        Answer::Picked(at) => at,
                        Answer::Other => return None,
                        again => {
                            if let Answer::Unclear(u) = again {
                                *unclear = u;
                            }
                            sess.asked = Some(asked);
                            return self.ask(sess, now);
                        }
                    },
                };
                let format = if *key == "day" {
                    "%Y-%m-%d"
                } else {
                    timeparse::FORMAT
                };
                for (_, args) in &mut asked.calls {
                    args[*key] = json!(at.format(format).to_string());
                }
            }
        }
        let mut texts = Vec::new();
        for (name, args) in &asked.calls {
            let result = self.tools.call(name, args);
            texts.push(reply_for(name, &result).unwrap_or_else(
                || match result["error"].as_str() {
                    Some(e) if e.starts_with("nothing to change") => {
                        "It's already set for then.".to_string()
                    }
                    Some(e) => e.to_string(),
                    None => "Something went wrong.".to_string(),
                },
            ));
        }
        Some(Reply {
            calls: asked
                .calls
                .into_iter()
                .map(|(name, args)| CallLog { name, args })
                .collect(),
            ..Reply::text(texts.join("\n"))
        })
    }

    /// The reply that asks (or repeats) the session's "when" question.
    fn ask(&self, sess: &Session, now: NaiveDateTime) -> Option<Reply> {
        let asked = sess.asked.as_ref()?;
        Some(Reply {
            question: Some(asked.question(now)),
            ..Reply::text(asked.when_text(now))
        })
    }

    /// If the user's words leave open when a call is for ("next friday"),
    /// holds the call back until they say. Calls for one message share one
    /// question ("add milk and eggs today").
    fn ask_when(&self, sess: &mut Session, name: &str, args: &Value, user: &str) -> bool {
        let key = match name {
            "add_task" | "update_task" => "due",
            "list_tasks" => "day",
            _ => return false,
        };
        let repeats = args["repeat"]
            .as_str()
            .is_some_and(|r| !NO_REPEAT.contains(&r.trim().to_lowercase().as_str()));
        if args[key].as_str().is_none() || repeats {
            return false;
        }
        let words = without_ids(user);
        if key == "day" && timeparse::week(&words, self.tools.now()).is_some() {
            return false;
        }
        let mut subject = args["title"].as_str().map(str::to_string);
        if name == "update_task" {
            // Not found: let the tool say so.
            let Some(task) = self.tools.resolve_task(args) else {
                return false;
            };
            // "make it at 9" keeps the task's day.
            if self.tools.on_its_day(&task, &words).is_some() {
                return false;
            }
            subject = Some(format!("#{} {}", task.id, task.title));
        }
        let Some(unclear) = timeparse::unclear(&words, self.tools.now()) else {
            return false;
        };
        if key == "day" && !unclear.which_day {
            return false;
        }
        let call = (name.to_string(), args.clone());
        match &mut sess.asked {
            Some(Asked {
                calls,
                about:
                    About::When {
                        key: same,
                        subjects,
                        ..
                    },
                ..
            }) if *same == key => {
                calls.push(call);
                subjects.extend(subject);
            }
            _ => {
                let about = About::When {
                    key,
                    unclear,
                    subjects: subject.into_iter().collect(),
                };
                sess.asked = Some(Asked::new(vec![call], about));
            }
        }
        true
    }

    /// For a task tool aimed at an "#id": the id, if the task's title shares
    /// no meaningful word with what the user typed. Picking a task by meaning
    /// ("I walked the dog" -> "Walk Jax") is the model's job, but when there
    /// is no overlap at all it is often a wrong guess ("finished the trash"
    /// -> "Walk Jax" because the trash task was already done). The task the
    /// message is known to be about (a reply to its alert) is exempt: "ok,
    /// done" needs no title words.
    fn needs_confirmation(
        &self,
        name: &str,
        args: &Value,
        user: &str,
        focus: Option<i64>,
    ) -> Option<i64> {
        if !TASK_TOOLS.contains(&name) {
            return None;
        }
        let id = target_id(args)?;
        if Some(id) == focus {
            return None;
        }
        let title = self.tools.title_of(id)?;
        let said = content_words(user);
        let overlap = content_words(&title)
            .iter()
            .any(|t| said.iter().any(|w| same_word(w, t)));
        (!overlap).then_some(id)
    }
}

fn is_confirm(asked: &Option<Asked>) -> bool {
    asked
        .as_ref()
        .is_some_and(|q| matches!(q.about, About::Confirm(_)))
}

/// The user's words without task ids: "#5" isn't five o'clock.
fn without_ids(user: &str) -> String {
    user.split_whitespace()
        .filter(|w| !w.starts_with('#'))
        .collect::<Vec<_>>()
        .join(" ")
}

/// "#3 Walk Jax (Sun Dec 13 13:00)" for the open-task list in the prompt.
fn brief(t: &thunderhead::db::Task) -> String {
    let due = t
        .due_at
        .as_deref()
        .and_then(|d| chrono::NaiveDateTime::parse_from_str(d, thunderhead::timeparse::FORMAT).ok())
        .map(|d| format!(" ({})", d.format("%a %b %-d %H:%M")))
        .unwrap_or_default();
    let repeats = if t.repeat.is_some() { " ↻" } else { "" };
    format!("#{} {}{due}{repeats}", t.id, t.title)
}

/// "Wed Dec 16 18:00".
fn short_due(d: &str) -> String {
    chrono::NaiveDateTime::parse_from_str(d, timeparse::FORMAT)
        .map(|d| d.format("%a %b %-d %H:%M").to_string())
        .unwrap_or_else(|_| d.to_string())
}

/// If a task tool targets an "#id" the model has never been shown, returns
/// it. Ids must come from the prompt's task list or a tool result, never from
/// the prompt's examples or a guess, since acting on the wrong task is worse
/// than asking.
fn unknown_id(name: &str, args: &Value, known: &HashSet<i64>) -> Option<i64> {
    if !TASK_TOOLS.contains(&name) {
        return None;
    }
    let id = target_id(args)?;
    (!known.contains(&id)).then_some(id)
}

/// Every "#123" mentioned in a tool result.
fn ids_in(text: &str) -> Vec<i64> {
    text.split('#')
        .skip(1)
        .filter_map(|rest| {
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            digits.parse().ok()
        })
        .collect()
}

/// Dates come from the user's words, never the model's (design.md §9.2).
///
/// * If the user's message contains no date or time, any `due` (or `day`
///   filter) the model added is invented: remove it.
/// * If the model rewrote the user's phrase ("friday 3pm" → "Fri Dec 17
///   15:00", which was even the wrong day), and the rewrite doesn't resolve to
///   the same time, use the user's own words instead; the parser picks the
///   time phrase out of the sentence.
///
/// * Repeats likewise: a `repeat` the user didn't ask for is removed, and if
///   the user said how often ("every wednesday at 6pm") but the model left
///   it out or changed it, their words are used. The rule then sets the due
///   time, so `due` is removed.
///
/// * Types too: one the user didn't name can't narrow a list or change a task.
///   (A new task's type is the model's to pick.)
///
/// * "Someday" is passed on as the `due`: without one, a new task gets the
///   default time.
///
/// Returns a note for each change, for the log.
fn ground(name: &str, args: &mut Value, user: &str, now: chrono::NaiveDateTime) -> Vec<String> {
    let mut notes = Vec::new();
    let Some(obj) = args.as_object_mut() else {
        return notes;
    };
    let words = without_ids(user);

    if matches!(name, "update_task" | "list_tasks")
        && let Some(c) = obj.get("category").and_then(Value::as_str)
        && !Category::parse(c).is_some_and(|c| c.is_named_in(&words))
    {
        notes.push(format!("dropped category {c:?}: the user didn't name it"));
        obj.remove("category");
    }

    if matches!(name, "add_task" | "update_task") {
        let model = obj
            .get("repeat")
            .and_then(Value::as_str)
            .map(str::to_string);
        let due = obj.get("due").and_then(Value::as_str).map(str::to_string);
        // The model may split "every wednesday" / "6pm" between the two.
        let combined = |r: &str| match &due {
            Some(d) => format!("{r} {d}"),
            None => r.to_string(),
        };
        match recur::parse(&words, now) {
            Repeat::None => {
                if let Some(r) = model {
                    let lower = words.to_lowercase();
                    let stopping = NO_REPEAT.contains(&r.trim().to_lowercase().as_str())
                        && ["repeat", "recur", "every", "once", "one-off", "one time"]
                            .iter()
                            .any(|w| lower.contains(w));
                    if !stopping {
                        obj.remove("repeat");
                        notes.push(format!(
                            "dropped repeat {r:?}: the user didn't say how often"
                        ));
                    }
                }
            }
            user_repeat => {
                if name == "add_task" || model.is_some() || due.is_some() {
                    let same = match (&user_repeat, &model) {
                        (Repeat::Rule(u, _), Some(m)) => matches!(
                            recur::parse(&combined(m), now),
                            Repeat::Rule(r, _) if r.same_schedule(u)
                        ),
                        _ => false,
                    };
                    let value = match (&model, same) {
                        (Some(m), true) => combined(m),
                        _ => {
                            notes.push(format!(
                                "repeat {model:?} replaced with the user's own words"
                            ));
                            words.clone()
                        }
                    };
                    obj.insert("repeat".into(), Value::String(value));
                    obj.remove("due");
                }
            }
        }
    }
    let user_time = timeparse::resolve(&words, now).ok();
    if name == "list_tasks" && timeparse::week(&words, now).is_some() {
        obj.insert("day".into(), Value::String(words));
        return notes;
    }
    for key in ["due", "day"] {
        let Some(v) = obj.get(key).and_then(Value::as_str).map(str::to_string) else {
            continue;
        };
        if user_time.is_none() {
            obj.remove(key);
            notes.push(format!(
                "dropped {key} {v:?}: the user gave no date or time"
            ));
            continue;
        }
        // Even a phrase copied from the user can lose part of it ("10:43am"
        // out of "10:43am today"), so compare what each one means.
        let same = if key == "due" {
            timeparse::resolve(&v, now).ok() == user_time
        } else {
            let user_day = timeparse::resolve_day(&words, now).ok();
            user_day.is_some() && timeparse::resolve_day(&v, now).ok() == user_day
        };
        if !same {
            obj.insert(key.into(), Value::String(words.clone()));
            notes.push(format!("replaced {key} {v:?} with the user's own words"));
        }
    }
    if user_time.is_none()
        && matches!(name, "add_task" | "update_task")
        && !obj.contains_key("repeat")
        && timeparse::undated(&words)
    {
        obj.insert("due".into(), "someday".into());
    }
    notes
}

/// Sent to a model that said it did something without calling a tool.
const NUDGE: &str = "(No tool was called, so nothing has changed. If I asked for a change, call the tool for it now, with the best matching open task, or add_task for something new. If not, answer without saying you changed anything.)";
/// The reply if it does so again.
const NOTHING_DONE: &str = "I haven't added or changed anything. Could you say it another way?";

/// Whether a reply says a task was or will be changed: "I'll mark that as
/// complete", "I've moved it", "Done!", "The task has been deleted". Without
/// a tool call, that's false. A wrong "yes" only costs a second model turn.
fn claims_action(text: &str) -> bool {
    const ACTIONS: &[&str] = &[
        "mark",
        "complet",
        "add",
        "creat",
        "delet",
        "remov",
        "updat",
        "chang",
        "mov",
        "schedul",
        "reschedul",
        "skip",
        "cancel",
        "set",
        "remind",
        "noted",
    ];
    let acts = |w: &str| ACTIONS.iter().any(|a| w.starts_with(a));
    let lower = text.to_lowercase().replace(['\'', '’'], "");
    lower.split(['.', '!', '?', '\n', ';']).any(|sentence| {
        let words: Vec<&str> = sentence
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .collect();
        let opens = words
            .first()
            .is_some_and(|w| *w == "done" || (acts(w) && w.ends_with("ed")));
        opens
            || (0..words.len()).any(|i| {
                let after = match words[i..] {
                    ["ill" | "ive", ..] => 1,
                    ["i", "will" | "have" | "just", ..] => 2,
                    ["has" | "have", "been", ..] | ["is", "now", ..] => 2,
                    _ => return false,
                };
                // "I'll go ahead and mark it"
                words[i + after..].iter().take(4).any(|w| acts(w))
            })
    })
}

/// Whether a reply describes a change as made: "The reminder is set for 9:00",
/// "You're all set". Only false if a change was asked for: "It is scheduled
/// for Friday" is a fine answer to "when is the dentist?".
fn says_it_is_done(text: &str) -> bool {
    const MADE: &[&str] = &[
        "set",
        "added",
        "created",
        "scheduled",
        "rescheduled",
        "moved",
        "updated",
        "changed",
        "deleted",
        "removed",
        "cancelled",
        "canceled",
        "skipped",
        "marked",
        "noted",
    ];
    if text.trim_end().ends_with('?') {
        return false; // "Should I set it for Friday?"
    }
    let lower = text.to_lowercase().replace(['\'', '’'], "");
    let words: Vec<&str> = lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    words.windows(2).any(|w| {
        let before = matches!(
            w[0],
            "is" | "are" | "its" | "now" | "all" | "i" | "reminder" | "reminders" | "task"
        );
        before && MADE.contains(&w[1])
    })
}

/// Whether the user is asking something, not asking for a change. "Can you
/// remind me …?" asks for a change.
fn is_question(user: &str) -> bool {
    const OPENERS: &[&str] = &[
        "what", "whats", "when", "whens", "which", "who", "where", "wheres", "how", "why", "is",
        "are", "do", "does", "did", "have", "any", "show", "list", "tell",
    ];
    let lower = user.to_lowercase().replace(['\'', '’'], "");
    lower
        .split(|c: char| !c.is_alphanumeric())
        .find(|w| !w.is_empty())
        .is_some_and(|w| OPENERS.contains(&w))
}

/// If the user is asking to see their tasks ("what's on my list?", "anything
/// due tomorrow?"), the `list_tasks` arguments for it. A question that names a
/// task ("what day do I have the dentist?") isn't one: that's about the task.
fn list_request<'a>(
    user: &str,
    mut titles: impl Iterator<Item = &'a str>,
    now: chrono::NaiveDateTime,
) -> Option<Value> {
    const OPENERS: &[&str] = &[
        "what", "whats", "which", "show", "list", "any", "anything", "read", "tell",
    ];
    const SUBJECTS: &[&str] = &[
        "list",
        "task",
        "tasks",
        "todo",
        "todos",
        "reminders",
        "agenda",
        "schedule",
        "due",
        "overdue",
        "left",
        "have",
        "got",
    ];
    const OTHER: &[&str] = &[
        "do", "does", "is", "are", "on", "in", "me", "all", "still", "need",
    ];
    let lower = user.to_lowercase().replace(['\'', '’'], "");
    let words: Vec<&str> = lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let to_do = words.windows(2).any(|w| w == ["to", "do"]);
    if !words.first().is_some_and(|w| OPENERS.contains(w))
        || !(to_do || words.iter().any(|w| SUBJECTS.contains(w)))
    {
        return None;
    }
    let rest: Vec<&str> = words
        .iter()
        .copied()
        .filter(|w| ![OPENERS, SUBJECTS, OTHER].iter().any(|set| set.contains(w)))
        .collect();
    let named = content_words(&rest.join(" "));
    if titles.any(|t| {
        content_words(t)
            .iter()
            .any(|t| named.iter().any(|w| same_word(w, t)))
    }) {
        return None;
    }
    let mut args = json!({});
    if timeparse::resolve_day(user, now).is_ok() || timeparse::week(user, now).is_some() {
        args["day"] = user.into();
    }
    if ["done", "finished", "completed"]
        .iter()
        .any(|w| words.contains(w))
    {
        args["status"] = "done".into();
    }
    if let Some(c) = Category::ALL.into_iter().find(|c| c.is_named_in(user)) {
        args["category"] = c.key().into();
    }
    Some(args)
}

/// The "#id" (or bare number) a task tool targets, if it uses one.
fn target_id(args: &Value) -> Option<i64> {
    match args.get("task").or_else(|| args.get("id"))? {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().trim_start_matches('#').parse().ok(),
        _ => None,
    }
}

/// The user-facing reply for a successful final tool, or `None` if the model
/// should see the result and continue (errors).
fn reply_for(name: &str, result: &Value) -> Option<String> {
    if !FINAL_TOOLS.contains(&name) || result.get("error").is_some() {
        return None;
    }
    let line = |key: &str| result[key].as_str().unwrap_or_default().to_string();
    Some(match name {
        "add_task" if result["note"].is_string() => {
            format!("Added {}\n{}", line("created"), line("note"))
        }
        "add_task" => format!("Added {}", line("created")),
        "update_task" => format!("Updated {}", line("updated")),
        "complete_task" => format!("Completed {}", line("completed")),
        "skip_task" => format!("Skipped {}", line("skipped")),
        "delete_task" => format!("Deleted {}", line("deleted")),
        "get_current_datetime" => format!("It is {} {}.", line("weekday"), line("now")),
        _ if result["agenda"].is_string() => line("agenda"),
        _ => {
            let tasks: Vec<&str> = result["tasks"]
                .as_array()?
                .iter()
                .filter_map(Value::as_str)
                .collect();
            if tasks.is_empty() {
                "No matching tasks.".into()
            } else {
                tasks.join("\n")
            }
        }
    })
}

/// The system prompt. Tool definitions are sent separately (Ollama renders
/// them into the model's own chat template).
fn system_message() -> Value {
    json!({"role": "system", "content": SYSTEM_PROMPT})
}

const SYSTEM_PROMPT: &str = r##"You are a todo-list assistant. Each user message starts with the current time in brackets and the user's open tasks.

Rules:
- "due" is the user's own time words, copied exactly: "tomorrow morning", "friday 3pm", "in 2 hours". Never turn them into a date; the server does that. If the user gave no time, leave "due" out. Titles never contain time words.
- "category" is the kind of task. "health": something to do for the user's own health (pills, exercise, calling a doctor). "house": the home, chores, and caring for pets, their medicine too. "work": tasks for a job. "events": anything one attends at a set time: every appointment (medical ones too), meetings, dinners, concerts. "other": nothing else fits. "Call the doctor" is something to do, so health; a visit with a time ("doctor friday at 2pm", "haircut at 4") is an appointment, so events.
- An event or something to do is a request to add it, even if it only states it ("Lunch with Sam, tuesday at noon").
- If the user says they did, finished or handled something, that completes the matching open task. Match by meaning, not exact words ("I walked the dog" matches "Walk Rex"), and call complete_task with its id from the list.
- A line "(replying about the reminder for #N …)" means "it", "that" and "done" refer to task #N.
- For a repeating task ("every wednesday at 6pm", "every day", "on the 1st of every month"), copy the user's repeat words into "repeat" and leave "due" out. Tasks marked ↻ repeat: "skip" means skip_task, which removes only the current occurrence.
- "Delete", "remove", "cancel" or "stop reminding me about" a task means delete_task.
- To change or delete a task, use its id from the open task list, or words from its title if it is not listed. Never invent ids, dates or tasks.
- If a tool returns an error, fix the call or ask the user a short question.
- Always reply in English, in one short sentence.

Examples (open tasks for these: #41 Water the plants (Wed Dec 16 09:00) ↻; #42 Call the dentist (Tue Dec 15 10:00)):
User: remind me tomorrow morning to call the dentist
<tool_call>
{"name": "add_task", "arguments": {"title": "Call the dentist", "category": "health", "due": "tomorrow morning"}}
</tool_call>
User: remind me every wednesday at 6pm to roll the trash cans down to the curb
<tool_call>
{"name": "add_task", "arguments": {"title": "Roll the trash cans down to the curb", "category": "house", "repeat": "every wednesday at 6pm"}}
</tool_call>
User: skip the plants this week
<tool_call>
{"name": "skip_task", "arguments": {"task": "#41"}}
</tool_call>
User: add buy batteries
<tool_call>
{"name": "add_task", "arguments": {"title": "Buy batteries", "category": "other"}}
</tool_call>
User: Lunch with Sam at the diner, tuesday at noon
<tool_call>
{"name": "add_task", "arguments": {"title": "Lunch with Sam at the diner", "category": "events", "due": "tuesday at noon"}}
</tool_call>
User: dentist thursday at 3pm
<tool_call>
{"name": "add_task", "arguments": {"title": "Dentist", "category": "events", "due": "thursday at 3pm"}}
</tool_call>
User: move the dentist to friday 3pm
<tool_call>
{"name": "update_task", "arguments": {"task": "#42", "due": "friday 3pm"}}
</tool_call>
User: I watered the plants
<tool_call>
{"name": "complete_task", "arguments": {"task": "#41"}}
</tool_call>
User: (replying about the reminder for #42 Call the dentist) ok, it's done
<tool_call>
{"name": "complete_task", "arguments": {"task": "#42"}}
</tool_call>
User: what do I have tomorrow?
<tool_call>
{"name": "list_tasks", "arguments": {"day": "tomorrow"}}
</tool_call>
User: what's on my list?
<tool_call>
{"name": "list_tasks", "arguments": {}}
</tool_call>
User: what house stuff do I have?
<tool_call>
{"name": "list_tasks", "arguments": {"category": "house"}}
</tool_call>
User: the plants are work
<tool_call>
{"name": "update_task", "arguments": {"task": "#41", "category": "work"}}
</tool_call>"##;

type ToolCall = Result<(String, Value), String>;

/// Extracts tool calls a model wrote as text instead of using native tool
/// calling: `<tool_call>{json}</tool_call>` blocks (tolerating a missing
/// opening or closing tag) or `add_task {...}` lines.
fn parse_tool_calls(text: &str) -> Vec<ToolCall> {
    let mut calls = Vec::new();
    let trimmed = text.trim_start();
    if !trimmed.starts_with("<tool_call>") && trimmed.starts_with("{\"name\"") {
        let end = trimmed.find("</tool_call>").unwrap_or(trimmed.len());
        calls.push(parse_one(trimmed[..end].trim()));
    }
    if calls.is_empty() && !text.contains("<tool_call>") {
        calls.extend(text.lines().filter_map(bare_call));
    }
    let mut rest = text;
    while let Some(start) = rest.find("<tool_call>") {
        rest = &rest[start + "<tool_call>".len()..];
        let end = rest.find("</tool_call>").unwrap_or(rest.len());
        calls.push(parse_one(rest[..end].trim()));
        rest = &rest[end..];
    }
    calls
}

/// Recognizes `add_task {"title": ...}`, a format small models fall into.
fn bare_call(line: &str) -> Option<ToolCall> {
    let (name, args) = line.trim().split_once(' ')?;
    let known = ToolServer::specs()
        .iter()
        .any(|s| s["function"]["name"] == name);
    let args: Value = serde_json::from_str(args.trim())
        .ok()
        .filter(Value::is_object)?;
    known.then(|| Ok((name.to_string(), args)))
}

fn parse_one(body: &str) -> ToolCall {
    let v: Value =
        serde_json::from_str(body).map_err(|e| format!("invalid tool call JSON: {e}"))?;
    let name = v["name"]
        .as_str()
        .ok_or("tool call is missing \"name\"")?
        .to_string();
    let args = match &v["arguments"] {
        // Some models double-encode the arguments as a string.
        Value::String(s) => {
            serde_json::from_str(s).map_err(|e| format!("invalid arguments: {e}"))?
        }
        Value::Null => Value::Object(Default::default()),
        other => other.clone(),
    };
    Ok((name, args))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> chrono::NaiveDateTime {
        chrono::NaiveDate::from_ymd_opt(2026, 12, 13)
            .unwrap()
            .and_hms_opt(10, 55, 0)
            .unwrap()
    }

    #[test]
    fn parses_tool_calls_written_as_text() {
        let out = "<tool_call>\n{\"name\": \"add_task\", \"arguments\": {\"title\": \"Call dentist\", \"due\": \"tomorrow morning\"}}\n</tool_call>\n<tool_call>\n{\"name\": \"list_tasks\", \"arguments\": \"{}\"}";
        let calls = parse_tool_calls(out);
        assert_eq!(calls.len(), 2);
        let (name, args) = calls[0].clone().unwrap();
        assert_eq!(name, "add_task");
        assert_eq!(args["due"], "tomorrow morning");
        assert_eq!(calls[1].clone().unwrap().0, "list_tasks");
        assert!(parse_tool_calls("Done! Added it.").is_empty());
        assert!(parse_tool_calls("<tool_call>{oops</tool_call>")[0].is_err());
        let untagged =
            parse_tool_calls("{\"name\": \"list_tasks\", \"arguments\": {}}\n</tool_call>");
        assert_eq!(untagged[0].clone().unwrap().0, "list_tasks");
        let bare = parse_tool_calls("add_task {\"title\": \"Buy milk\"}");
        assert_eq!(bare[0].clone().unwrap().1["title"], "Buy milk");
        assert!(parse_tool_calls("Sure {not json}").is_empty());
    }

    #[test]
    fn invented_times_are_dropped() {
        let mut args = json!({"title": "Water the plants", "due": "Sunday 2026-12-13"});
        let notes = ground(
            "update_task",
            &mut args,
            "remind me to water the plants",
            now(),
        );
        assert_eq!(notes.len(), 1);
        assert!(args.get("due").is_none());

        let mut args = json!({"day": "today"});
        ground("update_task", &mut args, "what's on my list?", now());
        assert!(args.get("day").is_none());
    }

    #[test]
    fn a_week_is_not_one_day() {
        for (user, day) in [
            ("what do I have this week?", Some("This week")),
            ("what's on for next week", Some("Next week")),
            ("what do I have next tuesday", None),
        ] {
            let list = call("list_tasks", json!({"day": "monday"}));
            let (mut agent, _requests) = scripted(vec![list]);
            let text = agent.handle("t", user, None).unwrap().text;
            assert_eq!(
                text.split(':').next() == day,
                day.is_some(),
                "{user}: {text}"
            );
        }
    }

    #[test]
    fn someday_means_no_date() {
        for (user, someday) in [
            ("remind me to call mom someday", true),
            ("call mom sometime", true),
            ("call mom whenever", true),
            ("eventually, call mom", true),
            ("add call mom, no date", true),
            ("add call mom", false),
            ("call mom sometime tomorrow", false),
        ] {
            // Even if the model makes up a time.
            for mut args in [json!({"title": "Call mom"}), json!({"due": "today"})] {
                ground("add_task", &mut args, user, now());
                assert_eq!(args["due"] == "someday", someday, "{user}: {args}");
            }
        }
    }

    /// An invented time isn't used, and the reply says what was.
    #[test]
    fn a_task_given_no_time_gets_the_default() {
        let add = json!({"title": "Buy milk", "category": "other", "due": "friday 3pm"});
        let (mut agent, _requests) = scripted(vec![call("add_task", add)]);
        let reply = agent.handle("t", "add buy milk", None).unwrap();
        assert!(reply.text.contains("18:00") && reply.text.contains("You gave no time"));
        assert_eq!(due(&agent, "milk").unwrap(), "2026-12-13 18:00");
    }

    #[test]
    fn only_types_the_user_named_count() {
        for (name, user, kept) in [
            ("update_task", "move the dentist to friday", false),
            ("update_task", "that's an event", true),
            ("list_tasks", "what's on my list?", false),
            ("list_tasks", "what appointments do I have?", true),
            ("add_task", "dentist friday at 2pm", true),
        ] {
            let mut args = json!({"category": "events"});
            ground(name, &mut args, user, now());
            assert_eq!(args.get("category").is_some(), kept, "{user}");
        }
    }

    #[test]
    fn the_users_repeat_words_win() {
        let user = "remind me every wednesday at 6pm to roll the trash cans down to the curb";
        // Copied: kept.
        let mut args = json!({"title": "Roll the trash", "repeat": "every wednesday at 6pm"});
        assert!(ground("add_task", &mut args, user, now()).is_empty());
        assert_eq!(args["repeat"], "every wednesday at 6pm");

        // Split between repeat and due: joined, and due removed.
        let mut args =
            json!({"title": "Roll the trash", "repeat": "every wednesday", "due": "6pm"});
        assert!(ground("add_task", &mut args, user, now()).is_empty());
        assert_eq!(args["repeat"], "every wednesday 6pm");
        assert!(args.get("due").is_none());

        // Left out (a one-off on Wednesday): the user's words.
        let mut args = json!({"title": "Roll the trash", "due": "wednesday at 6pm"});
        assert_eq!(ground("add_task", &mut args, user, now()).len(), 1);
        assert_eq!(args["repeat"], user);
        assert!(args.get("due").is_none());

        // Invented: dropped.
        let mut args = json!({"title": "Call mom", "due": "friday", "repeat": "every friday"});
        assert_eq!(
            ground("add_task", &mut args, "remind me friday to call mom", now()).len(),
            1
        );
        assert!(args.get("repeat").is_none());
        assert_eq!(args["due"], "friday");

        // Stopping a repeat is allowed when the user says so.
        let mut args = json!({"task": "#5", "repeat": "none"});
        assert!(ground("update_task", &mut args, "stop repeating the trash", now()).is_empty());
        assert_eq!(args["repeat"], "none");

        // Other tools are left alone.
        let mut args = json!({"task": "#5"});
        assert!(
            ground(
                "complete_task",
                &mut args,
                "did the every-wednesday trash",
                now()
            )
            .is_empty()
        );
    }

    #[test]
    fn the_users_time_words_win() {
        // Copied verbatim: kept.
        let mut args = json!({"title": "Call the dentist", "due": "tomorrow morning"});
        assert!(
            ground(
                "add_task",
                &mut args,
                "remind tomorrow morning to call the dentist",
                now()
            )
            .is_empty()
        );
        assert_eq!(args["due"], "tomorrow morning");

        // Rewritten to the wrong date (Dec 17 is a Thursday): replaced.
        let mut args = json!({"task": "#5", "due": "Fri Dec 17 15:00"});
        let notes = ground(
            "update_task",
            &mut args,
            "push the dentist to friday 3pm",
            now(),
        );
        assert_eq!(notes.len(), 1);
        let due = args["due"].as_str().unwrap();
        assert_eq!(
            timeparse::resolve(due, now()).unwrap().to_string(),
            "2026-12-18 15:00:00"
        );

        // Copied, but only part of it: "today" was lost, so "10:43am" on
        // its own (already past) would mean tomorrow. Replaced.
        let late = now() + chrono::Duration::hours(2); // 12:55
        let mut args = json!({"title": "Walk Jax", "due": "10:43am"});
        let notes = ground(
            "update_task",
            &mut args,
            "remind me to walk jax at 10:43am today",
            late,
        );
        assert_eq!(notes.len(), 1);
        assert_eq!(
            timeparse::resolve(args["due"].as_str().unwrap(), late)
                .unwrap()
                .to_string(),
            "2026-12-13 10:43:00"
        );

        // Rewritten but equivalent: kept.
        let mut args = json!({"due": "tomorrow 9am"});
        assert!(ground("update_task", &mut args, "do it tomorrow morning", now()).is_empty());

        // Task ids in the sentence aren't times.
        let mut args = json!({"task": "#5", "due": "friday"});
        assert!(ground("update_task", &mut args, "move #5 to friday", now()).is_empty());
        let mut args = json!({"task": "#5", "due": "5pm"});
        assert!(!ground("update_task", &mut args, "move #5", now()).is_empty());
        assert!(args.get("due").is_none());

        // A day filter the model reworded.
        let mut args = json!({"day": "Mon Dec 14"});
        ground("update_task", &mut args, "what do I have tomorrow?", now());
        assert_eq!(
            timeparse::resolve_day(args["day"].as_str().unwrap(), now())
                .unwrap()
                .to_string(),
            "2026-12-14"
        );
    }

    #[test]
    fn claims_are_recognised() {
        for text in [
            "I walked the dog, so I'll mark that task as complete.",
            "I've noted the team lunch on the first Monday of every month.",
            "I’ve moved it to Friday.",
            "Done! Anything else?",
            "Added Buy milk.",
            "The task has been deleted.",
            "Sure, I'll go ahead and mark it done.",
        ] {
            assert!(claims_action(text), "{text}");
        }
        for text in [
            "You haven't paid the rent yet. Task #9 \"Pay the rent\" is still open.",
            "You're welcome! Let me know if you need help with anything else.",
            "Which task should I mark as done?",
            "I can add, move and complete tasks.",
        ] {
            assert!(!claims_action(text), "{text}");
        }
    }

    #[test]
    fn a_change_described_as_made_is_a_claim() {
        for text in [
            "Your dinner on Saturday at 7 is noted.",
            "The reminder for \"Test notifications\" is set for in 2 minutes.",
            "You're all set!",
            "Reminder set for 9:00.",
            "Got it, buy milk is now scheduled for tomorrow.",
        ] {
            assert!(says_it_is_done(text), "{text}");
        }
        for text in [
            "Walk Jax is still open.",
            "Should I set it for Friday? Or is it set already?",
            "You already have a task to buy milk.",
        ] {
            assert!(!says_it_is_done(text), "{text}");
        }
        for user in [
            "When is the dentist?",
            "what's the plan",
            "is the rent paid",
        ] {
            assert!(is_question(user), "{user}");
        }
        for user in ["remind me to call Sam", "Can you add milk?", "walked jax"] {
            assert!(!is_question(user), "{user}");
        }
    }

    /// The model copies its old answer when the task was deleted elsewhere.
    #[test]
    fn a_false_claim_is_retried_without_the_old_conversation() {
        let add = call("add_task", json!({"title": "Buy milk"}));
        let claim = json!({"content": "The reminder to buy milk is set."});
        let (mut agent, requests) = scripted(vec![add.clone(), claim, add]);
        agent.handle("t", "remind me to buy milk", None).unwrap();
        agent.tools.call("delete_task", &json!({"task": "#2"}));
        let reply = agent.handle("t", "remind me to buy milk", None).unwrap();
        assert!(
            reply.text.starts_with("Added #3 Buy milk"),
            "{}",
            reply.text
        );
        let sent: Vec<String> = requests.iter().map(|r| r["messages"].to_string()).collect();
        assert!(sent[1].contains("Added #2") && !sent[2].contains("Added #2"));
        assert!(!sent[2].contains("is set"), "{}", sent[2]);
    }

    /// An answer about a task isn't a claim to have changed it.
    #[test]
    fn a_question_may_be_answered_with_is_scheduled() {
        let answer = "Walk Jax is scheduled for Friday.";
        let (mut agent, _requests) = scripted(vec![json!({"content": answer})]);
        let reply = agent
            .handle("t", "when is the walk with jax?", None)
            .unwrap();
        assert_eq!(reply.text, answer);
    }

    /// An agent with one task (#1 Walk Jax) whose model gives `replies` in
    /// turn; also returns the requests the model gets.
    fn scripted(replies: Vec<Value>) -> (Agent, std::sync::mpsc::Receiver<Value>) {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.server_addr());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for message in replies {
                let mut request = server.recv().unwrap();
                let body: Value = serde_json::from_reader(request.as_reader()).unwrap();
                tx.send(body).unwrap();
                let reply = json!({"message": message}).to_string();
                request
                    .respond(tiny_http::Response::from_string(reply))
                    .unwrap();
            }
        });
        let config: crate::config::Config =
            toml::from_str(thunderhead::config::DEFAULT_CONFIG).unwrap();
        let llm = crate::config::LlmConfig {
            url,
            timeout_secs: 5,
            ..config.llm
        };
        let db = thunderhead::db::Db::open(":memory:").unwrap();
        db.add("Walk Jax", None, None).unwrap();
        let tools = ToolServer::with_clock(db, now);
        (Agent::new(Ollama::new(llm), tools, &config.agent), rx)
    }

    #[test]
    fn a_claim_without_a_tool_call_is_sent_back() {
        let claim = json!({"content": "I walked the dog, so I'll mark that task as complete."});
        let call = json!({"content": "", "tool_calls": [
            {"function": {"name": "complete_task", "arguments": {"task": "#1"}}}]});
        let (mut agent, requests) = scripted(vec![claim, call]);
        let reply = agent.handle("t", "took the dog out", None).unwrap();
        assert!(reply.confirm);
        assert!(
            reply.text.starts_with("Did you mean #1 Walk Jax"),
            "{}",
            reply.text
        );
        let nudged = requests.iter().nth(1).unwrap();
        let last = nudged["messages"].as_array().unwrap().last().unwrap();
        assert_eq!(last["content"], NUDGE);
        // Neither the claim nor the nudge stays in the conversation.
        let kept = json!(agent.sessions["t"].turns).to_string();
        assert!(!kept.contains("I walked the dog") && !kept.contains("No tool was called"));
        // "yes" then really completes it.
        agent.handle("t", "yes", None).unwrap();
        assert_eq!(agent.tools.task(1).unwrap().status, "done");
    }

    #[test]
    fn a_repeated_claim_is_never_passed_on() {
        let claim = json!({"content": "Done!"});
        let (mut agent, _requests) = scripted(vec![claim.clone(), claim]);
        let reply = agent.handle("t", "took the dog out", None).unwrap();
        assert_eq!(reply.text, NOTHING_DONE);
        assert!(reply.calls.is_empty());
        assert_eq!(agent.tools.task(1).unwrap().status, "open");
    }

    fn call(name: &str, args: Value) -> Value {
        json!({"content": "", "tool_calls": [{"function": {"name": name, "arguments": args}}]})
    }

    /// The due time of the task whose title contains `word`.
    fn due(agent: &Agent, word: &str) -> Option<String> {
        let tasks = agent.tools.open_tasks(99).unwrap();
        tasks
            .iter()
            .find(|t| t.title.contains(word))?
            .due_at
            .clone()
    }

    /// `now` in these tests is a Sunday morning, so "sunday" is unclear.
    #[test]
    fn an_unclear_day_is_asked_about() {
        let add = call(
            "add_task",
            json!({"title": "Call Sam", "due": "sunday at 5pm"}),
        );
        let (mut agent, _requests) = scripted(vec![add.clone(), add.clone(), add]);
        let said = "call sam sunday at 5pm";

        let reply = agent.handle("t", said, None).unwrap();
        assert_eq!(
            reply.text,
            "Call Sam: Today, or Sunday next week?\ntoday 17:00, or Sun Dec 20 17:00?"
        );
        assert!(!reply.confirm);
        assert_eq!(due(&agent, "Sam"), None, "nothing is added yet");
        let old = reply.question.unwrap();

        // "no" adds nothing.
        let reply = agent.handle("t", "no", None).unwrap();
        assert_eq!(reply.text, "OK, I didn't add it.");
        assert_eq!(due(&agent, "Sam"), None);

        // A button under that first question does nothing now, even while a
        // newer question is open.
        let question = agent.handle("t", said, None).unwrap().question.unwrap();
        let stale = Question::button_message(&old.id, &old.answers[0].value);
        let reply = agent.handle("t", &stale, None).unwrap();
        assert_eq!(reply.text, "That question is out of date.");
        assert_eq!(due(&agent, "Sam"), None);
        let button = Question::button_message(&question.id, &question.answers[1].value);
        agent.handle("t", &button, None).unwrap();
        assert_eq!(due(&agent, "Sam").unwrap(), "2026-12-20 17:00");

        // A typed answer works too, and one that doesn't settle it asks again.
        agent.tools.db.delete(2).unwrap();
        agent.handle("t", said, None).unwrap();
        let reply = agent.handle("t", "yes", None).unwrap();
        assert!(reply.question.is_some(), "{}", reply.text);
        agent.handle("t", "today", None).unwrap();
        assert_eq!(due(&agent, "Sam").unwrap(), "2026-12-13 17:00");
    }

    #[test]
    fn one_question_covers_every_task_in_a_message() {
        let both = json!({"content": "", "tool_calls": [
            {"function": {"name": "add_task", "arguments": {"title": "Buy milk", "due": "sunday"}}},
            {"function": {"name": "add_task", "arguments": {"title": "Buy eggs", "due": "sunday"}}}]});
        let (mut agent, _requests) = scripted(vec![both]);
        let reply = agent.handle("t", "buy milk and eggs sunday", None).unwrap();
        assert!(
            reply.text.starts_with("Buy milk, Buy eggs: "),
            "{}",
            reply.text
        );
        agent.handle("t", "next week", None).unwrap();
        for word in ["milk", "eggs"] {
            assert!(due(&agent, word).unwrap().starts_with("2026-12-20"));
        }
    }

    #[test]
    fn the_task_is_settled_before_the_time() {
        let moved = call("update_task", json!({"task": "#1", "due": "sunday at 5pm"}));
        let (mut agent, _requests) = scripted(vec![moved]);
        let reply = agent
            .handle("t", "push the dog to sunday at 5pm", None)
            .unwrap();
        assert!(reply.confirm, "{}", reply.text);
        let reply = agent.handle("t", "yes", None).unwrap();
        assert!(
            reply.text.starts_with("#1 Walk Jax: Today, or"),
            "{}",
            reply.text
        );
        agent.handle("t", "today", None).unwrap();
        assert_eq!(due(&agent, "Jax").unwrap(), "2026-12-13 17:00");
    }

    #[test]
    fn clear_times_and_new_requests_are_not_held_up() {
        let moved = call("update_task", json!({"task": "jax", "due": "at 9"}));
        let repeat = call(
            "add_task",
            json!({"title": "Trash", "repeat": "every sunday at 5pm"}),
        );
        let ask = call("add_task", json!({"title": "Call Sam", "due": "sunday"}));
        let list = call("list_tasks", json!({}));
        let (mut agent, _requests) = scripted(vec![moved, repeat, ask, list]);
        agent.tools.db.delete(1).unwrap();
        agent
            .tools
            .db
            .add("Walk Jax", Some("2026-12-18 14:00"), None)
            .unwrap();
        let task = agent.tools.open_tasks(9).unwrap()[0].id;
        assert_eq!(task, 2);
        // "at 9" keeps the task's own day.
        let reply = agent.handle("t", "make jax at 9", None).unwrap();
        assert!(reply.question.is_none(), "{}", reply.text);

        let reply = agent
            .handle("t", "trash every sunday at 5pm", None)
            .unwrap();
        assert!(reply.question.is_none(), "{}", reply.text);

        // Anything that isn't an answer is a new request.
        assert!(
            agent
                .handle("t", "call sam sunday", None)
                .unwrap()
                .question
                .is_some()
        );
        let reply = agent.handle("t", "what's on my list?", None).unwrap();
        assert!(reply.question.is_none());
        assert_eq!(due(&agent, "Sam"), None);
    }

    #[test]
    fn a_list_answered_from_the_prompt_is_listed_anyway() {
        let summary = json!({"content": "You have one task: Walk Jax."});
        let (mut agent, _requests) = scripted(vec![summary]);
        let reply = agent.handle("t", "what's on my list?", None).unwrap();
        assert_eq!(reply.calls[0].name, "list_tasks");
        assert_eq!(reply.text, "#1 Walk Jax [open]");
    }

    #[test]
    fn list_requests_are_recognised() {
        let titles = ["Call the dentist", "Do the laundry"];
        let ask = |text: &str| list_request(text, titles.into_iter(), now());
        for text in [
            "what's on my list?",
            "What’s on my list",
            "what do I have to do",
            "show me my tasks",
            "list everything I still have to do",
            "anything overdue?",
        ] {
            assert_eq!(ask(text), Some(json!({})), "{text}");
        }
        let day = ask("what do I have tomorrow?").unwrap();
        assert_eq!(
            timeparse::resolve_day(day["day"].as_str().unwrap(), now())
                .unwrap()
                .to_string(),
            "2026-12-14"
        );
        assert_eq!(
            ask("what tasks have I finished?"),
            Some(json!({"status": "done"}))
        );
        for text in [
            "what day do I have the dentist?", // about one task
            "take the milk off my list",
            "what can you do?",
            "thanks!",
            "add milk to my list",
        ] {
            assert_eq!(ask(text), None, "{text}");
        }
    }

    #[test]
    fn ids_must_have_been_shown() {
        let known: HashSet<i64> = [3, 7].into();
        assert_eq!(
            unknown_id("complete_task", &json!({"task": "#41"}), &known),
            Some(41)
        );
        assert_eq!(
            unknown_id("complete_task", &json!({"task": "#3"}), &known),
            None
        );
        assert_eq!(unknown_id("delete_task", &json!({"task": 7}), &known), None);
        assert_eq!(
            unknown_id("update_task", &json!({"task": "walk jax"}), &known),
            None
        );
        assert_eq!(
            unknown_id("add_task", &json!({"title": "#9"}), &known),
            None
        );
        assert_eq!(
            ids_in(r##"{"tasks":["#12 Buy milk","#3 Walk"]}"##),
            vec![12, 3]
        );
    }

    #[test]
    fn replies_only_for_successful_final_tools() {
        let added = json!({"created": "#1 Call the dentist [open]"});
        assert_eq!(
            reply_for("add_task", &added).unwrap(),
            "Added #1 Call the dentist [open]"
        );
        assert!(reply_for("add_task", &json!({"error": "bad time"})).is_none());
        let now = json!({"now": "2026-12-13 11:12", "weekday": "Sunday"});
        assert_eq!(
            reply_for("get_current_datetime", &now).unwrap(),
            "It is Sunday 2026-12-13 11:12."
        );
        let empty = json!({"count": 0, "tasks": []});
        assert_eq!(
            reply_for("list_tasks", &empty).unwrap(),
            "No matching tasks."
        );
    }
}
