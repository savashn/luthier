#!/bin/sh
# Opens the desktop app's AppImage on an X server of its own and checks
# where it took libxkbcommon-x11 from:
#
#     packaging/appimage-smoke.sh <AppImage> system|fallback
#
# `system` expects the machine's copy and no fallback on the library path;
# `fallback` expects the one the image carries, with its own libxkbcommon.
# Either way the window must still be open after ten seconds. It needs
# xvfb-run, and runs the image unpacked, so no FUSE either. CI runs it in a
# container with the library and again after removing it.
set -eu

if [ "${1:-}" = --inside-x ]; then
  app=$2
  expect=$3
  dir=$(mktemp -d)
  mkdir "$dir/root"
  # X11, as on the desktops this is about, even under a Wayland session.
  unset WAYLAND_DISPLAY
  "$app" --appimage-extract-and-run --root "$dir/root" --offline > "$dir/log" 2>&1 &
  sleep 10

  # The app itself, not the runtime that unpacked it and waits for it.
  pid=
  for proc in /proc/[0-9]*; do
    case "$(readlink "$proc/exe" 2> /dev/null || true)" in
    */usr/bin/luthier-desktop) pid=${proc#/proc/} ;;
    esac
  done
  if [ -z "$pid" ]; then
    cat "$dir/log" >&2
    echo "the app is not running ten seconds after it started" >&2
    exit 1
  fi

  status=0
  if tr '\0' '\n' < "/proc/$pid/environ" | grep -q '^LD_LIBRARY_PATH=.*/x11-fallback'; then
    used=fallback
  else
    used=system
  fi
  # What the loader opened, which is what decides.
  x11=$(grep -m 1 'libxkbcommon-x11\.so' "/proc/$pid/maps" | awk '{print $NF}' || true)
  core=$(grep -m 1 'libxkbcommon\.so' "/proc/$pid/maps" | awk '{print $NF}' || true)
  echo "AppRun chose: $used"
  echo "libxkbcommon-x11: ${x11:-not loaded}"
  echo "libxkbcommon: ${core:-not loaded}"
  if [ "$used" != "$expect" ]; then
    echo "expected AppRun to choose $expect" >&2
    status=1
  fi
  case "$expect:$x11:$core" in
  fallback:*/x11-fallback/*:*/x11-fallback/*) ;;
  system:/*:/*)
    case "$x11$core" in
    */x11-fallback/*)
      echo "expected the system's libraries and the image's were loaded" >&2
      status=1
      ;;
    esac
    ;;
  *)
    echo "libxkbcommon-x11 and libxkbcommon did not both come from the $expect copy" >&2
    status=1
    ;;
  esac
  kill "$pid"
  wait || true
  exit "$status"
fi

app=$(readlink -f "$1")
case "${2:-}" in
system | fallback) ;;
*)
  echo "usage: $0 <AppImage> system|fallback" >&2
  exit 2
  ;;
esac
exec xvfb-run -a -s "-screen 0 1280x800x24" sh "$0" --inside-x "$app" "$2"
