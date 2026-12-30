//! The tool server: JSON-schema tool specs for the model, plus a dispatcher
//! that executes calls against the database and clock.

use anyhow::{Result, anyhow, bail};
use chrono::{NaiveDateTime, NaiveTime};
use serde_json::{Value, json};

use thunderhead::agenda::{self, Agenda, Week};
use thunderhead::category::Category;
use thunderhead::db::{Db, Filter, Outcome, Task};
use thunderhead::recur::{self, Repeat};
use thunderhead::timeparse::{self, FORMAT};

use crate::config::AgentConfig;

/// `repeat` values that stop a task repeating.
pub const NO_REPEAT: &[&str] = &["none", "never", "no", "once", "off", "stop"];

pub struct ToolServer {
    pub db: Db,
    clock: fn() -> NaiveDateTime,
    /// When a task given no time is due.
    default_due: Option<NaiveTime>,
}

impl ToolServer {
    pub fn new(db: Db, config: &AgentConfig) -> Result<Self> {
        Ok(Self {
            db,
            clock: thunderhead::clock::now,
            default_due: config.default_due()?,
        })
    }

    #[cfg(test)]
    pub fn with_clock(db: Db, clock: fn() -> NaiveDateTime) -> Self {
        Self {
            db,
            clock,
            default_due: NaiveTime::from_hms_opt(18, 0, 0),
        }
    }

    pub fn now(&self) -> NaiveDateTime {
        (self.clock)()
    }

    /// Tool definitions in the OpenAI/Hermes function format Qwen was trained on.
    /// Descriptions are terse on purpose: every token here is re-read per request.
    pub fn specs() -> Vec<Value> {
        let f = |name: &str, desc: &str, props: Value, required: &[&str]| {
            json!({"type": "function", "function": {
                "name": name, "description": desc,
                "parameters": {"type": "object", "properties": props, "required": required}
            }})
        };
        let due = json!({"type": "string", "description":
            "When it is due, copied verbatim from the user, e.g. \"tomorrow morning\", \"friday 3pm\", \"in 2 hours\""});
        let task = json!({"type": "string", "description":
            "Which task: a few words from its title (e.g. \"dentist\") or its id like \"#3\""});
        let repeat = json!({"type": "string", "description":
            "Only for repeating tasks: how often, copied from the user, e.g. \"every wednesday at 6pm\", \"every weekday\", \"on the 1st of every month\". \"none\" stops it repeating."});
        let category = json!({"type": "string", "enum": Category::ALL.map(Category::key)});
        vec![
            f(
                "get_current_datetime",
                "Get the current local date, time and weekday.",
                json!({}),
                &[],
            ),
            f(
                "add_task",
                "Create a new task or reminder.",
                json!({"title": {"type": "string", "description": "Short task text without the time words, e.g. \"Call the dentist\""},
                     "category": category, "due": due, "repeat": repeat, "notes": {"type": "string"}}),
                &["title", "category"],
            ),
            f(
                "list_tasks",
                "List tasks, optionally filtered.",
                json!({"status": {"type": "string", "enum": ["open", "done", "all"]},
                     "day": {"type": "string", "description": "Only tasks due then, e.g. \"today\", \"friday\", \"this week\", \"next week\""},
                     "category": category,
                     "search": {"type": "string", "description": "Text to search for in titles"}}),
                &[],
            ),
            f(
                "update_task",
                "Change an existing task's title, category, due time, repeat or notes. For a repeating task, \"due\" moves only the current occurrence.",
                json!({"task": task, "title": {"type": "string"}, "category": category, "due": due, "repeat": repeat, "notes": {"type": "string"}}),
                &["task"],
            ),
            f(
                "complete_task",
                "Mark a task as done.",
                json!({"task": task}),
                &["task"],
            ),
            f(
                "skip_task",
                "Skip the current occurrence of a repeating task; it comes back at its next time.",
                json!({"task": task}),
                &["task"],
            ),
            f(
                "delete_task",
                "Permanently delete a task.",
                json!({"task": task}),
                &["task"],
            ),
        ]
    }

