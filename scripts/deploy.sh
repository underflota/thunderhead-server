#!/usr/bin/env bash
# Install or upgrade todo-agent (todod + calendar + Ollama) on another machine
# on your network, over ssh.
#
#   scripts/deploy.sh HOST             report: the machine, which models fit, and
#                                      what would be done. Changes nothing there.
#   scripts/deploy.sh HOST --commit    do it
#
# HOST is anything `ssh HOST` accepts without a password prompt. It must be Linux
# with systemd and a C compiler, and you must be root there or able to sudo.
#
# Options
#   --root-host NAME          ssh name that logs in to the same machine as root;
#                             used for the install step instead of sudo
#   --model TAG               use this Ollama model instead of choosing one
#   --retune                  on an upgrade, choose the model again
#   --skip-tune               don't benchmark: take --model or the best fit as is
#   -h, --help
#
# What --commit does on the target:
#   1. uploads the source to ~/.cache/todo-agent-build;
#   2. builds it there, installing Rust with rustup if needed (deploy/build.sh);
#   3. as root (deploy/install.sh): installs Ollama if missing and limits it to
#      localhost; unpacks Whisper from the distribution's packages, if it has
#      them, and downloads its model; creates the `todo` user, /etc/todo-agent,
#      /var/lib/todo-agent and the systemd units (deploy/systemd/), started at boot;
#      it takes this computer's time zone, unless the target has one set already;
#   4. on a first install, picks a model with `todod tune`, which downloads
#      candidates and keeps the first that is accurate and fast enough there;
#   5. starts everything and checks that it answers.
# Re-running upgrades the programs and todo.toml, and keeps todo.local.toml (the
# place for your own settings), tokens, database and model. It never touches the
# firewall.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BUILD_DIR=.cache/todo-agent-build   # in the login user's home; kept, so re-runs build fast
SSH=(ssh -o ConnectTimeout=10 -o ServerAliveInterval=30)

usage() { sed -n '2,/^set -e/p' "$0" | sed -e '$d' -e 's/^# \{0,1\}//'; }
die() { echo "$*" >&2; exit 2; }
less_than() { awk -v a="$1" -v b="$2" 'BEGIN { exit !(a < b) }'; }

parse_args() {
  host="" root_host="" commit=no model="" tune=yes retune=no
  while (( $# )); do
    case "$1" in
      --commit) commit=yes ;;
      --skip-tune) tune=no ;;
      --retune) retune=yes ;;
      --root-host) root_host="${2:?--root-host needs a name}"; shift ;;
      --model) model="${2:?--model needs a tag}"; shift ;;
      -h | --help) usage; exit 0 ;;
      -*) die "unknown option $1 (see --help)" ;;
      *) [[ -z "$host" ]] || die "only one HOST, please"; host="$1" ;;
    esac
    shift
  done
  [[ -n "$host" ]] || { usage >&2; exit 2; }
}

# --- look at the machine ------------------------------------------------------

# This computer's time zone, e.g. "America/New_York": macOS and Linux both link to it.
local_zone() { readlink /etc/localtime | sed -n 's|.*/zoneinfo/||p'; }

fact() { sed -n "s/^$1=//p" <<<"$facts"; }

probe() {
  echo "Probing $host ..."
  if ! facts="$("${SSH[@]}" -o BatchMode=yes "$host" sh -s <"$ROOT/scripts/deploy/probe.sh" 2>&1)" ||
     [[ "$(fact done)" != 1 ]]; then
    echo "Couldn't inspect '$host' over ssh (it needs key-based login):" >&2
    sed 's/^/  /' <<<"$facts" >&2
    exit 1
  fi
  sudo_mode="$(fact sudo)"
  ram_gb="$(awk -v kb="$(fact ram_kb)" 'BEGIN { printf "%.1f", kb / 1048576 }')"
  # Ollama spreads a model over several NVIDIA cards, so their memory adds up.
  gpus="$(fact nvidia | grep -c . || true)"
  vram_gb="$(fact nvidia | awk -F'|' '{ mib += $2 } END { printf "%.1f", mib / 1024 }')"
}

