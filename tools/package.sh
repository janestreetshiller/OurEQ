#!/usr/bin/env bash
# Build a self-contained release directory and tarball for one architecture.
#
#   tools/package.sh                 aarch64 from the cross toolchain path
#   tools/package.sh x86_64-unknown-linux-gnu
#
# Output: dist/oureq-<version>-<arch>/ and dist/oureq-<version>-<arch>.tar.gz
# plus a SHA-256 file. The directory holds exactly what install.sh installs.
set -euo pipefail
root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
target=${1:-aarch64-unknown-linux-gnu}
version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$root/Cargo.toml" | head -1)
arch=${target%%-unknown*}
name="oureq-$version-$arch"
dist="$root/dist"
stage="$dist/$name"
binary="$root/target/$target/release/oureq"

cd "$root"
if [ "$target" = "aarch64-unknown-linux-gnu" ]; then
  CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=clang \
  RUSTFLAGS="-Clink-arg=--target=aarch64-linux-gnu \
    -Clink-arg=--sysroot=$HOME/Dependencies/aarch64-sysroot \
    -Clink-arg=-fuse-ld=lld \
    -Clink-arg=-B$(dirname "$(rustc --print target-libdir)")/bin/gcc-ld" \
    cargo build --locked --release --target "$target"
else
  cargo build --locked --release --target "$target"
fi

rm -rf "$stage"
install -d "$stage/plugin/oureq.bar"
install -m755 "$binary" "$stage/oureq"
install -m755 "$root/packaging/oureq-open" "$stage/oureq-open"
install -m755 "$root/packaging/oureq-media" "$stage/oureq-media"
install -m755 "$root/packaging/oureq-ouros" "$stage/oureq-ouros"
install -m755 "$root/packaging/oureq-spotify" "$stage/oureq-spotify"
if [ -n "${OUREQ_ACCOUNT_HELPER:-}" ]; then
  install -m755 "$OUREQ_ACCOUNT_HELPER" "$stage/ouros-spotify-account"
fi
install -m755 "$root/packaging/oureq-volume" "$stage/oureq-volume"
install -m644 "$root/packaging/omarchy-bindings.lua" "$stage/omarchy-bindings.lua"
install -m644 "$root/packaging/oureq.service" "$stage/oureq.service"
install -m644 "$root/packaging/oureq.desktop" "$stage/oureq.desktop"
install -m644 "$root/assets/oureq.png" "$stage/oureq.png"
install -m644 "$root/packaging/install.sh" "$stage/install.sh"
install -m644 "$root/plugin/oureq.bar/"*.qml "$stage/plugin/oureq.bar/"
install -m644 "$root/plugin/oureq.bar/manifest.json" "$stage/plugin/oureq.bar/manifest.json"
cp "$root/README.md" "$stage/README.md"
cp "$root/DESIGN.md" "$stage/DESIGN.md"
chmod 755 "$stage/install.sh"

tar -C "$dist" -czf "$dist/$name.tar.gz" "$name"
(cd "$dist" && sha256sum "$name.tar.gz" >"$name.tar.gz.sha256")
echo "$dist/$name.tar.gz"
