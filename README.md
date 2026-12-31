# thunderhead-server

A private todo list you talk to in plain English. It runs on your own computer or home
server, and nags you until things are done.

```
> remind me tomorrow morning to call the dentist
Added #1 Call the dentist — due Tue Dec 15 09:00 (tomorrow) [open]
> I called the dentist
Completed #1 Call the dentist — due Tue Dec 15 09:00 (tomorrow) [done]
```

A local model (Qwen3, through [Ollama](https://ollama.com)) understands what you say, and
your tasks stay in a SQLite file on your machine.

## How it fits with the apps

**Thunderhead** for iPhone and Apple Watch is a front end to this server. Everyone runs their
own server, and pairs their phone with it. The apps aren't in the App Store yet. Without
them, everything here works except notifications on your phone.

## What's here

| | |
|---|---|
| `todod` | The server: understands requests, keeps the tasks, sends the reminders |
| `repl` | Chat with it from a terminal |
| `calendar` | Your tasks as a live web calendar |
| [`api/openapi.yaml`](api/openapi.yaml) | The API, for writing a client of your own |

## Quick start

On macOS or Linux, with [Rust](https://rustup.rs) and [Ollama](https://ollama.com) running:

```sh
git clone https://github.com/underflota/thunderhead-server && cd thunderhead-server
ollama pull qwen3:4b-instruct     # once, ~2.5 GB
scripts/todo-agent start          # the server and the calendar
cargo run --release -p repl       # chat; Ctrl-D quits
```

The calendar is at <http://localhost:8080>. `scripts/todo-agent stop` stops everything.

### Connect the app

The app needs to reach the server at an `https` address. Either use your own domain and
certificate, with [a proxy](docs/server.md#reaching-it-from-anywhere) in front of port 8090,
or a service like Tailscale.

[Tailscale](https://tailscale.com) connects your devices over a private network, and is free
for personal use. Its [Funnel](https://tailscale.com/kb/1223/funnel) feature gives one port
on your computer a public `https` address, with no domain, certificate or router changes.
With Tailscale installed and signed in:

```sh
tailscale funnel --bg 8090     # shows the address
```

Then get a pairing code, and enter it in the app with the address:

```sh
cargo run --release -p todod -- pair-device
```

Only paired devices get in.
[How to turn it off again](docs/server.md#turning-it-off).

For reminders all day, [put it on a server](docs/server.md) that stays on.

## More

* [Using it](docs/using.md): what you can say, reminders, grocery lists, the calendar
* [Running a server](docs/server.md): deploying, settings, security, troubleshooting
* [On your own computer](docs/development.md): commands, and working on the code
* [Design](docs/design.md): how it works, and why
* [Future work](docs/future.md): known gaps

## License

[MIT](LICENSE). The calendar's fonts have their own, the SIL Open Font License, in
[`crates/calendar/static/fonts`](crates/calendar/static/fonts).
