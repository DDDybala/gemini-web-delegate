#!/usr/bin/env bash
set -euo pipefail

PORT=18020
CDP_PORT=9222
MENTION="agy"
WEB_MODEL="Neon,Hydrogen"
THINKING="high"
SKIP_BUILD=0
FORCE=0

usage() {
  cat <<'EOF'
Usage: ./scripts/install.sh [options]

Options:
  --port <PORT>            Gateway port (default: 18020)
  --cdp-port <PORT>        Chrome CDP port (default: 9222)
  --mention <NAME>         Gemini Custom MCP App mention name (default: agy)
  --web-model <MODELS>     Candidate Gemini web models (default: Neon,Hydrogen)
  --thinking <LEVEL>       Thinking level (default: high)
  --skip-build             Skip cargo build --release if bin/gemlatch exists
  --force                  Rebuild binary and overwrite existing allowlist.toml
  -h, --help               Show this help message
EOF
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --port) PORT="$2"; shift 2 ;;
    --cdp-port) CDP_PORT="$2"; shift 2 ;;
    --mention) MENTION="$2"; shift 2 ;;
    --web-model) WEB_MODEL="$2"; shift 2 ;;
    --thinking) THINKING="$2"; shift 2 ;;
    --skip-build) SKIP_BUILD=1; shift ;;
    --force) FORCE=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown argument: $1" >&2; usage >&2; exit 1 ;;
  esac
done

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
BIN_DIR="$REPO_ROOT/bin"
BIN_PATH="$BIN_DIR/gemlatch"
RELEASE_BIN="$REPO_ROOT/target/release/gemlatch"

echo "==> [1/4] Preparing GemLatch binary..."
mkdir -p "$BIN_DIR"

NEED_BUILD=0
if [ "$SKIP_BUILD" -eq 0 ]; then
  if [ "$FORCE" -eq 1 ] || [ ! -x "$BIN_PATH" ]; then
    NEED_BUILD=1
  fi
fi

if [ "$NEED_BUILD" -eq 1 ]; then
  if ! command -v cargo >/dev/null 2>&1; then
    echo "Error: cargo not found in PATH. Install Rust 1.96+ (https://rustup.rs) or place bin/gemlatch and pass --skip-build." >&2
    exit 1
  fi
  echo "Running cargo build --release ..."
  (cd "$REPO_ROOT" && cargo build --release)
  cp -f "$RELEASE_BIN" "$BIN_PATH"
  chmod +x "$BIN_PATH"
  echo "Copied $RELEASE_BIN -> $BIN_PATH"
else
  if [ ! -x "$BIN_PATH" ]; then
    if [ -x "$RELEASE_BIN" ]; then
      cp -f "$RELEASE_BIN" "$BIN_PATH"
      chmod +x "$BIN_PATH"
      echo "Copied existing $RELEASE_BIN -> $BIN_PATH"
    else
      echo "Error: binary not found at $BIN_PATH (and --skip-build was specified)." >&2
      exit 1
    fi
  else
    echo "Using existing binary: $BIN_PATH"
  fi
fi

echo "==> [2/4] Installing Antigravity plugin..."
SRC_PLUGIN="$REPO_ROOT/plugin/gemini-web-delegate"
DST_PLUGINS_ROOT="$HOME/.gemini/config/plugins"
DST_PLUGIN="$DST_PLUGINS_ROOT/gemini-web-delegate"
mkdir -p "$DST_PLUGINS_ROOT"
rm -rf "$DST_PLUGIN"
cp -R "$SRC_PLUGIN" "$DST_PLUGIN"
echo "Installed plugin -> $DST_PLUGIN"

echo "==> [3/4] Seeding allowlist.toml..."
CONF_DIR="$HOME/.config/gemini-long-tx-proxy"
SRC_ALLOWLIST="$REPO_ROOT/config/allowlist.toml"
DST_ALLOWLIST="$CONF_DIR/allowlist.toml"
mkdir -p "$CONF_DIR"
if [ ! -f "$DST_ALLOWLIST" ] || [ "$FORCE" -eq 1 ]; then
  cp -f "$SRC_ALLOWLIST" "$DST_ALLOWLIST"
  echo "Copied $SRC_ALLOWLIST -> $DST_ALLOWLIST"
else
  echo "Preserved existing allowlist: $DST_ALLOWLIST (use --force to overwrite)"
fi

echo "==> [4/4] Configuring Antigravity MCP & delegation rules..."
(
  cd "$REPO_ROOT"
  "$BIN_PATH" setup-agent \
    --agent antigravity \
    --port "$PORT" \
    --cdp-port "$CDP_PORT" \
    --mention "$MENTION" \
    --web-model "$WEB_MODEL" \
    --thinking "$THINKING" \
    --sync-rules
)

cat <<EOF

Installation complete!
Next steps:
  1. Enable Tailscale Funnel and initialize OAuth secrets:
     tailscale funnel --bg $PORT
     tailscale funnel status
     # Start once with --oauth-dir to generate master_bearer / owner_code / cookie_secret:
     $BIN_PATH --root "$REPO_ROOT" --allowlist "$DST_ALLOWLIST" --key-file "$CONF_DIR/secret.key" \\
       --host 127.0.0.1 --port $PORT --enable-delegate --enable-async-jobs \\
       --oauth-dir "$CONF_DIR" --public-host <your-ts-host>
     # Then view your owner_code: cat "$CONF_DIR/owner_code"
  2. In Gemini Web (https://gemini.google.com, English US UI -> Preferences -> Developer Mode),
     add Custom MCP App: URL = https://<your-ts-host>/mcp, Protocol = Streamable HTTP, Name = $MENTION
  3. Bootstrap gateway + Chrome CDP and run health check:
     $BIN_PATH ensure-ready --port $PORT --cdp-port $CDP_PORT --format text
     $BIN_PATH doctor --port $PORT --cdp-port $CDP_PORT
  4. (Optional) Register background daemon on login:
     $BIN_PATH daemon install --port $PORT --cdp-port $CDP_PORT
  5. Open a NEW conversation in Antigravity and start with @agy or @Gemini.
EOF