    /// Runs a tool. Errors are returned to the model as `{"error": ...}` so it can recover.
    pub fn call(&self, name: &str, args: &Value) -> Value {
        match self.dispatch(name, args) {
            Ok(v) => v,
            Err(e) => json!({"error": e.to_string()}),
        }
    }

    /// `describe` as of now.
    fn describe(&self, t: &Task) -> String {
        describe(t, self.now())
    }

    /// The same with its type, so that a wrong one stands out.
    fn describe_with_type(&self, t: &Task) -> String {
        let titled = Task {
            title: format!("{} ({})", t.title, t.category.name()),
            ..t.clone()
        };
        self.describe(&titled)
    }

    fn dispatch(&self, name: &str, args: &Value) -> Result<Value> {
        let now = self.now();
        match name {
            "get_current_datetime" => Ok(json!({
                "now": now.format(FORMAT).to_string(),
                "weekday": now.format("%A").to_string(),
            })),
            "add_task" => {
                let repeat = opt_str(args, "repeat")
                    .filter(|r| !NO_REPEAT.contains(&r.to_lowercase().as_str()))
                    .map(|r| self.repeat(r, opt_str(args, "due")))
                    .transpose()?;
                let due = match &repeat {
                    Some((_, first)) => Some(first.clone()),
                    None => self.due_or_none(opt_str(args, "due"))?,
                };
                // No time was given, nor "someday".
                let default = match (&due, opt_str(args, "due")) {
                    (None, None) => self.default_due,
                    _ => None,
                }
                .map(|t| timeparse::end_of_day(t, now).format(FORMAT).to_string());
                let due = due.or_else(|| default.clone());
                let mut task = self.db.add(
                    req_str(args, "title")?,
                    due.as_deref(),
                    opt_str(args, "notes"),
                )?;
                task.repeat = repeat.map(|(rule, _)| rule);
                // A type nobody has heard of is no reason to lose the task.
                task.category = opt_str(args, "category")
                    .and_then(Category::parse)
                    .unwrap_or_default();
                let task = self.db.save(&task)?;
                let mut result = json!({"created": self.describe_with_type(&task)});
                if default.is_some() {
                    result["note"] = "You gave no time, so I picked the end of the day.".into();
                }
                Ok(result)
            }
            "list_tasks" => {
                let status = match opt_str(args, "status").unwrap_or("open") {
                    "all" => None,
                    s @ ("open" | "done") => Some(s.to_string()),
                    other => bail!("unknown status {other:?}"),
                };
                let mut week = opt_str(args, "day").and_then(|d| timeparse::week(d, now));
                if status.as_deref() == Some("done") || opt_str(args, "search").is_some() {
                    week = None;
                }
                if let Some(monday) = week {
                    let mut week = Week::starting(&self.db, monday, now)?;
                    if let Some(c) = category(args)? {
                        week = week.only(c);
                    }
                    return Ok(json!({"count": week.open_count(), "agenda": week.text(now)}));
                }
                let day = opt_str(args, "day")
                    .map(|d| timeparse::resolve_day(d, now).map_err(|e| anyhow!(e)))
                    .transpose()?;
                let filter = Filter {
                    status,
                    day,
                    search: opt_str(args, "search").map(String::from),
                    category: category(args)?,
                };
                // Today is split into what's to come, overdue and finished.
                if day == Some(now.date())
                    && filter.search.is_none()
                    && filter.status.as_deref() != Some("done")
                {
                    let mut today = Agenda::today(&self.db, now)?;
                    if let Some(c) = filter.category {
                        today = today.only(c);
                    }
                    return Ok(json!({"count": today.open_count(), "agenda": today.text()}));
                }
                let mut found: Vec<(String, String)> = self
                    .db
                    .list(&filter)?
                    .iter()
                    .map(|t| (t.due_at.clone().unwrap_or_default(), self.describe(t)))
                    .collect();
                // Later occurrences of repeating tasks that fall on that day.
                if let (Some(day), false) = (day, filter.status.as_deref() == Some("done")) {
                    let mut later = self.db.repeats_on(day)?;
                    later.retain(|t| filter.category.is_none_or(|c| t.category == c));
                    found.extend(
                        later
                            .iter()
                            .map(|t| (t.due_at.clone().unwrap_or_default(), self.describe(t))),
                    );
                    found.sort();
                }
                let tasks: Vec<String> = found.into_iter().map(|(_, d)| d).collect();
                Ok(json!({"count": tasks.len(), "tasks": tasks}))
            }
            "update_task" => {
                let mut task = self.find_task(args)?;
                let snapshot = |t: &Task| {
                    (
                        t.title.clone(),
                        t.due_at.clone(),
                        t.notes.clone(),
                        t.repeat.clone(),
                        t.category,
                    )
                };
                let original = snapshot(&task);
                if let Some(t) = opt_str(args, "title") {
                    task.title = t.to_string();
                }
                if let Some(c) = category(args)? {
                    task.category = c;
                }
                match opt_str(args, "repeat") {
                    Some(r) if NO_REPEAT.contains(&r.to_lowercase().as_str()) => {
                        task.repeat = None;
                        if let Some(d) = opt_str(args, "due") {
                            task.due_at = self.new_due(&task, d)?;
                        }
                    }
                    Some(r) => {
                        let (rule, first) = self.repeat(r, opt_str(args, "due"))?;
                        task.repeat = Some(rule);
                        task.due_at = Some(first);
                    }
                    None => {
                        if let Some(d) = opt_str(args, "due") {
                            task.due_at = self.new_due(&task, d)?;
                        }
                    }
                }
                if task.repeat.is_some() && task.due_at.is_none() {
                    bail!("a repeating task needs a date");
                }
                if let Some(n) = opt_str(args, "notes") {
                    task.notes = Some(n.to_string());
                }
                if snapshot(&task) == original {
                    // A no-op usually means the model meant something else.
                    bail!(
                        "nothing to change on {}; if the user did it, call complete_task instead",
                        self.describe(&task)
                    );
                }
                let retyped = task.category != original.4;
                let task = self.db.save(&task)?;
                let text = if retyped {
                    self.describe_with_type(&task)
                } else {
                    self.describe(&task)
                };
                Ok(json!({"updated": text}))
            }
            "complete_task" => {
                let task = self.find_task(args)?;
                let f = self.db.finish(task.id, Outcome::Done, now)?;
                Ok(json!({"completed": finished(&f, now)}))
            }
            "skip_task" => {
                let task = self.find_task(args)?;
                let f = self.db.finish(task.id, Outcome::Skipped, now)?;
                Ok(json!({"skipped": finished(&f, now)}))
            }
            "delete_task" => {
                let task = self.find_task(args)?;
                Ok(json!({"deleted": self.describe(&self.db.delete(task.id)?)}))
            }
            other => bail!("unknown tool {other:?}"),
        }
    }

