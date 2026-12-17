#!/usr/bin/env bash
# Assert what the app wrote: private mode, atomic write (no .tmp leftover),
# strict TOML 1.0 syntax (when python3 with tomllib is available), and that
# specific fields survived the round trip through the wizard's save path.
#
# usage: check-config.sh CONFIG [REQUIRED_LITERAL...]
#
# Every REQUIRED_LITERAL must appear verbatim in the file, e.g.
#   'default_output_tokens = 512' 'temperature = 0.7' 'high = 2048'
# Exit status 0 only when every check passes; each result is printed.
set -uo pipefail

CONFIG="${1:?usage: check-config.sh CONFIG [REQUIRED_LITERAL...]}"
shift

fail=0
if [ ! -f "$CONFIG" ]; then
	echo "FAIL missing $CONFIG"
	exit 1
fi

mode=$(stat -c %a "$CONFIG" 2>/dev/null || stat -f %Lp "$CONFIG" 2>/dev/null || echo "?")
if [ "$mode" = "600" ]; then
	echo "PASS mode 600"
else
	echo "FAIL mode $mode (want 600)"
	fail=1
fi

leftovers=$(find "$(dirname -- "$CONFIG")" -maxdepth 1 -name '*.tmp' -print)
if [ -z "$leftovers" ]; then
	echo "PASS no .tmp leftovers"
else
	echo "FAIL temp leftovers: $leftovers"
	fail=1
fi

if command -v python3 >/dev/null 2>&1 && python3 -c 'import tomllib' 2>/dev/null; then
	if python3 -c 'import pathlib, sys, tomllib; tomllib.loads(pathlib.Path(sys.argv[1]).read_text(encoding="utf-8"))' "$CONFIG" 2>/dev/null; then
		echo "PASS valid TOML 1.0"
	else
		echo "FAIL invalid TOML 1.0"
		fail=1
	fi
fi

for want in "$@"; do
	if grep -qF -- "$want" "$CONFIG"; then
		echo "PASS field: $want"
	else
		echo "FAIL missing field: $want"
		fail=1
	fi
done

[ "$fail" = 0 ] && echo "CONFIG_OK" || echo "CONFIG_FAILED"
exit "$fail"
