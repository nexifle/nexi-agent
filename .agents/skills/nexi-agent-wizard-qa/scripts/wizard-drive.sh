#!/usr/bin/env bash
# Drive the nexi-agent TUI through a private tmux pty for wizard QA.
#
# Every key is a separate tmux client call with a delay, so nexi sees one
# keystroke per read. `submit` sends C-m; that is the only reliable "Enter"
# after typing, because nexi's paste heuristic coalesces a plain-text burst
# with an immediately following CR into a paste (the CR becomes a newline in
# the draft and the command or message is never submitted).
#
# env:
#   NEXI_QA_HOME     scratch HOME (required for start)
#   NEXI_QA_DIR      artifact dir (default $NEXI_QA_HOME/out)
#   NEXI_BIN         binary (default <repo>/target/release/nexi)
#   NEXI_REPO        repo root (default: four levels above this script)
#   NEXI_QA_SOCKET   tmux socket (default nexi-qa-$$)
#   NEXI_QA_SESSION  tmux session (default app)
#   NEXI_QA_COLS / NEXI_QA_ROWS / NEXI_QA_DELAY / NEXI_QA_TERM
#
# usage: wizard-drive.sh <start|type|send|submit|frame|wait|raw|resize|status|stty|stop> [args]
set -uo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
NEXI_REPO="${NEXI_REPO:-$(cd -- "$SCRIPT_DIR/../../../.." && pwd)}"
NEXI_BIN="${NEXI_BIN:-$NEXI_REPO/target/release/nexi}"
NEXI_QA_HOME="${NEXI_QA_HOME:-}"
SOCKET="${NEXI_QA_SOCKET:-nexi-qa-$$}"
SESSION="${NEXI_QA_SESSION:-app}"
COLS="${NEXI_QA_COLS:-100}"
ROWS="${NEXI_QA_ROWS:-30}"
DELAY="${NEXI_QA_DELAY:-0.2}"
TERM_VALUE="${NEXI_QA_TERM:-xterm-256color}"
QA_DIR="${NEXI_QA_DIR:-${NEXI_QA_HOME:-$PWD}/out}"

usage() {
	sed -n '2,26p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
}

need_session() {
	tmux -L "$SOCKET" has-session -t "$SESSION" 2>/dev/null || {
		echo "no nexi session '$SESSION' on socket '$SOCKET'" >&2
		return 1
	}
}

normalise_key() {
	case "$1" in
	Enter | enter | Return) printf 'C-m' ;;
	Esc | esc) printf 'Escape' ;;
	Ctrl-C) printf 'C-c' ;;
	Ctrl-D) printf 'C-d' ;;
	Down | Up | Left | Right | Space | Tab | BSpace | Home | End | PageUp | PageDown | C-m | C-j | C-c | C-d | Escape)
		printf '%s' "$1"
		;;
	*)
		echo "unknown key name: $1 (use 'type' for literal text)" >&2
		return 1
		;;
	esac
}

cmd_start() {
	: "${NEXI_QA_HOME:?export NEXI_QA_HOME to a scratch directory}"
	mkdir -p "$QA_DIR" "$NEXI_QA_HOME/work"
	rm -f "$QA_DIR/exit.txt" "$QA_DIR/stty-before.txt" "$QA_DIR/stty-after.txt"
	tmux -L "$SOCKET" kill-server 2>/dev/null || true
	tmux -L "$SOCKET" -f /dev/null new-session -d -s "$SESSION" -x "$COLS" -y "$ROWS" \
		-c "$NEXI_QA_HOME/work" \
		"TERM='$TERM_VALUE' NEXI_QA_HOME='$NEXI_QA_HOME' NEXI_QA_DIR='$QA_DIR' \
NEXI_BIN='$NEXI_BIN' NEXI_REPO='$NEXI_REPO' NEXI_QA_TERM='$TERM_VALUE' \
'$SCRIPT_DIR/run-app.sh' $*"
	tmux -L "$SOCKET" set-option -g extended-keys off 2>/dev/null || true
	sleep 0.4
}

cmd_type() {
	need_session
	tmux -L "$SOCKET" send-keys -l -t "$SESSION" -- "$1"
	sleep "$DELAY"
}

cmd_send() {
	need_session
	local key
	for key in "$@"; do
		tmux -L "$SOCKET" send-keys -t "$SESSION" "$(normalise_key "$key")" || return 1
		sleep "$DELAY"
	done
}

cmd_frame() {
	need_session
	local out
	out=$(tmux -L "$SOCKET" capture-pane -p -t "$SESSION")
	[ $# -gt 0 ] && [ -n "$1" ] && printf '%s\n' "$out" >"$1"
	printf '%s\n' "$out"
}

cmd_wait() {
	need_session
	local text="$1" seconds="${2:-15}" deadline
	deadline=$(($(date +%s) + seconds))
	while :; do
		if tmux -L "$SOCKET" capture-pane -p -t "$SESSION" 2>/dev/null | grep -qF -- "$text"; then
			return 0
		fi
		if [ "$(date +%s)" -ge "$deadline" ]; then
			echo "timeout after ${seconds}s waiting for: $text" >&2
			tmux -L "$SOCKET" capture-pane -p -t "$SESSION" >&2 || true
			return 1
		fi
		sleep 0.1
	done
}

case "${1:-}" in
start)
	shift
	cmd_start "$@"
	;;
type)
	shift
	cmd_type "$@"
	;;
send)
	shift
	cmd_send "$@"
	;;
submit)
	need_session
	tmux -L "$SOCKET" send-keys -t "$SESSION" C-m
	sleep "$DELAY"
	;;
frame)
	shift
	cmd_frame "$@"
	;;
wait)
	shift
	cmd_wait "$@"
	;;
raw)
	shift
	need_session
	tmux -L "$SOCKET" pipe-pane -o -t "$SESSION" "cat > '$1'"
	;;
resize)
	shift
	need_session
	tmux -L "$SOCKET" resize-window -t "$SESSION" -x "${1%x*}" -y "${1#*x}"
	sleep "$DELAY"
	;;
status)
	if [ -s "$QA_DIR/exit.txt" ]; then cat "$QA_DIR/exit.txt"; else echo "still running" >&2; exit 1; fi
	;;
stty)
	if [ ! -f "$QA_DIR/stty-before.txt" ] || [ ! -f "$QA_DIR/stty-after.txt" ]; then
		echo "no stty dumps in $QA_DIR" >&2
		exit 1
	fi
	# Window size is not a restored mode; normalise it before comparing.
	before=$(sed -E 's/rows [0-9]+; columns [0-9]+/rows N; columns N/' "$QA_DIR/stty-before.txt")
	after=$(sed -E 's/rows [0-9]+; columns [0-9]+/rows N; columns N/' "$QA_DIR/stty-after.txt")
	if [ "$before" = "$after" ]; then
		echo "STTY_IDENTICAL: termios restored"
	else
		diff -u <(printf '%s\n' "$before") <(printf '%s\n' "$after") >&2
		echo "STTY_DIFFERS: termios NOT restored" >&2
		exit 1
	fi
	;;
stop)
	tmux -L "$SOCKET" kill-session -t "$SESSION" 2>/dev/null || true
	if ! tmux -L "$SOCKET" list-sessions >/dev/null 2>&1; then
		tmux -L "$SOCKET" kill-server 2>/dev/null || true
	fi
	;;
*)
	usage
	exit 2
	;;
esac
