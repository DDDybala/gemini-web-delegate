#!/usr/bin/env bash
set -euo pipefail

PORT=18020
PUBLIC_HOST=""
OAUTH_DIR=""
MENTION="agy"
KEEP_RUNNING=0

usage() {
  cat <<'EOF'
Usage: ./scripts/init-oauth-funnel.sh [options]

Configure Tailscale Funnel and initialize GemLatch OAuth credentials on macOS / Linux.

Options:
  --port <PORT>            Gateway port (default: 18020)
  --public-host <HOST>     Override Tailscale Funnel hostname (e.g. my-node.ts.net)
  --oauth-dir <DIR>        OAuth config directory (default: ~/.config/gemini-long-tx-proxy)
  --mention <NAME>         Gemini Custom MCP App mention name (default: agy)
  --keep-running           Keep the temporary OAuth bootstrap gateway running
  -h, --help               Show this help message
EOF
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --port) PORT="$2"; shift 2 ;;
    --public-host) PUBLIC_HOST="$2"; shift 2 ;;
    --oauth-dir) OAUTH_DIR="$2"; shift 2 ;;
    --mention) MENTION="$2"; shift 2 ;;
    --keep-running) KEEP_RUNNING=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown argument: $1" >&2; usage >&2; exit 1 ;;
  esac
done

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
if [ -z "$OAUTH_DIR" ]; then
  OAUTH_DIR="$HOME/.config/gemini-long-tx-proxy"
fi

parse_funnel_host() {
  printf '%s\n' "$1" | sed -nE 's/.*https:\/\/([^/:[:space:]]+).*/\1/p' | head -n 1
}

funnel_matches_port() {
  local text="$1"
  local port="$2"
  printf '%s\n' "$text" | grep -q "Funnel on" && printf '%s\n' "$text" | grep -Eq ":${port}([^0-9]|$)"
}

find_tailscale() {
  if command -v tailscale >/dev/null 2>&1; then
    command -v tailscale
  elif [ "$(uname -s)" = "Darwin" ] && [ -x "/Applications/Tailscale.app/Contents/MacOS/Tailscale" ]; then
    echo "/Applications/Tailscale.app/Contents/MacOS/Tailscale"
  fi
}

echo "==> [1/3] Checking Tailscale Funnel on port $PORT..."
TAILSCALE_BIN="$(find_tailscale || true)"
if [ -z "$TAILSCALE_BIN" ]; then
  echo "Error: tailscale CLI not found in PATH or /Applications/Tailscale.app. Install Tailscale (https://tailscale.com/download) and sign in first." >&2
  exit 1
fi

STATUS_TEXT="$("$TAILSCALE_BIN" funnel status 2>&1 || true)"
if ! funnel_matches_port "$STATUS_TEXT" "$PORT"; then
  echo "Enabling Tailscale Funnel: $TAILSCALE_BIN funnel --bg $PORT ..."
  if ! "$TAILSCALE_BIN" funnel --bg "$PORT"; then
    echo "Error: tailscale funnel --bg $PORT failed. Ensure Tailscale is signed in and Funnel is enabled in your tailnet ACLs." >&2
    exit 1
  fi
  sleep 1
  STATUS_TEXT="$("$TAILSCALE_BIN" funnel status 2>&1 || true)"
fi

if [ -z "$PUBLIC_HOST" ]; then
  PUBLIC_HOST="$(parse_funnel_host "$STATUS_TEXT")"
fi
if [ -z "$PUBLIC_HOST" ]; then
  echo "Error: Could not extract public HTTPS host from 'tailscale funnel status'. Pass --public-host <your-node.ts.net> explicitly." >&2
  exit 1
fi
echo "Tailscale Funnel host: https://$PUBLIC_HOST -> 127.0.0.1:$PORT"

echo "==> [2/3] Initializing OAuth credentials in $OAUTH_DIR..."
mkdir -p "$OAUTH_DIR"

ALLOWLIST_PATH="$OAUTH_DIR/allowlist.toml"
REPO_ALLOWLIST="$REPO_ROOT/config/allowlist.toml"
if [ ! -f "$ALLOWLIST_PATH" ] && [ -f "$REPO_ALLOWLIST" ]; then
  cp -f "$REPO_ALLOWLIST" "$ALLOWLIST_PATH"
fi

