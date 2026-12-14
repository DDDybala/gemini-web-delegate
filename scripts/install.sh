#!/usr/bin/env bash
set -euo pipefail

PORT=18020
CDP_PORT=9222
MENTION="agy"
UI_MODE=""
WEB_MODEL="Neon,Hydrogen"
THINKING="high"
AGENT="antigravity"
RELEASE_REPO="DicSeek/gemlatch"
RELEASE_TAG="latest"
FROM_SOURCE=0
SKIP_BUILD=0
SKIP_FUNNEL=0
INSTALL_DAEMON=0
NON_INTERACTIVE=0
FORCE=0

usage() {
  cat <<'EOF'
Usage: ./scripts/install.sh [options]

Beginner-friendly one-step installer for GemLatch on macOS / Linux (no Rust required).

Options:
  --port <PORT>            Gateway port (default: 18020)
  --cdp-port <PORT>        Chrome CDP port (default: 9222)
  --mention <NAME>         Gemini Custom MCP App mention name (default: agy)
  --ui-mode <MODE>         Optional MCP stdio UI mode gate (e.g. chat, task, none; default: task)
  --web-model <MODELS>     Candidate Gemini web models (default: Neon,Hydrogen)
  --thinking <LEVEL>       Thinking level (default: high)
  --agent <AGENT>          Target host agent: antigravity|claude|cursor|codex|all (default: antigravity)
  --release-repo <REPO>    GitHub repo for prebuilt releases (default: DicSeek/gemlatch)
  --release-tag <TAG>      Release tag or "latest" (default: latest)
  --from-source            Compile from source with cargo instead of downloading a prebuilt binary
  --skip-build             Reuse existing bin/gemlatch without downloading or building
  --skip-funnel            Skip Tailscale Funnel + OAuth initialization
  --install-daemon         Register background auto-start on login (gemlatch daemon install)
  --non-interactive        Skip interactive prompts
  --force                  Re-download/rebuild binary and overwrite existing allowlist.toml
  -h, --help               Show this help message
EOF
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --port) PORT="$2"; shift 2 ;;
    --cdp-port) CDP_PORT="$2"; shift 2 ;;
    --mention) MENTION="$2"; shift 2 ;;
    --ui-mode) UI_MODE="$2"; shift 2 ;;
    --web-model) WEB_MODEL="$2"; shift 2 ;;
    --thinking) THINKING="$2"; shift 2 ;;
    --agent) AGENT="$2"; shift 2 ;;
    --release-repo) RELEASE_REPO="$2"; shift 2 ;;
    --release-tag) RELEASE_TAG="$2"; shift 2 ;;
    --from-source) FROM_SOURCE=1; shift ;;
    --skip-build) SKIP_BUILD=1; shift ;;
    --skip-funnel) SKIP_FUNNEL=1; shift ;;
    --install-daemon) INSTALL_DAEMON=1; shift ;;
    --non-interactive) NON_INTERACTIVE=1; shift ;;
    --force) FORCE=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown argument: $1" >&2; usage >&2; exit 1 ;;
  esac
done

case "$AGENT" in
  antigravity|claude|cursor|codex|all) ;;
  *) echo "Error: --agent must be one of antigravity|claude|cursor|codex|all" >&2; exit 1 ;;
esac

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
BIN_DIR="$REPO_ROOT/bin"
BIN_PATH="$BIN_DIR/gemlatch"
RELEASE_BIN="$REPO_ROOT/target/release/gemlatch"

detect_asset_suffix() {
  local os arch
  os="$(uname -s)"
  arch="$(uname -m)"
  case "${os}:${arch}" in
    Darwin:arm64|Darwin:aarch64) echo "macos-aarch64.tar.gz" ;;
    Linux:x86_64|Linux:amd64) echo "linux-x86_64.tar.gz" ;;
    *) echo "" ;;
  esac
}