    /// Open tasks for the model's context, soonest first (undated last).
    pub fn open_tasks(&self, limit: usize) -> Result<Vec<Task>> {
        let mut tasks = self.db.list(&Filter {
            status: Some("open".into()),
            ..Default::default()
        })?;
        tasks.truncate(limit);
        Ok(tasks)
    }

    /// The one-line description of task `id`, as tools report it.
    pub fn describe_id(&self, id: i64) -> Result<String> {
        Ok(self.describe(&self.db.get(id)?))
    }

    /// The task, if it exists.
    pub fn task(&self, id: i64) -> Option<Task> {
        self.db.get(id).ok()
    }

    /// Title of task `id`, if it exists.
    pub fn title_of(&self, id: i64) -> Option<String> {
        self.db.get(id).ok().map(|t| t.title)
    }

    /// The task a call refers to, if it can be found.
    pub fn resolve_task(&self, args: &Value) -> Option<Task> {
        self.find_task(args).ok()
    }

    /// A repeat phrase (plus any separate due phrase: the model may split
    /// "every wednesday" / "6pm") as a stored rule and its first due time.
    fn repeat(&self, phrase: &str, due: Option<&str>) -> Result<(String, String)> {
        let phrase = match due {
            Some(d) => format!("{phrase} {d}"),
            None => phrase.to_string(),
        };
        match recur::parse(&phrase, self.now()) {
            Repeat::Rule(rule, first) => Ok((rule.to_string(), first.format(FORMAT).to_string())),
            Repeat::Unsupported(why) => bail!("can't repeat that: {why}"),
            Repeat::None => bail!(
                "no repeat in {phrase:?}; copy the user's words, e.g. \"every wednesday at 6pm\""
            ),
        }
    }

