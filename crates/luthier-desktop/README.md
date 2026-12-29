# luthier-desktop

A desktop front end for Luthier, written with [Slint](https://slint.dev). It
searches and filters the package lists, lists what is installed, shows a
package's details and picture, and installs or removes packages in the plugin
formats you tick, after showing what that does and asking.

It is a separate binary and a separate package. Installing `luthier` never
brings it in, and `cargo build` and `cargo test` without `-p luthier-desktop`
skip it.

## Running

```console
cargo run -p luthier-desktop -- --root /tmp/luthier-test
```

`--root` and `--offline` mean what they mean for `luthier`. Without
`--root` the window works on the real installation, as `luthier` does.

Installed, it is the `luthier-desktop` package; `luthier` is the command line
alone, which the app depends on. On NixOS, run it from the development shell: winit, softbuffer and the text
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

It is drawn in software, so there is no OpenGL to find. The pages are in a
sidebar, which keeps only its icons below 1080 pixels wide. Below 680, as in a
niri column, they go across the top, and the list and the details stack
instead of sitting side by side. Light or dark follows the desktop.

## Keyboard

Everything can be done from the keyboard; the mouse is optional.

| Keys | Does |
|---|---|
| `/`, `Ctrl+F` | Search |
| `Ctrl+H`, `Ctrl+L` | The page to the left, to the right (wraps round) |
| `Ctrl+1` … `Ctrl+4` | The Discover, Installed, Updates and Settings pages |
| `↓`, `Enter`, `Tab` | From the search field to the list |
| `j` `k`, `↑` `↓` | Move in the list; scroll the details |
| `PgUp` `PgDn`, `u` `d` | A page at a time |
| `Home` `End`, `g` `G` | First, last |
| `Enter`, `→`, `l` | Details of the selected package |
| `Esc`, `←`, `h` | Back; in the search field, clear it |
| `i` | Install the selected package, apply the formats ticked, reinstall it or keep it (below) |
| `x`, `Delete` | Remove it |
| `u`, `Shift+U` | On Updates: upgrade the selected package; upgrade everything |
| `Shift+A` | On Installed: remove what nothing needs (`autoremove`) |
| `1` `2` `3` | In the details: tick CLAP, VST3, LV2 |
| `o` | Open the package's website, or the first page it names, in the browser |
| `Enter` / `y`, `Esc` / `n` | Confirm or cancel what is about to be done |
| `j` `k`, `↑` `↓`, `PgUp` `PgDn` | In a confirmation or the list of keys: scroll what is longer than the window |
| `Alt+C` `Alt+V` `Alt+L` `Alt+B` | Filter by CLAP, VST3, LV2, library |
| `Alt+G`, `Alt+K` | Next category, next kind |
| `Alt+I` | Installed, not installed, or both |
| `Alt+0` | Clear the filters |
| `Ctrl+R`, `F5` | Update the package lists (`luthier update`) |
| `Ctrl+U` | Upgrade Luthier, when a new one is out and this is the AppImage |
| `Ctrl+Q` | Quit; while an install, removal or upgrade runs, asks first |
| `F1`, `?` | The list of keys |

Letters are commands only in the list and the details. In the search field
they are text, and only `Ctrl` shortcuts and function keys act.

The keyboard map is tested headless (`cargo test -p luthier-desktop`): the tests
press keys and check where the keyboard ends up, with no display. They do need
a font, and fontconfig to find it: some click on what the window laid out, and
without one text takes no room. `nix/desktop.nix` gives its sandbox both.

## How it is built

- `ui/app.slint` draws the window and maps keys. It decides nothing about
  packages. Its colours and icons are in `ui/theme.slint` and `ui/icons/`,
  its buttons, fields and lists of choices in `ui/widgets.slint`. The
  software renderer draws no shadows and clips to rectangles only, so depth
  is a border and a shade.
- `src/main.rs` turns what luthier-core returns into rows and fields.
- `src/browser.rs` opens a page with `xdg-open`, or what stands in for it, in
  the environment the app was started from: the Nix package and the AppImage
  add libraries to the app's that a browser must not load.
- `src/worker.rs` runs luthier-core on threads of its own, each with a tokio
  runtime, so the window never waits on it, nor a search on a download; only
  the look at the lists when the window opens comes before the first list. Each
  request builds a fresh `Session`, because a session is one command: it
  keeps the index it read, and a window stays open for hours. Requests that queue while one runs are
  collapsed to the newest of each kind, and the window drops any answer that
  is older than what it last asked for.

## Licence

Slint is available under GPL-3.0-only, so this binary is distributed under
GPL-3.0. The crates it calls, `luthier-core` and `luthier-manifest`, stay
LGPL-2.1-or-later; their "or later" is what lets them combine with it.
`deny.toml` allows GPL-3.0 for this crate and Slint's alone.

## Pages

- **Discover**: every package, narrowed by the query and the filters. The
  query also matches tags, which a package's details list, so a word such as
  `drums` or `synth` finds packages of that kind.
- **Installed**: what is installed; `Shift+A` removes what nothing needs.
- **Updates**: what `luthier outdated` lists; `u` upgrades one, `Shift+U` all.
  The number on its tab is how many `Shift+U` would move, so a pinned package
  is listed and not counted. It is counted once the package lists were looked
  at when the window opens, after each refresh of them and after each job.
- **Settings**: where each part lives (cache, libraries, plugins, or one
  format alone), and the formats installed when none is chosen. A form: `Tab`
  moves between fields, `Enter` in a path sets it.

## A new Luthier

Once it starts, the window asks whether a newer Luthier is out, as `luthier
update` does, and says so above the status line. The AppImage upgrades
itself: `Ctrl+U` or the button shows what it downloads and replaces, and
once confirmed puts the new AppImage where the old one is, after trying it.
The new version runs from the next start. A .deb or .rpm is upgraded by
`luthier upgrade --self` in a terminal, where sudo can ask for a password,
and takes the app along; one from Nix or built from source is left to what
installed it.

## Links

A package's website, source code and manual open in the browser, from the
buttons in its details. The addresses come from the package lists, so only
`http` and `https` ones are offered: any other kind could open a file or start
a program. The details also spell every address out, those of another kind
included, to read or copy.

## Confirmations

Installing, removing and upgrading show what they will do and ask first. A
plan longer than the window scrolls, with the mouse or the keys above, and
the title and the buttons stay in view.

Upgrading and removing what nothing needs carry out the plan that was shown,
not one worked out again after the answer: a package installed, or left
unneeded, while you read it is not touched, and one another command removed
meanwhile is said to be gone.

## Installing again

With a package installed in the formats ticked, the button and `i` depend on
how it came to be installed:

- **Reinstall**, for one installed by name, is `luthier install --force`: it
  places the package and what it needs again, which puts back any of their
  files that were changed or deleted, and takes the newest release, as an
  install does. The confirmation lists the files that differ from what was
  installed, since what was changed in them is lost.
- **Keep**, for one installed as a dependency, records it as asked for by
  name, so removing what nothing needs leaves it when the package that
  brought it goes. Nothing is downloaded or placed, so nothing is asked; the
  status line says it was done.

## Quitting

`Ctrl+Q` and the window's close button quit at once, unless an install,
removal or upgrade is under way: then they ask first. Quitting stops it. What it finished
stays installed; a package it was in the middle of placing is rolled back by
Luthier's next install or upgrade, from the window or the command line, and
a download it stopped resumes then. If the job finishes while the question
is open, the question closes.

## Formats

The details tick what the package is installed in, or for one not installed
everything it offers. Install takes what is ticked; with the package
installed, unticking a format and pressing `i` removes just that format, and
ticking one more installs it again in the new set. The choice is kept, so an
upgrade does not bring back what was taken away. Every format ticked is no
choice at all: the package keeps getting whatever it offers.

## Not yet

- Progress shows the download only, and a run cannot be cancelled from the
  window, only interrupted by quitting (above).
- `export`, `import`, `pin` and `verify` are the command line's.
- Building a session is repeated from the `luthier` crate; it belongs in
  `luthier_core::api`.
- Packaging: no Flatpak yet. A Flatpak must share the host's
  Luthier data directories, or it would manage the same plugin directories
  with a state file of its own.
- Following the desktop's light or dark preference has not been checked on
  every desktop.