verify_sha256() {
  local file="$1"
  local expected="$2"
  local actual=""
  if command -v sha256sum >/dev/null 2>&1; then
    actual="$(sha256sum "$file" | awk '{print tolower($1)}')"
  elif command -v shasum >/dev/null 2>&1; then
    actual="$(shasum -a 256 "$file" | awk '{print tolower($1)}')"
  else
    return 0
  fi
  [ "$actual" = "$(printf '%s' "$expected" | tr '[:upper:]' '[:lower:]')" ]
}

try_download_prebuilt() {
  local suffix api_url release_json asset_url asset_name sums_url tmp_dir archive_path found_bin expected_hash
  suffix="$(detect_asset_suffix)"
  if [ -z "$suffix" ]; then
    echo "No prebuilt archive pattern for $(uname -s)/$(uname -m)." >&2
    return 1
  fi
  if ! command -v curl >/dev/null 2>&1; then
    echo "curl not found; cannot download prebuilt binary." >&2
    return 1
  fi

  if [ "$RELEASE_TAG" = "latest" ]; then
    api_url="https://api.github.com/repos/$RELEASE_REPO/releases/latest"
  else
    api_url="https://api.github.com/repos/$RELEASE_REPO/releases/tags/$RELEASE_TAG"
  fi

  echo "Checking prebuilt binary ($suffix) from GitHub Releases ($RELEASE_REPO@$RELEASE_TAG)..."
  release_json="$(curl -fsSL -H "User-Agent: gemlatch-installer" --max-time 20 "$api_url")" || return 1
  asset_url="$(printf '%s\n' "$release_json" | grep -Eo "https://[^\"]+${suffix}" | head -n 1 || true)"
  if [ -z "$asset_url" ]; then
    echo "No asset ending in $suffix found in release." >&2
    return 1
  fi
  asset_name="$(basename "$asset_url")"
  sums_url="$(printf '%s\n' "$release_json" | grep -Eo 'https://[^"]+SHA256SUMS\.txt' | head -n 1 || true)"

  tmp_dir="$(mktemp -d)"
  trap 'rm -rf "$tmp_dir"' RETURN
  archive_path="$tmp_dir/$asset_name"
  echo "Downloading $asset_name ..."
  curl -fsSL -H "User-Agent: gemlatch-installer" --max-time 120 -o "$archive_path" "$asset_url" || return 1

  if [ -n "$sums_url" ]; then
    curl -fsSL -H "User-Agent: gemlatch-installer" --max-time 30 -o "$tmp_dir/SHA256SUMS.txt" "$sums_url" || true
    if [ -f "$tmp_dir/SHA256SUMS.txt" ]; then
      expected_hash="$(awk -v f="$asset_name" '$2 == f || $2 == "*"f {print $1; exit}' "$tmp_dir/SHA256SUMS.txt")"
      if [ -n "$expected_hash" ]; then
        if ! verify_sha256 "$archive_path" "$expected_hash"; then
          echo "Error: SHA256 mismatch for $asset_name." >&2
          return 1
        fi
        echo "SHA256 verified: $asset_name"
      fi
    fi
  fi

  mkdir -p "$tmp_dir/extract"
  tar -xzf "$archive_path" -C "$tmp_dir/extract" || return 1
  found_bin="$(find "$tmp_dir/extract" -type f -name "gemlatch" | head -n 1 || true)"
  if [ -z "$found_bin" ]; then
    echo "Error: gemlatch binary not found inside $asset_name." >&2
    return 1
  fi
  cp -f "$found_bin" "$BIN_PATH"
  chmod +x "$BIN_PATH"
  echo "Installed prebuilt binary -> $BIN_PATH"
  return 0
}

has_chrome() {
  command -v google-chrome >/dev/null 2>&1 \
    || command -v chromium >/dev/null 2>&1 \
    || command -v chromium-browser >/dev/null 2>&1 \
    || [ -x "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" ]
}

echo ""
echo "=== GemLatch Guided Installer (macOS / Linux) ==="
echo "==> [1/6] Checking local environment..."
HAS_CHROME=0
if has_chrome; then
  HAS_CHROME=1
  echo "  [OK]   Chrome    : detected"
