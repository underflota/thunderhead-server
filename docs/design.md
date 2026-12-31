# Design

How todo-agent is built and **why**: the assumptions, what was measured, and
what was tried and dropped. Usage is in the [README](../README.md);
deployment and operations are in
[server.md](server.md); known gaps are in
[future.md](future.md).

## Contents

1. [Goals and constraints](#1-goals-and-constraints)
2. [Architecture](#2-architecture)
3. [Data model](#3-data-model)
4. [The agent](#4-the-agent)
5. [Alerts](#5-alerts)
6. [Repeating tasks](#6-repeating-tasks)
7. [The calendar](#7-the-calendar)
8. [Configuration and model choice](#8-configuration-and-model-choice)
9. [Decisions](#9-decisions)
10. [Measurements](#10-measurements)

---

## 1. Goals and constraints

| Requirement | Consequence |
|---|---|
| Runs on small hardware (developed on an 8 GB M1; runs on a CPU-only Ubuntu server) | A 4B model by default; bigger machines get bigger models via `tune` (§8). |
| Private: only the API may face the internet | Ollama on localhost; API and calendar on localhost, or the LAN when deployed; the API alone through Tailscale Funnel, for the apps (§9.11). |
| Talk to it from a terminal and a phone | One daemon (`todod`) owns the agent; the REPL and the iPhone and watch apps are front ends. |
| Natural-language dates and repeats | Deterministic Rust parsers; the model only copies the user's words (§9.2). |
| Nag until done | Alert state derived from the database; per-channel cadence (§5). |
| Live calendar | Separate process, Server-Sent Events; edits only from the same machine by default (§9.9). |
| Everything in Rust | Rust for all code; the model runs in Ollama (llama.cpp) rather than in-process (§9.4). |

## 2. Architecture

```
 repl ──HTTP + SSE──▶ todod ──▶ Ollama (127.0.0.1:11434)
 apps ──HTTPS───────▶  │ └───▶ Whisper (127.0.0.1:8092), for speech
                       │  ├──▶ todo.db (SQLite) ◀── calendar (SSE to browser)
                       │  └──▶ alert scheduler (every minute)
                       └──── push relay (outgoing HTTPS) ──▶ Apple ──▶ apps
```

* **todod** owns `todo.db` and is the only Ollama client. It runs the agent
  on a single worker thread (Ollama serves one request at a time anyway),
  checks for overdue tasks every minute, serves an HTTP API with bearer-token
  auth, and sends the apps' notifications.
* **repl** is a thin HTTP client: it starts instantly and can run on another
  machine on the LAN. Alerts arrive over an SSE stream.
* **calendar** opens `todo.db` directly, on the same machine as todod. Where
  edits are allowed (§9.9) it writes there too.
* **Why a daemon:** SQLite over a network share corrupts, so only
  processes on one machine open the database, and everything else talks to them.

```
crates/
  thunderhead/  shared library: db (tasks, history), edit (checked changes from
                clients), devices (paired phones and watches), channels (send
                log, state), timeparse, recur
                (repeat rules), alerts (overdue rule, messages, cadence),
                agenda (today at a glance), clock (configured time zone),
                config
  todod/        daemon: agent, tools, ollama, worker, http + api (for the apps
                and the REPL), speech (Whisper), devices (pairing), sync, alerts (scheduler),
                push (notifications), tune (model choice)
  repl/         terminal client
  calendar/     web calendar; static/ is compiled into the binary
```

The iPhone and watch apps and the push relay (§9.14) aren't in this repository. What they
need from the server is in [`api/openapi.yaml`](../api/openapi.yaml).

Interfaces depend on `thunderhead`, never on each other. (It isn't called
`core` so it doesn't shadow Rust's built-in crate.)

## 3. Data model

```sql
tasks        (id AUTOINCREMENT, title, notes, due_at, status 'open'|'done',
              created_at, updated_at, repeat,   -- repeat: rule text or NULL
              category)                         -- §4; '' = other
task_history (task_id, due_at, outcome 'done'|'skipped'|'missed', at)
alert_log    (task_id, due_at, channel, last_point, clear_owed, ...)  -- §5
state        (key, value)       -- pairing code, summaries sent
devices      (id AUTOINCREMENT, name, kind 'phone'|'watch', token_hash,
              added_by, push_token, push_env, ...)                    -- §9.11
groceries    (item, search, guess)                             -- §9.13
corrections  (item, store, place)                              -- §9.13
lookups      (search, store, place, product, looked_up)        -- §9.13
stores       (id, name, address, looked_up)                    -- §9.13
```

* Times are wall-clock strings `YYYY-MM-DD HH:MM` in the configured zone
  (§9.6). They sort correctly as text, so range queries are string
  comparisons.
* `AUTOINCREMENT` never reuses ids, so the highest id is the newest task.
* New columns and tables are added on open (`repeat`, `category` and `clear_owed` via
  `ALTER TABLE` when missing), so old databases keep working. Ones from before 2026-12-27 also have
  `alert_messages`, `paired_users` and `alert_log.message_id`, which nothing uses.

## 4. The agent

### The loop

1. Each request goes to the model with the current time and up to 30 open
   tasks (`#3 Walk Jax (Mon Dec 14 13:00) ↻`), so it can map "I walked jax"
   to task #3. A message that replies to an alert also names that task.
2. The model answers with native tool calls (Ollama's `/api/chat`); calls
   written as text are parsed as a fallback.
3. Guardrails check and correct each call, then it runs against the database.
4. If a *final* tool succeeds (add, update, complete, skip, delete, list,
   get-date), the reply is rendered in code from its result and the loop ends.
   Errors go back to the model for another try, up to `max_steps`.
5. Plain-text answers (small talk, a clarifying question) are the reply.

The REPL has one conversation, and each phone has one that it shares with its
watch, so what you said to one you can follow up on the other: "move it to
friday" refers to the last exchange on either. History is trimmed all
at once and forgotten after 30 idle minutes, which keeps Ollama's prompt
cache effective (§9.5).

### Tools

| Tool | Arguments |
|---|---|
| `get_current_datetime` | — |
| `add_task` | `title`, `due?`, `repeat?`, `notes?` |
| `list_tasks` | `status?`, `day?`, `search?` |
| `update_task` | `task`, `title?`, `due?`, `repeat?` (`"none"` stops it), `notes?` |
| `complete_task`, `skip_task`, `delete_task` | `task` |

`task` is an `#id` or words from the title. Matching stems words (walk,
walked and walking are the same), ignores filler, and picks the task sharing
the most words; ties return an error listing the candidates. Results are
one-line descriptions that double as the reply.

### Types

Every task has one of five types (`category.rs`): health, house, work, events or
other. The model picks it from the meaning of the request, in the call that adds
the task, so it takes no extra time. It is a fixed list because a type means
something: it has an icon, and events are announced ahead of time (§5).

* "Call the dentist" is something to do (health); "dentist friday at 2pm" is
  something to attend (an event). The prompt has both.
* The reply to a new task names the type, so a wrong one stands out. "That's
  work" corrects it, and so do the apps and the calendar.
* An unknown or missing type becomes other: no reason to lose a task.
* The model can't narrow a list to a type, or change a task's, unless the user
  named one.

### Guardrails

Each was added after a real failure in testing.

| Failure | Guardrail (in code, not the prompt) |
|---|---|
| Kept calling tools after succeeding, once completing the task it had just added. | Stop after a successful final tool; render the reply in code. |
| Invented due dates and day filters. | If the user's words contain no date or time, `due`/`day` are dropped. |
| A task given no time. | It is due at `default_due` (18:00) today, or tomorrow from two hours before that, and the reply says so. "Someday", "whenever" or "no date" keeps it undated, or takes a date off. |
| Rewrote dates, sometimes wrongly ("friday 3pm" → "Fri Dec 17 15:00"), or dropped part of them ("10:43am" from "10:43am today"). | The model's value must mean the same as the user's words; otherwise the user's words are used. |
| Left out or invented repeats. | The same rule for `repeat`: the user's repeat words win, and a repeat they didn't ask for is dropped. |
| Guessed task ids. | An `#id` must have been shown to the model in this request. |
| Completed the wrong task ("finished the trash" → Walk Jax). | If the target's title shares no word with the request, ask "Did you mean …?" first. Exception: the task the message replies to. |
| Picked one meaning of an unclear time without saying so ("next friday"; "buy milk today" in the afternoon was overdue at once). | `timeparse::unclear` lists the meanings (§9.2) and the call waits for the answer. |
| A no-op update instead of completing. | No-op updates are rejected with a hint to use `complete_task`. |
| Deleting a whole repeating series by accident. | Deleting a repeating task always asks, and offers "skip" for just this occurrence. |
| Answered "what's on my list?" from the tasks in its prompt instead of calling `list_tasks` (30B). | If the user's words ask for the list and the model made no call, `list_tasks` runs anyway. Questions about one task are left to the model. |
| Said "I'll mark that task as complete" without calling a tool (30B), so nothing happened. | A reply that claims a change when no tool succeeded is sent back to the model once. If it claims so again, the user is told nothing changed. |
| Said "the reminder is set", copying its earlier "Added …" for a task deleted since (30B). | A false claim is first retried without the old conversation. "Is set" counts as a claim unless the user asked a question. |
| Called an event stated without a verb ("Dinner with Robin, Saturday at 7") "noted", and saved nothing (30B). | An example of it in the prompt; "noted" counts as a claim. |
| Misquoted dates in summaries; drifted out of English. | Lists and confirmations are rendered in code. |

**Questions.** A channel has at most one open question: "Did you mean …?" or
"Which Friday …?". It holds the tool calls until the next message, which code
reads without the model (`timeparse::answer` for times). A message that isn't
an answer is a new request and drops the question. The apps show the answers
as buttons; each carries its question's id, so one under an old question is
refused, also after a restart or 30 idle minutes.

So the model only decides **which tool to call and with what words**; dates,
ids and replies are exact. Replies say how far away
a date is ("Fri Dec 25 14:00 (in 3 days)"), so a misunderstood one stands out.

## 5. Alerts

* **Rule** (`thunderhead::alerts::overdue`): a task alerts while it is open,
  has a due time, and that time has arrived. The state is **derived, not
  stored**: completing, deleting or moving a task (from anywhere) stops its
  alerts at the next check. Snoozing is rescheduling.
* **Messages** get snarkier by how late the task is (tiers from "due now" to
  days), as plain text plus a tier; the REPL colours them.
* **Cadence** per channel: pushes at the `push_at` minutes, then every
  `then_every`. The REPL gets a line at each push; the apps get a
  notification (the phone buzzes), held during quiet hours.
* **iPhone and watch** (`push.rs`, `[alerts.app]`): pushes, the summary and
  catch-up are tracked per device. A notification can't be
  edited, so each push replaces the task's previous one. If Apple says the app
  is gone, the device's push address is forgotten; any other failure is tried
  again the next minute. They go through a relay that can't read them (§9.14).
* **Which device alerts** is Apple's choice. todod sends to both, with the same
  id, and the system shows one: the phone if it's in use, else the watch if it's
  worn and unlocked, else the phone.
* **Done or swiped away on one device clears it on the others.** todod sends
  them a background push, which shows nothing, listing what to remove. The
  scheduler looks for changes every second (`PRAGMA data_version`), so it doesn't
  matter whether the app, the chat or the calendar made them. Swiping one away
  (`POST /v1/alerts/dismissed`) doesn't finish the task: the next push still comes.
  * Apple may delay these pushes, allows only a few an hour, and drops them if the
    app was force-quit. So the watch also tells the phone directly, and an app
    removes what's out of date whenever it fetches the list.
  * A late one could remove a newer reminder of the same task, so each says when
    it was sent, and the app spares anything delivered after that.
  * One that fails is tried again each minute for 3 hours.
* **Events are also announced ahead** (`alerts::upcoming`, `[alerts.events]`): a
  day and an hour before, then they nag like any task, so a wrong type never
  loses a reminder.
  * An announcement is an alert with negative minutes, in the same send log, so
    "once", "replaces the last" and "one catch-up" hold for it too.
  * It is calm, and doesn't count as overdue in the badge or anywhere else.
  * One that would fall in quiet hours goes out just before they begin: waiting
    for their end could be too late.
  * One whose time had passed when the event was added or last changed is
    skipped, so adding dinner three hours ahead brings only the 1-hour one.
  * Done on one finishes the event.
* **Each notification has its type's icon**, sent as a name (`icon`). The drawings
  are in the apps, so nothing is fetched.
* **Tasks announced together name each other** ("Also due: …"). Devices stack
  notifications that arrive at once, and Apple keeps only one for a device that's
  off, so any one of them has to do.
* **Send log** (`alert_log`): only the apps need state. It remembers the last push
  for each task and device, so after downtime todod sends one catch-up
  notification rather than a burst.
* **Buttons** carry the task id and due time, so a press on an out-of-date
  alert is refused rather than acting on a moved task.
* **Summaries** (`thunderhead::agenda`): one notification per device with the day
  (`summary_at`, 07:30), and on Sunday evening one with the week from Monday
  (`week_summary_at`).
  * They are grouped by type, with at most three tasks each and then "+2", so
    they stay short. A repeating task is one entry in a week ("Pills daily").
  * They go out even in quiet hours, since their times are chosen; if todod was
    down they are sent up to 4 hours late, then skipped.
* **"What do I have today?"** is in order of time instead, with the numbers needed
  to change something, and also lists what is finished: tasks due today and done
  or skipped. A one-off task due another day but done today isn't listed. "This
  week" and "next week" give the week by type, with times and numbers.

## 6. Repeating tasks

* **One row that moves forward.** A repeating task's `due_at` is its current
  occurrence. Done or skip records the occurrence in `task_history` and moves
  `due_at` to the rule's next time after both that occurrence and now. Doing
  Wednesday's task late, early, or after snoozing it to Thursday all lead to
  next Wednesday. Because the alert log is keyed by `(task, due_at)`, each
  occurrence gets fresh alerts with no extra code.
* **Missed.** If a repeat is still open when its next occurrence arrives, the
  scheduler records the old one as missed and moves it on, so it never nags
  about last week alongside this week.
* **Rules** (`recur.rs`) are parsed from the user's words: daily, every N
  days, weekdays and weekends, weekday lists, every other week, monthly on a
  day (the 31st falls on the last day of shorter months; "last day" works
  too), yearly, and "starting …". They are stored in a subset of iCalendar
  RRULE syntax plus the first date (`FREQ=WEEKLY;INTERVAL=1;BYDAY=WE;
  BYHOUR=18;BYMINUTE=0;DTSTART=2026-12-16`), so they're readable and could
  be exported.
* **Moving one occurrence.** `due` on an update moves only the current
  occurrence. A time with no date keeps the occurrence's day.
* **Calendar.** The calendar server expands each rule over the dates on
  screen and includes the history, so the page draws every instance without
  working out dates. Moving a whole series rewrites its rule
  (`Rule::shifted`); its first date becomes the new current occurrence.

## 7. The calendar

* `tiny_http`, serving the page (`static/`, no build step or dependencies),
  a JSON API under `/api` (`store.rs` for reading, `thunderhead::edit` for
  changes) and `/events` (SSE).
* **Change detection:** each SSE connection polls `PRAGMA data_version` on
  its own read-only connection every 300 ms. SQLite bumps that value when
  *another* connection commits, which makes it an exact and cheap "something
  changed" signal. The page then reloads the dates it is showing, or waits
  until an open dialog or a drag is finished.
* **Upgrades:** the page carries a hash of itself and its assets, and each
  `/events` connection starts with the server's. If they differ (a tab left
  open across a deploy), the page reloads, once per version.
* **Edits** use the same `Db::finish`, `Db::delete` and `Rule` as todod, so
  repeats roll forward the same way and the apps' notifications stop.
  Moving or finishing a task sends the due time the page knew; if it has
  changed since, the edit is refused and the page reloads. Text edits don't
  have this check: the last save wins.
* **Reminders** (5 minutes after the due time) are the page's own. Dismissals
  and snoozes live in the browser's `localStorage`, apart from todod's alerts.
* **Weather:** overdue tasks set the sky: 0 clear, 1–3 breezy, 4–9 rain, 10+
  storm. `?weather=storm` previews one, `?static` stops all animation, and
  reduced motion is respected. The iPhone app's Living sky theme uses the same steps.

## 8. Configuration and model choice

* `todo.toml` (committed, and compiled in as the defaults) holds every
  setting. Each program reads only the sections it needs.
* `todo.local.toml` beside it (gitignored) overrides values for one machine.
  `tune` writes the model there; `scripts/deploy.sh` writes a server's paths
  and addresses. So a server's `todo.toml` is always the current release's,
  complete with any new settings, and upgrades never have to merge edits.
* Secrets (the API token, Kroger's) are separate files that only todod's user
  can read (systemd credentials work too), never in either toml file.
* **`todod tune`** detects RAM and GPU (NVIDIA via `nvidia-smi`, Apple
  Silicon's shared memory) and filters a ladder of Qwen3 instruct models by
  memory: 4B q4, 4B q8, 30B-A3B q4, 30B-A3B q8, 235B (GPU only). With
  `--apply`, it tests each candidate, best first, with 16 real
  requests through the agent on a scratch database: six basic ones, which must
  all be right, and ten harder ones (loose wording, similar names, follow-ups,
  questions that aren't instructions), of which one may be wrong. It keeps the
  first that passes fast enough and writes it to `todo.local.toml`. Memory says what
  *can* run; only measuring says what runs *well*. `--list` shows what would
  fit on some other machine, which is how `scripts/deploy.sh` reports on a
  server before anything is installed there.

## 9. Decisions

### 9.1 Qwen3 instruct models

* Trained for tool calling, Apache 2.0, and one family from 4B to 235B with
  the same chat template and tool format. Moving to a bigger model is a
  config change; the prompt and guardrails stay.
* **Non-thinking (2507 instruct) builds only.** The thinking builds
  (`qwen3:4b`) ignored `think: false` in testing and reasoned for 40–200 s per
  request.
* **30B-A3B** is a mixture-of-experts model that uses about 3B parameters per
  token. It is much smarter than the 4B and nearly as fast on a CPU, which
  makes it the right step up for a large-RAM machine without a GPU.
* Other families (Llama, Gemma, gpt-oss) weren't benchmarked.

### 9.2 Dates and repeats are parsed in Rust, not by the model

Small models are bad at calendar arithmetic. The model copies the user's
phrase; `timeparse` and `recur` turn it into times. The parsers ignore
unknown words, so they can also scan the whole sentence, which is how the
guardrails check the model (§4). Interpretation rules:

| Phrase | Meaning |
|---|---|
| morning / noon / afternoon / evening / night | 09:00 / 12:00 / 14:00 / 18:00 / 20:00 |
| a date with no time | 09:00 that day |
| a time with no date | the next time the clock shows it, unless it passed in the last 5 minutes (then today). On an update, the time on the task's own day, unless that has passed. |
| bare hour ("at 3", "7 tonight") | 1–7 means pm; also pm when an afternoon/evening/night word is present |
| weekday ("friday", "next friday") | the upcoming one; today counts unless "next" is said or the time has passed |
| "in 2 hours", "2 hours from now", "30 minutes later" | relative to now |
| "for 2 hours" ("snooze it for 2 hours") | relative, but only when nothing else gives a time ("study for 2 hours tomorrow at 3pm" means 3pm) |
| "next week" / "next month" | +7 days / +1 month, at 09:00 |
| "dec 20" / "20 december" | this year, or next year if already past |

Phrases with two sensible meanings are asked about instead:

| Phrase | Asked when | Choices |
|---|---|---|
| "next friday" | this week's Friday is still ahead (weeks start on Monday) | this week's, next week's |
| "friday" | today is Friday, unless a time that has passed settles it | today, next week |
| "today", "tonight" | the time given, or the default one, has passed | later today, tomorrow |
| "at 9" (8–11, no am/pm, not "09:00") | 9am has passed and 9pm hasn't | this evening, tomorrow morning |

A list ("what do I have next friday?") is only asked about in the first case.
Repeats never are: their rule sets the first time. English only.

### 9.3 The model routes, code answers

Letting the model phrase replies cost an extra generation round and produced
wrong dates. Replies built from tool results are faster and always exact.

### 9.4 Ollama rather than an in-process model

The first version ran Qwen3 in-process with candle (pure Rust). It moved to
Ollama because:

* the model has to live on the server anyway;
* llama.cpp is faster on CPUs and supports MoE models (candle's Qwen3 MoE
  couldn't reset its KV cache);
* native tool calls are built in;
* the prompt prefix cache replaced hand-written cache management.

### 9.5 Ollama settings

Requests use `temperature: 0` (repeatable tool calls), `think: false`,
`keep_alive: -1` (never unload, so there's no reload delay after a quiet
spell) and `num_ctx: 4096`. With `OLLAMA_NUM_PARALLEL=1`, Ollama caches only
the most recent prompt. That is why history is trimmed all at once, not a
turn at a time (trimming one turn changes the prefix and forces a re-read),
and why idle conversations are dropped.

### 9.6 One configured time zone

Every program takes "now" in `[time] zone`, so a server on UTC and the laptop agree.
Unset, it is the host's own; `deploy.sh` sets the laptop's on a server that has none.
Times are stored without a
zone; if you travel, they keep their wall-clock value. Resolution is one
minute.

### 9.7 SQLite and concurrency

One file, the default rollback journal, and a 2 s busy timeout. Writes are
tiny and rare. WAL isn't used: read-only connections to a WAL database need
a writable `-shm` file, which weakens the "viewer can't write" guarantee.

### 9.8 No Telegram bot

Until 2026-12-27 a Telegram bot was the way in from a phone. The iPhone and
watch apps replaced it, so there is one less party that sees whole conversations (bot chats
aren't end-to-end encrypted) and one less way in to secure.

### 9.9 Calendar: SSE and `data_version`, no login, edits only locally

Updates flow server → browser, so SSE is enough, with no extra crates and
automatic reconnects. File watchers fire on journal files and differ by OS;
`data_version` is exact.

There is no login: being able to connect is the only credential. So edits are
on by default only when `bind` is a loopback address. On a server,
`scripts/deploy.sh` opens the calendar to the whole network: anyone on the LAN
can read the list, but not change it, unless `allow_edits = true`. While edits
are off, the API refuses them, the database is only opened read-only, and the
systemd unit has no write access to it.

A website open in the same browser could also reach a local calendar, so edits
must carry the page's own `Origin`, POSTs must be JSON, and a local calendar
only accepts edits addressed to a loopback name (against DNS rebinding).

### 9.10 Presentation

Tasks have no duration; the week and day views draw each at the same height,
side by side when they overlap. Red always means overdue. The calendar shows
weeks from Sunday, but "every other week" counts weeks from Monday (`recur.rs`).
The editor's "Notes" is the task's `notes`.

### 9.11 The apps' API: a token per device, and `hyper`

* **Each phone and watch has its own random token**, so one can be removed
  without touching the rest. Only its SHA-256 is stored, which is enough for a
  256-bit random value. Removing a phone removes the watch it added.
* **Pairing** uses an 8-character code from `todod pair-device`: ten minutes,
  one use, five wrong tries. The phone fetches its watch's token itself.
* **Retries are safe.** A watch often loses the reply to a request that worked.
  Changes carry an `Idempotency-Key`; the same key gets the first answer again,
  even while the first request is still running. Kept in memory for ten minutes.
* **A tap names the occurrence it saw** (`due_at`), so Done on a stale screen or
  notification is refused rather than finishing the next one.
* **`hyper`, not `tiny_http`:** the API is meant to be reachable from the
  internet. tiny_http has no timeouts or connection limit, and reserves as much
  memory as a request claims to need: `Content-Length: 4611686018427387904`,
  with no token, stopped todod. The calendar still uses it and stays on the LAN.
* **Refusals are limited, clients are not.** Requests without a valid token share
  a limit per minute; those with one never count towards it.
* **The owner token is refused from the internet.** The REPL sends it over plain
  HTTP at home, so it could be overheard there. Funnel marks requests from
  outside with a header that clients can't set or remove; other proxies, such as
  Caddy, add `X-Forwarded-For` or the like. Any of them is enough to refuse it. A
  proxy that adds none (nginx, unless told to) must be set up to.
* **Removing a device takes effect at once**, also on a stream it has open.
* **Known and accepted:** someone flooding the address can make the apps slow or
  unreachable, or hold up pairing. Alerts and the home network's data
  aren't affected, and turning Funnel off ends it.
* **A versioned API with a written spec**, [`api/openapi.yaml`](../api/openapi.yaml). Published apps and other people's
  servers won't be updated together, so each must know what the other can do.
  * Every path starts with `/v1`, except `/health`. Within v1, fields are only added.
  * `GET /v1/config` lists the features this server is set up for: chat, speech,
    groceries, notifications. The rest is refused as `not_set_up`. An app hides what's missing, and ignores what it doesn't
    know. It needs a token, so strangers learn nothing about the server. `/status`
    is different: it says whether things work right now.
  * Errors have a `code` that never changes, beside the text for people.
  * The spec is written by hand, and tests hold the server to it (`spec.rs`): every
    endpoint, and every request and answer in the tests of `api.rs`. A spec made
    from the code would change whenever the code does, unnoticed.
  * Themes aren't in it: they are drawn by the app, and the server has no part in them.

### 9.12 Speech from the watch

* **The watch sends sound, not text.** watchOS has no speech recognition for apps, and
  its dictation screen doesn't let an app start or stop it. So the watch records,
  and Whisper on the server writes it down. The iPhone's Action button uses Apple's own
  dictation in a shortcut, and sends text.
* **One request** (`POST /v1/say`): the server finishes the job even if the watch drops
  off. The reply includes what was `heard`.
* **When it stops** is up to the app: two seconds after the last word, judged against
  the background's loudness; or by a double tap, or after 30 seconds. Nothing said
  for five seconds sends nothing. In a noisy place it can miss speech, so there it
  records ten seconds and lets Whisper decide.
* **Open tasks' titles are given to Whisper as a hint**; without it, "vet" was heard
  as "vent".
* **Whisper makes up words for noise** ("Thank you.", "Bye."). A recording with
  nothing else in it counts as silence, and never reaches the model.
* **Times** are often written "4.45" or "1030"; code adds the colon where a time is meant.
* **Days of the month**: "the 14th" is the next one to come. "The first Monday of
  every month" isn't supported and is refused, never taken as today's date.

### 9.13 Grocery lists

The household's list is a shared Apple Note, which no app can read or change. So its
text is sent to `POST /v1/groceries`, and comes back sorted for a walk through one store.
The note stays as it was.

* **Headings are read by code** (`groceries.rs` in the core): departments, other stores
  (`other_stores`), and "Meals", which isn't shopping. "Bread" is a heading when it stands
  alone and an item straight after another one.
* **The model names a product for each item** before Kroger is asked: "Spin dip" →
  "spinach dip". For a vague one it makes its best guess, from the rest of the list and
  the meals: "Other chips" beside Ruffles → "tortilla chips". It also guesses a department.
  The list keeps the user's own words, with that guess (`meaning`) beside them.
* **Aisles come from Kroger's public API**, for the store the request names, or else
  `[groceries] store`. The server doesn't remember a choice: the app sends it each time.
  `GET /v1/groceries/stores` finds stores around a point to choose from, only Kroger's,
  since there are no aisles for any other. The order of the walk (`order`) is one setting
  for all of them. Search results can
  start with something odd, so the first ten vote, the most relevant counting most.
  Checkout displays and the gas station shop don't count. The product is returned too, to
  show up a wrong match.
* **Where an item goes**, in order of trust: a correction (`POST /v1/groceries/place`),
  Kroger, the note's heading, the model's guess, "Not sure where".
* **Kroger's answers are cached** (`lookups`) by the normalized name and the store, so
  "Spin dip" and "spinach dip" share one. Kroger is asked only about a name that is new
  or was last asked about 6 months ago; "nothing found" is kept as long. If Kroger can't
  be reached, an old answer is used. The store's own name and address, shown above the
  list, are kept as long (`stores`).
* **What an item means is remembered** by its wording, and so is a correction, for each
  store by itself. "Look it up again" in the app forgets the meaning, and the correction
  and Kroger's answer for that store.
* **If Kroger or the model fails**, the list still comes, with a `problem` to show.
* Kroger sees search words and the store's number, never the note. When someone looks for
  a store it also sees the point searched around, which the app rounds to about a
  kilometer.
* **The sorted list stays on the phone**, so ticking things off needs no signal.

### 9.14 Pushes go through a relay

* **Why:** Apple accepts pushes only when signed with a key of the app's developer. That key
  can't be given to everyone who runs a server, so the developer runs a relay that has it.
* **The relay can't read anything.** Each app makes an encryption key and gives it to its own
  server, which encrypts the whole note. An extension decrypts it on the device, so
  Apple can't read it either.
* **If it can't be decrypted**, the relay's own line shows: a reminder without its text is
  better than none. Pushes that show nothing don't start an extension, so the app opens those.
* **The app names the relay** when it sends its push address. So a server needs no push
  settings, and an app built by someone else can use a relay of its own.
* **No accounts at the relay.** A device's push address can't be guessed, and the relay
  writes the visible text itself, so a stolen one allows no more than a fixed line. Limits
  per sender, per device and overall keep one sender from using it up for the rest.
* **`todod` posts where a paired app tells it to**, so only `https` without a path is
  accepted, redirects aren't followed, and of a refusal only its short code is logged.
* **Notification ids are hashed with one secret per server.** They contain task ids and
  times. The phone and the watch must still get the same id, or both would alert (§5).
* **Everyone uses it**, the developer's own server too: one way to send, tried every day.
* **What it costs:** one more thing that must be up for reminders to arrive. A failed push is
  tried again the next minute, as before.

## 10. Measurements

December 2026, Ollama 0.40. Small samples; treat as indicative.

M1 MacBook Air, 8 GB, `qwen3:4b-instruct` (q4):

| Setup | Model load + system prompt (1,644 tokens) | Typical request | Memory |
|---|---|---|---|
| Ollama on the M1 GPU (`num_gpu = -1`, today's default) | 10–13 s | 1.4 s (slowest 2.5 s), from `tune` | 2.9 GB |
| CPU only (earlier, when Ollama ran it ~98 % on CPU) | 25–30 s | ~5 s (~50 prompt tokens/s in, ~10 tokens/s out) | — |

Server (i7-10700, 31 GB RAM, no usable GPU), the 16 `tune` requests:

| Model | Right | Typical | Slowest | Load | RAM in use (whole machine) |
|---|---|---|---|---|---|
| `qwen3:30b-instruct` (q4) | 15/16 | 3.6 s | 7.5 s | 36 s | ~19 GB |
| `qwen3:4b-instruct-2507-q8_0` | 15/16 | 5.2 s | 9.2 s | 26 s | ~5.6 GB |

The server runs the 30B. Its miss: for "took the dog out" it twice said it
would mark Walk Jax done without calling a tool, so the guardrail (§4) replied
that nothing had changed. The 4B's: it answered "did I pay the rent yet?" with a list of
finished tasks. The 30B is faster because it runs only ~3B parameters per
token, at 4 bits rather than 8.

Speech on the same server, `small.en` with 8 threads: about 1.2 s for each of ten
real requests, all right with the titles as a hint; 657 MB. The 30B is as fast with it
loaded. `base.en` got one of six test phrases wrong. From the end of a recording to the
reply takes 6–13 s, nearly all of it the 30B.