    /// A task's new due time. A time with no date ("move it to 7pm") keeps
    /// the task's day if that day hasn't passed: the dentist on Friday moves
    /// to 7pm on Friday, not today. Otherwise the phrase decides.
    fn new_due(&self, task: &Task, phrase: &str) -> Result<Option<String>> {
        match self.on_its_day(task, phrase) {
            Some(at) => Ok(Some(at.format(FORMAT).to_string())),
            None => self.due_or_none(Some(phrase)),
        }
    }

    /// The due time in a phrase; `None` if it says there is none ("someday").
    fn due_or_none(&self, phrase: Option<&str>) -> Result<Option<String>> {
        phrase
            .map(|p| match self.due(p) {
                Err(_) if timeparse::undated(p) => Ok(None),
                due => due.map(Some),
            })
            .transpose()
            .map(Option::flatten)
    }

    /// The time in a phrase with no date, on the task's own day, unless that
    /// has passed.
    pub fn on_its_day(&self, task: &Task, phrase: &str) -> Option<NaiveDateTime> {
        let now = self.now();
        let due = NaiveDateTime::parse_from_str(task.due_at.as_deref()?, FORMAT).ok()?;
        let at = due.date().and_time(timeparse::time_only(phrase, now)?);
        (!timeparse::passed(at, now)).then_some(at)
    }

    /// Normalizes a due phrase (natural language or ISO) to the storage format.
    fn due(&self, phrase: &str) -> Result<String> {
        let dt = timeparse::resolve(phrase, self.now()).map_err(|e| anyhow!(e))?;
        Ok(dt.format(FORMAT).to_string())
    }

    /// Finds the task a call refers to, by "#id" or by words from its title.
    /// Small models are bad at carrying ids between steps, so matching by
    /// title lets "mark the dentist done" work in a single tool call.
    fn find_task(&self, args: &Value) -> Result<Task> {
        let key = match args.get("task").or_else(|| args.get("id")) {
            Some(Value::Number(n)) => n.to_string(),
            Some(Value::String(s)) => s.trim().to_string(),
            _ => bail!("missing required argument \"task\""),
        };
        if let Ok(id) = key.trim_start_matches('#').parse::<i64>() {
            return self.db.get(id);
        }

        // Fuzzy match: "walked jax" or "walking jax" both find "Walk Jax". Each
        // query word matching a title word (after crude stemming) scores a
        // point; the best-scoring task wins.
        let words: Vec<String> = content_words(&key);
        if words.is_empty() {
            bail!("say which task, e.g. words from its title");
        }
        let scored: Vec<(usize, Task)> = self
            .db
            .list(&Filter::default())?
            .into_iter()
            .map(|t| {
                let title = content_words(&t.title);
                let score = words
                    .iter()
                    .filter(|w| title.iter().any(|tw| same_word(w, tw)))
                    .count();
                (score, t)
            })
            .filter(|(score, _)| *score > 0)
            .collect();
        let best = scored.iter().map(|(score, _)| *score).max().unwrap_or(0);
        let mut hits: Vec<Task> = scored
            .into_iter()
            .filter(|(s, _)| *s == best)
            .map(|(_, t)| t)
            .collect();
        // Prefer open tasks when an old, completed one has the same name.
        if hits.iter().any(|t| t.status == "open") {
            hits.retain(|t| t.status == "open");
        }
        match hits.len() {
            0 => bail!("no task matches {key:?}"),
            1 => Ok(hits.remove(0)),
            _ => {
                let options: Vec<String> = hits.iter().map(|t| self.describe(t)).collect();
                bail!(
                    "several tasks match {key:?}: {}. Call again with task set to the right \"#id\".",
                    options.join("; ")
                )
            }
        }
    }
}

