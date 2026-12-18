#!/usr/bin/env bash
# Build a self-contained release directory and tarball for this machine's arch.
#
#   tools/package.sh            build and package for uname -m
#
# Output: dist/oureq-<version>-<arch>/ and dist/oureq-<version>-<arch>.tar.gz
# plus a SHA-256 file. The directory holds everything install.sh needs.
set -euo pipefail
root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$root/Cargo.toml" | head -1)
arch=${1:-$(uname -m)}
host_arch=$(uname -m)
if [ "$arch" != "$host_arch" ]; then
  echo "package.sh builds natively; run it on a $arch machine (this host is $host_arch)." >&2
  exit 2
fi
case "$arch" in
  x86_64|aarch64) ;;
  *) echo "package.sh: unsupported architecture $arch" >&2; exit 2 ;;
esac

cd "$root"
cargo build --locked --release
binary="$root/target/release/oureq"
test -x "$binary"

dist="$root/dist"
name="oureq-$version-$arch"
stage="$dist/$name"
rm -rf -- "$stage"
mkdir -p "$stage/bin" "$stage/share/ouros/audio/oureq.bar" "$dist"

install -m755 "$binary" "$stage/bin/oureq"
for file in setup.py ouros-audio omarchy-bindings.lua oureq.service; do
  install -m644 "$root/packaging/$file" "$stage/share/ouros/audio/$file"
done
chmod 755 "$stage/share/ouros/audio/ouros-audio"
install -m644 "$root/assets/IBMPlexSans-LICENSE.txt" "$stage/share/ouros/audio/IBMPlexSans-LICENSE.txt"
for file in manifest.json Bar.qml SpeakerIcon.qml; do
  install -m644 "$root/$file" "$stage/share/ouros/audio/oureq.bar/$file"
done
install -m755 "$root/install.sh" "$stage/install.sh"
install -m755 "$root/uninstall.sh" "$stage/uninstall.sh"
install -m755 "$root/uninstall.sh" "$stage/share/ouros/audio/uninstall.sh"
install -m644 "$root/README.md" "$root/LICENSE" "$root/DESIGN.md" "$stage/"

tar -C "$dist" -czf "$dist/$name.tar.gz" "$name"
(cd "$dist" && sha256sum "$name.tar.gz" >"$name.tar.gz.sha256")
echo "$dist/$name.tar.gz"
