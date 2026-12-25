#!/usr/bin/env bash
# Packages a Linux release tarball (from scripts/package-linux.sh or the releases repo)
# into a Debian/Ubuntu .deb without rebuilding from source.
#   scripts/package-deb.sh [--tarball PATH] [--version VERSION] [--out DIR]
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
VERSION=""
TARBALL=""
OUT_DIR="$ROOT/build"

usage() {
  echo "Usage: scripts/package-deb.sh [--tarball PATH] [--version VERSION] [--out DIR]" >&2
  exit 2
}

while (($#)); do
  case "$1" in
    --tarball) [[ $# -ge 2 ]] || usage; TARBALL="$2"; shift 2 ;;
    --version) [[ $# -ge 2 ]] || usage; VERSION="$2"; shift 2 ;;
    --out)     [[ $# -ge 2 ]] || usage; OUT_DIR="$2"; shift 2 ;;
    -h|--help) usage ;;
    *) usage ;;
  esac
done

command -v dpkg-deb >/dev/null || { echo "dpkg-deb is required to build a .deb package." >&2; exit 1; }
command -v readelf >/dev/null || { echo "readelf (binutils) is required to inspect ELF architecture and glibc requirements." >&2; exit 1; }

HOST_ARCH="$(uname -m)"
[[ "$HOST_ARCH" != arm64 ]] || HOST_ARCH=aarch64
if [[ -n "$TARBALL" && -z "$VERSION" ]]; then
  echo "Pass --version when packaging an explicit --tarball so the .deb version matches the archive." >&2
  exit 2
fi
if [[ -z "$VERSION" ]]; then
  VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' "$ROOT/engine/Cargo.toml" | head -1)"
fi
[[ -n "$VERSION" ]] || { echo "Could not determine version; pass --version." >&2; exit 1; }

if [[ -z "$TARBALL" ]]; then
  TARBALL="$ROOT/build/October-Lantern-linux-$HOST_ARCH.tar.gz"
fi
[[ -f "$TARBALL" ]] || { echo "Missing release tarball: $TARBALL (run scripts/package-linux.sh or pass --tarball)." >&2; exit 1; }

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

UNPACK="$WORK/unpack"
STAGE="$WORK/stage"
mkdir -p "$UNPACK" "$STAGE"
tar -xzf "$TARBALL" -C "$UNPACK"

BINARIES=(october-lantern lantern-engine october-bus)
DATA_FILES=(october-lantern.png LICENSE OCTOBER-BUS-LICENSE OCTOBER-BUS-COMMIT lantern-gnome-extension.zip)
for f in "${BINARIES[@]}" "${DATA_FILES[@]}"; do
  if [[ -L "$UNPACK/$f" || ! -f "$UNPACK/$f" ]]; then
    echo "Release tarball must contain regular file $f (symlinks are not allowed)." >&2
    exit 1
  fi
done

# Determine the Debian architecture from the bundled ELF binaries themselves, not the filename or host.
elf_deb_arch() {
  local machine
  machine="$(LC_ALL=C readelf -h "$1" 2>/dev/null | sed -n 's/^[[:space:]]*Machine:[[:space:]]*//p' | head -1)"
  case "$machine" in
    *"X86-64"*)  echo amd64 ;;
    *"AArch64"*) echo arm64 ;;
    *) echo "Unsupported ELF architecture in $1: ${machine:-unknown}" >&2; return 1 ;;
  esac
}
DEB_ARCH="$(elf_deb_arch "$UNPACK/october-lantern")"
for b in "${BINARIES[@]}"; do
  bin_arch="$(elf_deb_arch "$UNPACK/$b")"
  [[ "$bin_arch" == "$DEB_ARCH" ]] || {
    echo "Architecture mismatch in tarball: $b is $bin_arch, expected $DEB_ARCH" >&2
    exit 1
  }
done

BUNDLE="$STAGE/usr/lib/october-lantern"
install -d -m 755 \
  "$BUNDLE" \
  "$STAGE/usr/bin" \
  "$STAGE/usr/share/applications" \
  "$STAGE/usr/share/pixmaps" \
  "$STAGE/usr/share/doc/october-lantern" \
  "$STAGE/DEBIAN"

for b in "${BINARIES[@]}"; do
  install -m 755 "$UNPACK/$b" "$BUNDLE/$b"
