#!/usr/bin/env bash
# Run the real nexi binary inside this pty with a scratch HOME.
#
# Called by wizard-drive.sh start, but usable directly:
#   NEXI_QA_HOME=/tmp/qa-home NEXI_QA_DIR=/tmp/qa-home/out run-app.sh [-- args]
#
# NEXI_QA_XDG_CONFIG_HOME overrides the exported `XDG_CONFIG_HOME` (default
# `$NEXI_QA_HOME/.config`). Point it somewhere else to prove the app honours
# the variable instead of hard-coding `$HOME/.config`.
#
# It dumps `stty -a` before the binary starts and after it exits, and records
# the exit code, so terminal restore and "exited 0" are assertable from files.
set -uo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
NEXI_REPO="${NEXI_REPO:-$(cd -- "$SCRIPT_DIR/../../../.." && pwd)}"
NEXI_BIN="${NEXI_BIN:-$NEXI_REPO/target/release/nexi}"

: "${NEXI_QA_HOME:?set NEXI_QA_HOME to the scratch HOME}"
NEXI_QA_DIR="${NEXI_QA_DIR:-$NEXI_QA_HOME/out}"
mkdir -p "$NEXI_QA_DIR" "$NEXI_QA_HOME/work"

export HOME="$NEXI_QA_HOME"
export XDG_CONFIG_HOME="${NEXI_QA_XDG_CONFIG_HOME:-$NEXI_QA_HOME/.config}"
export XDG_STATE_HOME="$NEXI_QA_HOME/.local/state"
export XDG_CACHE_HOME="$NEXI_QA_HOME/.cache"
export TERM="${NEXI_QA_TERM:-xterm-256color}"
cd "$NEXI_QA_HOME/work" || exit 1

stty -a >"$NEXI_QA_DIR/stty-before.txt" 2>/dev/null || printf 'stty: no tty\n' >"$NEXI_QA_DIR/stty-before.txt"
"$NEXI_BIN" "$@"
code=$?
stty -a >"$NEXI_QA_DIR/stty-after.txt" 2>/dev/null || printf 'stty: no tty\n' >"$NEXI_QA_DIR/stty-after.txt"
printf '%s\n' "$code" >"$NEXI_QA_DIR/exit.txt"
exit "$code"
