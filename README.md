# thunderhead-server

A private todo list you talk to in plain English, from a terminal, an
iPhone or an Apple Watch.
A local model (Qwen3 via Ollama) turns requests into tasks in SQLite; a live
web calendar shows them; overdue tasks nag until they're done. Nothing listens
on the internet, unless you [turn that on](#reaching-it-from-anywhere) for the
phone and watch apps.

This is the server, with a terminal client and the calendar. Everyone runs their own, and
their tasks stay on it. The iPhone and watch apps, **Thunderhead**, aren't in the App Store
yet; without them, the terminal and the calendar do everything but notify your phone.

```
> remind me tomorrow morning to call the dentist
Added #1 Call the dentist — due Tue Dec 15 09:00 (tomorrow) [open]
> I called the dentist
Completed #1 Call the dentist — due Tue Dec 15 09:00 (tomorrow) [done]
```

* [Try it on your own computer](#quick-start)
* [Put it on a server](#deploying-to-another-machine), for reminders all day
* [Turn it off, or lock out a lost phone](#turning-it-off)

## Quick start

On macOS or Linux. Needs Rust (2024 edition) and [Ollama](https://ollama.com)
(`brew install ollama && brew services start ollama`).

```sh
git clone https://github.com/underflota/thunderhead-server && cd thunderhead-server
ollama pull qwen3:4b-instruct     # once, ~2.5 GB
scripts/todo-agent start          # todod (daemon) + calendar
cargo run --release -p repl       # chat; Ctrl-D quits
open http://localhost:8080        # calendar
```

## Commands

| Task | Command |
|---|---|
| Start / stop / restart all | `scripts/todo-agent start` · `stop` · `restart` |
| Just one service | `scripts/todo-agent restart todod` (or `calendar`) |
| Status / logs | `scripts/todo-agent status` · `logs [calendar]` |
| Rebuild and restart | `scripts/todo-agent rebuild` |
| Pick the best model for this machine | `scripts/todo-agent tune` (`--dry-run` to just look) |
| Sort a grocery list ([by aisle](docs/server.md#grocery-aisles)) | `pbpaste \| cargo run --release -p todod -- groceries` |
| Run todod in the foreground | `cargo run --release -p todod -- -v` |
| Pair an iPhone | `cargo run --release -p todod -- pair-device` |
| List / remove phones and watches | `cargo run --release -p todod -- devices` · `-- unpair-device ID` |
| Wipe all tasks (also unpairs phones and watches) | `scripts/todo-agent stop && rm todo.db && scripts/todo-agent start` |

Logs and PID files are in `.run/`. Restart after editing `todo.toml`. On the
home server systemd manages todod instead
([server.md](docs/server.md#start-stop-restart)).

## What you can say

The same in the REPL and the apps.

| Say | Result |
|---|---|
| `remind me tomorrow morning to call the dentist` | task due tomorrow 09:00 |
| `remind me to water the plants` | due today at 18:00, or tomorrow from 16:00 on (`default_due`) |
| `remind me to water the plants someday` | undated task |
| `what do I have tomorrow?` · `what's on my list?` | lists tasks |
| `what's left today?` | what's still to come, what's overdue, what's finished |
| `what do I have next week?` | the week, by type |
| `what house stuff do I have?` · `the filter is work` | lists or changes a type |
| `move the dentist to friday 3pm` · `snooze it for 2 hours` | reschedules |
| `I called the dentist` | marks it done (matched by meaning) |
| `delete the milk task` | deletes it |
| `remind me every wednesday at 6pm to roll the trash cans down` | repeating task |
| `every day at 9pm` · `on weekdays` · `every other saturday` · `on the 1st of every month` | other repeats |
| `skip the trash this week` | skips one occurrence |
| `stop repeating the trash` | makes it a one-off |

Every task gets a type: health, house, work, events or other. The model picks
it; the reply names it, and you can change it by saying so, in the app or in the
calendar.

If the task the model picked doesn't match your words, it asks first ("Did you
mean #3 Walk Jax?"). Deleting a repeating task always asks, and "skip" removes
just the current occurrence. Done or skipped repeats move to their next time;
if one is still open when the next arrives, it counts as missed.

If a time could mean two things, it asks before doing anything: "next friday"
while this week's is still ahead, today's own name ("friday" on a Friday),
"today" once 09:00 has passed, "at 9" when 9am is over. Answer in words ("the
first one", "tonight", "jan 9 at 3pm"), tap an answer in the app, or say "no".
Anything else counts as a new request, and the question is dropped.

REPL commands: `/list`, `/all`, `/status`, `/help`, `/quit`. `repl -e "..."`
sends one request; `--server URL` points at another machine.

## Grocery lists

A note from Apple Notes becomes a checklist in the iPhone app, sorted for a walk through
the store:

1. In the note, tap Share, then Thunderhead (perhaps under More).
2. Notes asks you to confirm that you are sharing **a copy of the note**. That is what's
   wanted: Thunderhead only gets the text. The note, and who it is shared with, stay as
   they are.
3. Thunderhead opens and asks what to do with the note. Tap **Sort grocery list**.
4. The list comes by aisle, under the store's name and address. Tap things
   as you find them; that works without a signal, and doesn't check them off in the note.

A copy doesn't follow the note. If someone adds to it, share it again: what you checked
off in the last 12 hours stays checked. Press and hold an item to say where it really is,
or to have it looked up again. The cart button brings the list back, and the clock button
there shows earlier ones.

Tap the store's name to choose another Kroger store on a map. The list is sorted again for
it, and so are later ones. This needs [Kroger set up](docs/server.md#grocery-aisles).

Aisles need a free Kroger account ([server.md](docs/server.md#grocery-aisles)); without
one, the list is sorted by department.

## Deploying to another machine

```sh
scripts/deploy.sh myserver             # report: hardware, which models fit, what would change
scripts/deploy.sh myserver --commit    # install or upgrade; calendar at http://myserver:8080
```

`myserver` is anything `ssh myserver` accepts with a key. It needs Linux with
systemd, a C compiler, and root or `sudo` (if root has its own ssh name, pass
`--root-host NAME`). The script builds there, installs Rust and Ollama if
missing, picks a model with `todod tune`, and starts everything at boot.

* **Upgrades** are the same command. They keep tokens, database, model and
  `/etc/todo-agent/todo.local.toml`, which is the place for the server's own
  settings (`todo.toml` beside it is replaced each time).
* **Network:** the calendar (`:8080`, read-only by default, **no login**) and todod's API
  (`:8090`, needs the token) are open to your whole network. Don't
  port-forward them. If `ufw` is on, the script prints the commands to allow
  them; it never changes the firewall. Ollama is limited to localhost.
* **Phone:** pair it on the server with
  `sudo -u todo todod pair-device --config /etc/todo-agent/todo.toml`. It needs
  a [public address](#reaching-it-from-anywhere).
* **Model:** `--retune`, `--model TAG`, `--skip-tune`.

`scripts/deploy.sh --help` lists every step. Running the server day to day:
[server.md](docs/server.md).

### Reaching it from anywhere

The phone and watch apps need todod's API (not the calendar or Ollama) at a
public address. [Tailscale Funnel](https://tailscale.com/kb/1223/funnel) gives it
one, encrypted all the way to the server, with no change to your router. On the
server, with Tailscale installed:

```sh
sudo tailscale up                                            # sign in with the link it shows
sudo tailscale funnel --bg --https=443 http://127.0.0.1:8090 # on, also after a restart
tailscale funnel status                                      # shows the address
sudo tailscale funnel --https=443 off                        # off
```

Put the address in `/etc/todo-agent/todo.local.toml` (`[daemon]`, `public_url`)
and restart, so `todod pair-device` can show it.

* **Forward only port 8090**: the calendar has no login. Anyone can find the
  address, but without a paired device's token they get nothing; the REPL's
  token is refused from outside.
* **It comes back by itself** when the server restarts, unless turned off.
* **Turn off key expiry** for the server on Tailscale's
  [Machines page](https://login.tailscale.com/admin/machines), or it drops off
  after six months.
* **"Could not resolve host"** at first is normal: a new address takes ten
  minutes to work everywhere, and a computer that tried too early may remember
  the failure a while longer.
* **Without Tailscale**, any proxy that gives port 8090 an `https` address will do, if it
  adds `X-Forwarded-For`: that is how `todod` knows to refuse the REPL's token from
  outside. Caddy does it by itself; nginx must be told to.

### Turning it off

On the server. **Off the internet** (the home network and notifications keep working; the
apps can't connect):

```sh
sudo tailscale funnel --https=443 off
tailscale funnel status                              # "No serve config" = it's off
```

**Everything** (no reminders either):

```sh
sudo systemctl stop todo-agent.target                # until started, or the server restarts
sudo systemctl disable --now todo-agent.target       # also after a restart
```

**A lost phone or watch** (removing a phone removes its watch):

```sh
sudo -u todo todod devices --config /etc/todo-agent/todo.toml
sudo -u todo todod unpair-device ID --config /etc/todo-agent/todo.toml
```

**Can't reach the server?** Remove it on Tailscale's
[Machines page](https://login.tailscale.com/admin/machines), which takes it off the
internet, or pull its plug.

### Using the REPL against the deployed server

The REPL needs the server's API token. Keep it in its own file: the default
`~/.config/todo-agent/api_token` belongs to a local todod.

```sh
mkdir -p ~/.config/todo-agent
ssh -t myserver 'sudo install -m 600 -o $USER /etc/todo-agent/api_token ~/api_token'
scp -p myserver:api_token ~/.config/todo-agent/myserver.token && ssh myserver rm api_token
cat > ~/.config/todo-agent/myserver.toml <<'EOF'
[client]
server = "http://myserver:8090"        # or its IP address
token_file = "~/.config/todo-agent/myserver.token"
EOF
cargo run --release -p repl -- --config ~/.config/todo-agent/myserver.toml
```

("todod rejected the API token" means the token file doesn't match the server's.)

## Alerts

From the due time until done or moved, getting snarkier. Timing is in
`todo.toml`: the REPL prints every minute; the phone and watch
are notified at 0, 10, 30 and 60 minutes, then every 3 hours, silent 22:00–08:00.
Done on one clears the notification on the other. So does swiping it away, but
that doesn't finish the task, and the next reminder still comes.

Events (appointments, dinners, meetings) are also announced a day and an hour
ahead (`[alerts.events]`).

Every morning at 07:30 they also get the day's tasks by type and what's overdue
(`summary_at`), and on Sundays at 18:00 the coming week (`week_summary_at`).
`""` turns either off.

## Calendar

Month, week, day and agenda views, today's remaining tasks, search, and
reminders for anything overdue. Changes made anywhere else show up at once.
The sky follows your overdue count, from clear (0) to a storm (10 or more).

Drag a task to move it, click it to edit, tick it when it's done, or add one
with **New task**. On a phone, press and hold to drag, and swipe to change
period. Moving a repeating task asks whether you mean this one or the series.
Most changes offer Undo; deleting doesn't.

Keys: `m` `w` `d` `a` views, `←` `→` move, `t` today, `n` new, `/` search.
Dismissing or snoozing a reminder affects only that browser, not the apps. Add
`?static` to the address to turn the animations off.

There is no login, so **editing is on only when the calendar is limited to
your own machine**, as it is when run locally. On a deployed server, which is
open to your network, it's read-only. To allow edits there too (anyone on the
network could then change or delete tasks), set `allow_edits = true` under
`[calendar]` in `/etc/todo-agent/todo.local.toml`, let the service write with
`sudo systemctl edit calendar`:

```ini
[Service]
ReadWritePaths=/var/lib/todo-agent
```

and run `sudo systemctl restart calendar`.

## Configuration

[`todo.toml`](todo.toml) holds all settings, with comments. Per-machine
overrides go in `todo.local.toml` (not committed; `tune` writes the model
there). Secrets are separate files in `~/.config/todo-agent/`. On a deployed
server all of these are in `/etc/todo-agent/`.

### Choosing a model

`scripts/todo-agent tune` checks RAM and GPU, then tries the biggest model
that fits: it asks before downloading, runs 16 test requests, and keeps the
first that is accurate (all six basic requests right, at most one of the ten
harder ones wrong) and typically answers in under 15 s (`--max-seconds N`).

| Model | Size | Machine |
|---|---|---|
| `qwen3:235b-instruct` | 142 GB | 160 GB+ GPU memory |
| `qwen3:30b-a3b-instruct-2507-q8_0` | 33 GB | 48 GB+ RAM |
| `qwen3:30b-instruct` | 19 GB | 32 GB RAM or 24 GB GPU |
| `qwen3:4b-instruct-2507-q8_0` | 4 GB | 16 GB RAM |
| `qwen3:4b-instruct` (default) | 2.5 GB | 8 GB RAM |

Options: `--model TAG` tests one model; `--ram GB`, `--vram GB`, `--cpu-only`
simulate other hardware. The script stops and restarts todod around the test.
For a server, use `scripts/deploy.sh HOST --commit --retune`.

## Development

```sh
cargo test --workspace && cargo clippy --workspace --all-targets && cargo fmt
```

Code is in `crates/`: `thunderhead` (shared library: database, date and repeat parsing,
alerts), `todod`, `repl`, `calendar`. For a test copy of todod next to the real one, use
`--db test.db --bind 127.0.0.1:8099`.

* [`api/openapi.yaml`](api/openapi.yaml): the API, for writing a client of your own.
  `cargo test` checks the server against it.
* [`docs/design.md`](docs/design.md): how it works, and why
* [`docs/server.md`](docs/server.md): running a server
* [`docs/future.md`](docs/future.md): known gaps

## License

[MIT](LICENSE). The calendar's fonts have their own, the SIL Open Font License, in
[`crates/calendar/static/fonts`](crates/calendar/static/fonts).
