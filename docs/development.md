# On your own computer

Running everything on macOS or Linux, to try it or to work on it. For reminders all day, put
it on [a server](server.md).

## Contents

* [Commands](#commands)
* [Differences from a server](#differences-from-a-server)
* [Working on the code](#working-on-the-code)

## Commands

| Task | Command |
|---|---|
| Start / stop / restart all | `scripts/todo-agent start` · `stop` · `restart` |
| Just one service | `scripts/todo-agent restart todod` (or `calendar`) |
| Status / logs | `scripts/todo-agent status` · `logs [calendar]` |
| Rebuild and restart | `scripts/todo-agent rebuild` |
| Pick the best model for this machine | `scripts/todo-agent tune` (`--dry-run` to just look) |
| Sort a grocery list ([by aisle](server.md#grocery-aisles)) | `pbpaste \| cargo run --release -p todod -- groceries` |
| Run todod in the foreground | `cargo run --release -p todod -- -v` |
| Pair an iPhone | `cargo run --release -p todod -- pair-device` |
| List / remove phones and watches | `cargo run --release -p todod -- devices` · `-- unpair-device ID` |
| Wipe all tasks (also unpairs phones and watches) | `scripts/todo-agent stop && rm todo.db && scripts/todo-agent start` |

Logs and PID files are in `.run/`. Restart after editing `todo.toml`. On a
server, systemd manages todod instead ([server.md](server.md#start-stop-restart)).

## Differences from a server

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

## Working on the code

```sh
cargo test --workspace && cargo clippy --workspace --all-targets && cargo fmt
```

| In `crates/` | What |
|---|---|
| `thunderhead` | The shared library: database, date and repeat parsing, alerts |
| `todod` | The server: chat, reminders and the API |
| `repl` | The terminal client |
| `calendar` | The web calendar |

[`api/openapi.yaml`](../api/openapi.yaml) describes the API, for writing a client of your
own. `cargo test` checks the server against it.

Testing without touching your real tasks:

```sh
cargo run --release -p todod -- --db /tmp/test.db --bind 127.0.0.1:8091 -v
cargo run --release -p repl -- --server http://127.0.0.1:8091
```
