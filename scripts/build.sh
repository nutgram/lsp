#!/usr/bin/env bash
# Builds the release binary and copies it to dist/<os>-<arch>/.
set -euo pipefail
cd "$(dirname "$0")/.."

cargo build --release

case "$(uname -s)" in
  Linux*) os=linux ;;
  Darwin*) os=darwin ;;
  MINGW*|MSYS*|CYGWIN*) os=win32 ;;
  *) os=unknown ;;
esac
case "$(uname -m)" in
  x86_64|amd64) arch=x64 ;;
  arm64|aarch64) arch=arm64 ;;
  *) arch=$(uname -m) ;;
esac
bin=nutgram-lsp
[ "$os" = win32 ] && bin=nutgram-lsp.exe

mkdir -p "dist/$os-$arch"
cp "target/release/$bin" "dist/$os-$arch/$bin"
echo "Built dist/$os-$arch/$bin"

