#!/usr/bin/env bash
# Negative controls. Each feature breaks one rule of the host lock design, in
# the machine (control-*) or in the model (model-control-*). Verus must reject
# every one with a failed proof; a control that verifies means the proofs no
# longer check what they claim, and this script fails.
#
# Usage: crates/lock/controls.sh [feature...]   (default: all of them)
set -u
cd "$(dirname "$0")"
rules=(no-fence-on-tick stale-equals-fence take-live-lock wake-unchecked
       lease-from-answer publish-stale assert-false)
if [ $# -gt 0 ]; then
    features=("$@")
else
    features=()
    for r in "${rules[@]}"; do features+=("control-$r" "model-control-$r"); done
    # The model has no servers to kill, so this rule is the machine's alone.
    features+=(control-kill-on-fence)
fi
bad=0
for f in "${features[@]}"; do
    out=$(cargo ${VERUS_RUST:+"+$VERUS_RUST"} verus verify -p baleya-lock --features "$f" 2>&1)
    # The crate's own result line is the last one; vstd prints one first.
    line=$(printf '%s\n' "$out" | grep 'verification results::' | tail -n 1)
    errors=$(printf '%s\n' "$line" | sed -n 's/.* \([0-9][0-9]*\) errors.*/\1/p')
    if [ -n "$errors" ] && [ "$errors" -gt 0 ]; then
        echo "rejected  $f  ($line)"
        # Where it failed, to check that the control breaks what it claims.
        printf '%s\n' "$out" | grep -A3 -E '^error' | grep -E '^error|-->' | head -n 4 | sed 's/^/          /'
    else
        echo "PASSED    $f  -- the proofs missed a broken rule, or the crate did not compile"
        printf '%s\n' "$out" | grep -E '^error' | head -n 5
        bad=1
    fi
done
exit $bad
