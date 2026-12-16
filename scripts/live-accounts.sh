#!/usr/bin/env bash
# The test accounts of the OneDrive live tests, in CI.
#
#   live-accounts.sh load A B   writes each account's secret into a Baleya
#                               home, $RUNNER_TEMP/account-<x>, and hides its
#                               name and email in the logs
#   live-accounts.sh save A B   writes each home's account.json back to its
#                               secret, so the newest tokens are kept
#
# A Microsoft sign-in lasts 90 days, and each use gives a new one, so saving
# after every run keeps the accounts signed in for good. Never prints a
# token. Needs BALEYA_ACCOUNT_<x> to load, and GH_TOKEN (a token that may
# write secrets) to save.
set -euo pipefail
action=$1
shift
# Hide both accounts' names and emails in this job's log, whichever it
# signs in: each shows up in the other's app, as who hosts.
if [ "$action" = load ]; then
    for var in BALEYA_ACCOUNT_A BALEYA_ACCOUNT_B; do
        json="${!var:-}"
        [ "${json:0:1}" = "{" ] || continue
        for field in name email; do
            value=$(printf '%s' "$json" | jq -r ".profile.$field // empty")
            [ -n "$value" ] && echo "::add-mask::$value"
        done
    done
fi
for x in "$@"; do
    home="$RUNNER_TEMP/account-$(echo "$x" | tr 'A-Z' 'a-z')"
    case $action in
    load)
        var="BALEYA_ACCOUNT_$x"
        if [ -z "${!var:-}" ]; then
            echo "::error::$var is not set; run the \"Sign in a test account\" workflow"
            exit 1
        fi
        mkdir -p "$home"
        printf '%s' "${!var}" > "$home/account.json"
        echo "BALEYA_ACCOUNT_$x=$home" >> "$GITHUB_ENV"
        ;;
    save)
        if [ -z "${GH_TOKEN:-}" ]; then
            echo "::warning::BALEYA_SECRETS_TOKEN is not set: account $x's new sign-in is not kept"
            continue
        fi
        # Only a sign-in that still parses is kept.
        if jq -e '.tokens.refresh_token' "$home/account.json" > /dev/null 2>&1; then
            gh secret set "BALEYA_ACCOUNT_$x" --repo "$GITHUB_REPOSITORY" < "$home/account.json"
            echo "kept account $x's newest sign-in"
        fi
        ;;
    *)
        echo "usage: $0 load|save A [B]" >&2
        exit 2
        ;;
    esac
done
