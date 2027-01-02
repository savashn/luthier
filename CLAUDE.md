# CLAUDE.md

Working notes for Luthier, a CLI package manager for FOSS Linux audio
software. Not a DAW: no audio engine, no plugin host, no MIDI, no GUI.

## Commands

```console
cargo test --workspace                     # 971 tests (258 the GUI's), fully offline
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all
cargo run -p luthier-registry-tool -- schema > schemas/package-v1.json   # after type changes
cargo deny check                           # advisories, licences, sources (deny.toml)
make build                                 # cargo build --workspace
make test                                  # cargo test --workspace
make lint                                  # cargo clippy, as above
make fmt                                   # cargo fmt --all
make check                                 # fmt --check, clippy, tests, cargo deny
make update-all                            # flake.lock and Cargo.lock, then check and the desktop build
make nix-build                             # nix build .#luthier -L
make nix-build-desktop                     # nix build .#luthier-desktop -L
make run ARGS="list"                      # nix run .#luthier, under LUTHIER_ROOT (default /tmp/luthier-test)
make run-desktop                           # nix run .#luthier-desktop, under LUTHIER_ROOT
make update                                # cargo update: newest versions the ranges and the MSRV allow
make upgrade                               # cargo upgrade --incompatible, then cargo update (cargo-edit)
make flake-update                          # nix flake update (flake.lock)
nix build .#luthier -L                     # the command line; runs the suite in the sandbox
nix build .#luthier-desktop -L             # the desktop app, with the command line
nix fmt                                    # after editing flake.nix or nix/
nix eval --impure --raw --file nix/tests/eval.nix   # the Home Manager module, evaluated (CI runs it)
```

The development machine is NixOS with no Rust toolchain installed. The
flake's `devShells.default` has it, with clippy, rustfmt, rust-analyzer,
cargo-deny, cargo-edit, pkg-config and nixpkgs' AWS-LC; `.envrc` loads it through
direnv on `cd`, otherwise prefix a command with `direnv exec .` or run it
inside `nix develop`.

Under Nix, aws-lc-sys links nixpkgs' `aws-lc` instead of compiling its
vendored copy: nixpkgs exports `AWS_LC_SYS_USE_SYSTEM=1` for every Rust
package since 2026-11 (`cargoUseSystemLibs`), and a build without a system
AWS-LC panics in aws-lc-sys's build script. The release binaries are built
outside Nix and still compile the vendored copy.

CI also checks the MSRV with Rust 1.93 (`cargo check --all-targets`). A
dependency update that raises it fails there; `cargo update` already picks
the newest version that allows 1.93.

