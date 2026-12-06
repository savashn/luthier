#!/bin/sh
# Makes the desktop app's AppImage from a built binary, run from the
# repository root:
#
#     packaging/appimage.sh <desktop-binary> <target>
#
# <target> is the binary's Rust target triple; its first part, x86_64 or
# aarch64, names the file, luthier-desktop-<arch>-linux.AppImage, written in
# the repository root, where .gitignore keeps it out of commits. The release
# workflow runs it beside package.sh; CI runs it on every change, on a debug
# build, so a broken AppDir shows up there rather than on a tag.
#
# An AppImage is a runtime, an ELF that mounts what follows it, with a
# SquashFS image of a directory appended. That is all this builds, with
# mksquashfs (squashfs-tools), rather than through appimagetool or
# linuxdeploy: both download the same runtime as this and add nothing the app
# needs. The app is the window alone. The command line is in the tarball,
# the .deb and the .rpm, and an AppImage would put it nowhere on PATH.
#
# No library is bundled. The window opens Wayland or X11, xkbcommon and
# fontconfig at run time (nfpm-desktop.yaml lists them), and every desktop
# that can show it has them: they are what the display server and every
# toolkit already need. It is built against glibc, so it runs where glibc is
# at least as new as where it was built, which is why the release builds it
# on Ubuntu 22.04.
set -eu

binary=$1
target=$2
[ -f packaging/io.github.savashn.Luthier.desktop ] || {
  echo "run this from the repository root" >&2
  exit 1
}
arch=${target%%-*}
case "$arch" in
x86_64 | aarch64) ;;
*)
  echo "no AppImage for $arch" >&2
  exit 1
  ;;
esac
command -v mksquashfs > /dev/null || {
  echo "mksquashfs is missing; it is in squashfs-tools" >&2
  exit 1
}
name="luthier-desktop-$arch-linux.AppImage"
app_id=io.github.savashn.Luthier

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# The runtime is AppImage's own static build, which needs no libfuse2 on the
# machine it runs on. It is published only as a continuous release, so no
# SHA-256 could be pinned for long; its signature is checked instead, against
# the key in appimage-runtime-key.asc (fingerprint
# 570C77ACEA40C0F1B758902CBF96CCA56490F695, the one upstream's
# signing-pubkey.asc holds). It is the target's runtime, not this machine's.
runtime_url="https://github.com/AppImage/type2-runtime/releases/download/continuous/runtime-$arch"
curl -fsSL --retry 3 -o "$work/runtime" "$runtime_url"
curl -fsSL --retry 3 -o "$work/runtime.sig" "$runtime_url.sig"
gpg --dearmor < packaging/appimage-runtime-key.asc > "$work/key.gpg"
gpgv --keyring "$work/key.gpg" "$work/runtime.sig" "$work/runtime" 2> "$work/gpgv.log" || {
  cat "$work/gpgv.log" >&2
  echo "runtime-$arch is not signed by the AppImage runtime's key" >&2
  exit 1
}

# The AppDir: the files the .deb puts under /usr, at the same paths, and at
# its top the three an AppImage is read by: AppRun, which the runtime starts;
# the menu entry, which integration tools copy; and the icon, also as
# .DirIcon for file managers.
appdir="$work/AppDir"
mkdir -p "$appdir/usr/bin" "$appdir/usr/share/applications" \
  "$appdir/usr/share/icons/hicolor/scalable/apps" "$appdir/usr/share/doc/luthier-desktop"
cp "$binary" "$appdir/usr/bin/luthier-desktop"
chmod 0755 "$appdir/usr/bin/luthier-desktop"
cp "packaging/$app_id.desktop" "$appdir/usr/share/applications/"
cp "packaging/$app_id.svg" "$appdir/usr/share/icons/hicolor/scalable/apps/"
cp crates/luthier-desktop/LICENSE "$appdir/usr/share/doc/luthier-desktop/LICENSE"
ln -s "usr/share/applications/$app_id.desktop" "$appdir/$app_id.desktop"
ln -s "usr/share/icons/hicolor/scalable/apps/$app_id.svg" "$appdir/$app_id.svg"
ln -s "$app_id.svg" "$appdir/.DirIcon"
# A link, not a script: nothing needs setting up, since nothing is bundled.
ln -s usr/bin/luthier-desktop "$appdir/AppRun"

# Readable by everyone, owned by root and dated at the epoch, so the image
# depends on its files alone and not on the umask it was built under: a
# directory left 0700 is unreadable to the user who mounts it.
chmod -R u=rwX,go=rX "$appdir"
# zstd is what the runtime reads fastest, and appimagetool's default.
mksquashfs "$appdir" "$work/payload.squashfs" -root-owned -noappend \
  -comp zstd -all-time 0 -mkfs-time 0 -quiet > /dev/null
cat "$work/runtime" "$work/payload.squashfs" > "$name"
chmod 0755 "$name"

sha256sum "$name"
