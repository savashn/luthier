# <img src="assets/wordmark.svg" alt="Luthier" width="320">

A DAW-agnostic package manager for Linux audio software, with a command line
and a desktop app. Provides CLAP, VST3 and LV2 plugins and sample libraries.

<a href="https://github.com/open-audio-stack"><img src="https://raw.githubusercontent.com/open-audio-stack/open-audio-stack-registry/refs/heads/main/src/assets/powered-by-open-audio-stack.svg" alt="Powered by Open Audio Stack"></a>

Linux audio plugins are scattered across GitHub releases, GitLab, vendor sites
and distribution repositories, in a handful of archive formats and several
plugin formats. Installing one usually means finding the project, finding the
release, downloading an archive, working out which directory each format
belongs in, and copying files by hand. Luthier replaces that with:

```console
$ luthier search synth
ID           NAME              VERSION  CATEGORY    TAGS
dexed        Dexed             1.0.1    instrument  synthesizer, fm
surge        Surge XT          1.3.4    instrument  synthesizer

$ luthier install surge
$ luthier list
$ luthier remove surge
```

Plugins land in `~/.clap`, `~/.vst3` and `~/.lv2`, which hosts already scan,
and sample libraries in `~/.local/share/luthier/libraries`. Every download is
checked against its SHA-256 before anything is unpacked, and removal deletes
only files Luthier installed.

It comes in two packages: `luthier`, the command line, and `luthier-desktop`,
a desktop app on top of it, listed in the menu as Luthier.

## Install

On x86_64 or aarch64 Linux:

| Your system | Command line | With the desktop app |
| --- | --- | --- |
| Debian, Ubuntu, Mint | `luthier-$(uname -m)-linux.deb` | and `luthier-desktop-$(uname -m)-linux.deb` |
| Fedora, openSUSE | `luthier-$(uname -m)-linux.rpm` | and `luthier-desktop-$(uname -m)-linux.rpm` |
| NixOS, or Nix anywhere | `github:savashn/luthier` | `github:savashn/luthier#luthier-desktop` |
| Anything else, without root | the install script, below | `luthier-desktop-$(uname -m)-linux.AppImage`, alone |

On Debian or Ubuntu, for example:

```console
curl -fLO https://github.com/savashn/luthier/releases/latest/download/luthier-$(uname -m)-linux.deb
sudo apt install ./luthier-$(uname -m)-linux.deb
```

Anywhere, into `~/.local`:

```console
curl -fsSL https://github.com/savashn/luthier/releases/latest/download/install.sh | sh
```

Every way, with checking a download, ARM and building from source, is in
[Installing Luthier](docs/INSTALL.md). Once installed, `luthier upgrade --self`
keeps it current.

## Use

```console
luthier search reverb
luthier install dragonfly-reverb
luthier update && luthier upgrade
```

Nothing needs fetching first, and anything that installs or deletes shows
what it will do and asks. Every command, option and what it decides is in
[The command line](docs/CLI.md).

## Documentation

- [The command line](docs/CLI.md) — every command, and where things go
- [Installing Luthier](docs/INSTALL.md) — every way, and checking a download
- [Nix and Home Manager](docs/NIX.md) — `programs.luthier`, and the flake
- [Export and import](docs/EXPORT.md) — reproducing a setup on another machine
- [Opening libraries in a player](docs/PLAYERS.md) — pointing sfizz, DrumGizmo and Carla at what Luthier installed
- [DAWs installed from Flathub](docs/FLATHUB.md) — what a sandboxed host sees
- [The desktop app](crates/luthier-desktop/README.md) — what it does, and what it does not yet
- [Scope](docs/SCOPE.md) — what it will not do, and why some plugins are missing
- [Security model](SECURITY.md) — what is trusted, and what is not
- [Roadmap](ROADMAP.md) and [Changelog](CHANGELOG.md)
- For contributors: [Architecture](docs/ARCHITECTURE.md), [Manifest format](docs/MANIFEST.md), [Registry](docs/REGISTRY.md), [Exit codes](docs/EXIT_CODES.md), [Contributing](CONTRIBUTING.md)

## Licence

Copyright (C) 2026 Luthier contributors.

Luthier is free software: you can redistribute it and/or modify it under the
terms of the GNU Lesser General Public License as published by the Free
Software Foundation, either version 2.1 of the License, or (at your option) any
later version. It is distributed in the hope that it will be useful, but
WITHOUT ANY WARRANTY; without even the implied warranty of MERCHANTABILITY or
FITNESS FOR A PARTICULAR PURPOSE. See the [GNU Lesser General Public
License](LICENSE) for details.

"Or any later version" is load-bearing rather than boilerplate here. Several
dependencies — `spdx`, the 7z and xz decoders, and two crates further down the
tree — are Apache-2.0 only, which the FSF reads as incompatible with the
version-2 licences and compatible with version 3. The option to take this
under LGPL-3.0-or-later is what keeps a build of Luthier distributable.

The package manifests live in `extras/`, under the MIT licence rather than the
LGPL: the tool stays free, the data stays maximally reusable. See
`extras/LICENSE`. The desktop app, `crates/luthier-desktop`, is distributed
under the GNU General Public License, version 3, because Slint, the toolkit
it is built with, is available under GPL-3.0-only; see
`crates/luthier-desktop/README.md`. The command line and
`luthier-core` do not depend on it.

Two things follow for anyone integrating with it.

**Running it was never restricted.** Any program — free or proprietary — may
execute the `luthier` binary and read its `--json` output. Invoking a program
is not derivative work under any of these licences, and it is the intended
integration path for a DAW.

**Linking the library is permitted too, on the LGPL's terms.** A front end may
depend on the `luthier-core` crate and stay under its own licence, provided the
conditions in section 6 of the LGPL are met — chiefly that changes to Luthier
itself remain under the LGPL, that the use is disclosed, and that the user can
replace the Luthier part with a modified version and relink. With Rust's static
linking that last condition is the one that takes work, so a front end that
does not want to deal with it can invoke the binary instead, which carries no
such condition.