`nix` does not work in Claude Code's sandbox on that machine, because the sandbox forbids
creating Unix sockets, which the Nix daemon needs ("cannot create Unix domain
socket: Operation not permitted"). The daemon itself is running; the user runs
`nix` commands (`make nix-build`, `make flake-update`, `make update-all`) outside the sandbox.
It does work in a Claude Code cloud session; evaluate `nix/tests/eval.nix` from
a fresh clone there, since it copies the checkout, `target/` included, into the
store.

Manual run against extras, which lives in this repository under `extras/`:

```console
cargo run -p luthier -- --root /tmp/luthier-test --registry-path extras \
  --yes install lsp-plugins
```

Always pass `--root` when testing by hand. Without it the binary writes to the
real `~/.clap` and `~/.vst3`.

## Crate map

| Crate | Contains | Must not contain |
|---|---|---|
| `luthier-manifest` | schema types, parse, validate, SPDX, path/hash newtypes, manifest discovery | async, HTTP, *installation* policy |
| `luthier-core` | registry, resolver, download, archive, install, state, scan, `api::{Session, Storage}` | anything CLI-shaped |
| `luthier` | `luthier` binary: clap args, rendering | **any business logic** |
| `luthier-registry-tool` | `luthier-registry` binary: validator + authoring helpers | dependency on `luthier` |
| `luthier-desktop` | `luthier-desktop` binary (Slint, GPL-3.0): window, keyboard map, worker threads calling `api::Session` | business logic; dependency on `luthier`; being a default member |

`docs/ARCHITECTURE.md` §"What each crate holds" lists every module and what it
carries; this table is only the boundary rules.

The `luthier` crate holding no decisions is a hard rule — a GUI is planned and will call
`api::Session` unchanged. If the CLI needs to decide something, add it to
`luthier-core::api`.

Changing a location is `api::Storage`, not `Session`: a session's `Layout`
already has the locations applied, and a reset needs the layout from before.

Modules are files, not `mod.rs` directories: `archive.rs` beside `archive/`.
The one exception is `crates/luthier-core/tests/support/mod.rs`, which must
stay a `mod.rs` because cargo compiles every direct child of `tests/` as its
own test target.

`luthier-manifest` staying async-free is load-bearing, and now enforced rather
than asserted: `luthier-registry-tool` has an `authoring` feature, on by
default, carrying everything that needs the network or an archive decoder
(`hash-url`, `inspect`, `check-updates`, `validate --check-urls`). Built with
`--no-default-features` it pulls 70 crates instead of 164 — no tokio, no
reqwest, no zip/tar/7z/xz, no `luthier-core` — and still validates and prints
the schema. That is what registry CI runs on every pull request, and the
manager's own CI builds it that way so the configuration cannot rot.

This is why `manifest_files` lives in `luthier-manifest` rather than
`luthier-core`: validating a tree should not need a runtime to list files.
`luthier-core` re-exports it, so there is still one implementation of the rules
— notably that a symlink in an untrusted snapshot is skipped. Discovery is not
the "filesystem policy" the crate map bans; that means `Layout`, destinations
and ownership, which stay in `luthier-core`.

The same rule applies to `install::derive`, which reads install rules out of an
extracted tree. `luthier-registry inspect` prints what it returns and the
installer will act on it, so there must be exactly one implementation or the
tool's suggestion and the manager's behaviour drift apart — which is how LV2
came to be dropped from every manifest written with `inspect`. It lives in
`luthier-core` because deriving what to install *is* installation policy, and
the crate map keeps that out of `luthier-manifest`.

## Invariants — do not break these

1. **Manifests never name a destination.** An install rule gives `format` +
   `source` (path inside archive) + `kind`; the destination is derived from the
   format's root. A `destination` field would be an arbitrary-write primitive
   for anyone with a merged registry PR. Optional `rename` is a single filename,
   validated as such.
2. **No install scripts, ever.** No field exists to run a command, and none
   should be added.
3. **One extraction policy.** All of it lives in `archive/safe.rs`. Never call
   `tar::Archive::unpack` or `ZipArchive::extract` — they apply their own
   policy. Per-format modules decide only *what entries exist*.
4. **Verify before extract, extract before install.** `Downloader::fetch`
   cannot return a file that failed its checksum. One level up,
   `OasRegistry::fetch` (and `HttpSnapshotRegistry::refresh`, which no
   default source uses now) parses a snapshot fully before it replaces the
   one on disk, so a broken snapshot never replaces a good one. For OAS, one
   that yields no package counts as broken: every field of a file is optional
   to the parser, so a reshaped index reads as an empty one.
5. **`Layout` is injected everywhere.** Nothing deep in the call graph reads
   `$HOME` or calls `dirs::home_dir()`. This is what makes the suite hermetic.
6. **State is authoritative for ownership; scanning is advisory.** Never delete
   a file because its name matches a package.
7. **Determinism.** Resolution branches on package ID, never iteration order
   (`BTreeMap`/`BTreeSet`, sorted edges, releases sorted by version). Lock files
   depend on this later.

## Gotchas found the hard way

- **`Path::components()` normalizes interior `.` away**, so `a/./b` slips past a
  component-based traversal check. Path validation in `luthier-manifest/src/path.rs`
  is deliberately *textual*.
- **Real tarballs are `./`-prefixed.** GNU tar writes `./` entries for
  `tar -C dir .`; Surge XT ships that way. `archive/safe.rs::normalise` strips a
  *leading* `./` only — interior `.` and any `..` stay refused.
- **Packs have no artifacts.** `kind: pack` (and `external`) must skip the
  artifact requirement in `resolver::select_version`, or they fail with
  "no release for <target>".
- **The `zip` crate refuses to write duplicate names**, so a fixture with
  one is the written archive patched afterwards
  (`zip_whose_headers_disagree_is_refused`); `name/` plus `name` is the
  collision it writes as it is.
- **`spdx` rejects deprecated ids at parse time**, so `GPL-3.0` surfaces as
  `InvalidExpression`, not our `Deprecated` variant.
- **zip 9 reads less than it is told.** It decodes a name by its bytes,
  ignoring the UTF-8 flag: valid UTF-8 is read as UTF-8, anything else as
  CP437, which never fails. zip 8 went by the flag, so a name that is
  UTF-8 without the flag, or flagged and not UTF-8, comes out differently
  than it did, and a `source` that `inspect` derived from such an entry
  under zip 8 may no longer match. It also builds an entry's Unix mode
  from its DOS attributes when the entry says it was made on DOS, which
  would pass a link for a file and drop an executable bit, so
  `zip_archive.rs` reads the mode from the upper half of the external
  attributes itself, as zip 8 did, and 7z reads the type there whether or
  not bit 15 is set (`safe::claimed_mode`; one type check for both,
  `SafeExtractor::check_type`). Since 9.2 an entry opens whatever its
  method, and one with no decoder fails on the first read, so a file is
  checked against `SUPPORTED_COMPRESSION_METHODS` before it is created,
  which keeps `UnsupportedMethod`. A directory is never read, so it is not
  asked; a traversal with no decoder is reported as the method, since a
  name is judged when its file is created. A name the central directory
  lists twice is `Duplicate`, found by reading the records, since the
  crate keeps one entry per name; a local header that disagrees with the
  central directory is `HeadersDisagree`, checked entry by entry
  (`enforce_header_consistency`), which also compares timestamps, sizes
  and CRCs, and since 9.3 Unicode Path fields, which can refuse a real
  archive: every zip in extras installs under 9.3; the Linux zips sampled
  from OAS passed before 9.3 and were not sampled again. 8.x was pinned
  while 9 was a prerelease; RUSTSEC-2026-0367 to 0369 are fixed only in 9.
- **`sevenz-rust2` takes no default features**, only `deflate` and
  `bzip2`, whose decoders zip already brings in (FreePats publishes
  Deflate 7z). A method still missing — PPMd, Deflate64 — is
  `ArchiveError::UnsupportedMethod`, never `Corrupt`; a test cannot write
  one, since the feature that writes a method also reads it. The
  dev-dependency adds `compress` because only the test fixtures write
  archives. It is in its own
  Dependabot group so that a release raising the MSRV again holds back only
  itself.
- **DPF-Plugins ships `ProM.clap` as a directory**, not a shared object, so no
  rule is derived for it and `ClapInstaller` would refuse one: relaxing that
  would install something no host is guaranteed to load. Derivation does not
  look *inside* it either — the binary in there sits beside the
  `resources/presets/*.milk` it loads, and installing the two apart is worse
  than installing neither. This is what retired the `dpf-plugins` shadow.
- **The static binary is not built on 22.04.** Ubuntu 22.04's musl-tools
  (1.2.2) cannot link a static PIE, which is how Rust links a musl binary:
  musl-gcc learned `-static-pie` in 1.2.4, and before that links `Scrt1.o`,
  so the binary passes `file` and `ldd` and crashes on its first
  instruction. The first v0.9.0 tag shipped nothing for it. The desktop
  app needs 22.04 for its glibc floor, so release.yml builds the two in
  separate jobs, and ci.yml's `musl` job builds and runs the static binary
  as `cli` does, since nothing else in CI builds against musl.
- **MSRV is 1.93**, set by `sevenz-rust2` 0.21+. It was 1.89 before, because
  `File::try_lock` is used instead of an `fs4` dep.
- **A download ceiling is per artifact, not global.** `Downloader::ceiling`
  reads the manifest's `size`; the fixed 4 GiB default applies only when a
  manifest declares none. A global ceiling made CrocellKit (5.26 GiB)
  uninstallable on every machine. `ExtractLimits::for_download` scales the same
  way, by ratio rather than by a fixed figure.
- **A `.part` file survives a failure that says nothing about its bytes.**
  Transport failures and `--offline` keep it so the next *command* resumes;
  anything about the bytes themselves (checksum, size, ceiling) deletes it. See
  `keeps_partial`.
- **`Session::index()` returns a borrow and memoises.** `install` used to build
  the merged index three times. Refresh does not read the index, so there is
  nothing a later call could see that the first did not. The two detection
  scans memoise for the same reason: `install` ran each twice, and a session is
  one command.
- **The OAS listing may be summaries; a package's own document is fetched
  when needed.** Since open-audio-stack-registry#933, `plugins/index.json`
  may hold each package's latest version only, every file without `url`
  and `sha256` (`OasPackage::is_summary`: all files lack both; a file
  lacking one is broken, as before). Such an entry has
  `IndexEntry::summary` and no artifact. `Session::prepare(Prepare::<command>)`,
  called by the CLI after `refresh_due` (and after `update`), decides in
  core what to fetch: the packages named, with retries (warned about
  offline), and for a resolving command the installed ones recorded as
  from that source, impatiently, and then what any of these depends on;
  nothing for search/remove/autoremove. It
  refuses to run once the index is built (it is built once). Documents go
  from `plugins/<org>/<name>/index.json` into
  `<snapshot dir>/packages/`, beside the snapshot so `cache clean` keeps
  it. A kept document is used only while `is_current`: same slug, same
  latest version, same files position by position less `url`/`sha256`
  (the spec guarantees the order). Never fetch every document on refresh:
  that is 400+ requests a day and undoes the PR's point. The listing
  over-counts — whether a file is an archive this build reads is in the
  URL — so a package can turn out uninstallable once read; it stays a
  summary saying so (`unavailable`) and is not fetched again until the
  listing moves. One whose latest version has no archive at all is not in
  the index, but a command that names it, or finds it installed, fetches
  its document all the same, since an older version may install. `import`
  reads its file before the session fetches, since
  stdin can be read once. `298f922` once refused such a listing as an
  index of nothing; a truly reshaped one still is.
- **Extras is built in; the OAS index refreshes itself.** `build.rs` embeds
  every manifest `manifest_files` finds in `extras/` (`registry/builtin.rs`,
  `RegistrySource::BuiltIn`, named `extras`), so a binary reads exactly the
  extras it was released with and nothing is fetched for it; `refresh` skips
  it (`is_built_in`), so it can never make a refresh that reached nothing
  look partial. A command that reads a registry calls `Session::refresh_due` before anything reads the index:
  the OAS index is fetched if it is missing or was last asked more than
  `AUTOMATIC_REFRESH_AFTER` (a day) ago, with the `ETag`/`Last-Modified` the
  provenance record kept, so an unchanged index costs a 304 and no bytes. Those
  validators are sent only while the snapshot on disk hashes to the recorded
  SHA-256, and to the recorded URL. The automatic fetch is
  `Downloader::impatient` (one try, 5 s to connect, 10 s per read), never
  fails the command, and is skipped under `--offline`. Refreshes take
  `Layout::registries_lock_file`, never the state lock, so reading packages
  never stops an install from starting: an automatic one skips while another
  runs, `refresh` waits for it. `refresh` is conditional too.
- **Every refusal in `remove` happens before the first delete**, and the state
  file is committed per package as `install_at` does. Deleting first and
  checking later left earlier packages gone from disk and still recorded —
  state that disagrees with itself, which `verify` reports as missing files and
  `install` refuses to fix because the package reads as satisfied. Naming a
  package twice is one removal, not two.
- **Removal decides file by file and follows no link.** Keeping a whole
  bundle because one file in it changed left a plugin hosts still loaded, or a
  library no command could reach, since the package was already gone from
  state. `install::remove_entry` deletes what still hashes as installed and
  keeps the rest; `remove_dir_all` never followed a symlink, and deleting file
  by file must not start. `upgrade` refuses up front (`LocalChanges`) rather
  than silently discarding the same edits.
- **A bare file is named by its URL.** The cache knows an artifact only by
  digest, and for `archive = "none"` the published name is what says the file
  is a CLAP. `archive::place` puts it through `SafeExtractor` like any entry
  and sniffs the bytes first; `ArchiveFormat::from_filename` is the one list
  of what may be bare (`.clap`, `.sf2` — never `.vst3`, a directory on Linux).
- **`Path::starts_with` is not containment.** `~/.clap/../x` starts with
  `~/.clap`. `Layout::is_managed_location` requires plain components strictly
  below a root, and never a root itself — roots nest, so that means *any*
  root.
- **The sources are fixed, and `config.json` cannot name one.** Luthier
  reads OAS and extras, its own list, nothing else — the user's decision, not a
  missing feature. `Config::registries` is `#[serde(skip)]`, so the file
  cannot name one; it stays a field only so a test or a front end can
  hand a `Session` different sources. Do not bring back 0.1's `bench add`, or any way to add a source, and do not
  add pinning of an origin: with the URL compiled in, a pin protects nothing
  and locks everyone out the day a release moves it.
- **The Home Manager module runs luthier; it does not reimplement it.**
  `nix/hm-module.nix` writes the declared packages to a file in the export
  format and calls `import --keep-going [--prune]`, so verification and
  placement have one implementation. Anything the module needs is a CLI
  feature first (that is how `--prune`, `--keep-going` and the line-by-line
  progress off a terminal came to exist). By default (`apply =
  "background"`) activation only links `wanted` to the script for this
  declaration and starts `luthier.service` with `--no-block`: the NixOS
  module kills activation after five minutes, and a sample library takes
  longer. The service deletes `applied` before it runs a declaration and
  writes it only when every step succeeded, loops while a switch declared
  something newer meanwhile, is never restarted by sd-switch
  (`X-SwitchMethod = keep-old`), and is started at login by
  `luthier-resume.service`, never wanted by a target itself — the login
  and sd-switch would wait for it. A failed run exits 75 and systemd
  starts it again 15 minutes later (`RestartForceExitStatus`, never
  `Restart=on-failure`, which would also restart a run the OOM killer
  took, uncounted and without end), three times, counted per declaration
  in `attempts`, replaced whole like `applied`; the fourth failure exits
  1, deletes the count and says so, and nothing restarts it until a
  switch or login, which also clear the count and use `restart` instead
  of `start` while it waits (a `start` would queue behind the wait).
  Unbounded, a download that keeps failing its checksum would be fetched
  again every quarter of an hour. Notifications are on by default: a run
  is announced once it has taken a minute, `announced` stays through the
  retries so the try that succeeds says so however quick, and giving up
  is always told. The runner's PATH is coreutils alone (no `sed`). The
  state directory is under
  `xdg.stateHome`, fixed at build time: activation and the user manager
  need not share `$XDG_STATE_HOME`; for the same reason, with
  `xdg.enable`, `luthier` runs with Home Manager's `XDG_CONFIG_HOME`,
  `XDG_DATA_HOME` and `XDG_CACHE_HOME`, or the service would apply the
  declaration to another installation than the shell reads. No import
  runs while a `location set` failed: it would install into the old
  location, the home disk on a first run. One race is accepted: a switch between
  the runner's last look at `wanted` and its exit has its start merged
  into the finishing job, and waits for the next login or switch. Every
  call is wrapped so a failure warns and the switch continues. Test a
  change to it with `nix/tests/hm/run.sh`: a flake of its own builds
  `activationPackage` with real Home Manager, and the script runs the
  service's runner, the apply script and the activation block in a scratch
  `HOME` and checks what they did — never activating, which touches the
  real profile. It needs the network (the OAS index, matsuri from GitHub),
  so it is run by hand and not in CI; extend it with the module.
  `nix/tests/eval.nix` is the part CI runs: it only evaluates. The module
  gets the flake's `packages` (`lib.modules.importApply`, `flakePackages`)
  and defaults to those, not to `pkgs.callPackage` on the configuration's
  `pkgs`: a binary cache holds the flake's derivations, and the same recipe
  against another nixpkgs is another derivation, built on every machine.
- **The Nix build's inputs are listed twice**: the `lib.fileset` in
  `nix/package.nix` and `nix/desktop.nix`, and `paths` in `nix.yml`. A file
  the build reads that the workflow does not watch changes the derivation
  without CI building it, or caching it; add a file to both or neither.
- **The binary cache is turned on by the user, never by the flake.**
  `savashn.cachix.org` is set in the system's Nix configuration
  (`docs/NIX.md`); the flake has no `nixConfig`, since the daemon ignores
  its substituters for a user not in `trusted-users`, which on NixOS is
  everyone but root, and never reads an input's. Cachix holds the signing
  key, so there is still no key to guard; the auth token reaches only
  `nix.yml`'s build job on a push to `main`, never a pull request or the
  `module` job, which evaluates unpinned Home Manager with `--impure`. A
  release is served because a tag names a commit `main` already built and
  nothing in the build reads the revision; keep it that way, or tags miss
  the cache. `SECURITY.md` *Trusting the binary cache* states the risk.
- **There are no environments, by decision.** 0.2 had `luthier env`,
  `--env` and `LUTHIER_ENV`; 0.3 removed them because `CLAP_PATH` and
  `VST3_PATH` only extend the standard locations (no real isolation), the
  variables reach only hosts started from that shell, and every environment
  duplicated its sample libraries. Reproducibility is `export`/`import
  --prune`, pins and the Home Manager module. Do not bring environments back.
- **The desktop app opens a browser itself, not through Slint.**
  `nix/desktop.nix` and `packaging/appimage-AppRun` add libraries to
  `LD_LIBRARY_PATH` that are for the app alone, and Slint's
  `Platform.open-url` passes the whole environment on, so a browser built
  against others could fail to start with nothing said. The wrappers save
  what the path was in `LUTHIER_LD_LIBRARY_PATH` and `browser.rs` gives the
  opener that. A wrapper that adds to the path must save it first.
- **Build nothing that needs the network or a CA store eagerly.** The HTTP
  client is built on the first request (`Downloader::client`): the Nix
  sandbox has no CA store, and building it up front panicked every test that
  only read `file://`. `nix/package.nix` adds `cacert` for the suite's local
  HTTP server.
- **Flathub DAWs were tested in Docker, not on the host.** A privileged
  `fedora` container with `flatpak`, a non-root user (`runuser`), Ardour from
  Flathub, and plugins installed with luthier. Inside the sandbox:
  `ardour9-lua` lists plugins only after
  `AudioEngine:set_backend("None (Dummy)", "", "")` and `AudioEngine:start(false)`
  (without them `list_plugins()` segfaults, and reading `PluginInfo.type`
  aborts — use `unique_id`); `/app/lib/ardour9/ardour-vst3-scanner -f <bundle>`
  loads a VST3 given `LD_LIBRARY_PATH=/app/lib/ardour9`. The findings are in
  `docs/FLATHUB.md`.
- **Nothing is signed, by decision.** Extras is part of the binary, and
  trusted on HTTPS and GitHub as it is; `SECURITY.md` *Trusting GitHub* states
  the risk.
  0.1 signed it (Ed25519, key compiled in) and briefly used minisign; both
  were removed. Do not reintroduce signing without the user asking — it puts
  a manual step with a secret key into every release.
- **Formats are chosen per package and kept by choice, not by files.**
  `formats::FormatSelection` decides what a package installs in: a choice
  made for it now (`--format`, the answer to the question at a terminal,
  an export file's `formats`), else the choice recorded in state
  (`InstalledPackage::chosen_formats`), else `config.json`'s `formats`,
  else everything it offers. Only an explicit choice is recorded; a package
  nobody chose for keeps getting every format, new ones included. Whether
  an installed package is satisfied compares the recorded choice, never
  its files: a derived release can claim a format its archive lacks, and
  comparing files would reinstall it on every command. A changed choice at
  the same version is `Disposition::Reformat`. After any replacement, what
  the old record had and the new one does not is deleted as `remove`
  deletes (`superseded_entries`) — before this, an upgrade that renamed a
  file left the old one behind, unrecorded. `remove --format` takes some
  formats and keeps the package, with the rest as its choice; formats are
  told apart by the plugin root an entry sits under. A choice of every
  plugin format (`formats::every`, what "all" and every box ticked send)
  is recorded as such, so it wins over the preference and takes new
  formats; an export file's `formats = []` drops a recorded choice, which
  is what the Home Manager module writes for `null`. Rules are filtered
  only where something narrowed the formats (`Effective::keep`): a
  package nobody narrowed installs everything its archive holds, claimed
  or not. What ticks and answers ask for is decided in
  `formats::from_ticks`, never in a front end. A change of formats is
  refused over local changes, as an upgrade is (`local_changes`), and
  under `--keep-going` a choice that matches nothing fails that package
  at install (`FormatSelection::lenient`), not the resolution.
- **A plan carries its own refusal** (`InstallPlan::blocked` / `refusal()`).
  A front end raises that rather than calling `install` and letting the
  installer re-derive a verdict from freshly-read state; two derivations can
  disagree, and then something nobody confirmed gets installed.
- **An install is undone until the state names it.** The journal and the
  backups of the version replaced outlive the placing and go only once the
  state file is written; `install::recover_interrupted` reads the state to
  tell which side a dead run fell on. It runs before installs, removals and
  plans, must be safe to run twice, and keeps a journal it cannot read.
- **Requirements found late are learned, then the walk starts again.** The
  resolver does not backtrack, so a requirement met after its package was
  decided goes into `Learned` and the walk runs again knowing it; otherwise
  the answer depended on which ID sorts first. `ResolveRequest::hold_others`
  is the same for installed packages the command does not touch: nothing is
  moved past what one of them needs.
- **Releases are chosen in `Manifest::releases_by_preference`**, stable
  before pre-release unless a pre-release is installed, and "any version" is
  met by a pre-release though semver's `*` is not (`resolver::meets`). What
  `search` and `info` name as the version is `Session::release_to_get`, the
  one an install would bring to this target.
- **A kept OAS document can be wrong while the listing looks current**:
  upstream corrects a URL or checksum at the same version and the listing
  shows neither. A download that is gone or does not match makes the source
  forget the document (`RegistryProvider::distrust`), so the next command
  fetches it again.
- **The window confirms lines, and runs only what still comes to them.**
  `Job::Install` carries what was shown; planned again, anything else
  installs nothing. A key acts on a package only while the details shown are
  those of the row selected (`detail-is-of-row`).
- **`--json` is not consent.** It says how to render an answer. Destructive
  commands need `--yes`, exactly as they do on any non-interactive stdin —
  and at a terminal too, since under `--json` the preview is silent and a
  question would be about a list nobody saw (`confirm` in `main.rs`).
- **A `.part` is never held by a package.** Its digest names what the finished
  file will hash to, so matching it against installed artifacts reports a
  truncated download as in use and keeps `cache clean` from ever collecting it.
- **The commands follow apt and Homebrew, by decision.** `update` fetches the
  package lists (`Session::refresh`; the method kept its name) and counts
  what can be upgraded; `outdated` lists it; `upgrade` upgrades the named
  packages, or with none named every explicit one, after a confirmation;
  `autoremove` removes orphans. 0.4's `refresh`, `cleanup` and
  `update <package>` are gone with no alias: nobody used Luthier yet.
  `upgrade --self` stays apart from `upgrade`: packages never need root,
  and a .deb or .rpm Luthier goes through sudo.
- **An installed package no source can supply is a fixed point.**
  `resolver::frozen` lists, before the walk, every installed package no
  source carries or builds for this target, and everything those reach
  in the state (`Frozen::NeededBy`). The resolver resolves each one at
  the installed version, from the state when no release of that version
  is published (`Resolution::kept`), and checks every requirement
  against it, so a gone package never fails a resolution and nothing
  moves what it was built against — its manifest, and with it what it
  supports, is gone. A requirement it cannot meet is
  `ResolveError::KeptConflict`, naming what holds it, whichever was
  reached first. Computed up front because a hold must not depend on
  whether its holder was reached: it stays installed either way. Only a
  gone package an explicit one or the command's roots reach holds
  anything (an orphan is `autoremove`'s), and none in
  `ResolveRequest::leaving`, what an `import --prune` is about to remove
  — or a file that drops the holder and moves what it held could never
  be imported. "No build here" uses `newest_installable`, the resolver's
  own choice, so yanked releases and uninstallable artifacts do not
  count, and `outdated` uses it too; a kept package whose installed
  release is still published (yanked included) resolves through its
  source, so `--force` reinstalls it, and one with nothing to fetch is
  `NotReinstallable`, never a silent no-op. A kept package is in the
  plan (`InstallPlan::kept`), and asking for one by name marks it
  requested.
- **What `import --prune` removes is a fixed point.** `import_leaving`
  starts from everything installed but the file's roots, resolves with
  that as `leaving`, and takes what the resolution neither reaches nor
  keeps (nor reaches through what it keeps) as the next set, until it
  stops changing; that set is both what is removed (`InstallPlan::prune`)
  and what holds nothing. It starts optimistic on purpose: the installed
  graph is the one before the upgrade, and a gone package the new
  release dropped would otherwise hold, and refuse, the very import that
  removes it. Worked out for the plan, and once more by `import` under
  the lock it installs and removes under; what it removes is the plan's
  list where that second answer agrees, less anything a package installed
  since needs (`shown_and_unneeded`, and `still_unneeded` again after the
  install), never a package nobody was shown; only that list holds
  nothing while the install resolves, and what it shows and keeps is
  named (`prune_kept`). While any
  source failed to load nothing is removed (`prune_withheld`, in the
  plan and the outcome): what that
  source carries would read as unwanted, and the module runs it
  unattended. The install still goes ahead. Nor while a package failed
  under `--keep-going` (`prune_held_for_failures`). That install was
  resolved with the list as `leaving`, so a gone package on it held
  nothing and can be left installed with a dependency moved past what it
  needs, until a run succeeds and removes it: accepted, since it takes a
  gone package, a prune and a failure at once.
- **An import upgrades nothing installed.** `ResolveRequest::keep_installed`
  keeps an installed package at its version wherever every constraint
  allows it; the resolver does not backtrack, so a kept version a requirer
  reached later cannot use is let go of (or, when it was not kept, the
  kept requirers whose requirement what the others settle on does not
  meet: `let_go_of_requirers`) and the walk runs again. No version left to
  choose while a kept requirer asks for one is such a clash too, since
  both requirements can arrive before the package is decided. `install`
  still moves what it touches, as apt does; the Home Manager module
  imports whenever the declaration changes, and upgrading there moved
  packages for unrelated reasons.
- **`outdated` and `upgrade` share one survey, or they disagree.**
  `Session::survey` reads `resolver::frozen` rather than predicting it.
  `upgrade` with nothing named resolves every explicit package; what the
  resolver keeps is an `Unavailable` (`NotCarried`, or `SourceUnreadable`
  while a source failed to load, since the index cannot tell the two
  apart; `NoReleaseForTarget`; `NeededByUnavailable`), an update is
  listed where an explicit package reaches it, at the version that
  resolution lands on (a requirement holding a dependency back holds it
  back in both), and an orphan's is `Orphaned`. An explicit package whose
  upgrade cannot be resolved is held back, as apt keeps one back
  (`resolve_upgrade`, `Unresolvable`, `ResolveRequest::held`): it and
  what it needs stay at the version installed, as for a gone package, so
  the rest upgrades without moving a shared dependency past what it
  needs (`HeldBy`, reported as `NeededByHeldBack`). So is one whose new release needs an
  `external` that is missing. Held back is what fails on its own, never what sorts last; where roots resolve alone and
  clash only with each other, a minimal set that clashes, found in order
  of ID, is held back whole, one clash at a time, since which one moves is the user's call.
  If even holding everything resolves nothing, `outdated` still lists
  what it can and `upgrade` says why. Named, a package is refused rather
  than held. The plan carries `held_back`, `holding` and the `roots` it
  resolved, and `Session::upgrade` executes those — minus any removed
  meanwhile, which the outcome names — not ones worked out again after
  the user answered.
- **`autoremove` removes the list it showed.** `Session::autoremove`
  checks it again under the lock and refuses (`NoLongerUnneeded`) if one
  was asked for by name, became needed, or became the last player of
  content meanwhile; one another command already removed is skipped and
  named (`RemoveOutcome::no_longer_installed`).
- **An explicit package is never demoted.** `Purpose::record_reasons`
  overrides the resolver, which knows roots and dependencies only: every
  installed package keeps its recorded reason, except a root of an
  install, which becomes explicit, as apt marks a package manual. An
  import also marks what its file says: explicit always, dependency only
  with `--prune`, where the file describes the installation
  (`Session::plan_import`). The plan carries the marks
  (`marked_requested`, `marked_dependency`); `install_for` applies them as
  it goes, and a plan with nothing else to do
  (`InstallPlan::only_marks`) goes to `Session::record_marks` — a front
  end decides nothing. Demoting an
  explicit package any other way is a deletion waiting for the next
  `autoremove`. `State::orphans` is reachability from explicit
  packages, so a chain or a cycle goes in one pass; `autoremove` then
  keeps any orphan engine that is the last player of content still
  installed, since content never depends on an engine. What content a
  package holds is recorded in state (`InstalledPackage::content`) when it
  is installed, so a library whose manifest left every source, or whose
  source cannot be read, still keeps its player.
- **Nothing is kept for 0.1–0.4.** Nobody used Luthier before 0.5, so no
  alias, shim or migration exists for what an earlier version spelled or
  left on disk — 0.2's `envs` directory, 0.4's `luthier-extras` snapshot,
  0.1's `registries` in `config.json` — and none should be added. The
  state, config and export formats did not change, so those still read.
- **One source failing does not fail `refresh`.** Each provider reports for
  itself (`RefreshOutcome::failure`), the snapshot already on disk survives a
  failed fetch, and only *every* source failing is an error. The default
  configuration fetched two until extras was built in, so the old
  behaviour — `?` on the first provider — meant an unpublished or briefly
  unreachable source cost the user the one that was working. A built-in source
  is not counted either way.
- **Derived rules can only promise what derivation recognises.**
  `install::installable` refuses an artifact whose rules are derived and whose
  `provides` names nothing in `derive::DERIVABLE_FORMATS`, before the download
  rather than after — the Open Audio Stack registry carries standalone
  programs and VST2 builds, and each used to be fetched in full and then
  turned down by the installer. A test keeps the list and `recognise` in step.
- **Content is derived from the archive's shape, not from a name.** A plugin
  announces itself with an extension; a folder of samples does not. So
  `derive::content_of` reads one wrapper directory or none, and
  `install::plan_content` installs it as `<library root>/<package id>` —
  the ID, because the wrapper is named after a commit and changes on every
  release. Shape is reported for *every* tree and acted on only where the
  artifact declares `library`; deriving content whenever no plugin turned up
  would install a broken plugin release as a folder of samples.
- **The home plugin directories are system roots, managed or not.**
  `system_roots_from` lists the layout's own `~/.clap`, `~/.vst3` and
  `~/.lv2` first (`.lv2` only while `LV2_PATH` does not replace the
  default), because hosts search them: under `dirs::home_dir()` for
  `from_env`, under the root for `Layout::rooted_seeing_the_machine`
  (`--root`), not `$HOME`'s, which for a rooted run is another
  installation's managed root (a search path variable naming it is
  still honoured: it says where hosts look). Nothing filters the managed
  root out of the system roots up front — that resolved every root of
  every command and went stale in a long session. A reader decides when
  it finds something: detection searches managed roots first, and
  `scan::on_system` skips a copy that really is the managed one, which
  covers the managed root by any spelling and a link back to it.
- **A chosen location is never created.** `location set` needs an existing
  directory and every write checks `unavailable_locations` first: creating
  the path of an unmounted disk fills the disk underneath. An unmounted
  disk's mount point stays behind as an empty directory, so `set` puts
  `LOCATION_MARKER` in the directory and one without it is refused. `set`
  on the location already in use does not put back a marker that is gone:
  the Home Manager module runs it at every switch, mounted or not. A
  location from before 0.12 gets its marker from `require_locations` once
  everything recorded below it is there (`is_in_use`). Moving libraries
  or plugins is refused while a package is installed there, since removal
  only deletes under the current roots. `rename` from the cache to the data
  directory can now cross a disk — use `fsutil::move_tree`.
- **Only the workspace copy is transient.** `space_needed` charges the cache
  and the install root the plan's total but the workspace only its largest
  single package, because `InstallTransaction::commit` deletes the workspace
  between packages. Charging the total three times refused installs that fit.

## Adding things

- **A plugin format** → implement `FormatInstaller` in `install/formats.rs`, add
  it to `installers()`, add its root to `Layout::default_plugin_roots` and
  `Layout::default_system_roots`, add the variant to `Format`, and list it in
  `validate::INSTALLABLE_FORMATS`. All staging/atomicity/rollback is shared; the
  impl is ~40 lines. `the_validator_and_the_installers_agree` fails until the
  constant and the installer table match, which is the drift this splits risks.
- **A warning a real manifest must be allowed to trip** → add a variant to
  `AllowedWarning` in `luthier-manifest/src/types.rs`, honour it where the
  warning is raised in `validate.rs`, and report the allowance as doing nothing
  when it silences nothing. Never add one that relaxes a check on *where* a
  file is written; these name conventions, not safety.
- **A new path** → add it to `Layout`. Every path comes from there, and code
  that builds one from `$HOME` or from `data_dir()` by hand is the bug.

- **A registry backend** → implement `RegistryProvider` (see `registry/local.rs`)
  and a `RegistrySource` variant in `config.rs`. It is for this project's own
  sources; users still cannot add one. `registry/oas/` is the worked
  example of a backend whose source has a different schema: every difference
  between the two vocabularies is decided in `oas/translate.rs`, and what the
  source does not carry is marked `derive_install` rather than invented.
  `GitRegistry` via `gix` is the obvious next one.
- **An archive format** → add to `ArchiveFormat`, `SUPPORTED_ARCHIVES`, the
  dispatch in `archive.rs`, the magic table in `sniff_bytes`, **and the
  security corpus**.
- **A package** → see `docs/REGISTRY.md`. Never hand-write a checksum or install
  rule; derive both with `luthier-registry hash-url` and `luthier-registry inspect`.
- **An engine** → `builtin_engines()` in `luthier-manifest/src/engines.rs` when
  it is the reference implementation for its format or otherwise worth every
  build knowing, with a `detect` rule only if the installed name is stable;
  otherwise one `[[engine]]` entry in a source's `engines.toml`, which merges on
  top. Nothing else in code. A `detect` rule is what finds a copy this manager
  did not install, so it is needed wherever the engine's own manifest carries
  none — everything from OAS. **New content** (a value like `sfz`) → add it to
  `Content` in `types.rs`, give it an engine in `builtin_engines()` (a test
  fails otherwise) and a sentence in `Content::played_by`, then regenerate the
  schema; the OAS translator picks it up from `contains` without further
  change.
- **A category** → add the variant to `Category` in `luthier-manifest/src/types.rs`,
  then regenerate the schema. Validation refuses unknown values, parsing keeps
  them (§7), so an older client reads a newer registry without installing from
  a category it cannot reason about.

## Testing conventions

- Every test builds `Layout::rooted_at(tempdir)`; nothing can reach a real
  plugin directory.
- Artifacts are generated at test time and served over `file://`. No test
  touches the network (§55). Where the behaviour under test *is* HTTP — resume,
  retry, `Range` — the server is a local `wiremock`, which is still not the
  network.
- `crates/luthier-registry-tool/tests/validate.rs` drives the `validate`
  binary the way a reviewer would, including `--strict`. It also validates the
  real `extras/`, unconditionally: that used to be a sibling checkout that might
  be absent, which made the one test covering real data the one most likely not
  to run.
- `crates/luthier-core/tests/archive_security.rs` is the malicious-archive corpus.
  Archives are *generated in code*, not committed as blobs, so a reviewer can
  see what each test feeds the extractor. Every case asserts both the refusal
  and that nothing was written outside the extraction dir. Extend it whenever
  extraction changes.
- `crates/luthier/tests/end_to_end.rs` drives the real binary through the §61
  lifecycle.

## Status

Phases 0–6 of the spec are complete: update, search, info, install, list,
verify, outdated, upgrade, remove, autoremove, pin/unpin, with dependency resolution and the
hardened extractor.

LV2 and sample libraries install; 7z extracts; a bare CLAP or SoundFont installs; tar hard links are materialised
as copies; `external` detection searches the system plugin directories as well
as the managed roots: `~/.clap`, `~/.vst3` and `~/.lv2` once plugins live
elsewhere, `/usr/lib`, the Debian multiarch directory,
`/usr/lib64` (Fedora, openSUSE) and the Nix profiles, with vendors' folders
below CLAP and VST3 ones (`scan::SystemPlugins`).

A `library` declares `content` (`sfz`, `sf2`, `drumgizmo`);
`builtin_engines()` maps content to engine package IDs, and an `engines.toml`
at a source's root adds to it — from any registry. Installing
content with no engine present, installed, or in the same plan is reported
before download (`engine::unplayable`), and the confirmation decides; it is
not refused, since a registry with no field for what plays what would make
every library look unplayable. This replaced
`requires.toml`, which pinned every SFZ library to sfizz alone. Deliberately
not a dependency: any one engine satisfies it.

Manifests are TOML (`<id>.toml`). Every package declares exactly one
`category` from a closed list (`Category` in `types.rs`, enforced in
`validate.rs`) plus free-form `tags`. `luthier export` / `import`
reproduce an installation elsewhere: export pins every version including
dependencies, import feeds them to the resolver as `required_versions`, which
behaves like a pin but is fatal when the version is gone. `import --prune`
removes what the file neither names nor needs.

`luthier-registry check-updates` reports what upstream has moved past. It reads
the repo from the **artifact URL**, not `repository` — those disagree (Surge XT
publishes from `releases-xt`). Tests point it at a `wiremock` server through the
hidden `--api` flag, so the suite stays offline. GitHub is the only forge, by
decision: nothing in extras points anywhere else, and SourceForge would mean
inferring a version from a filename (ROADMAP 1.1).

A `v*` tag publishes a release directly: for each of x86_64 and aarch64, the
static binary as a tarball and a `.deb` and an `.rpm` of the same files
(`packaging/nfpm.yaml`); and one `install.sh` that installs the right tarball
into `~/.local` — extras is inside the binaries — all with build provenance attested
through Sigstore (`gh attestation verify`). Nothing is signed by hand. Each
architecture builds and runs the suite on a runner of its own kind, in two
jobs: `cli` builds the static binary on Ubuntu 24.04 and runs it, and
`package` builds the desktop app on 22.04 (`ubuntu-22.04-arm` for aarch64),
for the glibc floor it keeps, and `packaging/package.sh` packages both;
`packaging/install-script.sh` then fills the `packaging/install.sh` template
in with the version and each tarball's SHA-256. CI runs both on every
change, on both architectures. Adding a file to the tarball means adding it
to `nfpm.yaml` and to the list `install.sh` installs too. The desktop app
also ships as `luthier-desktop-<arch>-linux.AppImage`, built by
`packaging/appimage.sh` from the same binary: AppImage's static type 2
runtime (continuous only, so checked by its signature against
`packaging/appimage-runtime-key.asc`, not by a pinned SHA-256) with a
SquashFS of the AppDir from `mksquashfs`; no appimagetool. The one library
it carries is `libxkbcommon-x11` (with the `libxkbcommon` and `libxcb-xkb`
from the same build machine, never mixed with the system's: the two share
the keymap's internal layout), which an X11 desktop can lack and without
which the window exits; `packaging/appimage-AppRun` puts it on the library
path only where `ldconfig` finds none, and `appimage-smoke.sh` checks both
cases in CI. The app replaces its own AppImage with the release's, so its
name is a contract too (below). The workflows read
the workspace version through `packaging/version.sh` (the Nix package reads
`Cargo.toml` itself), and nfpm is pinned by version and SHA-256 in
`package.sh` alone.

`luthier upgrade --self` (`selfupdate.rs`) reads the latest release from
GitHub's API and checks each download against the SHA-256 GitHub publishes for
the asset. Every release already out reads the next one that way, so the asset
names `luthier-<arch>-linux.{tar.gz,deb,rpm}` and `luthier-desktop-<arch>-linux.{deb,rpm,AppImage}`
and the tarball's layout (one top directory holding `luthier`, `luthier.1` and
`completions/`) are a contract with past releases: change them and those can
no longer update. The command line was `luthier-<arch>-linux.*` in 0.5 to 0.8,
and stays so, with the desktop app as `luthier-desktop`, so that those
update to the next release. A packaged command line is updated
together with the desktop app when its package is installed too, in one run of
the package manager (`SelfUpdatePlan::also`): the app depends on exactly the
same version, and updating one alone would have apt remove the other. So is `luthier --version` printing exactly `luthier <version>`, which the
update checks before it replaces anything, and `luthier-desktop --version`
printing exactly `luthier-desktop <version>` for the AppImage, which is asked
with `--appimage-extract-and-run` so the check needs no FUSE, and with
`TMPDIR` a directory made afresh, mode 0700, beside the image
(`PrivateDir`): the runtime unpacks into `$TMPDIR/appimage_extracted_<MD5
of the image>`, uses that directory whoever made it and keeps a file in it
whose size matches, so in a shared `/tmp` another user could plant the
AppRun the check runs, and a `/tmp` mounted noexec could not run it. A packaged
install runs `INSTALL_AS_ROOT` through sudo: root copies the download into
its own directory and checks the SHA-256 again before the package manager
reads it, with nothing but POSIX sh and coreutils. The suite never reaches
GitHub: the hidden `--releases-api` takes a `file://` description instead,
and the e2e fixture always passes one.

The desktop app updates only its own AppImage (`Installation::AppImage`,
told by the runtime's `APPDIR` and `APPIMAGE` and the binary being inside
`APPDIR`, since a program a terminal opened from an AppImage inherits both).
Which program runs is told to core (`Session::program`), not guessed from a
file name: a desktop app built from source is `Unpublished` and refused,
since the tarball holds the command line and would otherwise be put over
it. A packaged app is sent to `luthier upgrade --self` in a terminal,
because sudo asks for the password there. The app checks for a newer
Luthier once a start.

Adding an architecture touches, because a workflow matrix cannot share a
list:

- the code: `Arch` and `Target::host()` in `luthier-manifest`, the ELF
  machine and VST3 directory in `install/formats.rs`, and the multiarch
  library directory in `layout.rs`, whose fallbacks are x86_64's;
- `release.yml`: the `cli` and `package` matrices and the musl `CC_<triple>` and
  `CARGO_TARGET_<TRIPLE>_LINKER` variables (`publish` reads the
  architectures from the tarballs that arrive);
- `ci.yml`: the `test`, `package`, `musl` and `install-script` matrices, the
  `musl` job's `CC_<triple>` and linker variables, and the
  `install-script.sh` call; `nix.yml`'s two matrices, `systems` in `flake.nix` and
  `platforms` in `nix/package.nix`;
- `packaging/`: the `case` in `package.sh` (nfpm's name for it, and an nfpm
  build pinned for it as a build host), the `case` in `appimage.sh` (the
  runtime must be published for it), and the `sha256_<arch>` line and
  `uname -m` case in `install.sh`.

`luthier location` puts the cache, sample libraries or plugins in a directory
of the user's choosing (`locations` in `config.json`).

`luthier cache list` / `cache clean` prune the content-addressed artifact
cache; an entry is kept when some installed package recorded its digest.
`luthier sources` shows the two fixed sources in precedence order;
there is nothing to add or remove. `--registry-path` (hidden) swaps both for a
local directory, for developing extras. `registry/provenance.rs` records
each fetch, when the source was last asked and the validators for asking
again; it enforces nothing.

Deferred, roughly in order of value: macOS and
Windows layouts (the schema and resolver already model them; `Layout` and the
installers are Linux-only); reading OAS's `presets/` and
`projects/` indexes, which is blocked on deciding where a preset installs
given that a manifest may not name a destination; an aarch64 build of
matsuri, which lists x86_64 only (the other plugin and the kits list both); a
`GitRegistry` backend.

Vocabulary: a *source* is where Luthier reads package manifests from, and
there are exactly two; `luthier sources` lists them. *Extras* is Luthier's own
one, the manifests in `extras/` in this repository, built into the binary, so
users read what a release shipped, not whatever `main` holds, and never a set
written for a manifest format their binary does not know. The other is the
Open Audio Stack registry, `oas`. Up to 0.4 extras was called the bench (and
`luthier-extras`), and a bench was any such collection; neither word is used
now.
"Registry" in code stays the mechanism (`RegistryProvider`, `RegistryIndex`).

The spec lives in the original task description; section references like §30
throughout the code and docs point at it.
