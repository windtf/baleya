#!/usr/bin/env bash
# Plays through Baleya's sharing the way two friends would: a vanilla server
# is shared with `run --share`, `join <code>` opens the proxy on
# localhost:35565, and a real headless client (mineflayer) pings, joins and
# chats through it.
#
#   tests/clients/tunnel_e2e.sh <minecraft version> [--direct]
#
# --direct skips Cloudflare and joins the server itself, to check the client
# script on a network that blocks tunnels. BALEYA_CLI picks the binary.
set -euo pipefail
VERSION=${1:?minecraft version}
MODE=${2:-}
HERE=$(cd "$(dirname "$0")" && pwd)
BIN=${BALEYA_CLI:-$HERE/../../target/debug/baleya-cli}
NAME="e2e-${VERSION//./-}"
SERVER_PORT=${SERVER_PORT:-25601}
WORK=$(mktemp -d)
pids=()
cleanup() {
  for pid in "${pids[@]}"; do kill "$pid" 2>/dev/null || true; done
  wait 2>/dev/null || true
}
trap cleanup EXIT

wait_for() { # file pattern seconds
  for _ in $(seq "$3"); do
    grep -q -- "$2" "$1" 2>/dev/null && return 0
    if grep -q ">> exited\|>> tunnel failed\|^Error" "$1" 2>/dev/null; then break; fi
    sleep 1
  done
  echo "gave up waiting for '$2' in $1:"; tail -40 "$1"; return 1
}

export BALEYA_HOME=${BALEYA_HOME:-$HERE/.home}
# Git Bash on Windows: D:/a/b works for both bash and Windows programs.
command -v cygpath >/dev/null && BALEYA_HOME=$(cygpath -m "$BALEYA_HOME")
"$BIN" list | grep -q "^$NAME " || "$BIN" create "$NAME" --mc "$VERSION" --memory 1024 --accept-eula >/dev/null
dir="$BALEYA_HOME/servers/$NAME"
cat > "$dir/server.properties" <<PROPS
online-mode=false
enforce-secure-profile=false
server-port=$SERVER_PORT
motd=Baleya tunnel test
PROPS

share=()
[ "$MODE" = "--direct" ] || share=(--share)
"$BIN" run "$NAME" "${share[@]}" > "$WORK/host.log" 2>&1 < /dev/null &
pids+=($!)
wait_for "$WORK/host.log" ">> ready" 300

if [ "$MODE" = "--direct" ]; then
  target_port=$SERVER_PORT
else
  # Cloudflare publishes a new tunnel minutes after it connects; the host
  # says so once its probes pass.
  wait_for "$WORK/host.log" ">> friends can join" 600
  code=$(sed -n 's/^>> share code: //p' "$WORK/host.log" | tr -d '\r')
  echo "share code: $code"
  "$BIN" join "$code" > "$WORK/join.log" 2>&1 < /dev/null &
  pids+=($!)
  wait_for "$WORK/join.log" "join localhost" 10
  target_port=35565
fi

# Mineflayer speaks 1.8 and later. Older versions use Minecraft Console
# Client, set with MCC=/path/to/MinecraftClient.
play() {
  case "$VERSION" in
    1.[0-7]|1.[0-7].*) node "$HERE/mcc.mjs" "${MCC:?set MCC to a Minecraft Console Client binary}" "127.0.0.1:$target_port" "$VERSION" ;;
    *) node "$HERE/play.mjs" 127.0.0.1 "$target_port" "$VERSION" ;;
  esac
}

# A new tunnel can take a little while to answer; the client says why if not.
for attempt in 1 2 3 4 5 6; do
  if play; then exit 0; fi
  echo "attempt $attempt failed; trying again in 10 seconds"
  sleep 10
done
echo "--- host log"; tail -30 "$WORK/host.log"
exit 1
