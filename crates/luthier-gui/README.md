# luthier-gui (prototype)

A desktop front end for Luthier, written with [Slint](https://slint.dev). It
is read-only for now: search the package lists, list what is installed, and
read a package's details. Installing and removing stay in the CLI until the
prototype has been tried.

It is a separate binary and a separate package. Installing `luthier` never
brings it in, and `cargo build` and `cargo test` without `-p luthier-gui`
skip it.

## Running

```console
cargo run -p luthier-gui -- --root /tmp/luthier-test
```

`--root` and `--offline` mean what they mean for `luthier`. Without
`--root` the window reads the real installation, which is safe while it
cannot change anything.

On NixOS, run it from the development shell: winit, softbuffer and the text
layout open Wayland, X11, xkbcommon and fontconfig at run time, and the shell
puts them on `LD_LIBRARY_PATH`. After `flake.nix` changes, renew the shell with
`direnv exec . true` outside the sandbox.

## Where it runs

The window draws no title bar and no close button of its own. winit asks the
compositor for server-side decorations, so:

- niri (with `prefer-no-csd`), Hyprland and Sway draw none;
- KDE draws its own title bar;
- GNOME, which offers no server-side decorations, gets the one winit draws;
- on X11 the window manager decides, as for any X11 window.

It is drawn in software, so there is no OpenGL to find. Below 680 pixels wide,
as in a niri column, the list and the details stack instead of sitting side by
side.

## Keyboard

Everything can be done from the keyboard; the mouse is optional.

| Keys | Does |
|---|---|
| `/`, `Ctrl+F` | Search |
| `Ctrl+1`, `Ctrl+2` | The Search and Installed pages |
| `↓`, `Enter`, `Tab` | From the search field to the list |
| `j` `k`, `↑` `↓` | Move in the list; scroll the details |
| `PgUp` `PgDn`, `u` `d` | A page at a time |
| `Home` `End`, `g` `G` | First, last |
| `Enter`, `→`, `l` | Details of the selected package |
| `Esc`, `←`, `h` | Back; in the search field, clear it |
| `Ctrl+R`, `F5` | Update the package lists (`luthier update`) |
| `Ctrl+Q` | Quit |
| `F1`, `?` | The list of keys |

Letters are commands only in the list and the details. In the search field
they are text, and only `Ctrl` shortcuts and function keys act.

The keyboard map is tested headless (`cargo test -p luthier-gui`): the tests
press keys and check where the keyboard ends up, with no display.

## How it is built

- `ui/app.slint` draws and maps keys. It decides nothing about packages.
- `src/main.rs` turns what luthier-core returns into rows and fields.
- `src/worker.rs` runs luthier-core on a thread of its own with a tokio
  runtime, so the window never waits on it. Each request builds a fresh
  `Session`, because a session is one command: it keeps the index it read,
  and a window stays open for hours. Requests that queue while one runs are
  collapsed to the newest of each kind, and the window drops any answer that
  is older than what it last asked for.

## Licence

Slint is available under GPL-3.0-only, so this binary is distributed under
GPL-3.0. The crates it calls, `luthier-core` and `luthier-manifest`, stay
LGPL-2.1-or-later; their "or later" is what lets them combine with it.
`deny.toml` allows GPL-3.0 for this crate and Slint's alone.

## Not yet

- Install, upgrade and remove: plan, confirm, run, with progress. Core needs
  an observer for progress beyond bytes, and a defined point after which a
  run cannot be cancelled.
- Building a session is repeated from `luthier-cli`; it belongs in
  `luthier_core::api`.
- Packaging: no .deb, .rpm or Flatpak yet. A Flatpak must share the host's
  Luthier data directories, or it would manage the same plugin directories
  with a state file of its own.
- Following the desktop's light or dark preference has not been checked on
  every desktop.
