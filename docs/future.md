# Future work and known gaps

What's missing or untested, roughly in order of importance. Design rationale
is in [design.md](design.md), and running a server in [server.md](server.md).

## Deployment

* **No backups** of `todo.db` (server.md has the command a daily timer would run).
* **Tagged releases.** Cheap, and useful without Docker: tag `v0.3.0`, show the
  tag in `/status`, and let `deploy.sh` deploy a given tag, so going back is easy.
* **Docker, after that.** `todod` and `calendar` in one Compose file, sharing the
  database's folder; Ollama and Whisper stay on the host at first. It must keep
  today's limits: only `todod` reachable from outside, secrets as files, and the
  restrictions of the systemd units.
* **Deploy script limits:** Linux with systemd only; it can't copy an existing
  `todo.db` over; there is no uninstall. It has only been run on one machine
  (Ubuntu, x86-64, no NVIDIA GPU).
* **The calendar and API are open to the whole network** on a deployed
  server, and the calendar has no login (design.md §9.9).
* **On the laptop, nothing restarts todod** after a crash or at login. A
  launchd agent (`~/Library/LaunchAgents`) would do it.
* **The push relay is one machine**, run by the apps' developer. If it's down, no app gets
  reminders.
* **REPL away from home:** it only works on the home network. Tailscale
  would fix that without exposing anything (no code change).

## Model choice (`todod tune`)

* AMD and Intel GPUs aren't detected (treated as CPU-only; use `--vram`).
* **NVIDIA machines and the q8 30B and 235B models are untested**; NVIDIA
  detection is covered by parsing tests only.
* **Sixteen test requests are still a thin check.** A bigger, versioned
  evaluation set (every guardrail failure in design.md §4) would catch prompt
  regressions and compare models properly.
* **The prompt was tuned on the 4B.** Bigger models may do better with
  fewer examples (a shorter, faster prompt) or a larger `num_ctx`; `tune`
  doesn't adjust either.
* Downloaded-but-rejected models are listed, not removed.
* `tune` rewrites `todo.local.toml`: settings are kept, comments aren't.

## Agent

* **The 30B won't act on some loose wording.** For "took the dog out" (Walk
  Jax) it claims to complete the task but calls no tool, even when told so.
  The user is told nothing changed (design.md §4) and has to rephrase. A
  prompt example for this might fix it.
* **Only open tasks are in the model's context.** A request about an
  already-completed task can land on an open one that shares a word ("I
  walked jax" with Walk Jax done completed "Talk walk tito"). Listing
  recently completed tasks, or requiring the distinctive words to match,
  would fix it.
* **No undo.** A completed or deleted task can't be brought back by asking;
  a `reopen_task` tool would be small.
* **Descriptions are rarely filled in.** The model puts everything in the
  title, so `notes` is usually empty. A prompt rule and an example would help.
* **One conversation cached at a time.** With `OLLAMA_NUM_PARALLEL=1`,
  switching between the REPL and an app re-reads the other conversation.
  `OLLAMA_NUM_PARALLEL=2` keeps both, at ~0.5 GB more RAM.
* English only, for both chat and date parsing.
* **One time per message.** "Dentist next friday and gym tomorrow" gives both
  tasks the last date. "Move it to 9" isn't read as a time; "at 9" and "9am"
  are.
* **A bare statement may not become a task.** The 30B took "dentist next friday
  at 2pm" as information; "remind me about the dentist …" works.

## Repeating tasks

* **Not supported:**
  * more often than daily ("every 2 hours");
  * end dates ("until March", "for 6 weeks");
  * the nth weekday of a month ("first monday of every month");
  * repeats counted from completion ("3 days after I last did it").
* **Moving an occurrence past the next one skips that one silently.** Move
  Wednesday's trash to next Thursday and the Wednesday in between never
  alerts.
* **Deleting a series deletes its history**, so the calendar loses its past
  occurrences too.
* **Only the current occurrence can be moved on its own.** Later ones aren't
  stored, so moving one in the calendar moves the whole series.

## Alerts and access

* **Only events are announced ahead**, and all at the same times: no "remind me 3
  hours before".
* **The types are fixed**: no custom ones.
* **Quiet hours are global**, not per task (a 6am pill reminder waits until
  08:00).
* **Single user, on purpose.** Other people run servers of their own. Several people on one
  server would need per-user task lists (a schema change), not just more paired devices.
* **Notifications only reach the apps.** If the relay or Apple fails, or the relay's key is
  revoked, only an open REPL or calendar still reminds.
* **The API token is rotated by hand** on both machines (server.md).

## Data and calendar

* **No durations, priorities, tags or archive.** Completed tasks stay in the
  database and in `/all` forever.
* **The calendar has no login**, so on a server it's read-only by default
  (design.md §9.9). Editing safely from a phone or laptop needs
  authentication first.
* **Calendar text edits have no conflict check**: saving overwrites a change
  made elsewhere while the editor was open.