else
  echo "  [WARN] Chrome    : not detected (needed for delegate/CDP mode; install Google Chrome 136+)"
fi

find_tailscale() {
  if command -v tailscale >/dev/null 2>&1; then
    command -v tailscale
  elif [ "$(uname -s)" = "Darwin" ] && [ -x "/Applications/Tailscale.app/Contents/MacOS/Tailscale" ]; then
    echo "/Applications/Tailscale.app/Contents/MacOS/Tailscale"
  fi
}

HAS_TAILSCALE=0
TAILSCALE_BIN="$(find_tailscale || true)"
if [ -n "$TAILSCALE_BIN" ]; then
  HAS_TAILSCALE=1
  echo "  [OK]   Tailscale : $TAILSCALE_BIN"
else
  echo "  [WARN] Tailscale : not found (recommended for HTTPS Funnel: https://tailscale.com/download)"
fi

if command -v cargo >/dev/null 2>&1; then
  echo "  [OK]   Cargo     : found (optional; only needed for --from-source)"
else
  echo "  [INFO] Cargo     : not installed (OK - will use prebuilt release binary)"
fi

echo "==> [2/6] Preparing GemLatch binary..."
mkdir -p "$BIN_DIR"

NEED_BINARY=0
if [ "$FORCE" -eq 1 ] || [ ! -x "$BIN_PATH" ]; then
  NEED_BINARY=1
fi

if [ "$SKIP_BUILD" -eq 1 ] && [ ! -x "$BIN_PATH" ] && [ -x "$RELEASE_BIN" ]; then
  cp -f "$RELEASE_BIN" "$BIN_PATH"
  chmod +x "$BIN_PATH"
  echo "Copied existing $RELEASE_BIN -> $BIN_PATH"
  NEED_BINARY=0
fi

if [ "$NEED_BINARY" -eq 1 ]; then
  if [ "$SKIP_BUILD" -eq 1 ]; then
    echo "Error: binary not found at $BIN_PATH (and --skip-build was specified)." >&2
    exit 1
  fi

  ACQUIRED=0
  if [ "$FORCE" -eq 0 ] && [ "$FROM_SOURCE" -eq 0 ] && [ -x "$RELEASE_BIN" ]; then
    cp -f "$RELEASE_BIN" "$BIN_PATH"
    chmod +x "$BIN_PATH"
    echo "Copied existing $RELEASE_BIN -> $BIN_PATH"
    ACQUIRED=1
  fi

  if [ "$ACQUIRED" -eq 0 ] && [ "$FROM_SOURCE" -eq 0 ]; then
    if try_download_prebuilt; then
      ACQUIRED=1
    else
      echo "Prebuilt download unavailable; falling back to local cargo build..." >&2
    fi
  fi

  if [ "$ACQUIRED" -eq 0 ]; then
    if ! command -v cargo >/dev/null 2>&1; then
      echo "Error: could not download prebuilt binary and 'cargo' is not installed." >&2
      echo "Download a release archive from https://github.com/$RELEASE_REPO/releases/latest into bin/, or install Rust 1.96+ (https://rustup.rs)." >&2
      exit 1
    fi
    echo "Running cargo build --release ..."
    (cd "$REPO_ROOT" && cargo build --release)
    cp -f "$RELEASE_BIN" "$BIN_PATH"
    chmod +x "$BIN_PATH"
    echo "Copied $RELEASE_BIN -> $BIN_PATH"
  fi
else
  echo "Using existing binary: $BIN_PATH"
fi

echo "==> [3/6] Installing Antigravity plugin..."
SRC_PLUGIN="$REPO_ROOT/plugin/gemini-web-delegate"
DST_PLUGINS_ROOT="$HOME/.gemini/config/plugins"
DST_PLUGIN="$DST_PLUGINS_ROOT/gemini-web-delegate"
mkdir -p "$DST_PLUGINS_ROOT"
rm -rf "$DST_PLUGIN"
cp -R "$SRC_PLUGIN" "$DST_PLUGIN"
echo "Installed plugin -> $DST_PLUGIN"

