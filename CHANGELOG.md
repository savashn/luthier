# Changelog

Notable changes to the manager. A package added to or corrected in `extras/`
is not one of them — the git log says it better, and every manifest carries
its own version history in the `releases` it lists. What is recorded here is a
change to the *shape* of extras: the schema, the layout, the conventions
`engines.toml` follows. Up to 0.4, extras was called the bench.

The format is [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and
this project follows [semantic versioning](https://semver.org/). Until 1.0 the
command-line surface and the `--json` shapes may still change; the manifest
schema is versioned separately (`schema = 1`) and an older client is expected
to read a newer registry without installing from a category it cannot reason
about.

## [Unreleased]

What a review of the whole code found.

### Security

- `luthier location search-path` quotes what it prints, so a directory whose
  name holds shell code is exported, not run, by `eval`.
- Control characters are taken out of the names and descriptions in the Open
  Audio Stack index, which a terminal would have obeyed.
- The names and metadata in a tar archive are bounded before they are read
  into memory, and a 7z archive is read no further once an entry is refused.

### Changed

- A pre-release is chosen only where a package has no stable release, or by
  someone who already has one. `search` and `info` show the version an
  install would bring here, not one built for other machines only.
- Whether requirements fit together no longer depends on the packages'
  names, and an install moves nothing past what another installed package
  needs.
- `outdated` lists every move `upgrade` makes, and a step back to an older
  version is called a downgrade.
- `import` sets and lifts the pins its file says, also where there is
  nothing to install, and its plan shows them.
- The desktop app asks again rather than install something other than what
  it showed, and says what to do about a failure where it is known.

### Fixed

- A crash or a full disk between placing a package's files and recording
  them no longer loses the version that was there, and recovering twice
  deletes nothing it should not.
- A package pinned at a version no longer published, or needing software
  that is not installed, no longer stops every other package's upgrade.
- A package whose new release needs software that is not installed is held
  back by `upgrade`, which says what it needs, and the rest is upgraded.
- A package whose latest version on the Open Audio Stack registry has no
  archive can be installed by name at the newest version that has one.
- The empty mount point an unmounted disk leaves behind is no longer taken
  for the location on it and written into. `location set` puts a file,
  `.luthier-location`, in the directory, and one without it is refused; a
  location chosen earlier is given its file once what is installed there is
  found in it.
- `verify` and the check for local changes see replaced links and files that
  cannot be read.
- A download that was already whole is accepted instead of failing to
  resume, and an artifact upstream replaced with a corrected checksum
  installs on the next try.
- A release with one archive per format installs the one holding the formats
  asked for.
- An entry of the package index that does not read no longer costs the whole
  index, and two packages no longer come to one ID.
- `install.sh` works where `/tmp` is mounted `noexec`, `upgrade --self` takes
  zypper's informational answers for success, and the desktop app's `.rpm`
  asks for libraries rather than Fedora's package names.
- In the desktop app, a key pressed while another package's details are
  still arriving no longer acts on the one before, and the outcome of an
  upgrade stays on the status line.
- The Home Manager module's `LV2_PATH` keeps the Fedora, openSUSE and Debian
  directories.
- `luthier-registry validate` reports unknown fields in a licence, a target
  and a checksum, and `check-updates` takes the highest tag rather than the
  first and names what it could not check.

## [0.11.0] — 2027-01-02

### Added

- The desktop app's Updates page says how many updates there are before it is
  opened, and a package's website, source code and manual open in the browser
  from its details (`o` for the first).

### Changed

- The desktop app has a new design: pages in a sidebar that folds to icons
  and then to a row across the top as the window narrows, packages told apart
  by an icon for their category, filters as chips and lists beside the
  search, and light and dark colours of its own. The Search page is called
  Discover. Every key does what it did.
- The desktop app's Installed page says what each package is, from the
  package lists, and a page just opened no longer shows the rows of the one
  before while its own are read.

### Fixed

- In a narrow window of the desktop app a click on a package opens its
  details. Only a key did, so with the mouse nothing could be installed or
  removed there.
- In the desktop app the list keeps its place, and the package selected, when
  an install, an upgrade or a refresh ends. It went back to its first row,
  and the details to another package.
- On the desktop app's Settings page, formats ticked and not yet saved stay so
  when a location is changed or a job ends, and in a package's details those
  ticked and not yet installed when a refresh or another job does.
- In the desktop app a click on an empty part of the window no longer stops
  what is being typed in the search field, and a confirmation is no longer
  covered by a filter's list of choices left open, which took its answer.

### Security

- The desktop app's zbus is 5.19.3 and its zvariant 5.15.2, which fix
  RUSTSEC-2026-0724, RUSTSEC-2026-0740 and RUSTSEC-2026-0741: one message from
  any program on the same D-Bus could cut the app off from it, use up memory
  or make it panic. They also fix RUSTSEC-2026-0752, a deadlock after which a
  program stops answering on the D-Bus. The command line uses neither.

## [0.10.0] — 2026-12-21

### Added

- The desktop app says when a new Luthier is out, once it starts. The
  AppImage upgrades itself from the window (`Ctrl+U`): it downloads the
  release's AppImage, checks it against the SHA-256 GitHub publishes, tries
  it (unpacked in a directory of its own beside it, never a shared `/tmp`),
  and puts it where the old one is. A .deb or .rpm is sent to `luthier
  upgrade --self` in a terminal. The AppImage's name,
  `luthier-desktop-<arch>-linux.AppImage`, is now one later releases keep.
- A binary cache for Nix, `savashn.cachix.org`: every build of `main`, and
  every release from this one on, for x86_64 and aarch64, so Nix downloads
  Luthier instead of compiling it and running its test suite. It is turned
  on in the system's Nix configuration (`docs/NIX.md`, *A binary cache*);
  `SECURITY.md` says what trusting its key means. The Home Manager example
  no longer has the `luthier` input follow your nixpkgs, which builds
  Luthier on your machine.

### Changed

- The desktop app's details list a package's tags, as `luthier info` does.
  The search matches them, so they show which words find packages like it.
- The desktop app's icon is the logo white on a black tile, the logo's own
  colours, instead of gold on blue.
- The Home Manager module's `package` and `desktop.package` default to the
  flake's own `luthier` and `luthier-desktop`, built against the nixpkgs the
  flake reads (yours, with `inputs.nixpkgs.follows`), rather than the same
  recipe against the configuration's `pkgs`. A switch installs exactly what
  `nix build github:savashn/luthier` builds, so a binary cache of those
  builds serves it too. A `package` of your own still goes into the desktop
  app.
- The Home Manager module refuses a platform other than Linux with an
  assertion that names it, rather than with a missing package.

### Fixed

- `install --force` shows a package it places again at the version
  installed, and what it needs, as `reinstall` in its plan, instead of
  `upgrade from` that same version. So does the desktop app's Reinstall.
- In the desktop app, a key held with Ctrl is a Ctrl shortcut wherever the
  window is: in a package's details `Ctrl+1` to `Ctrl+3` ticked a format
  instead of changing the page, and `Ctrl+I` and `Ctrl+X` asked to install
  or remove the package.
- In the desktop app, upgrading and removing what nothing needs carry out
  the plan the confirmation showed. Both worked it out again after the
  answer, so removing what nothing needs could delete a package left
  unneeded meanwhile, which nobody was shown, and upgrading everything
  could upgrade a package installed meanwhile. One another command removed
  meanwhile is now said to be gone instead of nothing being said.
- In the desktop app, Reinstall reinstalls. It was an install that found the
  package installed and did nothing; it is now `luthier install --force`,
  which puts back the changed or deleted files of the package and of what it
  needs. The confirmation lists the files that differ from what was
  installed, since what was changed in them is lost.
- In the desktop app, a package installed as a dependency offers Keep
  instead of Reinstall, which records it as asked for by name, without a
  question or a download, as `luthier install` does. The window never
  recorded it, so removing what nothing needs could later remove a package
  the user had asked for.
- In the desktop app, quitting with `Ctrl+Q` or the window's close button
  while an install, removal or upgrade runs asks first, instead of stopping
  it without a word.
- In the desktop app, opening the Settings page no longer says "Settings
  saved".
- In the desktop app, a confirmation longer than the window scrolls, with
  the mouse or `↑ ↓ j k PgUp PgDn`, and keeps its title and buttons in view.
  Its buttons were pushed out of the window, so a long plan could only be
  answered from the keyboard.
- In the desktop app, a confirmation that arrives while the list of keys is
  open closes the list. It opened beneath it, where it still took every key,
  so `Enter` confirmed a plan nobody could see.

## [0.9.0] — 2026-12-19

### Changed

- **The desktop app is a package of its own**, `luthier-desktop`, which depends
  on `luthier` at the same version: `luthier-desktop-<arch>-linux.{deb,rpm}`,
  the flake's `luthier-desktop`, and `desktop.enable` in the Home Manager
  module. The command line keeps its names, `luthier` and
  `luthier-<arch>-linux.{tar.gz,deb,rpm}`, so 0.8 and earlier can still
  `upgrade --self`. The flake's default is the command line. An earlier,
  unreleased draft of 0.9 on `main` named these `luthier-cli`, `luthier-gui`
  and the module's `gui`; they were renamed without an alias.
- The Home Manager module takes `pin = true` or `false` per package to pin or
  unpin it, and `"default"` and `"all"` to put a location or the format
  preference back.
- The desktop app's icon is the new logo, a guitar neck bent into an L
  (`assets/logo.svg`); the README opens with a wordmark that uses it as its L
  (`assets/wordmark.svg`).
- A packaged `luthier upgrade --self` updates the desktop app in the same run
  when it is installed.

### Added

- **The desktop app as an AppImage**, `luthier-desktop-<arch>-linux.AppImage`,
  for any distribution with glibc 2.35 or newer, without root. It is the
  window alone and is not updated by `upgrade --self`. It carries
  `libxkbcommon-x11` for X11 desktops that lack it.
- `install --format` and `remove --format`, a question at a terminal when a
  package offers more than one format, `luthier formats` for a preference,
  and the choice kept per package, through upgrades and exports.
- `location set clap|vst3|lv2`: one format in a directory of its own.
- `search --format --category --kind --installed --not-installed`.
- Manifests may name an `image`; the Open Audio Stack registry's is kept.
- The desktop app: search with filters, details with a picture, install and
  remove in the formats ticked, upgrade, autoremove and locations, all from
  the keyboard.

### Fixed

- Replacing a package deletes the files its old record had and the new one
  does not; an upgrade that renamed a file used to leave the old one behind.
- A state lock this process had just released could look taken for a few
  milliseconds while another thread started a process, and the next command in
  the library failed with "locked". The lock is now waited for up to half a
  second before it is reported as held.

### Security

- **serde_json 1.0.157** (RUSTSEC-2026-0649, 0650 and 0659). None reaches
  Luthier as built: two need the `raw_value` feature, which nothing in the
  tree turns on, and the third a map keyed by `bool`, which nothing
  declares. Moved anyway, with the floor in `Cargo.toml`, so the lock cannot
  go back to a version that has them.

## [0.8.0] — 2026-11-27

### Added

- **The Open Audio Stack registry is read in its trimmed form too.** Once
  open-audio-stack-registry#933 is merged, the package list carries only
  each package's latest version, without download URLs or checksums.
  Luthier lists every package from it as before, and fetches a package's
  own description — its whole history, with what to download — when a
  command needs it: the packages named, and the ones installed. It is kept
  until a new release is listed, so a package costs one request when first
  needed. A package whose description cannot be fetched is refused by name,
  never installed from the list. Today's full list is read as before.
- **A mistyped package ID is answered with what was meant.** `install`,
  `info`, `upgrade` and the rest add `Did you mean: virtual-playing-orchestra?`
  under "not found" when an ID, or a display name typed for one, is a typo
  away. A swapped pair of letters counts as one typo, and the reach is one
  per three characters, as cargo's own suggestions use.
- **`search` turns fuzzy when nothing contains the query**, matching IDs,
  names and the words in them a typo away. Queries under four characters
  stay exact.
- **`search` marks what is installed**: `[installed]`, or
  `[installed: <version>]` when that is not the newest release. `--json`
  gives each result an `installed` field, the version or `null`.

## [0.7.0] — 2026-11-03

### Added

- **Installing a plugin a system directory already holds says so.** A
  plugin from apt, dnf or Nix and the same one from here are both found
  by a host, which lists it twice or loads whichever it reads first.
  Where the manifest names the plugin, the plan says it before anything
  is downloaded; where it is read from the archive, as for everything
  from the Open Audio Stack registry, it is said once the package is
  installed. It is a warning, never a refusal. `--json` lists them as
  `on_system` in the outcome, for the packages that installed. Found in a
  vendor's folder below a CLAP or VST3 directory too, as a host finds it.
  Matched by name: a copy named differently goes unnoticed.

### Changed

- **Plugins moved with `location set plugins` leave `~/.clap`, `~/.vst3`
  and `~/.lv2` searched as the system's**, since every host still looks
  there — `~/.lv2` only while `LV2_PATH` does not replace the default. A
  copy put there by hand is reported as a second one, and an engine or an
  `external` package installed there by hand is found, as one in
  `/usr/lib` is. A link back to the copy Luthier installed is not a second
  one. `--no-system-plugins` still sees none of them.
- **An engine or an `external` package in a vendor's folder is found**
  (`/usr/lib/vst3/<vendor>/sfizz.vst3`), as a CLAP or VST3 host finds it;
  only the top of each directory was looked at. LV2 is still looked for
  only at the top, which is all an LV2 host loads.

### Fixed

- **An Open Audio Stack index with nothing to install no longer replaces the
  one on disk.** It parsed, so a reshaped index would have emptied the package
  list and said nothing. It is now reported as a failed refresh, and the
  packages already here stay; every command asks again and says so, as after
  any other failed refresh, until a release that can read it is installed.

## [0.6.0] — 2026-10-25

### Added

- **`luthier list <package>` prints where a package is installed**, one
  path per file or bundle and nothing else, as `brew list <formula>`
  does, so the output can go straight to another program. A package that
  is not installed is an error, not an empty answer. `luthier info` shows
  the same paths as `Location`, and its `--json` gains a `files` list
  (empty when the package is not installed). Sample libraries live in a
  hidden directory, and a player has to be pointed at their folder by
  hand.
- **Installing a sample library prints its folder** under the line
  saying it was installed. A plugin's paths are not printed: a host
  finds it by itself.

- **`--keep-going` for `install`, `upgrade` and `import`.** A package that
  fails is reported, with its reason, and the rest are installed; what
  needs it is not tried, and `import --prune` removes nothing while
  anything failed. The command still fails at the end, with the status of
  the first failure, or 4 if any download did not match its checksum.
  `--json` lists `failed` and `not_attempted`. A full or read-only disk
  stops it trying more, and what was not tried for that is listed with
  `stopped`.
- **Progress off a terminal is a line now and then** — when a download
  starts and at every tenth of it — rather than nothing, so a log or the
  journal shows where an hour-long download is.
- **Home Manager: the declaration is applied in the background.**
  `programs.luthier.apply = "background"`, the default, has the switch start
  `luthier.service`, a systemd user service, and not wait for it; it runs
  only when the declaration changed or the last run did not finish, and
  picks up a switch made while it runs. A run cut short resumes at the next
  login, and one that failed is tried again a quarter of an hour later,
  three times. Desktop notifications (`programs.luthier.notify`, on by
  default) say when a run has taken a minute, when it is done, and when it
  gives up. `"activation"` keeps the old way.

### Changed

- **`import` upgrades nothing already installed.** A package without a
  version in the file stays at the version installed, as the Home Manager
  module's documentation always said; `upgrade` moves it. A dependency a
  newly imported package needs newer still moves.

### Fixed

- **The NixOS module no longer stops a switch halfway through.** Home
  Manager's activation is killed after five minutes there, and a large
  sample library took longer; with it went everything activation had left
  to do. Applying in the background is what fixes it.
- **Resuming a large download no longer reads the partial file into
  memory**, which needed as much memory as had been downloaded.
- **7z archives compressed with Deflate or BZip2 extract.** Only LZMA,
  LZMA2 and the filters were read before, and FreePats publishes its 7z
  libraries with Deflate (`hang-d-minor` from the Open Audio Stack
  registry). Both decoders were already in the build through zip.
- **An archive Luthier cannot decode is no longer called corrupt.** A
  compression method with no decoder, in a 7z or a zip, is its own error
  naming the method; "corrupt" is kept for an archive that is damaged.
- **An archive's error names the package and version** it was installing,
  so an `import` that stops on one of twenty says which.

### Security

- **rustls-webpki 0.103.16** (RUSTSEC-2026-0382): a certificate path
  through one of the distrusted emSign intermediates, whose private keys
  are now known, could be accepted where the trust anchors allowed it.
- **tokio 1.54.1** (RUSTSEC-2026-0384), and off 1.54.0, which was
  yanked. The race is in `tokio::time::Interval`, which Luthier does not
  use; moved anyway, since 1.54.1 is where it is fixed.

## [0.5.0] — 2026-10-20

### Added

- **`luthier upgrade` with no package upgrades everything installed**,
  after showing the plan and asking, as every upgrade does. Dependencies
  come along to their newest compatible release; a pinned package stays
  put and is named. A package nothing can upgrade any more — no source
  carries it, or none builds it for this machine — stays where it is and
  is named; whatever needs it resolves against the copy installed, and
  what it needs stays at the version installed, so nothing moves a shared
  dependency past what it was built against. A package whose own upgrade
  cannot be resolved — its new release needs more than such a copy, say —
  is held back with what it needs, and named with why, and the rest
  upgrades; named on its own, it is refused with the same reason. An
  upgrade never changes why a package is installed: a dependency upgraded
  by name is still a dependency. What runs is the plan that was shown, even
  if another terminal installs or removes something while the question is
  open.
- **`luthier autoremove`** removes the packages installed as dependencies
  that nothing needs any more, after showing what it will delete and
  asking; `--dry-run` only shows it. A whole chain goes in one pass: a
  dependency needed only by another orphan is one too. An engine that is
  the last thing able to play a library still installed is kept, and said
  to be (in `--json` too, as `kept`) — also when no source carries the
  library any more, since what a library holds is now recorded when it is
  installed. A package installed by name is never collected: installing
  one that came in as a dependency marks it as requested, as apt marks it
  manual, and installing or upgrading another package that needs it no
  longer records it as a dependency. `import` records what its file asked
  for by name as requested too; with `--prune`, what the file lists as a
  dependency becomes one. `import --prune` never removes a package the
  file names because no source carries it any more, nor what such a
  package needs, and while a source cannot be read it installs what the
  file asks for and removes nothing, saying why, since what that source
  carries would look unneeded. A file made before an upgrade, still
  listing a package the new release dropped, imports cleanly.
  `install --force` reinstalls a yanked release that is still published,
  and of a package nothing can supply says it cannot be reinstalled
  rather than that it is installed.
- **`luthier outdated` names what nothing can upgrade any more**: a
  package neither source carries now (or, while a source cannot be read,
  one that source may still carry), one with no release built for this
  machine, one whose own upgrade cannot be resolved, one such a package
  needs and so keeps where it is, and an orphan nothing installed needs.
  It keeps working where it is; `update` counts these, and `upgrade` says
  it left them. They used to be skipped without a word, or listed as
  updates `upgrade` never made. An update is listed at the release
  `upgrade` would install, not the newest one a requirement rules out.
- **`luthier upgrade --self`.** Luthier upgrades itself the way it was
  installed: a binary from the install script or the tarball is run once
  where it will live, then replaces the old one, with the man page and
  completions beside it; the .deb or .rpm goes through apt, dnf or zypper,
  with `sudo`, so the package manager keeps track of it, and root installs a
  copy it has checked again where the user cannot change it. A Luthier from
  Nix, or in a directory another package manager owns, is refused, with how
  to update it there. Every download is checked against the SHA-256 GitHub
  publishes for the release asset. It shows what it will do and asks first,
  as `install` does.
- **`update` and `outdated` say when a newer Luthier is out.** One request,
  given three seconds once the command has done its work; `--json`,
  `--quiet` and `--offline` skip it, and so does a Luthier from Nix, whose
  version is up to whatever installs it.
- **The Open Audio Stack list keeps itself current.** `search`, `info`,
  `install`, `outdated`, `upgrade`, `remove`, `autoremove` and `import`
  fetch it when it has never been fetched, and ask for a newer one when it
  was last asked more than a day ago, so nothing needs `update` to see new
  versions. A failure only warns,
  and the command goes on with the list it has; `--offline` skips it, and so
  does another Luthier refreshing the list at that moment. It never holds up
  an install in another terminal.

### Changed

- **The commands are apt's and Homebrew's.** `luthier refresh` is now
  `luthier update`, which also says how many packages can be upgraded;
  what `update` with no package reported is `luthier outdated`;
  `luthier update <package>` is `luthier upgrade <package>`, and upgrading
  something not installed is refused rather than installed; `luthier
  cleanup`, which only listed orphans, is `luthier autoremove`, which
  removes them. There are no aliases: the 0.4 spellings are usage errors.
  `outdated --json` is an object, `{"updates": [...], "unavailable": [...]}`,
  where `update --json` printed the list of updates alone. The Home
  Manager module's `refresh` option is `update`, and runs `luthier update`.
- **`--json` needs `--yes` to change anything, at a terminal too.** A
  command that would ask first refuses under `--json` without it: the plan
  it would ask about is not shown.
- **Luthier's own manifests are built into it, and are called `extras`.**
  The handful of manifests Luthier corrects or adds to the Open Audio Stack
  registry with were fetched as `luthier-extras` from the latest release;
  they are now part of the binary, so they are there from the first command,
  offline too, and a binary only ever reads the ones it was released with.
  They change with Luthier itself (`luthier upgrade --self`). `luthier update` no
  longer lists them.
- **`luthier bench list` is now `luthier sources`.** It lists the two
  sources, extras (`built-in`, located in `luthier <version>`) and the Open
  Audio Stack registry; its `--json` document is unchanged. There is no
  `bench` alias, so a script calling `luthier bench list` gets a usage error.
  "Bench" is no longer a word Luthier uses, and the manifests moved from
  `bench/` to `extras/` in this repository.
- **The Open Audio Stack list downloads only when it has changed.** Every
  request for it, `update`'s included, sends the `ETag` and `Last-Modified`
  the last one came with, and an unchanged list costs a 304 and no bytes
  (`update` says "unchanged"). It used to be downloaded whole, and twice, on
  every 0.4 `refresh`: the first copy only to learn its SHA-256.
- **Two `update`s, or an `update` and an `install`, no longer meet.** Two
  refreshes at once could write the same snapshot together; one now waits
  for the other, under a lock of their own, apart from the one installs take.

### Removed

- **The `bench.tar.gz` release asset.** Nothing reads it any more, so
  releases no longer publish it.
- **What 0.1–0.4 left behind is no longer read or kept for them**: the
  environment a 0.2 export named, the signer a 0.1 provenance record
  named, and the `luthier-extras` snapshot 0.4 fetched. Unknown fields
  in an export or a record are still ignored, so the files read.

### Fixed

- **`remove --json` prints one JSON document.** It printed the plan and
  then the outcome, which no JSON parser reads as one answer; the outcome
  is the answer now, as it is for `install`.
- **The list of available updates names a real command.** It ended with
  `audio update <package>`, a name Luthier never had.
- **A download no longer panics on its last attempt.** A resumed download
  that failed its checksum on the fourth try ended in a panic rather than
  the checksum error; it now reports the mismatch, and the next run starts
  the file over.

### Security

- **rustls 0.23.46** (RUSTSEC-2026-0346 to 0349): `Debug` output of a
  client session could show TLS secrets, data could reach the outer server
  after an ECH rejection, a compressed certificate could take up to 1 GiB
  before authentication, and an unauthenticated ServerHello could make
  later connections fall back to classical key exchange.
- **zip 9** (RUSTSEC-2026-0367 to 0369). None of the three reaches Luthier:
  they are in the crate's own `extract`, which Luthier never calls, and in
  keeping setuid and setgid bits, which its extractor always drops. Moved
  anyway, since 9 is where they are fixed. A zip that lists a name twice,
  or whose local headers disagree with its central directory, is now
  refused: what a review of it shows and what lands on disk could differ.
  An entry marked as made on DOS keeps the Unix mode it carries, link and
  executable bit alike, as it did with zip 8, and a 7z entry that claims
  to be a link is refused whether or not it marks its mode as Unix.

## [0.4.0] — 2026-10-06

### Added

- **Linux on 64-bit ARM (aarch64).** Every release now carries a static
  aarch64 build too, as a tarball, a .deb and an .rpm, built and tested on an
  ARM runner; `install.sh` picks the build for the machine it runs on, and
  the flake builds for `aarch64-linux`. On ARM, Luthier installs what is
  published for ARM: some 65 Open Audio Stack packages publish a Linux
  archive for aarch64, against some 330 for x86_64; the bench's own packages
  are x86_64 only. The end-to-end tests' fixtures publish for the
  architecture they run on rather than for x86_64.
- **A .deb, an .rpm and an install script** beside the tarball on every
  release, each carrying the same static binary, man page and completions.
  The packages put them where a distribution keeps them, so `man luthier`
  and completion work straight away and the package manager removes it all;
  `install.sh` installs the tarball into `~/.local` without root, and
  refuses it unless its SHA-256 is the one the release wrote into the
  script. Their names carry no version, so `releases/latest/download/`
  links stay correct, and the build provenance attestation covers them too.
  The README now sends each distribution to its own.

### Security

- **rustls 0.23.45** (RUSTSEC-2026-0285). 0.23.43 accepted TLS 1.3
  handshake messages sent at the wrong encryption level. The handshake
  transcript is still authenticated, so nothing could be altered or
  completed through it; every fetch goes through rustls, so it is updated
  anyway. `cargo deny check` now runs in CI, and weekly, to catch the next
  one.
- **sevenz-rust2 0.23.** 0.21.3 and 0.21.4 harden its 7z header parsing
  against malformed archives: a panic, an infinite loop, an unbounded
  allocation and an overflow in the coder stream count. A 7z is parsed after
  its checksum matches the manifest, so reaching this needed a merged
  manifest pointing at a crafted archive. 0.21.1's path-traversal fix is in
  the crate's own extraction helper, which Luthier never calls: every entry
  still goes through `archive/safe.rs`.

### Changed

- **Building from source needs Rust 1.93**, up from 1.89. sevenz-rust2 0.21
  and later require it. The release binary is unaffected.

## [0.3.0] — 2026-09-27

### Added

- **Nix: a flake and a Home Manager module.** `nix run github:savashn/luthier`
  runs it; `programs.luthier` declares the packages to install, where
  downloads, libraries and plugins go, and whether anything not declared is removed, and applies it on every
  `home-manager switch`. See `docs/NIX.md`.
- **`import --prune`.** Also removes every installed package the file
  neither names nor needs, so the installation ends up exactly as the file
  describes and importing it again does nothing. With `--prune`, a file
  naming no packages removes everything.
- **Plugins from Nix profiles are detected.** `/run/current-system/sw/lib`,
  `~/.nix-profile/lib`, `~/.local/state/nix/profile/lib` and
  `/etc/profiles/per-user/<user>/lib` are searched alongside `/usr/lib`, so
  an engine installed from nixpkgs counts for the sample libraries it plays.

### Changed

- **`luthier export` and `luthier import` replace `env export` and
  `env import`**, with the same file format and the same options. A file
  0.2 exported still imports.
- **An exported file may hold some packages at a version and not others.**
  A `version` is a hard requirement wherever one is given, not only in a
  `pinned` file, and `registry` may be left out.

### Fixed

- **Plugins a Fedora or openSUSE package installed are found.** Those
  distributions put 64-bit plugins in `/usr/lib64/lv2`, `/usr/lib64/vst3` and
  `/usr/lib64/clap`, which detection did not search, so an engine installed
  with `dnf` counted as absent. `/usr/lib64` and `/usr/local/lib64` are
  searched now.
- **No CA certificates no longer means a crash.** The HTTP client was built
  up front and panicked on a machine without a CA store, taking `file://`
  URLs and `--offline` down with it. It is built on the first request, and a
  missing store is an error that says what to install.

### Removed

- **Environments.** `luthier env create`, `list`, `activate`, `deactivate`,
  `show`, `path` and `remove`, the global `--env` flag and `LUTHIER_ENV` are
  gone, and so is `environments` in the Home Manager module. Hosts see
  CLAP and VST3 plugins in `~/.clap` and `~/.vst3` whatever `CLAP_PATH` and
  `VST3_PATH` say, so an environment never isolated them; the variables
  reached only a DAW started from that shell; and each environment kept its own
  copy of every sample library. `export`, `import --prune` and pins do what they
  were for. Directories 0.2 created under `~/.local/share/luthier/envs` are
  left in place and no longer read; delete them when you no longer need what
  is in them.
- **The `.sha256` files beside release assets.** GitHub shows every asset's
  SHA-256 on the release page, and `gh attestation verify` checks it along
  with where the file was built.

## [0.2.0] — 2026-09-27

### Added

- **Build provenance for every release.** The release workflow attests the
  binary and the bench through Sigstore, so a download can be traced to the
  workflow and commit that built it:
  `gh attestation verify luthier-x86_64-linux.tar.gz -R savashn/luthier`.

### Removed

- **Third-party benches.** `bench add`, `bench remove`, `bench trust` and
  `bench untrust` are gone. Luthier reads the Open Audio Stack registry and its
  own bench, which corrects it, and nothing else; `bench list` shows the two.
  A `registries` list in `config.json` is ignored, and no longer written.
- **Bench signatures.** The bench is no longer signed or verified; it is
  trusted on HTTPS and GitHub, as the binary is. `refresh --allow-unsigned`
  and `luthier-registry keygen` / `sign` are gone, and a release is published
  as soon as its tag is built. **0.1 requires the signature and refuses the
  bench from this release on** (the Open Audio Stack registry keeps working):
  upgrade to read it. `SECURITY.md` states what this trusts.
- **Origin pinning.** With the sources fixed in the binary, a pin protected
  nothing and would have locked every user out the day a release moved a URL.
  The provenance record remains, for audit.
- **`--registry-path` is hidden.** It still works, for developing the bench
  against a checkout.

### Fixed

- **A SoundFont library suggested a player nobody could install.** The only
  SoundFont engine known was `fluida-lv2`, which neither registry carries;
  `fluidsynth-clap`, which the Open Audio Stack registry does, is suggested
  too. It links the system's `libfluidsynth`.
- **A closed pipe no longer panics.** `luthier completions zsh | head`
  panicked outright, and `luthier --json search | head` on the first write
  after `head` exited. Luthier now ends quietly with status 141, as other
  command-line tools do.

## [0.1.0] — 2026-09-27

The first release: everything below is new.

### Added

- **Commands.** `refresh`, `search`, `info`, `install`, `list`, `verify`,
  `update`, `remove`, `cleanup`, `pin`/`unpin`, `cache list`/`clean`,
  `bench list`/`add`/`remove`/`trust`/`untrust`, `location`, `env` (create, list,
  activate, deactivate, show, path, remove, export, import), `completions`
  and a man page the binary generates itself. Every command speaks `--json`,
  and every destructive one needs `--yes` when stdin is not a terminal —
  `--json` says how to render an answer, never that consent was given.
- **Formats.** CLAP, VST3, LV2 and sample libraries, installed from
  `.tar.gz`, `.tar.xz`, `.zip` and `.7z`, on Linux x86_64. Destinations are
  derived from the format, never named by a manifest.
- **Two registries read together.** The curated bench and the Open Audio
  Stack registry, merged in configured order so a local manifest can correct
  a derived one. Which packages play `sfz`, `sf2` and `drumgizmo` content is
  a list every build carries, which any bench's `engines.toml` adds to, so a
  library read from a registry with no field for that still knows what it
  needs — and an engine installed by a distribution still counts.
- **The default bench, in `bench/`.** Six manifests filed as `<id>.toml`:
  what the Open Audio Stack registry cannot express — two `external` engines,
  three DrumGizmo kits it has no `contains` value for, and one shadow that
  says at the top of the file why it exists and what would retire it. It is
  MIT rather than LGPL, and ships as the `bench.tar.gz` release asset, which
  is what a detached signature can be published beside.
- **Environments.** `--env` and `LUTHIER_ENV` redirect the per-installation
  parts of a layout; `env export` and `env import` reproduce an installation
  elsewhere, pinning every version including dependencies.
- **Locations on another disk.** `location set cache|libraries|plugins <dir>`
  moves downloads, sample libraries or plugins into a directory of the user's
  choosing — an external disk, typically — and `location reset` puts one
  back. The directory must already exist and is never created: while its
  disk is not mounted, anything that would write to it or delete from it is
  refused instead of filling the disk underneath. A location that packages
  are installed in cannot be moved away from until they are removed, and
  `location search-path` prints the exports hosts need to find plugins
  outside `~/.clap`, `~/.vst3` and `~/.lv2`.
- **Registry provenance.** A bench's origin — scheme, host and port — is
  pinned on first fetch, and one that later answers from somewhere else is
  refused before anything is downloaded from the new host.
- **Registry signatures.** A bench may publish a detached Ed25519 signature
  beside its snapshot; it is verified between the download and the extractor,
  and the signing key is pinned exactly as the origin is. `bench add --key`
  and `bench trust` require a key from the first fetch, `refresh
  --allow-unsigned` accepts a missing signature for one run without
  discarding the pin, and a signature that fails to verify is refused
  whatever any flag says. `luthier-registry keygen` and `sign` are the
  publishing side. The default bench ships with its public key built in, so
  even the first fetch is verified rather than pinning whatever signed it.
- **A bench that cannot be reached costs only itself.** `refresh` asks every
  configured bench, reports per bench, and keeps the snapshot a failed one
  already had; only a run where nothing could be refreshed is an error.
- **A bundle in the wrong shape is left alone, not taken apart.** A directory
  whose name claims a plugin format is listed and skipped rather than
  descended into: DPF's `ProM.clap` holds a binary next to the presets it
  loads, and deriving a rule for the binary alone installed a plugin stripped
  of its content.
- **Content that nothing plays is reported, not refused.** A library says
  what it holds; before downloading, the plan says what playing it takes and
  which engine is a command away. What a user does with a folder of samples
  is their business, and a registry with no field for what plays what — the
  Open Audio Stack's — would otherwise make every library it carries
  uninstallable.
- **Sample content from a registry that carries no install rules.** Where an
  artifact declares a `library`, the rule is read from the archive's shape —
  one wrapper directory, or none — and the content installs as
  `<library root>/<package id>`, a path that stays put across releases even
  though the directory inside the archive is named after a commit.
- **Refusal before the download.** A release is checked against what this
  build can actually install while the plan is being made: an artifact whose
  rules must be derived from its archive is refused unless it declares a
  format derivation can read. The Open Audio Stack registry carries
  standalone programs, VST2 builds and sample content, and each of those used
  to be downloaded in full — up to gigabytes — before the installer turned it
  down with a message about the archive.
- **A hardened extractor.** One extraction policy for every container, with a
  38-case malicious-archive corpus that asserts both the refusal and that
  nothing was written outside the extraction directory.
- **Registry tooling.** `luthier-registry validate` (the registry's CI gate,
  which builds without the network or an archive decoder), `hash-url`,
  `inspect`, `check-updates` against GitHub, and `schema`.

### Security

- No install scripts, and no field that could add one. A manifest cannot run a
  command or name a destination, which is what keeps a merged registry pull
  request from being code on a user's machine.
- Nothing is installed system-wide and root is never required. System plugin
  directories are read to detect distribution-provided packages and are
  excluded from the managed locations an uninstaller may delete from.
- Every artifact is verified against its manifest checksum before it is
  extracted, cache hits included.

[Unreleased]: https://github.com/savashn/luthier/compare/v0.11.0...HEAD
[0.11.0]: https://github.com/savashn/luthier/compare/v0.10.0...v0.11.0
[0.10.0]: https://github.com/savashn/luthier/compare/v0.9.0...v0.10.0
[0.9.0]: https://github.com/savashn/luthier/compare/v0.8.0...v0.9.0
[0.8.0]: https://github.com/savashn/luthier/compare/v0.7.0...v0.8.0
[0.7.0]: https://github.com/savashn/luthier/compare/v0.6.0...v0.7.0
[0.6.0]: https://github.com/savashn/luthier/compare/v0.5.0...v0.6.0
[0.5.0]: https://github.com/savashn/luthier/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/savashn/luthier/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/savashn/luthier/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/savashn/luthier/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/savashn/luthier/releases/tag/v0.1.0
