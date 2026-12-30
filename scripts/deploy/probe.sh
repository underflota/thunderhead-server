#!/bin/sh
# Runs ON the target (piped through ssh by scripts/deploy.sh). Read-only:
# prints key=value facts about the machine, changes nothing.
export LC_ALL=C
kv() { printf '%s=%s\n' "$1" "$2"; }
yesno() { if "$@" >/dev/null 2>&1; then echo yes; else echo no; fi; }
free_gb() { df -Pk "$1" | awk 'NR==2 {printf "%.1f", $4 * 1024 / 1e9}'; }
PATH="$PATH:$HOME/.cargo/bin"   # rustup's, which ssh commands often don't have

kv os "$(uname -s)"
kv arch "$(uname -m)"
kv user "$(id -un)"
kv home "$HOME"
[ -r /etc/os-release ] && kv distro "$(. /etc/os-release && echo "$PRETTY_NAME")"
[ -r /proc/meminfo ] && kv ram_kb "$(awk '/^MemTotal:/ {print $2}' /proc/meminfo)"
[ -r /proc/cpuinfo ] &&
  kv cpu "$(awk -F: '/^model name/ {gsub(/^ +/, "", $2); print $2; exit}' /proc/cpuinfo)"
kv cores "$(getconf _NPROCESSORS_ONLN 2>/dev/null || echo 1)"

# NVIDIA cards Ollama can use: "nvidia=name|MiB", one line each.
if command -v nvidia-smi >/dev/null 2>&1; then
  nvidia-smi --query-gpu=name,memory.total --format=csv,noheader,nounits 2>/dev/null |
    awk -F', *' 'NF >= 2 { printf "nvidia=%s|%s\n", $1, $2 }'
fi
# Any display adapter, to explain "no usable GPU" (AMD, Intel, missing driver).
command -v lspci >/dev/null 2>&1 &&
  lspci 2>/dev/null |
    sed -nE 's/^[^ ]+ (VGA compatible|3D|Display) controller: /display=/p'

# Disk where Ollama keeps models: the first of these that exists.
for d in "${OLLAMA_MODELS:-}" /usr/share/ollama/.ollama/models "$HOME/.ollama/models" /usr/share /; do
  if [ -n "$d" ] && [ -d "$d" ]; then
    kv disk_path "$d"
    kv disk_free_gb "$(free_gb "$d")"
    break
  fi
done
kv home_free_gb "$(free_gb "$HOME")"

kv systemd "$(yesno test -d /run/systemd/system)"
if [ "$(id -u)" = 0 ]; then kv sudo root
elif ! command -v sudo >/dev/null 2>&1; then kv sudo none
elif sudo -n true 2>/dev/null; then kv sudo passwordless
else kv sudo password; fi
for t in curl tar cc; do kv "has_$t" "$(yesno command -v "$t")"; done
kv rust "$(rustc --version 2>/dev/null | awk '{print $2}')"
kv whisper "$(yesno apt-cache show whisper.cpp)"
kv ollama "$(ollama --version 2>/dev/null | awk 'END {print $NF}')"

# What's already deployed.
kv installed "$(yesno test -x /usr/local/bin/todod)"
kv running "$(yesno systemctl is-active --quiet todo-agent.target)"
kv zone "$(awk -F'"' '/^zone *= *"[^"]/ {print $2; exit}' /etc/todo-agent/todo.local.toml /etc/todo-agent/todo.toml 2>/dev/null)"
kv model "$(awk -F'"' '/^model *=/ {print $2; exit}' /etc/todo-agent/todo.local.toml 2>/dev/null)"

# Network: address and subnet on the default route, busy ports, firewall.
# (`ufw status` needs root; its config file doesn't.)
dev=$(ip -o -4 route show default 2>/dev/null | awk '{for (i = 1; i < NF; i++) if ($i == "dev") {print $(i + 1); exit}}')
if [ -n "$dev" ]; then
  kv lan_ip "$(ip -o -4 addr show dev "$dev" | awk '{sub(/\/.*/, "", $4); print $4; exit}')"
  kv subnet "$(ip -o -4 route show dev "$dev" scope link | awk '$1 ~ /\// {print $1; exit}')"
fi
for p in 8080 8090 8092; do
  ss -ltnH "sport = :$p" 2>/dev/null | grep -q . && kv busy_port "$p"
done
kv ufw "$(yesno grep -qi '^ENABLED=yes' /etc/ufw/ufw.conf)"
kv done 1
