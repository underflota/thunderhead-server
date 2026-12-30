#!/bin/bash
# Runs ON the target as root, from the uploaded and built source tree: installs
# Ollama, Whisper, the binaries, config and systemd units, picks a model, and starts
# everything. Safe to re-run: it upgrades the programs and keeps
# todo.local.toml, the tokens, the database and the model.
#
# Environment, all optional:
#   MODEL=TAG             use this model instead of choosing one
#   TUNE=no               don't benchmark
#   RETUNE=yes            choose the model again on a re-run
#   ZONE=NAME             time zone to use if none is set, e.g. America/New_York
set -euo pipefail

SRC="$(cd "$(dirname "$0")/../.." && pwd)"
UNITS="$SRC/scripts/deploy/systemd"
ETC=/etc/todo-agent
VAR=/var/lib/todo-agent
CONF=$ETC/todo.toml          # this release's defaults; replaced every time
LOCAL=$ETC/todo.local.toml   # this machine's settings; kept

step() { printf '\n==> %s\n' "$*"; }

# A quoted setting's value, by a regex for its line; local overrides win.
setting() { awk -F'"' -v re="$1" '$0 ~ re {print $2; exit}' "$LOCAL" "$CONF"; }

# wait_for NAME URL SECONDS [UNIT]: until it answers, else show UNIT's log and fail.
wait_for() {
  for _ in $(seq 1 "$3"); do
    curl -fsS -m 2 "$2" >/dev/null 2>&1 && { echo "$1 is up at $2"; return; }
    sleep 1
  done
  echo "$1 did not answer at $2. Last log lines:"
  journalctl -u "${4:-$1}" -n 20 --no-pager || true
  exit 1
}

# If anything fails, don't leave a machine down that was running before.
was_running=no
systemctl is-active --quiet todo-agent.target && was_running=yes
on_exit() {
  local rc=$?
  if [ $rc -ne 0 ] && [ $was_running = yes ]; then
    echo "!! install failed (exit $rc); making sure todo-agent is running"
    systemctl start todo-agent.target || true
  fi
}
trap on_exit EXIT

# --- Ollama -------------------------------------------------------------------
if ! command -v ollama >/dev/null 2>&1; then
  step "installing Ollama (official script from ollama.com)"
  curl -fsSL https://ollama.com/install.sh | sh
fi
step "configuring Ollama"
dropin=/etc/systemd/system/ollama.service.d/todo-agent.conf
systemctl enable --quiet ollama
# Restart only if needed: it unloads the model.
if ! cmp -s "$UNITS/ollama-override.conf" "$dropin"; then
  install -D -m 0644 "$UNITS/ollama-override.conf" "$dropin"
  systemctl daemon-reload
  systemctl restart ollama
fi
systemctl start ollama
wait_for ollama http://127.0.0.1:11434/api/version 60

# --- Whisper (speech from the watch) ------------------------------------------
# Only the server and its two libraries, unpacked from the distribution's own
# packages: installing those would bring 40 more, for graphics and sound.
LIB=/usr/local/lib/todo-agent
SPEECH_MODEL=$LIB/ggml-small.en.bin
SPEECH_MODEL_URL=https://huggingface.co/ggerganov/whisper.cpp/resolve/5359861c739e955e79d9a303bcbc70fb988958b1/ggml-small.en.bin
SPEECH_MODEL_SHA=c6138d6d58ecc8322097e0f987c32f1be8bb0a18532a3f88f734d1bbf9c41e5d

