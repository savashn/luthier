# Nix and Home Manager

Luthier ships a flake with a package and a Home Manager module,
`programs.luthier`. With the module, the plugins and sample libraries you use
are declared in your Home Manager configuration and installed on every
`home-manager switch`, alongside the rest of your setup.

nixpkgs already packages many plugins and the engines that play sample
content — sfizz, DrumGizmo, LSP Plugins. What it does not carry is the content
itself: drum kits, SFZ and SoundFont libraries, measured in gigabytes. Nor does
Home Manager have an option for the set of plugins a DAW should see. That is
what this module is for. It works alongside plugins from nixpkgs: Luthier looks
in your Nix profiles when it decides whether a sample library has something to
play it.

## Contents

- [Adding the flake](#adding-the-flake)
- [A binary cache](#a-binary-cache)
- [A first configuration](#a-first-configuration)
- [Options](#options)
- [What a switch does](#what-a-switch-does)
- [Another disk](#another-disk)
- [Without Home Manager](#without-home-manager)

## Adding the flake

In the flake that holds your Home Manager configuration:

```nix
{
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    home-manager = {
      url = "github:nix-community/home-manager";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    luthier.url = "github:savashn/luthier";
  };

  outputs = { nixpkgs, home-manager, luthier, ... }: {
    homeConfigurations."you" = home-manager.lib.homeManagerConfiguration {
      pkgs = nixpkgs.legacyPackages.x86_64-linux; # or aarch64-linux
      modules = [
        luthier.homeManagerModules.default
        ./home.nix
      ];
    };
  };
}
```

With Home Manager as a NixOS module instead, add the module to
`home-manager.sharedModules`, or import it in your user's configuration:

```nix
home-manager.users.you = {
  imports = [ luthier.homeManagerModules.default ];
};
```

To follow a release rather than `main`, pin the input to a tag:
`url = "github:savashn/luthier/v0.11.0"`.

The module installs the flake's own packages, built against the nixpkgs the
flake locks, exactly as `nix build github:savashn/luthier` builds them, which
is what the [binary cache](#a-binary-cache) holds. With
`inputs.nixpkgs.follows = "nixpkgs"` in the `luthier` input they are built
against your nixpkgs instead: one nixpkgs in your store rather than two, but
Luthier compiled on every machine, its test suite included.

## A binary cache

Every push to `main` builds `luthier` and `luthier-desktop` for x86_64 and
aarch64 Linux and puts them in a Cachix cache, `savashn.cachix.org`, so Nix
can download them instead of compiling Luthier and running its test suite.
A release is a tag on such a commit, the same build, so the releases after
0.9.0 are in it too; 0.9.0 itself is not.

A cache is a setting of the Nix daemon, so it goes in the system's
configuration. On NixOS, which keeps cache.nixos.org beside it:

```nix
nix.settings = {
  substituters = [ "https://savashn.cachix.org" ];
  trusted-public-keys = [
    "savashn.cachix.org-1:gLbHtr2NcIpP3dKVNf6TGwFXgKfaldPbkjTpH7wkCFA="
  ];
};
```

Elsewhere, add these two lines to `/etc/nix/nix.conf` as root, and restart
the daemon (`sudo systemctl restart nix-daemon`):

```ini
extra-substituters = https://savashn.cachix.org
extra-trusted-public-keys = savashn.cachix.org-1:gLbHtr2NcIpP3dKVNf6TGwFXgKfaldPbkjTpH7wkCFA=
```

The daemon ignores a cache named by a user who is not in `trusted-users`, so
`~/.config/nix/nix.conf`, Home Manager's `nix.settings` and `--option
substituters` do nothing for most users. The flake has no `nixConfig` for
the same reason: Nix would ask every user to accept it, then ignore it for
all but the trusted ones, and it never reads one from a flake that is
another flake's input.

The cache holds what `nix build github:savashn/luthier` builds, against the
nixpkgs the flake locks. With `inputs.nixpkgs.follows`, the overlay, or the
module's `package` set to one of your own, Luthier is built against your
nixpkgs, which is another build, and compiled on your machine. Whether the
cache answers:

```console
$ nix build github:savashn/luthier --dry-run
```

lists what Nix would fetch and what it would build; Luthier among the
fetched is the cache at work.

Trusting the key trusts more than Luthier;
[SECURITY.md](../SECURITY.md#trusting-the-binary-cache) says what.

## A first configuration

In `home.nix`:

```nix
{
  programs.luthier = {
    enable = true;
    packages = [
      "surge"
      "lsp-plugins"
      "dragonfly-reverb"
    ];
  };
}
```

Run `home-manager switch`. Luthier fetches the package lists, installs the
three packages into `~/.clap`, `~/.vst3` and `~/.lv2`, and the `luthier`
command is on your `PATH` with its man page and shell completions. Restart
your DAW, or ask it to rescan, and the plugins appear.

Find package IDs with `luthier search <word>` and `luthier info <id>`.

Adding a package to the list and switching again installs it. Removing one
from the list does **not** uninstall it until you turn on `prune`; see below.

## Options

Every option sits under `programs.luthier`.

| Option | Default | What it does |
|---|---|---|
| `enable` | `false` | Install Luthier and apply the declaration when it changes. |
| `package` | the command line, built from the flake | The `luthier` package the declaration is applied with. |
| `desktop.enable` | `false` | Install the desktop app too, listed in the menu as Luthier. |
| `desktop.package` | the desktop app, built from the flake | The `luthier-desktop` package `desktop.enable` installs. |
| `packages` | `[ ]` | Packages to install, each with its version, formats and pin. |
| `prune` | `false` | Remove installed packages the declaration does not list. |
| `update` | `true` | Ask for the package list before applying. |
| `apply` | `"background"` | Apply in a user service the switch does not wait for, or during the switch. |
| `notify` | `true` | Desktop notifications from the service when a run is long, done, or given up. |
| `systemPlugins` | `true` | Count plugins from nixpkgs or your distribution as engines. |
| `formats` | `null` | The formats a package is installed in when its entry names none. |
| `locations.cache` | `null` | Where downloaded archives go. |
| `locations.libraries` | `null` | Where sample libraries go. |
| `locations.plugins` | `null` | Where plugins go, one subdirectory per format. |
| `locations.clap` | `null` | Where CLAP plugins go, wherever the rest are. |
| `locations.vst3` | `null` | Where VST3 plugins go, wherever the rest are. |
| `locations.lv2` | `null` | Where LV2 plugins go, wherever the rest are. |
| `setSearchPath` | `true` | With a plugin location set, tell hosts where to look. |

### Everything the command line and the app set

Whatever `luthier` or the desktop app keeps between runs has an option, so a
declaration can say all of it:

| By hand | In the desktop app | In the declaration |
|---|---|---|
| `luthier install <id>` | Install (`i`) | an entry in `packages` |
| `luthier install <id> --format clap` | the format boxes, then Install | `{ id = "<id>"; formats = [ "clap" ]; }` |
| `luthier remove <id> --format vst3` | untick VST3, then Apply formats | drop `"vst3"` from that entry's `formats` |
| `luthier remove <id>` | Remove (`x`) | drop the entry, with `prune = true` |
| `luthier autoremove` | Remove what nothing needs (`Shift+A`) | `prune = true` |
| `luthier pin <id>` | — | `{ id = "<id>"; pin = true; }` |
| `luthier pin <id> <version>` | — | `{ id = "<id>"; version = "<version>"; pin = true; }` |
| `luthier unpin <id>` | — | `{ id = "<id>"; pin = false; }` |
| `luthier formats set clap lv2` | Settings, formats, Save | `formats = [ "clap" "lv2" ];` |
| `luthier formats reset` | Settings, formats, Every format | `formats = "all";` |
| `luthier location set vst3 <dir>` | Settings, VST3, Set | `locations.vst3 = "<dir>";` |
| `luthier location reset vst3` | Settings, VST3, Default | `locations.vst3 = "default";` |
| `luthier update` | `Ctrl+R` | `update = true` (on every switch) |
| `--no-system-plugins` | — | `systemPlugins = false;` |
| `eval "$(luthier location search-path)"` | — | `setSearchPath = true` |

`luthier upgrade` is the one thing a switch does not do: a package with no
`version` is installed at the newest release and stays there until you
upgrade it, by hand or in the app's Updates page. Give it a `version` to move
it from the declaration instead.

A setting left at `null` is not touched, so one made by hand or in the app
stays; the declaration decides only what it names.

### `desktop`

```nix
programs.luthier.desktop.enable = true;
```

Installs `luthier-desktop`, the desktop app, with a menu entry called Luthier.
It carries the command line too, so it is installed in place of `package`
rather than beside it, and `luthier` stays on your `PATH`. Off, only the
command line is installed. The window draws no title bar of its own: on niri,
Hyprland and Sway it has none, on KDE and GNOME it has theirs.

The app and a switch work on the same installation. With `prune = true`, a
package installed from the app and not in `packages` is removed by the next
switch; keep `prune` off while you install from the app, or add what you
install to the declaration.

### `packages`

Each entry is a package ID, or an attribute set:

```nix
programs.luthier.packages = [
  "surge-xt"                                              # newest, every format
  { id = "lsp-plugins"; formats = [ "clap" "lv2" ]; }     # only these formats
  { id = "dragonfly-reverb"; version = "3.2.10"; }        # exactly this version
  { id = "vital"; version = "1.5.5"; pin = true; }        # and pinned there
  { id = "odin2"; pin = true; }                           # pinned where it is
];
```

| Field | Default | Meaning |
|---|---|---|
| `id` | — | The package ID, as `luthier search` shows it. |
| `version` | `null` | Hold the package at exactly this version. `null` installs the newest and leaves upgrading to `luthier upgrade`. |
| `formats` | `null` | Install it only in these: any of `"clap"`, `"vst3"`, `"lv2"`. `null` uses `formats` below, or every format it offers, and drops a choice made by hand or in the app. |
| `pin` | `null` | `true` pins it, so `luthier upgrade` and the app's Upgrade all leave it: at `version`, or without one at the version installed. `false` unpins it. `null` leaves a pin made by hand as it is. |

A package without a version is installed at the newest version the registry
offers; a switch does not upgrade it. A package with a version is held there:
change the version and the next switch installs it. If the registry no longer
offers that version, applying fails with a warning. Changing `formats`
installs the package again in the new set at the same version, and deletes
the files of a format no longer listed. List only what you want;
dependencies come with it. A package that offers none of the formats you
list is refused, and the rest go ahead.

### `prune`

Off, a switch only adds: a package you remove from the list stays installed,
and so does anything you installed by hand or from the app. That makes
enabling the module safe on a machine that already has plugins.

On, a switch makes the installation match the declaration exactly: every
package the declaration neither lists nor needs is removed, including any
you installed by hand.

```nix
programs.luthier = {
  enable = true;
  prune = true;
  packages = [ "surge-xt" ];   # everything else Luthier installed is removed
};
```

With `prune` on and `packages = [ ]`, a switch removes every package from your
home directory. Removal never deletes a file you changed after it was
installed; Luthier reports it and leaves it where it is.

### `update`

On, every switch asks for the Open Audio Stack package list first, so a package
published there since the last switch can be found; a list that has not
changed downloads nothing. Off, the switch asks for it only once a day has
passed since it last did, as any command does. Either way a switch with no
network goes ahead with the list already on disk. Luthier's own `extras` are
built into the binary, and change with the flake input.

### `apply` and `notify`

`apply = "background"`, the default, applies the declaration in
`luthier.service`, a systemd user service the switch starts and does not wait
for; `"activation"` applies it during the switch, which then waits for every
download. [What a switch does](#what-a-switch-does) has the details. `notify`
shows desktop notifications from the service: once a run has taken a minute,
when it is done, and whenever it gives up.

### `systemPlugins`

A sample library needs something to play it — an SFZ kit needs sfizz or
another SFZ player. Luthier looks for one in `~/.clap`, `~/.vst3` and `~/.lv2`,
in your Nix profiles (`~/.nix-profile`, `/etc/profiles/per-user/<you>`,
`/run/current-system/sw`) and in the usual system directories. If none is
found it warns before installing, and names what would play it. Turn this off
to ignore everything Luthier did not install itself.

So an engine can come from nixpkgs while the content comes from Luthier:

```nix
home.packages = [ pkgs.sfizz ];                           # the player
programs.luthier.packages = [ "salamander-drumkit" ];     # the samples
```

### `formats`

```nix
programs.luthier.formats = [ "clap" "lv2" ];   # or "all", or null
```

The formats a package is installed in when its entry in `packages` names
none, and when it is installed by hand or from the app without a choice. A
package offering none of them installs what it offers rather than nothing.
`"all"` is every format a package offers; `null` leaves the setting as it is.
It changes nothing already installed: a package keeps its formats until it is
installed again.

### `locations` and `setSearchPath`

See [Another disk](#another-disk). Each location is a directory that must
already exist, `"default"` to put it back where it is by default, or `null`
to leave it as it is.

## What a switch does

Applying the declaration means running `luthier` with `--yes`:

1. `luthier update`, unless `update = false`.
2. `luthier formats set <formats>`, or `luthier formats reset` for `"all"`,
   if `formats` is set.
3. `luthier location set <kind> <dir>` for each location that is set, or
   `luthier location reset <kind>` for `"default"`.
4. `luthier import --keep-going <file>`, with `--prune` if `prune` is on.
   The file is generated from `packages`, in the same format
   `luthier export` writes, and carries the pins at a declared version.
   It is skipped while a location could not be set, since it would install
   into the directory used before.
5. `luthier pin <id>` for each package with `pin = true` and no `version`,
   and `luthier unpin <id>` for each with `pin = false`.

With `xdg.enable` on, `luthier` runs with the `XDG_CONFIG_HOME`,
`XDG_DATA_HOME` and `XDG_CACHE_HOME` Home Manager gives your session, so
the service and the switch apply the declaration to the installation an
interactive `luthier` reads; neither the systemd user manager nor a switch
run by the NixOS module need have them otherwise.

`--keep-going` means a package that cannot be installed is reported and the
rest are installed anyway; what needs it is not tried, and `prune` removes
nothing until every package is in. An import never upgrades a package that
is already installed — `luthier upgrade` does — so applying the same
declaration again downloads nothing.

### In the background (the default)

Installing sample libraries can take an hour, and the NixOS module stops
Home Manager's activation after five minutes. So by default the switch only
records which declaration it wants and starts `luthier.service`, a systemd
user service, without waiting for it:

```console
$ journalctl --user -u luthier -f       # follow it
$ systemctl --user status luthier       # running, waiting to try again, done, or failed
```

The service runs only when there is something to do: the declaration (or
the luthier package) changed, or the last run did not finish. Applying is
recorded as done only once every step succeeded, so a run that was cut short
— the machine shut down, the session ended — is tried again at the next
login: what finished stays installed, a download picks up where it stopped,
and a package caught halfway into place is rolled back first. A run that
failed is tried again a quarter of an hour later, three times — a network
not up yet at login is the usual cause — and then at the next switch or
login; a switch or login while it waits starts it at once. Only one runs
at a time. A switch while it runs leaves it to finish, and it then applies
what that switch declared before it stops.

It tells you how it goes with desktop notifications (`notify`, on by
default): once a run has taken a minute, then whether a try failed and when
the next one is, when it is done, and when it gives up, which it always
says. A run with nothing to download says nothing. While it runs, a
`luthier` command that would change the installation is refused, saying
another Luthier process is running; reading — `list`, `info`, `search` —
works throughout.

The state lives in `luthier/home-manager` under `xdg.stateHome`
(`~/.local/state` unless you set it): `wanted` links to the script for the
declaration the last switch made, `applied` names the last one applied in
full, and is gone while a run is under way.

### During the switch

With `apply = "activation"`, the steps run in the activation script and the
switch waits for them; the NixOS module's five-minute limit still applies.
It suits a system without a systemd user session.

Either way, if a step fails — no network, a registry that is down, a disk
that is not mounted — Home Manager prints a warning (or the service logs it)
and the rest of the switch goes ahead. Nothing else in your configuration
depends on a plugin registry being reachable.

`home-manager switch --dry-run` prints the commands instead of running them.

Everything is installed in your home directory; nothing needs root, and
nothing is added to the Nix store except `luthier` itself and the generated
files.

## Another disk

Sample libraries in particular can be large enough to belong on another disk:

```nix
programs.luthier.locations = {
  libraries = "/mnt/audio/libraries";
  plugins   = "/mnt/audio/plugins";
};
```

The directories must already exist. Luthier never creates them, so that a
disk that is not mounted is noticed rather than filled underneath: until it
is mounted, a switch warns and installs nothing at all. It tells by the file
`.luthier-location` it puts in each, so mount the disk before the first
switch that names it. Moving a location that
packages are already installed in is refused; remove them, switch, and they
are installed in the new place.

With `locations.plugins` set, hosts would not find the plugins in their new
home, so the module sets `CLAP_PATH`, `VST3_PATH` and `LV2_PATH` for your
session (`setSearchPath`). Log out and back in, or start a new login shell,
for hosts to see them.

A DAW installed from Flathub sees neither a directory outside your home nor
all of these variables; see
[DAWs installed from Flathub](FLATHUB.md) for the
`flatpak override` that grants both.

`null`, the default, leaves a location as it is — including one you set by
hand with `luthier location set`.

## Without Home Manager

The package on its own:

```console
$ nix run github:savashn/luthier -- search reverb
$ nix profile install github:savashn/luthier
```

Or in a NixOS configuration, through the overlay, which builds it against
your nixpkgs:

```nix
nixpkgs.overlays = [ luthier.overlays.default ];
environment.systemPackages = [ pkgs.luthier ];
```

or as the flake builds it, which the [binary cache](#a-binary-cache) holds:

```nix
environment.systemPackages = [ luthier.packages.${pkgs.stdenv.hostPlatform.system}.luthier ];
```

The declarative part is two commands the module runs for you, and they work
the same by hand. Write the file once, keep it in version control, and apply
it on any machine:

```console
$ luthier export --loose -o plugins.toml
$ luthier import --prune plugins.toml
```
