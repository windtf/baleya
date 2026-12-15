#!/usr/bin/env bash
# Keeps the host lock proofs from proving a dud (design: "Keeping it from
# being a dud"). The machine in crates/lock decides; the shell in
# crates/core/src/realm/host/shell.rs only routes. This fails if:
#   1. the shell reads a clock other than through Clock::now, or names a
#      lease, lock number or staleness;
#   2. the shell grows past about 300 lines of code;
#   3. the machine's crate gains async, files, clocks, or a dependency
#      other than vstd.
set -u
cd "$(dirname "$0")/.."
shell=crates/core/src/realm/host/shell.rs
bad=0
fail() { echo "check-shell: $*"; bad=1; }

# Code only: drop comment lines and trailing comments.
code=$(sed -e 's://.*$::' "$shell")

hits=$(printf '%s\n' "$code" | grep -nE '\b([Ll]ease|[Gg]eneration|[Ss]tale\w*|[Ff]resh\w*|last_ok|[Ee]xpir\w*|beat_out)\b')
[ -z "$hits" ] || fail "the shell names lease state:"$'\n'"$hits"

hits=$(printf '%s\n' "$code" | grep -nE 'Instant|SystemTime|elapsed\(|chrono|time::now|\.now\(' | grep -v 'self\.clock\.now()')
[ -z "$hits" ] || fail "the shell reads a clock other than Clock::now:"$'\n'"$hits"

lines=$(printf '%s\n' "$code" | grep -cvE '^\s*$')
[ "$lines" -le 330 ] || fail "the shell has $lines lines of code; keep it near 300"

hits=$(grep -nE '\basync\b|\.await|std::fs|SystemTime|Instant|tokio|std::thread|std::net' crates/lock/src/*.rs)
[ -z "$hits" ] || fail "the machine's crate does IO or reads a clock:"$'\n'"$hits"

deps=$(sed -n '/^\[dependencies\]/,/^\[/p' crates/lock/Cargo.toml | grep -E '^[a-zA-Z_-]+ *=' | cut -d' ' -f1 | sort -u | tr '\n' ' ')
[ "$deps" = "vstd " ] || fail "the machine's crate depends on more than vstd: $deps"

[ $bad -eq 0 ] && echo "check-shell: the shell routes, the machine decides ($lines lines of shell code)"
exit $bad