install_whisper() (
  set -e
  packages=(whisper.cpp libwhisper1 libggml0)
  versions=$(apt-cache show --no-all-versions "${packages[@]}" | grep -E '^(Package|Version):')
  tmp=$(mktemp -d)
  trap 'rm -rf "$tmp"' EXIT
  if [ "$versions" != "$(cat "$LIB/whisper/versions" 2>/dev/null)" ]; then
    chmod 0755 "$tmp"   # apt downloads as a user of its own
    mkdir "$tmp/debs" "$tmp/root" "$tmp/whisper"
    chown _apt "$tmp/debs"
    (cd "$tmp/debs" && apt-get download -q "${packages[@]}")
    for deb in "$tmp"/debs/*.deb; do dpkg -x "$deb" "$tmp/root"; done
    # All in one directory: the server looks for its CPU libraries beside itself.
    find "$tmp/root/usr/lib" -name '*.so*' -exec cp -a -t "$tmp/whisper" {} +
    cp "$tmp/root/usr/bin/whisper-server" "$tmp/whisper/"
    echo "$versions" >"$tmp/whisper/versions"
    LD_LIBRARY_PATH="$tmp/whisper" "$tmp/whisper/whisper-server" --help >/dev/null 2>&1
    install -d -m 0755 "$LIB"
    rm -rf "$LIB/whisper"
    cp -r --preserve=mode,links "$tmp/whisper" "$LIB/whisper"
    chmod 0755 "$LIB/whisper"
  fi
  if ! echo "$SPEECH_MODEL_SHA  $SPEECH_MODEL" | sha256sum -c --status 2>/dev/null; then
    curl -fsSL -o "$SPEECH_MODEL.part" "$SPEECH_MODEL_URL"
    echo "$SPEECH_MODEL_SHA  $SPEECH_MODEL.part" | sha256sum -c --status
    chmod 0644 "$SPEECH_MODEL.part"
    mv "$SPEECH_MODEL.part" "$SPEECH_MODEL"
  fi
)

speech=no
if command -v apt-cache >/dev/null 2>&1 && apt-cache show whisper.cpp >/dev/null 2>&1; then
  step "installing Whisper (speech recognition; 490 MB the first time)"
  # Not in an `if`, which would turn `set -e` off inside.
  set +e; install_whisper; rc=$?; set -e
  if [ $rc = 0 ]; then speech=yes; else echo "!! Whisper wasn't installed or updated"; fi
else
  echo "    no whisper.cpp package here: the watch won't be able to send speech"
fi

# --- user, config, secrets ----------------------------------------------------
step "user, directories, config"
id todo >/dev/null 2>&1 || useradd --system --home "$VAR" --shell /usr/sbin/nologin todo
install -d -o todo -g todo -m 0750 "$VAR"
install -d -m 0755 "$ETC"

# Releases before 0.3 had a zone in todo.toml itself: keep using that one.
if ! grep -Eqs '^zone *= *"[^"]' "$LOCAL"; then
  [ ! -f "$CONF" ] || ZONE=$(awk -F'"' '/^zone *= *"[^"]/ {print $2; exit}' "$CONF" | grep . || echo "${ZONE:-}")
  if [ -n "${ZONE:-}" ] && ! grep -qs '^\[time\]' "$LOCAL"; then
    printf '\n[time]\nzone = "%s"\n' "$ZONE" >>"$LOCAL"
    echo "    time zone: $ZONE ($LOCAL)"
  fi
fi

new_conf=$(mktemp)
{ echo "# Replaced by every scripts/deploy.sh run: put changes in todo.local.toml."
  cat "$SRC/todo.toml"; } >"$new_conf"
if [ -f "$CONF" ] && ! cmp -s "$new_conf" "$CONF"; then
  cp -p "$CONF" "$CONF.bak"
  echo "    updating $CONF (the previous one is $CONF.bak)"
fi
install -m 0644 "$new_conf" "$CONF"
rm -f "$new_conf"

if ! grep -qs '^api_token_file' "$LOCAL"; then
  cat >>"$LOCAL" <<TOML

# This machine's paths and addresses (written once by scripts/deploy.sh).
# 0.0.0.0 = reachable from the whole network.
[database]
path = "$VAR/todo.db"

[daemon]
bind = "0.0.0.0:8090"
api_token_file = "$ETC/api_token"

[calendar]
bind = "0.0.0.0"
TOML
fi

if [ $speech = yes ] && ! grep -qs '^\[speech\]' "$LOCAL"; then
  printf '\n[speech]\nurl = "http://127.0.0.1:8092"\n' >>"$LOCAL"
fi

# Secrets: readable by the service (and `sudo -u todo todod pair-device`), nobody else.
secret() { (umask 077; cat >"$ETC/$1"); chown root:todo "$ETC/$1"; chmod 0640 "$ETC/$1"; }
[ -s "$ETC/api_token" ] || od -An -N32 -tx1 /dev/urandom | tr -d ' \n' | secret api_token

# --- programs and units -------------------------------------------------------
step "installing programs and systemd units"
# Catches a bad config while the old version is still running.
"$SRC/target/release/todod" tune --config "$CONF" >/dev/null
install -m 0755 "$SRC/target/release/todod" "$SRC/target/release/calendar" /usr/local/bin/
install -m 0644 "$UNITS/todo-agent.target" "$UNITS/todod.service" "$UNITS/calendar.service" \
  "$UNITS/whisper.service" \
  /etc/systemd/system/
systemctl daemon-reload

# --- model --------------------------------------------------------------------
if [ -n "${MODEL:-}" ] || [ "${RETUNE:-no}" = yes ] || ! grep -q '^model *=' "$LOCAL"; then
  step "choosing a model"
  args=(--apply --yes -v --config "$CONF")   # -v: show each test reply
  [ -z "${MODEL:-}" ] || args+=(--model "$MODEL")
  if [ "${TUNE:-yes}" = no ]; then
    args+=(--no-test)
  else
    systemctl stop todo-agent.target 2>/dev/null || true   # the benchmark needs its memory
  fi
  /usr/local/bin/todod tune "${args[@]}" ||
    echo "!! no model was chosen; staying with $(setting '^model *=')"
fi
model=$(setting '^model *=')
ollama list | awk 'NR > 1 {print $1}' | grep -qxF "$model" || ollama pull "$model"

# --- start --------------------------------------------------------------------
step "starting"
systemctl enable --quiet todo-agent.target
systemctl restart todo-agent.target
api=$(setting '^bind = ".*:[0-9]+"')
cal=$(setting '^bind = "[^:]*"')
port=$(awk -F'[=#]' '/^port *=/ {gsub(/ /, "", $2); print $2; exit}' "$LOCAL" "$CONF")
# 0.0.0.0 is every interface; check through loopback.
wait_for todod "http://${api/#0.0.0.0/127.0.0.1}/health" 90
wait_for calendar "http://${cal/#0.0.0.0/127.0.0.1}:$port/" 15
if [ $speech = yes ]; then wait_for whisper http://127.0.0.1:8092/ 30; fi
echo "model: $model"