# Fills `blockers` (the deploy can't work) and `warnings`.
check() {
  blockers=() warnings=()
  [[ "$(fact os)" == Linux ]] || blockers+=("it runs $(fact os); only Linux is supported")
  [[ "$(fact systemd)" == yes ]] || blockers+=("systemd isn't running")
  [[ "$(fact has_curl)" == yes ]] || blockers+=("curl is missing (sudo apt install curl)")
  [[ "$(fact has_tar)" == yes ]] || blockers+=("tar is missing (sudo apt install tar)")
  [[ "$(fact has_cc)" == yes ]] ||
    blockers+=("there is no C compiler, which the build needs (sudo apt install build-essential)")
  if [[ -n "$root_host" ]]; then
    [[ "$("${SSH[@]}" -o BatchMode=yes "$root_host" id -u 2>/dev/null)" == 0 ]] ||
      blockers+=("'ssh $root_host' doesn't log in as root")
  elif [[ "$sudo_mode" == none ]]; then
    blockers+=("$(fact user) isn't root and sudo isn't installed")
  elif [[ "$sudo_mode" == password && ! -t 0 ]]; then
    blockers+=("sudo needs a password, but there is no terminal to type it in (or use --root-host)")
  fi

  if [[ "$(fact running)" != yes ]]; then
    for port in $(fact busy_port); do warnings+=("port $port is already in use"); done
  fi
  less_than "$ram_gb" 2 && warnings+=("only $ram_gb GB RAM: the build may run out (add swap)")
  less_than "$(fact home_free_gb)" 3 &&
    warnings+=("only $(fact home_free_gb) GB free in the home directory; the build needs about 2")
  [[ "$(fact ufw)" == yes ]] &&
    warnings+=("ufw is on: ports 8080 and 8090 are blocked until you allow them")
  return 0
}

# --- report -------------------------------------------------------------------

describe_gpu() {
  local name; name="$(fact nvidia | head -1 | cut -d'|' -f1)"
  if (( gpus > 1 )); then echo "$gpus × $name, $vram_gb GB in total"
  elif (( gpus )); then echo "$name, $vram_gb GB"
  elif [[ -n "$(fact display)" ]]; then echo "none usable, only NVIDIA is (found: $(fact display | head -1))"
  else echo "none"; fi
}

# todod's own tuner decides what fits; it runs here, told about that machine.
list_models() {
  local hw=(--ram "$ram_gb" --disk "$(fact disk_free_gb)")
  if (( gpus )); then hw+=(--vram "$vram_gb"); else hw+=(--cpu-only); fi
  (cd "$ROOT" && cargo run --quiet --release -p todod -- tune --list "${hw[@]}") ||
    echo "(Couldn't run todod here to see which models fit.)"
}

