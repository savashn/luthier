#!/bin/sh
# Makes the desktop app's AppImage from a built binary, run from the
# repository root:
#
#     packaging/appimage.sh <desktop-binary> <arch>
#
# <arch>, x86_64 or aarch64, is the binary's architecture. It picks the
# runtime and names the file, luthier-desktop-<arch>-linux.AppImage, written
# in the repository root, where .gitignore keeps it out of commits. The release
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
# The window opens Wayland or X11, xkbcommon and fontconfig at run time
# (nfpm-desktop.yaml lists them), and nearly every desktop that can show it
# has them: they are what the display server and every toolkit already
# need. The exception is libxkbcommon-x11, which X11 needs and an X11
# desktop can lack, so the image carries it, with the libxkbcommon and
# libxcb-xkb it goes with, taken from this machine, which must have them
# (Debian and Ubuntu: libxkbcommon-x11-0); appimage-AppRun uses them only
# where the system has none, and says why. Nothing else is bundled. It is
# built against glibc, so it runs where glibc is at least as new as where it
# was built, which is why the release builds it on Ubuntu 22.04.
set -eu

binary=$1
arch=$2
[ -f packaging/io.github.savashn.Luthier.desktop ] || {
  echo "run this from the repository root" >&2
  exit 1
}
# The runtime's ELF machine, checked below: 62 is x86-64, 183 AArch64.
case "$arch" in
# ldconfig's name for it: the libraries bundled must be this one's.
x86_64)
  elf_machine=62
  ld_arch=x86-64
  ;;
aarch64)
  elf_machine=183
  ld_arch=AArch64
  ;;
*)
  echo "no AppImage for $arch" >&2
  exit 1
  ;;
esac
# ldconfig is in sbin, which a user's PATH may leave out.
PATH="$PATH:/usr/sbin:/sbin"
# Up front, so a missing gpgv reads as a missing tool and not as a runtime
# whose signature failed.
for tool in curl:curl gpg:gnupg gpgv:gpgv mksquashfs:squashfs-tools ldconfig:libc-bin; do
  command -v "${tool%%:*}" > /dev/null || {
    echo "${tool%%:*} is missing; it is in ${tool#*:}" >&2
    exit 1
  }
done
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
# Every runtime upstream has published carries a good signature, those for the
# other architecture and older builds alike, so the signature alone does not
# say this is the one asked for. The architecture is checked here; which build
# it is goes into the log, and the workflows run the AppImage before they keep
# it.
is_elf_for_arch() {
  [ "$(head -c 4 "$1" | od -An -c | tr -d ' ')" = '177ELF' ] &&
    [ "$(od -An -tu2 -j18 -N2 "$1" | tr -d ' ')" = "$elf_machine" ]
}
is_elf_for_arch "$work/runtime" || {
  echo "runtime-$arch is not an ELF executable for $arch" >&2
  exit 1
}
printf 'runtime: %s\n' "$(sha256sum "$work/runtime" | cut -d' ' -f1)"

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
# The runtime links libfuse (LGPL-2.1) and more statically, so the image
# carries their notice and the LGPL-2.1's text, which is the repository's own
# LICENSE. `--appimage-help` prints the runtime's list.
cp packaging/appimage-NOTICE "$appdir/usr/share/doc/luthier-desktop/APPIMAGE-NOTICE"
cp LICENSE "$appdir/usr/share/doc/luthier-desktop/LGPL-2.1"

# The X11 fallback, by soname, resolved through this machine's loader as
# the app would be, and copied as files rather than links. Each comes with
# its distribution's copyright file where there is one, as the notice says.
fallback="$appdir/usr/lib/x11-fallback"
mkdir -p "$fallback" "$appdir/usr/share/doc/luthier-desktop/x11-fallback"
for soname in libxkbcommon.so.0 libxkbcommon-x11.so.0 libxcb-xkb.so.1; do
  pattern=$(printf '%s' "$soname" | sed 's/\./\\./g')
  path=$(ldconfig -p | sed -n "s|^[[:space:]]*$pattern (libc6,${ld_arch}[^)]*) => ||p" | head -n 1)
  if [ -z "$path" ] || [ ! -f "$path" ]; then
    echo "$soname for $arch is missing; on Debian and Ubuntu it is in libxkbcommon-x11-0" >&2
    exit 1
  fi
  cp -L "$path" "$fallback/$soname"
  is_elf_for_arch "$fallback/$soname" || {
    echo "$path is not a library for $arch" >&2
    exit 1
  }
  # By the file the link names: with /lib merged into /usr, dpkg knows the
  # library by one spelling only.
  if command -v dpkg > /dev/null && package=$(dpkg -S "$(readlink -f "$path")" 2> /dev/null); then
    package=${package%%:*}
    copyright="/usr/share/doc/$package/copyright"
    if [ -f "$copyright" ]; then
      cp "$copyright" "$appdir/usr/share/doc/luthier-desktop/x11-fallback/$package.copyright"
    fi
  fi
done
ln -s "usr/share/applications/$app_id.desktop" "$appdir/$app_id.desktop"
ln -s "usr/share/icons/hicolor/scalable/apps/$app_id.svg" "$appdir/$app_id.svg"
ln -s "$app_id.svg" "$appdir/.DirIcon"
cp packaging/appimage-AppRun "$appdir/AppRun"
chmod 0755 "$appdir/AppRun"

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