echo "==> [4/6] Seeding allowlist.toml & configuring $AGENT MCP/rules..."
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

(
  cd "$REPO_ROOT"
  SETUP_ARGS=(
    --agent "$AGENT"
    --port "$PORT"
    --cdp-port "$CDP_PORT"
    --mention "$MENTION"
    --web-model "$WEB_MODEL"
    --thinking "$THINKING"
    --sync-rules
  )
  if [ -n "$UI_MODE" ]; then
    SETUP_ARGS+=(--ui-mode "$UI_MODE")
  fi
  "$BIN_PATH" setup-agent "${SETUP_ARGS[@]}"
)

echo "==> [5/6] Configuring Tailscale Funnel & OAuth..."
FUNNEL_READY=0
if [ "$SKIP_FUNNEL" -eq 1 ]; then
  echo "Skipped Tailscale Funnel + OAuth (--skip-funnel)."
elif [ "$HAS_TAILSCALE" -eq 0 ]; then
  echo "Tailscale not found; skipping Funnel + OAuth for now."
  echo "  Install Tailscale (https://tailscale.com/download), then run:"
  echo "  ./scripts/init-oauth-funnel.sh --port $PORT --mention $MENTION"
else
  chmod +x "$SCRIPT_DIR/init-oauth-funnel.sh" 2>/dev/null || true
  if "$SCRIPT_DIR/init-oauth-funnel.sh" --port "$PORT" --mention "$MENTION"; then
    FUNNEL_READY=1
  else
    echo "Tailscale Funnel / OAuth step did not finish. Re-run anytime after signing in to Tailscale:" >&2
    echo "  ./scripts/init-oauth-funnel.sh --port $PORT --mention $MENTION" >&2
  fi
fi

echo "==> [6/6] Starting services & running health check..."
SHOULD_INSTALL_DAEMON="$INSTALL_DAEMON"
if [ "$SHOULD_INSTALL_DAEMON" -eq 0 ] && [ "$NON_INTERACTIVE" -eq 0 ] && [ -t 0 ]; then
  printf "Register background auto-start on login (daemon install)? [y/N] "
  read -r ans || ans=""
  case "$ans" in
    y|Y|yes|YES) SHOULD_INSTALL_DAEMON=1 ;;
  esac
fi

if [ "$SHOULD_INSTALL_DAEMON" -eq 1 ]; then
  "$BIN_PATH" daemon install --port "$PORT" --cdp-port "$CDP_PORT" || true
fi

if [ "$HAS_CHROME" -eq 1 ]; then
  "$BIN_PATH" ensure-ready --port "$PORT" --cdp-port "$CDP_PORT" --format text || true
  "$BIN_PATH" doctor --port "$PORT" --cdp-port "$CDP_PORT" || true
else
  echo "Skipping ensure-ready/doctor because Chrome was not detected yet."
fi

cat <<EOF

============================================================
  GemLatch installation complete!
============================================================
Remaining manual steps (first time only):
EOF

if [ "$FUNNEL_READY" -eq 0 ]; then
  cat <<EOF
  1. Install & sign in to Tailscale, then run:
     ./scripts/init-oauth-funnel.sh --port $PORT --mention $MENTION
  2. In Gemini Web (https://gemini.google.com, English US UI -> Preferences -> </> Developer Mode),
     add Custom MCP App (Name = $MENTION, Protocol = Streamable HTTP) and authorize with Owner Code.
EOF
else
  cat <<EOF
  1. In Gemini Web (https://gemini.google.com, English US UI -> Preferences -> </> Developer Mode),
     add Custom MCP App with the URL & Owner Code shown above (Name = $MENTION, Protocol = Streamable HTTP).
EOF
fi

cat <<EOF
  2. Sign in to Google in the opened debug Chrome window (if not already signed in).
  3. Open a NEW conversation in $AGENT and start with @$MENTION or @Gemini.
EOF