/// Lowercased, stemmed words that carry meaning ("I walked the dog" -> walk, dog).
pub fn content_words(text: &str) -> Vec<String> {
    const FILLER: &[&str] = &[
        "the", "task", "todo", "reminder", "my", "for", "and", "to", "a", "an", "i", "just", "did",
        "done", "finished", "already",
    ];
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() >= 2 && !FILLER.contains(w))
        .map(stem)
        .collect()
}

/// Crude English stemmer, enough to equate walk/walked/walking, call/called,
/// email/emails, shop/shopping. Not linguistically correct, just consistent:
/// both the query and the titles go through it.
fn stem(word: &str) -> String {
    for suffix in ["ing", "ed", "es", "s"] {
        if let Some(base) = word.strip_suffix(suffix)
            && base.len() >= 3
        {
            // "shopping" -> "shopp" -> "shop", but keep "call", "miss", "buzz".
            let b = base.as_bytes();
            let last = b[b.len() - 1];
            if last == b[b.len() - 2] && !matches!(last, b'l' | b's' | b'z') {
                return base[..base.len() - 1].to_string();
            }
            return base.to_string();
        }
    }
    word.to_string()
}

/// Same stem, or one is a prefix of the other ("dent" ~ "dentist").
pub fn same_word(a: &str, b: &str) -> bool {
    let (short, long) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    short == long || (short.len() >= 4 && long.starts_with(short))
}

/// One-line description the model can quote directly in its reply.
fn describe(t: &Task, now: NaiveDateTime) -> String {
    let due = t
        .due_at
        .as_deref()
        .map(|d| format!(" — due {}", agenda::when(d, now)))
        .unwrap_or_default();
    let repeat = t
        .repeat_text()
        .map(|r| format!(" ↻ {r}"))
        .unwrap_or_default();
    format!("#{} {}{}{} [{}]", t.id, t.title, due, repeat, t.status)
}

/// "#7 Roll the trash cans down", plus which occurrence and what's next for
/// a repeating task.
fn finished(f: &thunderhead::db::Finished, now: NaiveDateTime) -> String {
    match (&f.next, &f.occurrence) {
        (Some(next), Some(occ)) => format!(
            "#{} {} for {}; next due {}",
            f.task.id,
            f.task.title,
            agenda::when(occ, now),
            agenda::when(next, now)
        ),
        _ => describe(&f.task, now),
    }
}

fn category(args: &Value) -> Result<Option<Category>> {
    opt_str(args, "category")
        .map(|c| Category::parse(c).ok_or_else(|| anyhow!("unknown category {c:?}")))
        .transpose()
}

