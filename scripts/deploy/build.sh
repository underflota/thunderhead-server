#!/bin/sh
# Runs ON the target as the ordinary login user (not root): makes sure a Rust
# toolchain is present and builds the release binaries from the uploaded
# source tree this script is in.
set -eu
cd "$(dirname "$0")/../.."
export PATH="$HOME/.cargo/bin:$PATH"

need_rust() {
  command -v cargo >/dev/null 2>&1 || return 0
  # The workspace uses the 2024 edition: Rust 1.85 or newer.
  v=$(rustc --version | awk '{print $2}')
  major=${v%%.*}; rest=${v#*.}; minor=${rest%%.*}
  [ "$major" -lt 1 ] || { [ "$major" -eq 1 ] && [ "$minor" -lt 85 ]; }
}

if need_rust; then
  if command -v rustup >/dev/null 2>&1; then
    echo "==> updating Rust (rustup update stable)"
    rustup update stable
  else
    echo "==> installing Rust with rustup (into ~/.cargo, no root needed)"
    curl --proto '=https' --tlsv1.2 -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal
  fi
fi

echo "==> $(rustc --version)"
echo "==> cargo build --release (a few minutes on a small machine)"
cargo build --release -p todod -p calendar