BIN_PATH="$REPO_ROOT/bin/gemlatch"
if [ ! -x "$BIN_PATH" ]; then
  if [ -x "$REPO_ROOT/target/release/gemlatch" ]; then
    BIN_PATH="$REPO_ROOT/target/release/gemlatch"
  else
    echo "Error: gemlatch binary not found at $BIN_PATH. Run ./scripts/install.sh first." >&2
    exit 1
  fi
fi

all_secrets_present() {
  [ -f "$OAUTH_DIR/master_bearer" ] && [ -f "$OAUTH_DIR/owner_code" ] && [ -f "$OAUTH_DIR/cookie_secret" ]
}

BOOTSTRAP_PID=""
cleanup() {
  if [ "$KEEP_RUNNING" -eq 0 ] && [ -n "$BOOTSTRAP_PID" ]; then
    kill "$BOOTSTRAP_PID" >/dev/null 2>&1 || true
    wait "$BOOTSTRAP_PID" >/dev/null 2>&1 || true
  fi
}
trap cleanup EXIT

if ! all_secrets_present; then
  KEY_FILE="$OAUTH_DIR/secret.key"
  echo "Starting one-time gemlatch OAuth bootstrap on 127.0.0.1:$PORT ..."
  (
    cd "$REPO_ROOT"
    exec "$BIN_PATH" \
      --root "$REPO_ROOT" \
      --allowlist "$ALLOWLIST_PATH" \
      --key-file "$KEY_FILE" \
      --host 127.0.0.1 \
      --port "$PORT" \
      --enable-delegate \
      --enable-async-jobs \
      --oauth-dir "$OAUTH_DIR" \
      --public-host "$PUBLIC_HOST"
  ) >/dev/null 2>&1 &
  BOOTSTRAP_PID=$!

  READY=0
  for _ in $(seq 1 40); do
    sleep 0.3
    if ! kill -0 "$BOOTSTRAP_PID" >/dev/null 2>&1; then
      echo "Error: gemlatch exited early during OAuth bootstrap. Check whether port $PORT is already in use." >&2
      exit 1
    fi
    if all_secrets_present; then
      if command -v curl >/dev/null 2>&1; then
        if curl -fsS --max-time 2 "http://127.0.0.1:$PORT/healthz" >/dev/null 2>&1; then
          READY=1
          break
        fi
      else
        READY=1
        break
      fi
    fi
  done

  if [ "$READY" -ne 1 ]; then
    echo "Error: Timed out waiting for OAuth initialization and /healthz on 127.0.0.1:$PORT." >&2
    exit 1
  fi
  echo "OAuth credentials generated in $OAUTH_DIR"
else
  echo "Existing OAuth credentials found in $OAUTH_DIR (reusing)."
fi

echo "==> [3/3] Gemini Web Developer Mode registration details"
OWNER_CODE="$(tr -d '\r\n' < "$OAUTH_DIR/owner_code")"

COPIED_NOTE=""
if command -v pbcopy >/dev/null 2>&1; then
  printf '%s' "$OWNER_CODE" | pbcopy && COPIED_NOTE=" (copied to clipboard)"
elif command -v wl-copy >/dev/null 2>&1; then
  printf '%s' "$OWNER_CODE" | wl-copy && COPIED_NOTE=" (copied to clipboard)"
elif command -v xclip >/dev/null 2>&1; then
  printf '%s' "$OWNER_CODE" | xclip -selection clipboard && COPIED_NOTE=" (copied to clipboard)"
fi

cat <<EOF

============================================================
  MCP Endpoint URL : https://$PUBLIC_HOST/mcp
  Protocol         : Streamable HTTP
  Auth             : OAuth (enter owner_code on authorize page)
  Owner Code       : $OWNER_CODE$COPIED_NOTE
============================================================

Steps in Gemini Web (https://gemini.google.com):
  1. Set Google Account language to English (United States) and enable Gemini Apps Activity.
  2. Open Preferences -> </> Developer Mode -> Add Custom MCP App.
  3. Enter Name = $MENTION (matching --mention), URL = https://$PUBLIC_HOST/mcp, Protocol = Streamable HTTP.
  4. Start the gateway before clicking Save/Authorize:
     $BIN_PATH ensure-ready --port $PORT --public-host $PUBLIC_HOST --format text
  5. When redirected to https://$PUBLIC_HOST/oauth/authorize, paste the Owner Code above and approve.
  6. Verify end-to-end readiness:
     $BIN_PATH doctor --port $PORT --public-host $PUBLIC_HOST
EOF
