#!/usr/bin/env sh
set -eu

# One-command installer for Mathaka (macOS & Linux)
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/fivetwentythree/mathaka/main/install.sh | sh
#   MATHAKA_NO_SETUP=1 ./install.sh               # install binary only (skip auto-setup)

INSTALL_DIR="${MATHAKA_INSTALL_DIR:-$HOME/.local/bin}"
MATHAKA_REPO="${MATHAKA_REPO:-fivetwentythree/mathaka}"
BIN_NAME="mathaka"
mkdir -p "$INSTALL_DIR"

detect_target() {
  os="$(uname -s)"
  arch="$(uname -m)"
  case "$os" in
    Darwin) os_part="apple-darwin" ;;
    Linux)  os_part="unknown-linux-gnu" ;;
    *)      return 1 ;;
  esac
  case "$arch" in
    arm64|aarch64) arch_part="aarch64" ;;
    x86_64|amd64)  arch_part="x86_64" ;;
    *)             return 1 ;;
  esac
  printf "%s-%s" "$arch_part" "$os_part"
}

installed=0
if [ -n "${MATHAKA_REPO:-}" ] && command -v curl >/dev/null 2>&1; then
  if target="$(detect_target)"; then
    url="https://github.com/${MATHAKA_REPO}/releases/latest/download/${BIN_NAME}-${target}.tar.gz"
    tmp="$(mktemp -d)"
    trap 'rm -rf "$tmp"' EXIT
    echo "Downloading ${url}..."
    if curl -fsSL "$url" -o "$tmp/pkg.tar.gz"; then
      tar -xzf "$tmp/pkg.tar.gz" -C "$tmp"
      install -m 755 "$tmp/$BIN_NAME" "$INSTALL_DIR/$BIN_NAME"
      installed=1
    else
      echo "Prebuilt release not found for $target; falling back to local Cargo build..."
    fi
  fi
fi

if [ "$installed" -eq 0 ]; then
  if ! command -v cargo >/dev/null 2>&1; then
    echo "error: cargo not found. Install Rust via https://rustup.rs and re-run." >&2
    exit 1
  fi
  SCRIPT_DIR="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"
  echo "Building $BIN_NAME in release mode..."
  cargo build --release --manifest-path "$SCRIPT_DIR/Cargo.toml"
  install -m 755 "$SCRIPT_DIR/target/release/$BIN_NAME" "$INSTALL_DIR/$BIN_NAME"
fi

echo "Installed $BIN_NAME to $INSTALL_DIR/$BIN_NAME"

case ":${PATH}:" in
  *":${INSTALL_DIR}:"*) ;;
  *)
    echo ""
    echo "Note: add $INSTALL_DIR to your PATH (e.g. in ~/.zshrc or ~/.bashrc):"
    echo "  export PATH=\"$INSTALL_DIR:\$PATH\""
    ;;
esac

if [ "${MATHAKA_NO_SETUP:-0}" != "1" ]; then
  echo ""
  "$INSTALL_DIR/$BIN_NAME" setup
fi
