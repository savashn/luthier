# Installing Luthier

Luthier runs on Linux, on x86_64 and on 64-bit ARM (aarch64). The commands
below name the file with `$(uname -m)`, which is `x86_64` or `aarch64`, so they
are the same on both; fish older than 3.4 wants `(uname -m)` instead.

- [Two packages](#two-packages)
- [Debian and Ubuntu](#debian-and-ubuntu)
- [Fedora and openSUSE](#fedora-and-opensuse)
- [AppImage](#appimage)
- [Install script](#install-script)
- [By hand](#by-hand)
- [From source](#from-source)
- [With Nix](#with-nix)
- [Checking a download](#checking-a-download)
- [On ARM](#on-arm)
- [Upgrading](#upgrading)

## Two packages

Every release has two: `luthier`, the command line, and `luthier-desktop`, the
desktop app, listed in the menu as Luthier. The app depends on `luthier` at
exactly its version, so installing it brings the command line with it; the
command is `luthier` either way. The install script and the tarball are the
command line alone; the [AppImage](#appimage) is the desktop app alone.

The command line is one statically linked binary: there is no runtime to
install and no toolchain to build it with. The desktop app is not static: it
is built against glibc and needs the system's display libraries, which its
.deb and .rpm depend on. The packages and the install script also put the man
page and shell completions in place.

## Debian and Ubuntu

The command line:

```console
curl -fLO https://github.com/savashn/luthier/releases/latest/download/luthier-$(uname -m)-linux.deb
sudo apt install ./luthier-$(uname -m)-linux.deb
```

The desktop app, which needs the command line's package beside it:

```console
curl -fLO https://github.com/savashn/luthier/releases/latest/download/luthier-$(uname -m)-linux.deb
curl -fLO https://github.com/savashn/luthier/releases/latest/download/luthier-desktop-$(uname -m)-linux.deb
sudo apt install ./luthier-$(uname -m)-linux.deb ./luthier-desktop-$(uname -m)-linux.deb
```

`sudo apt remove luthier-desktop` removes the desktop app and keeps the command
line; `sudo apt remove luthier` removes both.

## Fedora and openSUSE

```console
sudo dnf install \
  https://github.com/savashn/luthier/releases/latest/download/luthier-$(uname -m)-linux.rpm \
  https://github.com/savashn/luthier/releases/latest/download/luthier-desktop-$(uname -m)-linux.rpm
```

Leave out the second line for the command line alone.

On openSUSE, download it and install it with zypper. The package is not
signed with a key, so zypper has to be told to accept that; what proves where
it came from is the [attestation](#checking-a-download):

```console
curl -fLO https://github.com/savashn/luthier/releases/latest/download/luthier-$(uname -m)-linux.rpm
curl -fLO https://github.com/savashn/luthier/releases/latest/download/luthier-desktop-$(uname -m)-linux.rpm
sudo zypper install --allow-unsigned-rpm ./luthier-$(uname -m)-linux.rpm ./luthier-desktop-$(uname -m)-linux.rpm
```

`sudo dnf remove luthier-desktop` or `sudo zypper remove luthier-desktop`
removes the desktop app; `luthier` in its place removes both.

## AppImage

The desktop app as one file, for any distribution and without root:

```console
curl -fLO https://github.com/savashn/luthier/releases/latest/download/luthier-desktop-$(uname -m)-linux.AppImage
chmod +x luthier-desktop-$(uname -m)-linux.AppImage
./luthier-desktop-$(uname -m)-linux.AppImage
```

It is the window alone, with no command line. When a new release is out,
the window says so once it starts, and `Ctrl+U` or the button beside the
notice replaces the AppImage where it is, after trying the new one: it keeps
its name and place, so a menu entry or a link to it keeps working. The new
version runs from the next start. It uses the display libraries the system has, which
every desktop does; on an X11 desktop without `libxkbcommon-x11` it uses a
copy of its own. It needs glibc 2.35 or newer (Ubuntu 22.04, Debian 12,
Fedora 36). Without FUSE, run it with `--appimage-extract-and-run`.

## Install script

Installs the command line into `~/.local`, without root:

```console
curl -fsSL https://github.com/savashn/luthier/releases/latest/download/install.sh | sh
```

The script downloads the release's tarball and refuses it unless its SHA-256
is the one the release wrote into the script. To read it before it runs,
download it and run it with `sh install.sh`. `LUTHIER_PREFIX=/some/dir` installs
somewhere else; `sh install.sh --uninstall` removes what it installed.

## By hand

The tarball the other ways are made from:

```console
curl -fLO https://github.com/savashn/luthier/releases/latest/download/luthier-$(uname -m)-linux.tar.gz
tar xzf luthier-$(uname -m)-linux.tar.gz
install -Dm755 luthier-*/luthier ~/.local/bin/luthier
```

Nothing needs root, and nothing else needs installing.

If `luthier --version` then says the command is not found, `~/.local/bin` is
not on your `PATH`. Add it once, to `~/.bashrc` or `~/.zshrc` depending on
your shell, and open a new terminal:

```console
echo 'export PATH="$HOME/.local/bin:$PATH"' >> ~/.zshrc
```

The tarball also carries the man page and shell completions, which the binary
generates itself:

```console
install -Dm644 luthier-*/luthier.1 ~/.local/share/man/man1/luthier.1
mkdir -p ~/.zfunc && luthier completions zsh > ~/.zfunc/_luthier
```

## From source

With a Rust 1.93 or newer toolchain:

```console
cargo build --release
install -Dm755 target/release/luthier ~/.local/bin/luthier
```

## With Nix

The repository is a flake. To try it once, or to install it into your
profile:

```console
nix run github:savashn/luthier -- search reverb
nix profile install github:savashn/luthier
```

That is the command line. The desktop app is `luthier-desktop`, which carries
the command line too: `nix profile install github:savashn/luthier#luthier-desktop`.

Nix compiles Luthier and runs its test suite first, unless the binary cache
is turned on: every build of `main`, and every release after 0.9.0, is in
`savashn.cachix.org`. [A binary cache](NIX.md#a-binary-cache) says how.

The flake also has an overlay for a NixOS configuration, and a Home Manager
module, `programs.luthier`, that declares your plugins and sample libraries
and installs them in the background after a `home-manager switch`. Adding the
flake, every option of the module and what a switch does are in
[Nix and Home Manager](NIX.md).

## Checking a download

Compare `sha256sum` of the file with the SHA-256 GitHub shows beside it on the
[release page](https://github.com/savashn/luthier/releases/latest). With the
[GitHub CLI](https://cli.github.com), one command checks both that and that the
file was built by this repository's release workflow, from which commit; it
works for the tarball, the .deb, the .rpm, the AppImage and the install
script alike:

```console
gh attestation verify luthier-$(uname -m)-linux.tar.gz -R savashn/luthier
```

## On ARM

Luthier installs what is published for ARM, and most Linux audio software is
published for x86_64 only: some 65 of the Open Audio Stack registry's packages
publish a Linux archive for aarch64, against some 330 for x86_64. In extras,
LSP Plugins has both, matsuri is x86_64 only, and the DrumGizmo kits install
anywhere. `luthier search` shows everything; installing a package with no
build for your machine says so before anything is downloaded.

The ARM build is for a 64-bit system: a 32-bit one on a 64-bit kernel, such as
32-bit Raspberry Pi OS on a Pi 4 or 5, reports `aarch64` too, but its DAW
cannot load the plugins Luthier would install. The install script refuses such
a system; the packages and the tarball do not know to.

## Upgrading

`luthier upgrade --self` installs a new release the way this one came: a
binary from the install script or the tarball is run once where it will live,
then replaces this one, with its man page and completions; the .deb or .rpm
goes through apt, dnf or zypper (with `sudo`), so the package manager keeps
track of it, and the desktop app goes along when it is installed. A Luthier
from Nix, or from any other package manager, is left to it. Every download is
checked against the SHA-256 GitHub publishes for it.

The desktop app says when a new Luthier is out. The AppImage upgrades itself
from the window; the .deb or .rpm asks you to run `luthier upgrade --self` in
a terminal, where sudo can ask for your password, and the desktop app goes
along.
