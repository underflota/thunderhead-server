# Running the server

How `todod` is secured, configured, deployed and operated on a server at home.
Usage is in the [README](../README.md), design rationale in
[design.md](design.md), and open gaps in [future.md](future.md).

## Contents

* [Security](#security)
* [Configuration](#configuration)
* [Speech](#speech)
* [Notifications](#notifications)
* [Deployment](#deployment)
* [Start, stop, restart](#start-stop-restart)
* [Local development on macOS](#local-development-on-macos)

## Security

Threat model: a single user, a private LAN, and `todod`'s API as the only way in
from outside, through Tailscale Funnel (design.md §9.11).

* **Devices.** Each phone and watch has its own token, given out by pairing
  (`todod pair-device`); only its hash is stored. `todod unpair-device ID` locks
  one out at once.
* **API token** for `todod`'s HTTP API: 32 random bytes in
  `/etc/todo-agent/api_token`, mode `0640 root:todo` (the service and
  `sudo -u todo`, nobody else); on the laptop, a `0600` file in
  `~/.config/todo-agent/`.
* **Network:** Ollama and Whisper listen on 127.0.0.1 only. The API and the calendar
  listen on every interface (`0.0.0.0`); the router keeps the internet out,
  so nothing may be port-forwarded (Tailscale Funnel, if on, forwards only the
  API: README, "Reaching it from anywhere"). For more, limit both ports to your subnet
  with `ufw` ([Deployment](#deployment)), or set one LAN address in `todo.local.toml`. Outbound is
  unrestricted (the push relay needs 443).
* **Recordings** from the watch go to `todod`, which passes them to Whisper on the
  same machine. Neither saves or logs the sound; the words are logged like any request.
* **Notifications** are encrypted for the device they go to. The app developer's relay and
  Apple pass them on, and see only the device's push address, whether it is a phone or a
  watch, and when. The keys are in the database, like the tasks themselves.
* **Grocery lists** stay on the server and the phone. Kroger gets the products searched
  for and the store's number, never the note. Looking for another store also sends it
  roughly where.
* **Kroger's secret** (`kroger_secret`) is stored like the API token.
* **Service isolation:** dedicated `todo` system user; systemd hardening
  (`ProtectSystem=strict`, `ProtectHome`, `NoNewPrivileges`, `PrivateTmp`,
  write access only to `/var/lib/todo-agent`).

## Configuration

Everything is in `/etc/todo-agent/`:

| File | What | On an upgrade |
|---|---|---|
| `todo.toml` | This release's defaults, a copy of [`todo.toml`](../todo.toml), which documents every setting. | replaced (a changed one is kept as `todo.toml.bak`) |
| `todo.local.toml` | This server's settings, which override `todo.toml`. **Edit this one.** | kept |
| `api_token`, `kroger_secret` | [Secrets](#security). | kept |

`scripts/deploy.sh` starts `todo.local.toml` off with the paths and addresses,
and `todod tune` adds the model. Any other setting can go in too:

```toml
[database]
path = "/var/lib/todo-agent/todo.db"

[daemon]
bind = "0.0.0.0:8090"
api_token_file = "/etc/todo-agent/api_token"

[calendar]
bind = "0.0.0.0"

[llm]                              # from `todod tune`
model = "qwen3:4b-instruct-2507-q8_0"
timeout_secs = 120

[alerts.app]                       # an example of your own
quiet_hours = "23:00-07:00"
```

Changes take effect on [**restart**](#start-stop-restart). For the laptop's REPL, see the
README's "Using the REPL against the deployed server".

### What the server offers

The apps ask the server what it is set up for (`GET /v1/config`) and hide the
rest. Lists, editing and pairing are always there.

| Feature | On when | Turn it off with |
|---|---|---|
| Chat | `[llm] url` is set (the default) | `[llm] url = ""`: speech and grocery lists need it too |
| Speech | `[speech] url` is set, by the deploy script | `[speech] url = ""` |
| Grocery lists | Chat is on | `[groceries] enabled = false` |
| Notifications | Always, unless turned off | `[push] enabled = false` |

## Speech

The watch sends recordings to `POST /v1/say`, and whisper.cpp turns them into text.
`scripts/deploy.sh` installs it as `whisper.service`, from Ubuntu's packages and a
model checked against its SHA-256, both under `/usr/local/lib/todo-agent/`, and adds
this to `todo.local.toml`:

```toml
[speech]
url = "http://127.0.0.1:8092"      # "" = off
```

It uses about 700 MB and may not pass 1.5 GB or use swap, so it can't push out
the models. Both start together, so todod's log may first say `can't reach Whisper`;
`speech` in `GET /v1/status` tells whether it answers now. Without Whisper, everything
but recordings still works.

## Notifications

There is nothing to set up, and no Apple account or key is needed. Only the developer of the
apps can push to them, so each app names the developer's relay when it pairs, and `todod`
sends its reminders there, encrypted (design.md §9.14). The log says `Notifications: on`.

`[alerts.app]` in `todo.toml` has the times, quiet hours and summaries.

## Grocery aisles

`POST /v1/groceries` sorts a list by department until it can look up aisles. For that,
register an application at [developer.kroger.com](https://developer.kroger.com) with the
Products and Locations APIs, put its secret in `/etc/todo-agent/kroger_secret`
(`root:todo`, mode `0640`), and add to `todo.local.toml`:

```toml
[groceries]
kroger_client_id = "..."
kroger_secret_file = "/etc/todo-agent/kroger_secret"
store = ""                         # from the command below
```

`sudo -u todo todod stores ZIP --config /etc/todo-agent/todo.toml` lists the stores near a
ZIP code with their numbers. After a restart the log says `Grocery aisles: on`.

## Deployment

What a server needs:

* a Linux machine with systemd, 8 GB of RAM or more for the smallest model, and `ssh` to it;
* a public `https` address for the API, through Tailscale Funnel or a proxy of your own
  that adds `X-Forwarded-For`, so that the owner token is refused from outside.

From the laptop:

```sh
scripts/deploy.sh HOST             # report only
scripts/deploy.sh HOST --commit    # install or upgrade
```

`scripts/deploy.sh --help` lists the steps and options. The root part is
[`install.sh`](../scripts/deploy/install.sh), and the unit files are in
[`scripts/deploy/systemd/`](../scripts/deploy/systemd). A target
(`todo-agent.target`) groups todod and the calendar so one command starts or
stops both; Ollama stays a separate service, with a drop-in that limits it to
localhost and keeps the model loaded.

### What the script leaves to you

* **Time zone.** The script sets the laptop's, unless `todo.local.toml` has one
  already. If the server is for somewhere else, change `[time] zone` there
  (design.md §9.6). The server's own zone doesn't matter, but its clock must be right (`timedatectl`: "System clock synchronized: yes").
* **Phones.** Turn on Funnel (README, "Reaching it from anywhere"), then pair:

  ```sh
  sudo -u todo todod pair-device --config /etc/todo-agent/todo.toml
  ```
* **Firewall** (optional). Use your own subnet; if ufw is already on, the
  script prints these commands with it filled in.

  ```sh
  sudo ufw allow OpenSSH
  sudo ufw allow from 192.168.1.0/24 to any port 8090 proto tcp   # todod API
  sudo ufw allow from 192.168.1.0/24 to any port 8080 proto tcp   # calendar
  sudo ufw enable
  ```
* **Backups.** Not automated yet. A daily timer would run
  `sqlite3 /var/lib/todo-agent/todo.db ".backup FILE"`, which is safe while
  todod is running, and keep the last 14.

## Start, stop, restart

### Everyday commands

| I want to… | Command |
|---|---|
| **Start** everything (todod + calendar) | `sudo systemctl start todo-agent.target` |
| **Stop** everything | `sudo systemctl stop todo-agent.target` |
| **Restart** everything | `sudo systemctl restart todo-agent.target` |
| Start / stop / restart **only the daemon** | `sudo systemctl start todod` · `stop todod` · `restart todod` |
| Start / stop / restart **only the calendar** | `sudo systemctl start calendar` · `stop calendar` · `restart calendar` |
| Is it running? | `systemctl status todod` (also `todo-agent.target`, `calendar`, `ollama`) |
| Is it healthy? | `curl -s http://HOST:8090/health`, or `/status` in the REPL |
| Follow the logs | `journalctl -u todod -f` |
| Logs since a time | `journalctl -u todod --since "1 hour ago"` |
| Start at boot / don't | `sudo systemctl enable todo-agent.target` · `disable todo-agent.target` |
| Restart the model server | `sudo systemctl restart ollama` (todod reconnects on its own) |

Ollama is a separate service and is *not* stopped by stopping
`todo-agent.target`; stop it explicitly (`sudo systemctl stop ollama`) to free
its memory (~3 GB with the default model).

### What stop/start actually does

* **Stop** sends SIGTERM. `todod` stops taking new requests,
  finishes the one in progress (if any) and exits. If it takes longer than 30 s, systemd kills it.
* **While stopped:** no alerts are sent, the REPL shows "can't reach todod", and
  the apps show their last list and can't change anything.
* **Start:** `todod` checks Ollama (waits/retries if it's still loading),
  sends at most one catch-up alert per overdue task, then resumes the normal
  cadence. Open REPLs reconnect their alert stream automatically.
* **Crash:** systemd restarts it after 5 s (`Restart=on-failure`).
  `systemctl status todod` shows the restart count.

### Common tasks

* **Changed `todo.local.toml`** (nag cadence, quiet hours, model…):
  `sudo systemctl restart todo-agent.target`.
* **Upgrade to a new version:** `git pull && scripts/deploy.sh HOST --commit`
  from the laptop.
* **Changed a unit file:** edit it in `scripts/deploy/systemd/` and deploy;
  edits on the server are overwritten. For one server only, use
  `sudo systemctl edit todod`.
* **Switch model:** `scripts/deploy.sh HOST --commit --retune` to test again,
  or `--model TAG` for a particular one (add `--skip-tune` to skip the test).
  Use instruct (non-thinking) models only.
* **Rotate the API token:** delete `/etc/todo-agent/api_token` and deploy, which
  makes a new one; then copy it to the laptop again (README).

### Running in the foreground (development)

```sh
cargo run --release -p todod -- --config ./todo.toml
# Ctrl-C stops it (same graceful shutdown as SIGTERM)
cargo run --release -p repl                     # in another terminal; uses [client]
```

### Troubleshooting

| Symptom | Likely cause → fix |
|---|---|
| REPL: "can't reach todod" | Not on the home network; `todod` stopped (`systemctl status todod`); firewall (`ufw status`). |
| REPL: "todod rejected the API token" | API token differs between laptop and server. |
| No notifications | `journalctl -u todod`: `Notifications: off` → `[push] enabled` is false; otherwise the line says what failed. `can't reach the push relay` → it may be down: they are tried again each minute. Check `todod devices`, and that the app may notify in the phone's Settings. |
| Watch: Try again after speaking | `systemctl status whisper`, `journalctl -u todod`: `Speech: off` → no `[speech]` url. |
| First reply very slow | Model was unloaded: check `ollama ps`, `OLLAMA_KEEP_ALIVE=-1`. |
| Replies slow in general | CPU-bound; check `top` during a request; deploy with `--retune` (it steps down to a model that's fast enough). |
| Alerts at the wrong hour | `[time] zone` in the config, or a wrong server clock (`timedatectl`). |
| `todod` restarting in a loop | `journalctl -u todod -n 50`: usually a config parse error or unreadable database or token file. |

## Local development on macOS

Everything can also run on the laptop for development. Differences from the
server setup:

| | Laptop (development) | Home server |
|---|---|---|
| Start/stop/restart | `scripts/todo-agent start\|stop\|restart [todod\|calendar]` | `systemctl … todo-agent.target` |
| Status / logs | `scripts/todo-agent status`, `scripts/todo-agent logs` | `systemctl status`, `journalctl -u todod -f` |
| Ollama | Homebrew service: `brew services start\|stop\|restart ollama` | systemd `ollama.service` |
| Config | `./todo.toml` + `./todo.local.toml` in the repo | `/etc/todo-agent/todo.toml` + `todo.local.toml` |
| Database | `./todo.db` | `/var/lib/todo-agent/todo.db` |
| API token | `~/.config/todo-agent/api_token` (created on first start) | `/etc/todo-agent/api_token`, copied to the laptop |
| Binds | `127.0.0.1:8090` (API), `127.0.0.1:8080` (calendar) | `0.0.0.0:8090` (API), `0.0.0.0:8080` (calendar) |
| Time zone | its own (`[time] zone` is empty) | `[time] zone` in `todo.local.toml` |

A server's zone is in its config rather than taken from the host, so the
laptop and server agree even if the server's clock is on UTC.

`scripts/todo-agent` keeps PID files and logs in `.run/` (git-ignored). It
does not start anything at login; for that, a launchd agent
(`~/Library/LaunchAgents`) is the macOS equivalent of the systemd unit. That's
not needed for iterating.

Testing without touching your real tasks:

```sh
cargo run --release -p todod -- --db /tmp/test.db --bind 127.0.0.1:8091 -v
cargo run --release -p repl -- --server http://127.0.0.1:8091
```
