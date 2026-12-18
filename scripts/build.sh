#!/usr/bin/env bash
# Builds the release binary and copies it where the editor clients expect it.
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

mkdir -p "dist/$os-$arch" "clients/vscode/server/$os-$arch"
cp "target/release/$bin" "dist/$os-$arch/$bin"
cp "target/release/$bin" "clients/vscode/server/$os-$arch/$bin"
echo "Built dist/$os-$arch/$bin"

if [ "${1:-}" = "--clients" ]; then
  (cd clients/vscode && npm install --no-audit --no-fund && npm run compile && npm run package)
  echo "VS Code extension: $(ls clients/vscode/*.vsix)"
  if [ -x clients/jetbrains/gradlew ]; then
    (cd clients/jetbrains && ./gradlew buildPlugin ${LOCAL_IDE:+-PlocalIde=$LOCAL_IDE})
    echo "JetBrains plugin: $(ls clients/jetbrains/build/distributions/*.zip)"
  fi
fi
