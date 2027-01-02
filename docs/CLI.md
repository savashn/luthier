# The command line

`luthier` is the package manager itself; the desktop app is a front end to
the same library and does a subset of what is here. `luthier --help` and
`luthier <command> --help` say the same in brief, and `man luthier` once a
package or the install script has put the man page in place.

- [First steps](#first-steps)
- [Commands](#commands)
- [Options every command takes](#options-every-command-takes)
- [Asking before it acts](#asking-before-it-acts)
- [Keeping up to date](#keeping-up-to-date)
- [Plugin formats](#plugin-formats)
- [Where things go](#where-things-go)
- [Sample libraries and their players](#sample-libraries-and-their-players)
- [Where packages come from](#where-packages-come-from)
- [Moving a setup to another machine](#moving-a-setup-to-another-machine)

## First steps

Nothing needs fetching first: the package list fetches itself the first time
a command needs it.

```console
luthier search reverb
luthier install dragonfly-reverb
luthier list
```

Plugins land in `~/.clap`, `~/.vst3` and `~/.lv2`, which hosts already scan:
restart your DAW, or ask it to rescan, and they appear.

## Commands

```console
luthier update                  # fetch the package lists, count upgrades
luthier search [query]          # find packages; no query lists everything
luthier info <package>          # everything known about one
luthier install <package>...    # resolve, download, verify, install
luthier list                    # what is installed
luthier list <package>...       # where its files are, one path per line
luthier list --unmanaged        # also plugins installed outside Luthier
luthier verify [package]        # check installed files are unchanged
luthier outdated                # what has a newer release; changes nothing
luthier upgrade [package]...    # upgrade the named packages, or everything
luthier upgrade --self          # upgrade Luthier itself
luthier remove <package>...     # remove, deleting only files Luthier installed
luthier autoremove [--dry-run]  # remove dependencies nothing needs any more
luthier pin <package> [version] # hold a version back from upgrades
luthier unpin <package>         # let it be upgraded again

luthier formats show|set|reset  # which plugin formats install by default
luthier location show|set|reset # put downloads, libraries or plugins on another disk
luthier location search-path    # the exports hosts need for a moved location

luthier cache list              # what the download cache holds
luthier cache clean             # delete archives nothing installed needs

luthier sources                 # where packages come from, in precedence order

luthier export [-o file]        # write this installation to a portable file
luthier import <file>           # rebuild it somewhere else

luthier completions <shell>     # bash, elvish, fish, powershell or zsh
```

`search` narrows with `--format`, `--category`, `--kind`, `--installed` and
`--not-installed`. `install` and `import` take `--keep-going` to carry on past
a package that fails, listing at the end what failed and why. `install
--force` reinstalls a package already at the selected version, and `remove
--force` removes one another installed package still needs.

## Options every command takes

| Option | Does |
|---|---|
| `--json` | machine-readable output instead of a table |
| `-v`, `-vv` | more detail: debug, then trace |
| `-q` | no progress and nothing non-essential |
| `-y`, `--yes` | answer yes to the confirmation |
| `--offline` | never touch the network; work from the cache |
| `--root <dir>` | confine every path written to one directory |
| `--no-system-plugins` | resolve as though the machine were bare |

`--root` confines what is *written*; the system search paths govern what is
*seen*. They are separate: a rooted install still counts a
distribution-provided engine as satisfying a dependency, unless
`--no-system-plugins` says to ignore it. The test suite runs everything under
`--root`, which is how it never touches a real plugin directory.

Exit codes are listed in [Exit codes](EXIT_CODES.md).

## Asking before it acts

Anything that installs or deletes shows what it will do and asks first. In a
script, `--yes` answers; `--json` does not, because choosing how output is
rendered is not agreeing to have files removed. Without a terminal to ask on,
such a command refuses rather than assuming, and so does one under `--json`,
which shows no plan to answer about.

## Keeping up to date

The commands follow apt and Homebrew: `luthier update` fetches the package
lists, `luthier outdated` shows what can be upgraded, and `luthier upgrade`
upgrades it. An explicit package whose upgrade cannot be resolved is held
back, as apt keeps one back, and the rest upgrades.

The Open Audio Stack list, which almost every package comes from, keeps
itself current: once a day, a command that reads it first asks whether there
is a newer one, which downloads nothing when there is not. `--offline` skips
that, and so does a network that is not there, with a warning. `luthier
update` asks now.

`luthier update` and `luthier outdated` also say when a new Luthier is out,
and `luthier upgrade --self` installs it the way this one came: a binary from
the install script or the tarball is run once where it will live, then
replaces this one, with its man page and completions; the .deb or .rpm goes
through apt, dnf or zypper (with `sudo`), and takes the desktop app along when
it is installed. A Luthier from Nix, or from any other package manager, is
left to it. Every download is checked against the SHA-256 GitHub publishes for
it. The desktop app's AppImage is not the command line's to update: the app
replaces it itself, from its window.

## Plugin formats

A package is installed in every format it offers unless something narrows
it. At a terminal, `install` asks which formats to install when a package
offers more than one; `--format clap,vst3` answers up front, and `luthier
formats set` makes a choice the default for packages nobody chose for. A
choice made for a package is kept through upgrades and exports.

`luthier remove --format vst3` takes one format away and keeps the package in
the rest.

## Where things go

| What | Where |
| --- | --- |
| CLAP plugins | `~/.clap/` |
| VST3 plugins | `~/.vst3/` |
| LV2 plugins | `~/.lv2/` |
| Sample libraries, presets, soundfonts | `~/.local/share/luthier/libraries/` |
| State and registry snapshots | `~/.local/share/luthier/` |
| Downloaded artifacts | `~/.cache/luthier/` |
| Configuration | `~/.config/luthier/config.json` |

`luthier list <package>` prints where one package went, and `luthier info`
shows it as `Location`: the way to find a sample library's folder to open in
a player, since the library directory is hidden. Setting a player up once is
in [Opening libraries in a player](PLAYERS.md).

`luthier location set` moves downloads, sample libraries, every plugin
format, or one format, to a directory you create yourself, for instance on an
external disk. While that disk is not mounted, anything that would write to
it is refused rather than written to the disk underneath. Luthier tells by a
small file it puts in the directory, `.luthier-location`, which the empty
mount point left behind does not have; leave it there. Mount the disk before
`location set`, which cannot tell a mount point from a new directory. Hosts do not search
a moved plugin directory on their own; `luthier location search-path` prints
the exports that tell them to.

## Sample libraries and their players

A sample library says so before it is downloaded when nothing on the system
can play it, and names what would. The library says what it holds
(`content = ["sfz"]`), a built-in list and any source's `engines.toml` say what
plays that, and any one engine — detected, already installed, or named in the
same command — is enough. The warning comes with the plan, so you decide
whether to go ahead:

```console
$ luthier install crocellkit
warning: crocellkit holds DrumGizmo content, and playing it needs DrumGizmo, or another player of its kits. Nothing on this system looks like one; any of these would do:
  drumgizmo   Install from your distribution, for example `apt install drumgizmo` …
  drumcraker  luthier install drumcraker
```

## Where packages come from

Two sources, and no way to add another: the
[Open Audio Stack registry](https://github.com/open-audio-stack), and
`extras`, the few packages Luthier corrects or adds itself, which are built
into the binary and change when Luthier is upgraded. Extras is consulted
first, and the first source to carry a package ID keeps it, which is how a
curated manifest corrects a derived one. `luthier sources` lists them.

On ARM, Luthier installs what is published for ARM, and most Linux audio
software is published for x86_64 only. `luthier search` shows everything;
installing a package with no build for your machine says so before anything
is downloaded.

## Moving a setup to another machine

```console
luthier export -o studio.toml       # on the old machine
luthier import studio.toml          # on the new one
```

The file pins the exact version of every package, including the ones that
arrived as dependencies, so the import reproduces the set rather than
installing whatever is newest. `--loose` records names without versions when
that is what you want instead. It records no paths: where things land is the
receiving machine's business. `luthier import --prune` also removes whatever
the file does not list, so the installation ends up exactly as described.

See [Export and import](EXPORT.md) for the format, and
[Nix and Home Manager](NIX.md) for declaring a setup in a Home Manager
configuration.
