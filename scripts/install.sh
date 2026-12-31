#!/usr/bin/env bash
# Per-user installer for Flint headless runtime (flint-daemon + flint CLI)
# on Linux and macOS. Installs into ~/.local/bin without requiring root.
#
# Usage (from an extracted release bundle):
#   ./install.sh
#
# Usage (custom install prefix or uninstall):
#   ./install.sh --prefix "$HOME/.local"
#   ./install.sh --uninstall

set -euo pipefail

PREFIX="${FLINT_INSTALL_PREFIX:-$HOME/.local}"
UNINSTALL=0

while [ $# -gt 0 ]; do
  case "$1" in
    --prefix)
      PREFIX="${2:-}"
      shift 2
      ;;
    --uninstall)
      UNINSTALL=1
      shift
      ;;
    -h|--help)
      sed -n '2,10p' "$0" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    *)
      echo "Unknown option: $1" >&2
      exit 2
      ;;
  esac
done

if [ -z "$PREFIX" ]; then
  echo "Install prefix must not be empty." >&2
  exit 2
fi

BIN_DIR="$PREFIX/bin"

if [ "$UNINSTALL" -eq 1 ]; then
  if [ -x "$BIN_DIR/flint" ]; then
    "$BIN_DIR/flint" daemon-stop >/dev/null 2>&1 || true
  fi
  rm -f "$BIN_DIR/flint" "$BIN_DIR/flint-daemon"
  echo "Removed flint and flint-daemon from $BIN_DIR."
  echo "Your conversation history and settings (~/.flint) were preserved."
  exit 0
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
if [ -x "$SCRIPT_DIR/bin/flint" ] && [ -x "$SCRIPT_DIR/bin/flint-daemon" ]; then
  SRC_BIN="$SCRIPT_DIR/bin"
elif [ -x "$SCRIPT_DIR/../target/release/flint" ] && [ -x "$SCRIPT_DIR/../target/release/flint-daemon" ]; then
  SRC_BIN="$SCRIPT_DIR/../target/release"
else
  echo "Could not locate flint and flint-daemon binaries next to install.sh." >&2
  echo "Extract a Flint-v*-cli.tar.gz bundle and run ./install.sh from inside it." >&2
  exit 1
fi

mkdir -p "$BIN_DIR"

# Gracefully stop a previously installed daemon from the same bin directory.
if [ -x "$BIN_DIR/flint" ]; then
  "$BIN_DIR/flint" daemon-stop >/dev/null 2>&1 || true
fi

install -m 0755 "$SRC_BIN/flint" "$BIN_DIR/flint"
install -m 0755 "$SRC_BIN/flint-daemon" "$BIN_DIR/flint-daemon"

echo "Installed Flint runtime to:"
echo "  $BIN_DIR/flint"
echo "  $BIN_DIR/flint-daemon"

case ":${PATH:-}:" in
  *":$BIN_DIR:"*)
    echo "Verified: $BIN_DIR is already in PATH."
    ;;
  *)
    echo ""
    echo "Add the following line to your shell profile (~/.bashrc or ~/.zshrc):"
    echo "  export PATH=\"$BIN_DIR:\$PATH\""
    ;;
esac

echo ""
echo "Verify installation with: $BIN_DIR/flint status"