report() {
  local rust ollama installed cur
  rust="$(fact rust)" ollama="$(fact ollama)" installed="$(fact installed)" cur="$(fact model)"
  echo
  echo "$host: $(fact distro), $(fact arch), user $(fact user)"
  echo "  CPU:  $(fact cpu) ($(fact cores) threads)"
  echo "  RAM:  $ram_gb GB"
  echo "  GPU:  $(describe_gpu)"
  echo "  Disk: $(fact disk_free_gb) GB free for models ($(fact disk_path))"
  echo
  list_models
  echo
  echo "Plan:"
  echo "  Rust:       ${rust:-install with rustup}"
  echo "  Ollama:     ${ollama:-install from ollama.com}"
  if [[ "$(fact whisper)" == yes ]]; then echo "  Speech:     Whisper on localhost:8092, for the watch (~500 MB with its model, 0.7 GB RAM)"
  else echo "  Speech:     none (no whisper.cpp package there)"; fi
  if [[ "$installed" == yes ]]; then echo "  todo-agent: upgrade (settings, tokens and database are kept)"
  else echo "  todo-agent: install"; fi
  if [[ -n "$model" ]]; then echo "  Model:      $model (--model)"
  elif [[ -n "$cur" && "$retune" == no ]]; then echo "  Model:      keep $cur (--retune to choose again)"
  elif [[ "$tune" == no ]]; then echo "  Model:      the best fit above, untested"
  else echo "  Model:      test those that fit, best first; keep the first that's good enough"; fi
  echo "  Time zone:  $(fact zone | grep . || local_zone | grep . || echo "that machine's own") ([time] zone in todo.local.toml)"
  echo "  Network:    calendar on :8080 (read-only, NO login), API on :8090 (needs its token)"

  if (( ${#warnings[@]} )); then echo; printf 'Warning: %s\n' "${warnings[@]}"; fi
  if (( ${#blockers[@]} )); then
    echo; echo "Can't deploy to $host until this is fixed:"; printf '  x %s\n' "${blockers[@]}"
  fi
  if [[ "$commit" == no ]]; then
    echo; echo "Nothing was changed. To deploy, add --commit."
  fi
}

# --- deploy -------------------------------------------------------------------

# Just what the build and install need. Files deleted from the working tree but
# still in git's index are skipped; tar would fail on them.
upload_source() {
  (cd "$ROOT" &&
    git ls-files -z --cached --others --exclude-standard -- \
      Cargo.toml Cargo.lock todo.toml crates scripts/deploy |
    while IFS= read -r -d '' f; do if [[ -e "$f" ]]; then printf '%s\0' "$f"; fi; done |
    COPYFILE_DISABLE=1 tar --no-xattrs --null -T - -czf -) |
  "${SSH[@]}" "$host" "mkdir -p $BUILD_DIR && cd $BUILD_DIR &&
    find . -mindepth 1 -maxdepth 1 ! -name target -exec rm -rf {} + && tar -xzf -"
}

on_exit() {
  local rc=$?
  (( rc == 0 )) || echo "DEPLOY FAILED while $phase; the error is above. Re-running is safe." >&2
}

deploy() {
  local src runner env
  src="$(fact home)/$BUILD_DIR"
  phase="uploading the source"
  trap on_exit EXIT
  echo; echo "=== Uploading the source to $host ==="
  upload_source

  phase="building"
  echo; echo "=== Building on $host ==="
  "${SSH[@]}" "$host" "$BUILD_DIR/scripts/deploy/build.sh"

  phase="installing"
  echo; echo "=== Installing on $host (as root) ==="
  env="$(printf 'MODEL=%q TUNE=%q RETUNE=%q ZONE=%q' "$model" "$tune" "$retune" "$(local_zone)")"
  runner=("${SSH[@]}")
  if [[ -n "$root_host" ]]; then runner+=("$root_host" env)
  elif [[ "$sudo_mode" == root ]]; then runner+=("$host" env)
  elif [[ "$sudo_mode" == password ]]; then runner+=(-t "$host" sudo env)   # -t: it asks
  else runner+=("$host" sudo env); fi
  "${runner[@]}" "$env bash $(printf %q "$src/scripts/deploy/install.sh")"
}

next_steps() {
  local addr subnet port
  addr="$(fact lan_ip)" subnet="$(fact subnet)"
  echo
  echo "=== Done ==="
  echo "Calendar:  http://${addr:-$host}:8080"
  echo "Manage:    sudo systemctl start|stop|restart|status todo-agent.target   (on $host)"
  echo "Logs:      journalctl -u todod -f"
  echo "Settings:  /etc/todo-agent/todo.local.toml, then restart"
  echo "REPL here: docs/server.md, \"Using the REPL against the server\""
  echo "Phone:     sudo -u todo todod pair-device --config /etc/todo-agent/todo.toml   (needs a public address: docs/server.md)"
  if [[ "$(fact ufw)" == yes ]]; then
    echo "Firewall:  ufw is on; to reach both ports from your network, on $host:"
    for port in 8080 8090; do
      echo "  sudo ufw allow from ${subnet:-YOUR_SUBNET} to any port $port proto tcp"
    done
  fi
}

main() {
  parse_args "$@"
  probe
  check
  report
  (( ${#blockers[@]} == 0 )) || exit 1
  if [[ "$commit" == yes ]]; then
    deploy
    next_steps
  fi
}

# On one line, so bash has read all it needs before a long deploy starts and
# editing this file meanwhile can't break the run.
main "$@"; exit