fn opt_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn req_str<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    opt_str(args, key).ok_or_else(|| anyhow!("missing required argument {key:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server() -> ToolServer {
        ToolServer::with_clock(Db::open(":memory:").unwrap(), || {
            NaiveDateTime::parse_from_str("2026-12-13 10:55", FORMAT).unwrap()
        })
    }

    #[test]
    fn add_list_complete() {
        let s = server();
        let r = s.call(
            "add_task",
            &json!({"title": "Call the dentist", "due": "tomorrow morning"}),
        );
        assert_eq!(
            r["created"],
            "#1 Call the dentist (Other) — due Mon Dec 14 09:00 (tomorrow) [open]"
        );

        let r = s.call("list_tasks", &json!({"day": "tomorrow"}));
        assert_eq!(r["count"], 1);

        let r = s.call("complete_task", &json!({"task": "the dentist"}));
        assert!(r["completed"].as_str().unwrap().ends_with("[done]"));
        assert_eq!(s.call("list_tasks", &json!({}))["count"], 0);
        assert_eq!(s.call("list_tasks", &json!({"status": "all"}))["count"], 1);
    }

    #[test]
    fn tasks_have_types() {
        let s = server(); // Sunday 2026-12-13 10:55
        let add = |title: &str, category: &str| {
            let args = json!({"title": title, "due": "today 2pm", "category": category});
            s.call("add_task", &args)["created"].to_string()
        };
        assert!(add("Change the air filter", "house").contains("air filter (House) — due"));
        assert!(add("Email Dana", "Work").contains("(Work)"));
        assert!(add("Post letter", "errands").contains("(Other)"), "unknown");

        let r = s.call("list_tasks", &json!({"category": "house"}));
        assert_eq!(r["count"], 1, "{r}");
        let r = s.call("list_tasks", &json!({"category": "work", "day": "today"}));
        assert_eq!(r["agenda"], "Still to come today:\n14:00 #2 Email Dana");
        assert!(s.call("list_tasks", &json!({"category": "fun"}))["error"].is_string());

        let r = s.call(
            "update_task",
            &json!({"task": "letter", "category": "work"}),
        );
        assert!(
            r["updated"].to_string().contains("Post letter (Work)"),
            "{r}"
        );
        let r = s.call(
            "update_task",
            &json!({"task": "letter", "due": "today 3pm"}),
        );
        assert!(
            r["updated"].to_string().contains("Post letter — due"),
            "{r}"
        );
    }

    #[test]
    fn a_task_given_no_time_is_due_at_the_end_of_the_day() {
        let add = |clock, args: Value| {
            let s = ToolServer::with_clock(Db::open(":memory:").unwrap(), clock);
            let r = s.call("add_task", &args);
            (s.db.get(1).unwrap().due_at, r["note"].is_string())
        };
        fn at(time: &str) -> NaiveDateTime {
            NaiveDateTime::parse_from_str(&format!("2026-12-31 {time}"), FORMAT).unwrap()
        }
        let milk = || json!({"title": "Buy milk"});
        let today = (Some("2026-12-31 18:00".to_string()), true);
        let tomorrow = (Some("2027-01-01 18:00".to_string()), true);
        assert_eq!(add(|| at("00:05"), milk()), today);
        assert_eq!(add(|| at("15:59"), milk()), today);
        assert_eq!(add(|| at("16:00"), milk()), tomorrow);
        assert_eq!(add(|| at("23:00"), milk()), tomorrow);
        // Unless a time, a repeat or "someday" was given.
        for (key, words, due) in [
            ("due", "8pm", Some("2026-12-31 20:00")),
            ("repeat", "every day at 9pm", Some("2026-12-31 21:00")),
            ("due", "someday", None),
        ] {
            let got = add(|| at("10:00"), json!({"title": "Buy milk", key: words}));
            assert_eq!(got, (due.map(String::from), false), "{words}");
        }
        let mut s = server();
        s.default_due = None;
        s.call("add_task", &milk());
        assert_eq!(s.db.get(1).unwrap().due_at, None, "turned off");
    }

    #[test]
    fn a_date_can_be_taken_off() {
        let s = server();
        s.call("add_task", &json!({"title": "Buy milk"}));
        s.call(
            "add_task",
            &json!({"title": "Trash", "repeat": "every day at 9pm"}),
        );
        let r = s.call("update_task", &json!({"task": "milk", "due": "no date"}));
        assert_eq!(r["updated"], "#1 Buy milk [open]");
        let r = s.call("update_task", &json!({"task": "trash", "due": "someday"}));
        assert!(r["error"].is_string());
    }

    #[test]
    fn a_week_can_be_listed() {
        let s = server(); // Sunday 2026-12-13 10:55
        for (title, due) in [("Trash", "today 2pm"), ("Dentist", "tuesday 2pm")] {
            s.call("add_task", &json!({"title": title, "due": due}));
        }
        let ask = |day: &str| s.call("list_tasks", &json!({"day": day}))["agenda"].clone();
        let this = "This week: 1 to do\n\n🔔 Other:\nSun 14:00 #1 Trash";
        assert_eq!(ask("what do I have this week?"), this);
        let next = "Next week: 1 to do\n\n🔔 Other:\nTue 14:00 #2 Dentist";
        assert_eq!(ask("next week"), next);
        assert!(ask("tuesday next week").is_null(), "one day");
    }

    #[test]
    fn today_is_split() {
        let s = server(); // Sunday 2026-12-13 10:55
        s.call("add_task", &json!({"title": "Dentist", "due": "today 2pm"}));
        s.db.add("Post letter", Some("2026-12-13 09:00"), None)
            .unwrap();
        for args in [
            json!({"day": "today"}),
            json!({"day": "today", "status": "all"}),
        ] {
            let r = s.call("list_tasks", &args);
            assert_eq!(r["count"], 2);
            assert_eq!(
                r["agenda"],
                "Still to come today:\n14:00 #1 Dentist\n\nOverdue:\n#2 Post letter — due Sun Dec 13 09:00 (1h 55m ago)"
            );
        }
        // A search or "what did I finish" is still a plain list.
        for args in [
            json!({"day": "today", "search": "dentist"}),
            json!({"day": "today", "status": "done"}),
        ] {
            assert!(s.call("list_tasks", &args)["tasks"].is_array());
        }
    }

    #[test]
    fn finds_tasks_by_title_or_id() {
        let s = server();
        s.call(
            "add_task",
            &json!({"title": "Buy milk", "due": "friday 5pm"}),
        );
        s.call("add_task", &json!({"title": "Buy bread"}));

        let r = s.call(
            "update_task",
            &json!({"task": "milk", "due": "saturday evening"}),
        );
        assert_eq!(
            r["updated"],
            "#1 Buy milk — due Sat Dec 19 18:00 (in 6 days) [open]"
        );

        let r = s.call("complete_task", &json!({"task": "buy"}));
        assert!(r["error"].as_str().unwrap().contains("several tasks match"));

        let r = s.call("delete_task", &json!({"task": "#2"}));
        assert!(r["deleted"].as_str().unwrap().starts_with("#2 Buy bread"));
    }

    #[test]
    fn fuzzy_matching_handles_tense_and_extra_words() {
        let s = server();
        s.call(
            "add_task",
            &json!({"title": "Walk Jax", "due": "today 13:00"}),
        );
        s.call(
            "add_task",
            &json!({"title": "Call my wife", "due": "today 18:00"}),
        );
        s.call("add_task", &json!({"title": "Walk to the store"}));

        for phrase in ["I walked jax", "walking jax", "jax"] {
            let r = s.call("update_task", &json!({"task": phrase, "notes": phrase}));
            assert!(
                r["updated"].as_str().unwrap().starts_with("#1 Walk Jax"),
                "{phrase}: {r}"
            );
        }
        let r = s.call("complete_task", &json!({"task": "called my wife"}));
        assert!(
            r["completed"]
                .as_str()
                .unwrap()
                .starts_with("#2 Call my wife")
        );
        // "walk" alone is genuinely ambiguous.
        assert!(
            s.call("delete_task", &json!({"task": "walk"}))["error"]
                .as_str()
                .unwrap()
                .contains("several")
        );
    }

    #[test]
    fn repeating_tasks() {
        let s = server(); // Sunday 2026-12-13 10:55
        let r = s.call(
            "add_task",
            &json!({"title": "Roll the trash cans down", "repeat": "every wednesday at 6pm"}),
        );
        assert_eq!(
            r["created"],
            "#1 Roll the trash cans down (Other) — due Wed Dec 16 18:00 (in 3 days) ↻ every Wed at 18:00 [open]"
        );
        // The model split the phrase: still one rule.
        let r = s.call(
            "add_task",
            &json!({"title": "Pills", "repeat": "every day", "due": "9pm"}),
        );
        assert!(
            r["created"]
                .as_str()
                .unwrap()
                .contains("↻ every day at 21:00")
        );

        let r = s.call("complete_task", &json!({"task": "trash"}));
        assert_eq!(
            r["completed"],
            "#1 Roll the trash cans down for Wed Dec 16 18:00 (in 3 days); next due Wed Dec 23 18:00 (in 10 days)"
        );
        let r = s.call("skip_task", &json!({"task": "#1"}));
        assert!(
            r["skipped"]
                .as_str()
                .unwrap()
                .ends_with("next due Wed Dec 30 18:00 (in 17 days)")
        );

        // A later Wednesday lists both occurrences that fall on it.
        let r = s.call("list_tasks", &json!({"day": "2027-01-06"}));
        assert_eq!(r["count"], 2, "{r}");
        assert!(
            r["tasks"][0]
                .as_str()
                .unwrap()
                .contains("Wed Jan 6 2027 18:00")
        );

        // A time alone keeps the occurrence's day.
        let r = s.call("update_task", &json!({"task": "#1", "due": "7pm"}));
        assert!(
            r["updated"].as_str().unwrap().contains("Wed Dec 30 19:00"),
            "{r}"
        );

        // Changing the schedule, then stopping the repeat.
        let r = s.call(
            "update_task",
            &json!({"task": "#1", "repeat": "every thursday"}),
        );
        assert!(
            r["updated"]
                .as_str()
                .unwrap()
                .contains("Thu Dec 17 09:00 (in 4 days) ↻ every Thu")
        );
        let r = s.call("update_task", &json!({"task": "#1", "repeat": "none"}));
        assert!(!r["updated"].as_str().unwrap().contains('↻'));
        assert!(s.call("skip_task", &json!({"task": "#1"}))["error"].is_string());

        assert!(
            s.call(
                "add_task",
                &json!({"title": "x", "repeat": "every 2 hours"})
            )["error"]
                .as_str()
                .unwrap()
                .contains("more often")
        );
    }

    #[test]
    fn stemming() {
        for (a, b) in [
            ("walked", "walk"),
            ("walking", "walk"),
            ("called", "call"),
            ("shopping", "shop"),
            ("emails", "email"),
            ("watered", "water"),
            ("dishes", "dish"),
        ] {
            assert_eq!(stem(a), stem(b), "{a} vs {b}");
        }
    }

    #[test]
    fn errors_are_reported_not_raised() {
        let s = server();
        assert!(s.call("add_task", &json!({"title": "x", "due": "purple"}))["error"].is_string());
        assert!(s.call("delete_task", &json!({"task": "#42"}))["error"].is_string());
        assert!(
            s.call("complete_task", &json!({"task": "nothing like this"}))["error"].is_string()
        );
        assert!(s.call("nope", &json!({}))["error"].is_string());
        s.call("add_task", &json!({"title": "Walk Jax"}));
        let r = s.call("update_task", &json!({"task": "#1", "title": "Walk Jax"}));
        assert!(r["error"].as_str().unwrap().contains("complete_task"));
    }
}