done
for f in "${DATA_FILES[@]}"; do
  install -m 644 "$UNPACK/$f" "$BUNDLE/$f"
done

ln -s ../lib/october-lantern/october-lantern "$STAGE/usr/bin/october-lantern"
install -m 644 "$ROOT/linux/deb/dev.october.lantern.desktop" \
  "$STAGE/usr/share/applications/dev.october.lantern.desktop"
install -m 644 "$UNPACK/october-lantern.png" \
  "$STAGE/usr/share/pixmaps/dev.october.lantern.png"

# Detect the highest GLIBC symbol version required by the bundled ELF binaries.
MAX_GLIBC="$(
  for b in "${BINARIES[@]}"; do
    LC_ALL=C readelf -V "$UNPACK/$b" 2>/dev/null || true
  done | grep -oE 'GLIBC_[0-9]+(\.[0-9]+)+' | sed 's/^GLIBC_//' | sort -Vu | tail -n 1 || true
)"
[[ -n "$MAX_GLIBC" ]] || { echo "Could not detect required GLIBC version from bundled binaries." >&2; exit 1; }
LIBC_DEP="libc6 (>= $MAX_GLIBC)"

cat > "$STAGE/usr/share/doc/october-lantern/copyright" <<'COPYRIGHT'
Format: https://www.debian.org/doc/packaging-manuals/copyright-format/1.0/
Upstream-Name: October Lantern
Source: https://github.com/october-dev/october-lantern

Files: *
Copyright: 2026 October Lantern contributors
License: Apache-2.0
 On Debian and Ubuntu systems, the complete text of the Apache License
 version 2.0 can be found in /usr/share/common-licenses/Apache-2.0.
 The bundled LICENSE and OCTOBER-BUS-LICENSE files are also installed
 under /usr/lib/october-lantern/.
COPYRIGHT
chmod 644 "$STAGE/usr/share/doc/october-lantern/copyright"

CHANGELOG_DATE="$(LC_ALL=C date -Ru)"
cat <<CHANGELOG | gzip -9n > "$STAGE/usr/share/doc/october-lantern/changelog.gz"
october-lantern ($VERSION) unstable; urgency=medium

  * Packaged release v$VERSION from the Linux release tarball.

 -- October Lantern <hey@october.dev>  $CHANGELOG_DATE
CHANGELOG
chmod 644 "$STAGE/usr/share/doc/october-lantern/changelog.gz"

INSTALLED_SIZE="$(du -sk --exclude=DEBIAN "$STAGE" | cut -f1)"

cat > "$STAGE/DEBIAN/control" <<CONTROL
Package: october-lantern
Version: $VERSION
Section: devel
Priority: optional
Architecture: $DEB_ARCH
Maintainer: October Lantern <hey@october.dev>
Homepage: https://lantern.october.dev
Installed-Size: $INSTALLED_SIZE
Depends: $LIBC_DEP, libegl1, libgcc-s1, libgl1, libwayland-client0, libwayland-egl1, libx11-6, libx11-xcb1, libxcursor1, libxi6, libxkbcommon-x11-0, libxrandr2, tmux, xdg-desktop-portal, xdg-desktop-portal-gtk | xdg-desktop-portal-gnome | xdg-desktop-portal-kde | xdg-desktop-portal-lxqt, xdg-utils, xz-utils
Recommends: libsecret-tools
Suggests: gnome-shell-extension-appindicator, pipewire-bin, xwayland
Description: Little light that glows when an AI coding agent needs you
 October Lantern watches local AI coding agents across terminals and
 shows when an agent is working or waiting for your reply, with quick
 chat history and session launching.
CONTROL
chmod 644 "$STAGE/DEBIAN/control"

(cd "$STAGE" && find usr -type f -print0 | LC_ALL=C sort -z | xargs -0 md5sum > DEBIAN/md5sums)
chmod 644 "$STAGE/DEBIAN/md5sums"

mkdir -p "$OUT_DIR"
OUT_DEB="$OUT_DIR/october-lantern_${VERSION}_${DEB_ARCH}.deb"
dpkg-deb --root-owner-group --build "$STAGE" "$OUT_DEB" >/dev/null
(cd "$OUT_DIR" && sha256sum "$(basename "$OUT_DEB")" > "$(basename "$OUT_DEB").sha256")
echo "$OUT_DEB"
