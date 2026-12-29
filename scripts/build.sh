#!/bin/sh
# Build Beacon-RS static musl binary and ASUSTOR App Central package (.apk).
#
# Usage:
#   scripts/build.sh                # static arm64 musl binary + .apk
#   scripts/build.sh --arch amd64   # Intel ASUSTOR models
#   scripts/build.sh --check        # fmt, clippy (-D warnings), test only
set -eu

repo=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$repo"

version=$(tr -d ' \t\n\r' < VERSION)
arch=arm64
check_only=0

while [ $# -gt 0 ]; do
  case "$1" in
    --arch)    arch=$2; shift 2 ;;
    --version) version=$2; shift 2 ;;
    --check)   check_only=1; shift ;;
    -h|--help) sed -n '2,8p' "$0"; exit 0 ;;
    *) echo "unknown option: $1" >&2; exit 2 ;;
  esac
done

case "$arch" in
  arm64) target=aarch64-unknown-linux-musl ;;
  amd64) target=x86_64-unknown-linux-musl ;;
  *) echo "unsupported arch: $arch (expected arm64 or amd64)" >&2; exit 2 ;;
esac

echo "==> Checking"
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

[ "$check_only" -eq 1 ] && { echo "==> Checks passed"; exit 0; }

dist="$repo/dist"
stage="$dist/pkgroot"
rm -rf "$stage"
mkdir -p "$stage/CONTROL" "$dist"

echo "==> Cross-compiling beacon $version ($target)"
cargo zigbuild --release --target "$target" -p beacon
cp "target/$target/release/beacon" "$stage/beacon"

echo "==> Building host packaging tools"
cargo build --release -p mkicon -p mkapkg

echo "==> Staging package tree"
cp -R packaging/apkg/CONTROL/. "$stage/CONTROL/"
cp scripts/beaconctl.sh "$stage/"
cp beacon.example.toml "$stage/"

echo "==> Generating icon"
./target/release/mkicon "$stage/CONTROL/icon.png" 256

apkg="$dist/Beacon_${version}_${arch}.apk"
echo "==> Assembling $apkg"
./target/release/mkapkg -root "$stage" -out "$apkg" -version "$version" -arch "$arch"

size=$(wc -c < "$apkg")
echo "==> Done: $apkg ($((size / 1024)) KiB)"
echo "    Install on the NAS: App Central > Manual Install > Browse to this .apk > Upload."
