#!/usr/bin/env bash
set -euo pipefail

echo "=== GlassPress Ubuntu Build Script ==="

# 1. Install system dependencies required by Tauri v2 + WebKit2GTK + rfd (GTK3)
sudo apt-get update
sudo apt-get install -y \
  build-essential \
  curl \
  wget \
  file \
  pkg-config \
  libssl-dev \
  libwebkit2gtk-4.1-dev \
  libgtk-3-dev \
  libayatana-appindicator3-dev \
  librsvg2-dev \
  libglib2.0-dev \
  libjavascriptcoregtk-4.1-dev \
  libsoup-3.0-dev \
  patchelf

# 2. Ensure Rust toolchain is installed
if ! command -v cargo >/dev/null 2>&1; then
  echo "Installing Rust toolchain..."
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
  source "$HOME/.cargo/env"
fi

# 3. Ensure Tauri CLI v2 is installed
if ! command -v cargo-tauri >/dev/null 2>&1; then
  echo "Installing Tauri CLI v2..."
  cargo install tauri-cli --version "^2" --locked
fi

# 4. Run tests and build .deb + .AppImage bundles
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$SCRIPT_DIR/src-tauri"

echo "Running unit tests..."
cargo test --lib

echo "Building Ubuntu .deb and .AppImage packages..."
cargo tauri build --bundles deb,appimage

echo ""
echo "=== DONE! Packages created at: ==="
ls -lh "$SCRIPT_DIR/src-tauri/target/release/bundle/deb/"*.deb 2>/dev/null || true
ls -lh "$SCRIPT_DIR/src-tauri/target/release/bundle/appimage/"*.AppImage 2>/dev/null || true
echo ""
echo "To install the .deb package on Ubuntu:"
echo "  sudo dpkg -i src-tauri/target/release/bundle/deb/GlassPress_*.deb"
echo "  sudo apt-get install -f -y"
