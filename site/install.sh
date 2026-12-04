#!/bin/sh
# Install nib: curl -fsSL https://nib.click/install.sh | sh
# Puts the binary in ~/.local/bin (override with NIB_INSTALL_DIR). Pin a version with NIB_VERSION=v0.1.0.
set -eu

repo="franktheglock/nib"
dir="${NIB_INSTALL_DIR:-$HOME/.local/bin}"

os=$(uname -s)
arch=$(uname -m)
case "$os" in
  Linux)
    case "$arch" in
      x86_64|amd64) target=x86_64-unknown-linux-musl ;;
      aarch64|arm64) target=aarch64-unknown-linux-musl ;;
      armv7*|armv6*|armhf) target=armv7-unknown-linux-musleabihf ;;
      *) echo "nib: no Linux build for $arch. Build from source: cargo install --git https://github.com/$repo" >&2; exit 1 ;;
    esac ;;
  Darwin)
    case "$arch" in
      arm64|aarch64) target=aarch64-apple-darwin ;;
      x86_64) target=x86_64-apple-darwin ;;
      *) echo "nib: no macOS build for $arch" >&2; exit 1 ;;
    esac ;;
  *) echo "nib: no build for $os. On Windows, run in PowerShell: irm https://nib.click/install.ps1 | iex" >&2; exit 1 ;;
esac

# A 64-bit kernel can run a 32-bit userland (common on Raspberry Pi OS): match the userland.
if [ "$target" = aarch64-unknown-linux-musl ] && command -v getconf >/dev/null 2>&1 && [ "$(getconf LONG_BIT)" = 32 ]; then
  target=armv7-unknown-linux-musleabihf
fi

if [ -n "${NIB_VERSION:-}" ]; then
  url="https://github.com/$repo/releases/download/$NIB_VERSION/nib-$target.tar.gz"
else
  url="https://github.com/$repo/releases/latest/download/nib-$target.tar.gz"
fi

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
echo "Downloading nib for $target..."
if command -v curl >/dev/null 2>&1; then
  curl -fsSL "$url" -o "$tmp/nib.tar.gz"
elif command -v wget >/dev/null 2>&1; then
  wget -qO "$tmp/nib.tar.gz" "$url"
else
  echo "nib: needs curl or wget" >&2; exit 1
fi
tar -xzf "$tmp/nib.tar.gz" -C "$tmp"
mkdir -p "$dir"
mv "$tmp/nib" "$dir/nib"
chmod +x "$dir/nib"
echo "Installed nib to $dir/nib"

case ":$PATH:" in
  *":$dir:"*) echo "Run 'nib' in a project folder to start." ;;
  *)
    echo
    echo "$dir is not on your PATH. Add it with:"
    echo "  echo 'export PATH=\"$dir:\$PATH\"' >> ~/.profile && . ~/.profile"
    ;;
esac
