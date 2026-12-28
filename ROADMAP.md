# Roadmap

Where Luthier is, what comes next, and why in that order.

Phases are ordered by what unblocks what, not by how interesting the work is.
Each item says what "done" means, so it can be closed rather than lingering.
Items in **Deliberate ceilings** are not backlog: they are things this project
has decided not to do, recorded so the decision does not have to be re-argued.

## Where it is today

Four crates, 532 tests, fully offline. `update`, `search`, `info`, `install`,
`list`, `verify`, `outdated`, `upgrade`, `remove`, `autoremove`,
`pin`/`unpin`, and `export`/`import` all work end to end against real
packages; the verbs are apt's and Homebrew's (since 0.5: 0.4 called them
`refresh`, `update` and `cleanup`). Named
environments existed until 0.2 and were removed; see *Deliberate ceilings*.
`upgrade --self` upgrades Luthier itself the way it was installed, and
`update` and `outdated` say when a newer one is out (since 0.5.0; 0.4.0 has
neither, so its users install 0.5.0 once by hand).

CLAP, VST3, LV2 and sample libraries install, from `.tar.gz`, `.tar.xz`,
`.zip` and `.7z`, on Linux x86_64 and aarch64. Manifests are TOML; every package carries
one category from a closed list plus free-form tags. Extraction runs through
one hardened policy with a 48-case malicious-archive corpus.

Two registries are read together. The Open Audio Stack registry supplies
anything with a downloadable release binary — 464 of its 560 packages
translate, 299 of them installable on Linux x86_64 — and its install rules are
derived from the verified archive rather than declared; it refreshes itself
once a day, conditionally. Extras, Luthier's curated list, is built into the
binary and down to 7 manifests: what OAS cannot express — two `external` engines, three
DrumGizmo kits it does not carry, one shadow for an install rule nothing can
derive, and one for an archive that holds two builds of the same plugin. What plays SFZ, SoundFont 2 and DrumGizmo content is no longer
its business: that list ships with the manager, and a source's `engines.toml`
adds to it. A library whose engines are all absent
is reported before the download and installed anyway; the confirmation is where
the user decides. Where both registries carry an ID, extras wins.

Those two sources are the only ones, and users cannot add a third:
extras exists to correct OAS, not to host collections of its own. Neither is
signed: both are trusted on HTTPS and on GitHub, as the binary is. The release
workflow attests the build provenance of everything it publishes.

`v0.10.0` is the latest release: a static binary for Linux x86_64 and one for
aarch64, each as a tarball, a .deb and an .rpm, an install script that picks the
tarball for the machine, the desktop app as a .deb, an .rpm and an AppImage, and
extras, from the public repository at `savashn/luthier`, published straight from
a `v*` tag. Phase 0 is done.

---

## Phase 0 — Make it exist for other people

Nothing else matters until this is done. Every item below is small; together
they are the difference between a local working directory and a project.

### 0.1 Publish the repository — done

`luthier/` is public at `savashn/luthier`. `ci.yml` has run on every push to
`main` since 2026-09-18, the `--no-default-features` build of the validator
and the schema-drift check included. The release's musl build is 0.3; it
first ran for `v0.1.0`.

There used to be a second repository to publish. Extras now lives here
under `extras/`, which removed the part of this item that was genuinely awkward:
the CI for extras had to check out `savashn/luthier` to build the validator, and
a workflow's default token reaches only its own repository, so a private
manager meant a personal access token in the other repository's secrets. One
repository needs none of that. Making the manager public remains the right
answer anyway, and the one this project's licence assumes.

**Done when:** ~~the repository is pushed and public, and `ci.yml` is green
with the schema-drift check having run at least once~~.

### 0.2 Add the licence texts — done

`luthier/LICENSE` carries the canonical LGPL-2.1 text, which is a standalone
licence and needs no GPL text beside it. `extras/LICENSE` carries MIT plus
a scope note covering the generated schema and the fact that manifests record
upstream licences rather than granting them.

The split is deliberate: the tool stays free (LGPL-2.1-or-later, matching both
the stated GNU philosophy and the overwhelmingly copyleft Linux audio
ecosystem), the data stays maximally reusable (MIT, matching homebrew-core,
nixpkgs and winget-pkgs).

Lesser rather than plain GPL because of what this codebase is for. The `luthier` crate
holds no decisions precisely so that something else can call
`luthier_core::api` — a GUI first, and a DAW's own integration after that. Under
the GPL that caller would have to be GPL too; under the LGPL it can carry its
own licence while every change to Luthier itself stays copyleft, which is the
line this project actually cares about. Invoking the binary and reading
`--json` was never restricted under either, and remains the integration path
that asks nothing of the caller.

**The "or later" is not boilerplate.** Five crates in the runtime tree are
Apache-2.0 only — `spdx` in `luthier-manifest`, `sevenz-rust2` and its
`lzma-rust2` in `luthier-core`, `sync_wrapper` under reqwest, `zopfli` under
zip — and the FSF reads Apache-2.0 as incompatible with the version-2 licences
because of its patent-termination and indemnification clauses, and compatible
with version 3. Declaring `LGPL-2.1-or-later` rather than `-only` is what
keeps a build distributable: a recipient may take the whole thing under
LGPL-3.0-or-later, where the conflict does not arise. Dropping the "or later"
would make the dependency tree unshippable, so it is a decision rather than a
default.

### 0.3 Publish a release, and make the default registry resolve — done

`config.rs` pointed at `https://github.com/savashn/luthier/releases/latest/download/bench.tar.gz`
(until extras was built into the binary, after 0.4).
Until a release existed that URL did not resolve, `luthier refresh` failed out
of the box and every user had to pass `--registry-path`; and the only install
path was `cargo build --release` with a Rust 1.89 toolchain. The people this
tool is for are musicians.

The machinery for this exists: `.github/workflows/release.yml` builds a
statically linked musl binary on a `v*` tag, asserts it really is static
rather than trusting the target triple, packages it with the man page and
completions the binary generates itself, and publishes it — with a build
provenance attestation, and the SHA-256 GitHub shows for every asset —
under a versionless asset name so the README can name a `releases/latest`
URL that stays correct. Release notes come from `CHANGELOG.md`, and the job
refuses a tag that disagrees with the workspace version. The README's install
section leads with that download.

`v0.1.0` was tagged on 2026-09-27. The musl build passed on its first run,
extras was signed on the maintainer's machine and the draft published. On
a clean root, the downloaded binary refreshed both sources with no flags,
verifying the signature, and installed and verified `lsp-plugins`. Signing
was later removed (see 2.2); from 0.2 on, a tag publishes with no step on
the maintainer's machine.

**Done when:** ~~the README's install section leads with the binary rather
than with cargo, a tagged `v0.1.0` publishes a static `luthier` binary for
linux-x86_64, and `luthier refresh` works on a clean machine with no flags~~.

### 0.4 Repository hygiene — done

`CHANGELOG.md`, `CODE_OF_CONDUCT.md`, issue and pull-request templates in
both repositories, and a `.gitignore` for the registry that keeps the
archives `hash-url` and `inspect` pull down out of a repository whose whole
point is that it mirrors nothing.

The templates are not generic. The manager's feature-request form names the
deliberate ceilings and where their reasoning lives, so a request to lift one
starts by answering it; its pull-request template lists the four CI gates and
says which one surprises people and why. The registry's asks first whether a
package belongs in the Open Audio Stack registry instead, and its
pull-request template asks for the checksum and the install rules to have
been *derived* rather than written.

The two changelogs cover different things on purpose: the manager's is
releases of a program, the registry's is changes to the shape of a
collection. A package being added is not a change to either, which is what
the git log is for.

**Done when:** ~~present in both repositories, with the changelog covering
`v0.1.0`~~.

---

## Phase 1 — Make the registry maintainable

A curated registry dies of neglect, not of bad design. That is why extras
carries only what OAS cannot: seven manifests. The three kits and the two
shadows pin an artifact to a version upstream will move past; the two
`external` engines have nothing of their own to go stale.

The `external` entries were cut from twenty to two on the same reasoning. An
entry nothing depends on is an unverified claim — a bundle name and an
`apt install` line — that no tooling watches, in a registry whose whole promise
is checked data.

### 1.1 `luthier-registry check-updates` — done

Every comparable project solved this early: Scoop has `checkver`/`autoupdate`,
Homebrew has `brew livecheck` plus an autobump bot, nixpkgs has
`nixpkgs-update`, winget has `wingetcreate`. Without it, version tracking is a
person reading release pages, and the registry cannot grow past roughly its
current size.

`check-updates` walks the registry, asks each package's forge for its newest
tag and reports what is behind. Weekly in registry CI
(`.github/workflows/check-updates.yml`), filing a rolling issue rather than
failing the build — a package being behind is news, not a broken registry.

Three decisions worth keeping:

- The upstream repository comes from the **artifact URL**, not the `repository`
  field. Those disagree: Surge XT builds from `surge-synthesizer/surge` and
  publishes from `releases-xt`, so asking the source would report wrong
  versions forever.
- Nothing is rewritten. A new version needs a checksum from the real file
  (§26), so the command reports and a human runs `hash-url`.
- A tag that is not a version is reported as unreadable rather than coerced,
  and a rate limit is named rather than passing as "up to date" — the two ways
  this command could be confidently wrong.

**GitHub is the whole list, and that is now a decision rather than a gap.**
This once read "GitLab and SourceForge would each be a small addition to
`upstream.rs`". Both were written, and both came back out.

The data is the first half of the reason: of the seven manifests in extras,
the five with an artifact point at GitHub twice and at drumgizmo.org three
times. Nothing uses either forge, and this command never sees the Open Audio
Stack registry at all — it walks a directory of manifests.

The second half is that the two are not equally cheap. SourceForge has no tags
to ask for: `best_release.json` names a *file*, so a version has to be inferred
from a path like `/qtractor/1.6.4/qtractor-1.6.4.tar.gz` — inference, in the
one command whose whole discipline is not guessing. And the projects that would
benefit mostly publish source only, which makes them `external` packages here,
which this command skips by design. Self-hosted GitLab cannot be recognised
from a URL at all, so `gitlab.example.org` would have stayed unsupported
anyway; only `gitlab.com` was ever covered.

So a host this command does not know is reported as having no API, the three
DrumGizmo kits included, and a forge gets an arm on the day a manifest points
at it.

### 1.2 Test the rest of `luthier-registry-tool` — done

The tool went from zero tests to 33: ten unit tests, ten for `check-updates`
and thirteen in `tests/validate.rs`, which drives the binary the way registry
CI does. `validate` — the component registry CI depends on to catch a
contributor's mistake — now has a case per rule class: filing, duplicate IDs,
a parse error costing one file rather than the run, strict mode, an accepted
warning, content with no engine, a broken `engines.toml`, and a pass over the
real `extras/` when it is checked out.

`inspect`'s rule suggestion has cases too. They were added alongside the fix
for its LV2 arm, which listed a bundle and suggested nothing, so every manifest
written from `inspect` silently lost the format most Linux plugins ship. The
rendering is tested in the tool and the walking in `luthier-core::install::derive`,
which is where the rules live.

`hash-url` has cases now, against a release served by `wiremock` on localhost:
the four fields it prints in the shape they are pasted into a manifest, the
container inferred from the URL for each archive format the registry uses, a
URL that names no container printing no `archive` line at all, and — the one
that matters — a failed download printing no digest. An error page hashes to
something, and a digest printed for one would end up in a manifest and verify
forever against 404 bytes.

`inspect` now covers all three layouts a release ships in: version-nested,
flat, and one directory per format. The rule rendering moved into a function
of its own so the assertion is against the exact line a contributor pastes,
and two more cases pin down what must *not* produce a rule — a `.clap` inside
a `.vst3` bundle, and DPF's `ProM.clap`, which is a directory.

**Done when:** ~~`hash-url` has cases, and `inspect` covers the flat and
format-nested layouts as well as the version-nested one it already has~~.

### 1.3 Split the tool so registry CI stops building the world — done

`luthier-registry-tool` now has an `authoring` feature, on by default, carrying
everything that needs the network or an archive decoder: `hash-url`, `inspect`,
`check-updates` and `validate --check-urls`. Without it the crate builds
`validate` and `schema` from `luthier-manifest` alone.

| | crates | clean build | binary |
|---|---|---|---|
| default | 164 | 27 s | 11.8 MB |
| `--no-default-features` | 70 | 6 s | 2.8 MB |

No tokio, no reqwest, no zip/tar/7z/xz, no `luthier-core`. Registry CI's
per-pull-request `validate` job uses it; the `urls` job and the weekly
`check-updates` job still need the full build, which is correct — both make
network requests.

Two changes made this possible, both worth knowing:

- **`manifest_files` moved from `luthier-core` to `luthier-manifest`.**
  Validating a tree should not need a runtime to list files. `luthier-core`
  re-exports it, so there is still one implementation of the rules — notably
  that a symlink in an untrusted snapshot is skipped. This narrows the crate
  map's ban on "filesystem policy" in `luthier-manifest` to mean *installation*
  policy: `Layout`, destinations, ownership. Discovery is not that.
- **`cmd_validate` became synchronous.** It was `async` only because
  `--check-urls` lived inside it; the URL sweep is now a separate,
  feature-gated step. The validation pass is byte-identical in both builds.

The manager's CI builds `--no-default-features` on every push. Since
extras moved into this repository nothing else builds it that way, so that
job is what keeps the configuration from rotting silently.

---

## Phase 2 — Close the trust gaps — withdrawn

Neither item below was a live vulnerability. Both were places where the
security model rested on something narrower than it should, and both were
built, shipped in 0.1, and then taken out: the project trusts GitHub instead.

### 2.1 Verify the registry snapshot — done, then superseded

The document carrying every checksum was trusted on HTTPS alone.
`registry/provenance.rs` first answered that with trust on first use: each
source's origin was pinned on first fetch, and a later change of host refused.

That only made sense while users could add sources. Once the sources became
fixed in the binary (see 3.2), an origin pin protected nothing a compiled-in
URL did not already fix, and would have locked every user out the day a
release moved a URL — so it was removed. What remains is an audit record of
each fetch: URL, digest, size and time.

### 2.2 Signature verification — withdrawn

0.1 signed extras with Ed25519, a key kept off CI and compiled into the
manager, and verified it between the download and the extractor. That closed
the one gap HTTPS leaves: a compromised GitHub account, token or workflow
could otherwise publish a `bench.tar.gz` that points every user at a file of its
choosing. For a while it was moved to minisign's format so the signature
could be checked with standard tools.

It was then removed, by decision: extras is trusted on GitHub, as the
binary is, and a release is a tag with no key to guard and no step on the
maintainer's machine. Homebrew and Scoop make the same trade. What the
manager still guarantees whatever extras says — no destination in a
manifest, no scripts, checksums, one extraction policy — is in `SECURITY.md`
under *Trusting GitHub*, together with the risk this leaves.

If it comes back, the history of `registry/signature.rs` has a minisign
implementation tested against minisign's own output.

---

## Phase 3 — Reach

### 3.1 Distribution packaging

An AUR package, a `.deb`, and ideally a Flatpak. The static binary in a
release asset exists (0.3), and so does the flake; neither reaches someone
who installs software through their distribution. `cargo install` is not a
distribution channel for this audience.

Every release now also carries a `.deb`, an `.rpm` and an install script
(since 0.4.0), and `luthier upgrade --self` upgrades whichever of them, or the
tarball, Luthier came from. The AUR package and a Flatpak would still reach
people who install through their distribution's own tools.

**Done when:** at least the AUR package exists and is referenced from the
README.

**Package names — decided in 0.9.** `luthier` is the command line and
`luthier-desktop` the desktop app, as `git` and `git-gui`, or `docker` and
`docker-desktop`: Luthier is a package manager first, and what a package
manager installs by default is its command line, as apt, dnf and Homebrew do;
the app is a package of its own that a user asks for. The app depends on
`luthier` at exactly its version, and the command is `luthier` either way. The
same names everywhere: the .deb and .rpm, the flake, the AUR. The app is
never a tarball, since it links glibc and the display libraries a package
names; the install script stays the command line's. The command line keeps
the names it has had since 0.5, so 0.8 and earlier update themselves to
the next release. An earlier draft of 0.9 named the app `luthier` and the
command line `luthier-cli`; it was never released.

### 3.2 Third-party sources — withdrawn

0.1 shipped commands to add, remove, trust and untrust sources, so
users could read collections of manifests beyond the default one. They were
removed: Luthier reads the Open Audio Stack registry and extras, its own list, and
nothing else. See *Deliberate ceilings*.

### 3.3 A `GitRegistry` backend

Branch tarballs were the right call for the MVP: no git dependency, and forges
publish them. A `gix`-based backend would make incremental refresh cheap.

**Done when:** `RegistrySource::Git` exists and `refresh` updates without
re-downloading the whole tree.

### 3.4 Grow the registry

Concrete content gaps, in order of how visible they are:

- **`presets/` is empty.** The `preset-pack` category and kind both exist with
  no manifest using them. Reading the Open Audio Stack registry's own
  `presets/` index is the other half of this, and it now has an answer to
  follow: content derives its rule from the archive's shape and installs under
  the package ID, exactly as a `library` does.
- **No impulse-response content.** The vision document promises IRs; the
  registry has plugins that *load* IRs and no IR collections.
- **Few aarch64 artifacts.** From 0.4.0 on, releases ship an aarch64 build, and some 65
  Open Audio Stack packages publish a Linux archive for aarch64, against some
  330 for x86_64 (2026-10; counted before translation, unlike the 299 above);
  in extras, matsuri lists x86_64 only and LSP Plugins lists both. The three
  DrumGizmo kits list both, the same archive for each, since a kit is the same
  on every architecture.
- **Only two packages are `external`, and both are engines.** That is the point
  now: extras carries what OAS cannot, and `check-updates` is what will
  notice when an upstream starts publishing binaries.

**Done when:** at least one preset pack and one IR collection are listed, and
the README's claims match what the registry actually carries.

### 3.5 Declarative application, and Nix

This is the use the whole design points at, so it is recorded as work rather
than as an aspiration.

`export` and `import` are already the declarative half: a file that
pins every version, and a command that installs what it names. What is missing
is *convergence*. Import is additive — it installs what the file lists and
leaves everything else alone — so the file describes a lower bound on the
installation rather than the installation itself. A declaration has to be able
to say what is not there, or applying it twice from different starting points
gives two different machines.

**Done when:** ~~`import --prune` removes packages the file does not name,
and importing the same file again reports no work~~. Done: a dependency
survives as long as something named needs it, and with `--prune` a file
naming nothing removes everything.

Then the Nix-facing work, in order of what unblocks what:

1. **A nixpkgs package.** The repository's flake builds one
   (`nix/package.nix`, the suite as its check phase), which is what 2 needed.
   Upstreaming it to nixpkgs is still open, and would let a user without the
   flake input have it, built by Hydra and served from cache.nixos.org. The
   recipe already does what nixpkgs asks of one: the suite runs offline in
   the sandbox, the man page and completions are written only where the
   build can run the binary, and `versionCheckHook` runs it. A submitted
   copy would differ in fetching a tag (`fetchFromGitHub`, `cargoHash`, and
   the version written out, since reading `Cargo.toml` from a fetched source
   is import from derivation), in naming a maintainer, and in
   `passthru.updateScript`. It would be the command line alone, since the
   desktop app is newer and still changing. What holds it back is nixpkgs' own bar
   for a new package (`pkgs/README.md`, *Quick Start to Adding a Package*):
   not "too immature", and users beyond its author, which a project's own
   submission is "often a sign" it lacks.

   Until then, a binary cache — done: `savashn.cachix.org`. `nix.yml` reads
   from the cache the repository variable `CACHIX_CACHE` names, and a push
   to `main` writes what it built there; with no variable it does neither.
   A cache serves only the exact derivations it holds, so the Home Manager
   module's defaults are the flake's own packages (`nix/tests/eval.nix`
   checks it), and a user who has the flake follow their nixpkgs builds
   Luthier anyway. `docs/NIX.md` gives the key and the settings, and
   `SECURITY.md` what trusting it means. The flake carries no `nixConfig`:
   the daemon ignores its substituters for a user not in `trusted-users`,
   and an input's is never read.
2. **A Home Manager module — done.** `programs.luthier` (`nix/hm-module.nix`,
   documented in `docs/NIX.md`) writes the declared packages to a file in
   the export format and applies it with `import --keep-going`, `--prune`
   when asked, after `update` and `location set` — since 0.6 in
   `luthier.service`, a user service the switch does not wait for, since a
   sample library outlasts the five minutes the NixOS module gives
   activation. It runs luthier rather than
   building plugins as derivations, so there is one implementation of
   verification and placement; a failure warns rather than failing the
   switch. Tested against real Home Manager: install, a second switch doing
   nothing, pruning, a missing disk and a withdrawn version, and since 0.6
   by `nix/tests/hm/run.sh`, by hand when the module changes, and evaluated
   in CI by `nix/tests/eval.nix`. This is the thing
   a Nix user actually wants; 3 below is an alternative to it, not a
   prerequisite.

   It is not proposed to Home Manager for now. There it would ship apart
   from the binary it drives, so a command-line feature it needs (as
   `--prune` and `--keep-going` were) would wait for nixpkgs to carry that
   release; Home Manager's tests check the files a module generates and
   never run activation, which is where this module's behaviour is; and
   Home Manager asks a new module for few options, and for its program to
   be a nixpkgs package (`lib.mkPackageOption`), so 1 comes first.
3. **`luthier nix export`.** Emit a derivation set instead of installing one.
   Every artifact already carries a URL, a `sha256` and a size; no manifest can
   run a command; no manifest can name a destination. So a package translates
   to a fixed-output `fetchurl` plus a copy, with no impure step anywhere.
   Those properties came from the security model and happen to be exactly what
   a derivation requires — which is the reason to think this is a good fit
   rather than a fashionable one.

**Why it is worth doing at all**, stated plainly because the obvious objection
is that nixpkgs already has these plugins: it does. It carries the engines and
most of the plugin binaries, and it carries them well. What it does not carry,
and reasonably never will, is the content — kits, sample libraries and impulse
responses, redistributable but measured in gigabytes. Nor does Home Manager
have any notion of a plugin *set* for a DAW to scan. That is the gap, and it
is the same gap on every distribution; Nix is only where its absence is
felt most, because everything else on that machine is already declared.

### 3.6 The plugin directories a relocation leaves behind — done

After `location set plugins`, Luthier installs under the directory chosen,
but every host still searches `~/.clap` and `~/.vst3`, and `~/.lv2` unless
`LV2_PATH` replaces the default search path. A plugin there — put there by
hand, or left from before — is then neither managed nor in a system root,
so nothing looks at it: not the warning about a second copy, and not
`detect_externals` or `detect_engines` either, so an `external` sfizz in
`~/.lv2` read as missing. Tried on the branch that added the warning and
withdrawn there, because three things had to hold at once:

1. **Search where a host searches, and no more.** CLAP and VST3 hosts always
   search `$HOME/.clap` and `$HOME/.vst3`; an LV2 host searches `$HOME/.lv2`
   only when `LV2_PATH` does not replace the default, or when it lists it.
   That belongs in `Layout::system_roots_from`, where the variables'
   semantics already live: add the home directories there, from the `HOME`
   lookup it already takes, `.lv2` on the conventional branch only. Not in
   `with_locations`, which knows nothing of `LV2_PATH` — adding `~/.lv2`
   there reported a bundle no host can see. A rooted layout given the
   machine's roots (`--root` without `--no-system-plugins`) then sees the
   real `~/.clap`, which is what seeing the machine means.
2. **Whatever order the layout is built in.** Roots added in
   `with_locations` were lost to a later `with_system_roots`. With 1 the
   home directories are system roots from the start, and what is left is
   to leave out a system root that is the managed root for its format, once,
   in `Layout` — at query time in `system_roots`, or recomputed by both
   `with_locations` and `with_system_roots` — rather than in each caller.
   `scan::on_system`'s own skip then goes, and
   `system_roots_are_never_managed_locations` keeps holding because the
   managed root is filtered out rather than because it is never listed.
3. **A link to the managed copy is the managed copy.** A user who links
   `~/.clap/X.clap` to the relocated `…/clap/X.clap` so hosts find it must
   not be told of a second copy: compare the found copy's canonical path
   with the destination's (`plugin_root(format)` joined with the name), not
   only the roots.

`--no-system-plugins` still sees none of it, and `Layout::rooted_at` still
has no system roots unless asked.

**Done when:** ~~after `location set plugins`, installing X reports a
hand-installed `~/.clap/X.clap`; an engine or an `external` package in
`~/.lv2` is detected; with `LV2_PATH` set and not naming `~/.lv2`, nothing
there is reported; a link into the managed root is not a second copy;
calling `with_system_roots` after `with_locations` changes none of this; and
the changelog says so under *Changed*.~~ Done: `system_roots_from` lists
the layout's own home directories first, and `scan::on_system` skips a
copy that really is the managed one when it finds it. Points 1 and 2 were
done otherwise than they say. The home directories come from the
layout's own home, not `$HOME`: a `--root` run that searched the user's
real `~/.clap` called another installation's managed copies second ones
and counted its engines, so it searches the root's (a search path
variable naming the real one is still honoured). And filtering the
managed root out of the system roots in `Layout` resolved every root of
every command up front and went stale in a long session; deciding where
something is found needs neither, and has no order to get wrong.

---

## Phase 4 — Other platforms

macOS and Windows are modelled throughout — `Os`, `Arch`, `Target::host()`, and
the resolver all handle three platforms — but `Layout` builds Linux paths, the
installers validate ELF64 shared objects, and the registry holds no non-Linux
artifacts.

This is deliberately last. Adding a platform is a `Layout` variant plus
per-format installers plus registry content; it is not a schema change, and
nothing done before this point makes it harder. Linux first is a scope
decision, not an architectural one.

**Done when:** `luthier install` works on macOS with the same manifests, and
`import` reproduces a set across the two — the point at which the vision
document's "even to a different operating system" becomes true.

---

## Deliberate ceilings

Not backlog. These are decided.

**No install scripts, ever.** No field exists to run a command and none will be
added. A merged registry pull request must not be able to execute anything on a
user's machine. This is why a package that cannot be installed by copying files
into a format's directory is listed as `external` instead.

**Manifests never name a destination.** An install rule gives a format, a path
inside the archive, and a kind; the destination is derived. A `destination`
field would be an arbitrary-write primitive for anyone with a merged pull
request.

**No DAW integration.** The manager installs into the directories hosts already
scan. REAPER, Ardour, Bitwig and Qtractor are all consumers of `~/.clap`,
`~/.vst3` and `~/.lv2`, and nothing here knows about any of them. A DAW-specific
integration would mean writing into that DAW's own configuration — exactly the
kind of destination a manifest is forbidden from naming.

**Not a DAW.** No audio engine, no plugin host, no MIDI. A GUI is possible
later and would call `luthier_core::api::Session` unchanged, which is why
the `luthier` crate holds no decisions.

**Two sources, and users cannot add a third.** Luthier reads the Open Audio
Stack registry and extras, its own list, which corrects it, and nothing else. A
package with a downloadable release belongs upstream in OAS; extras keeps
only what OAS cannot express. Third-party sources existed in 0.1 and were
removed: every source is one more publisher whose manifests can decide what
lands in a user's plugin directories, and one more host to trust, for
a need that contributing to OAS already meets.

**No environments.** 0.2 had named environments — `luthier env`, `--env`,
`LUTHIER_ENV` — and 0.3 removed them. Hosts see an environment's plugins
through `CLAP_PATH`, `VST3_PATH` and `LV2_PATH`, and the first two add to the
standard locations instead of replacing them, so CLAP and VST3 were never
isolated; the variables reach only a host started from that shell, not one
opened from a menu; and each environment kept its own copy of every sample
library. Plugins, presets and samples are not things a musician needs isolated
from each other. What environments were for — a set that stays put, and the
same set on another machine — is `export`, `import --prune`, pins and the Home
Manager module.

**No system-wide installation.** Everything is user-local; root is never
required and system directories are never written to. They are read to detect
`external` packages and are deliberately excluded from
`Layout::is_managed_location`, so no state file can direct a delete into them.

---

## Open questions

Things without an answer yet, recorded so they are not mistaken for oversights.

**How does an exported file handle a package that has left the registry?**
Import currently fails, which is right for reproducibility and unhelpful when a
project simply moved. (`outdated` names such a package, and `upgrade` leaves
it where it is and says so.) A `--skip-missing` flag is the obvious answer; whether it
should also record what it skipped is not settled.

**What is the update story for a `pack`?** A pack resolves to dependencies, so
updating one means updating its members — but a pack's own version bump and its
members' bumps are different events, and `upgrade` does not currently
distinguish them.

### Command verbs — decided: apt's and Homebrew's

The spec's §26 said never to update everything silently, and 0.4 read that
as `update` with no package only reporting, with `refresh` fetching the
lists and `cleanup` only listing orphans. The verbs now follow what apt and
Homebrew users already type: `update` fetches the lists and counts what can
be upgraded, `outdated` lists it, `upgrade` with no package upgrades
everything and `autoremove` removes orphans. §26 still holds in the sense
that matters — every upgrade and every removal shows its plan and asks,
and `--json` is not consent — but `--yes` now upgrades everything in one
command, which is a choice the user makes by typing it.

`upgrade --self` stays a flag rather than part of `upgrade`, as rustup and
Scoop keep it: upgrading packages never needs root, and upgrading a .deb or
.rpm Luthier goes through sudo.

### Compatibility with 0.1–0.4 — decided: none kept

Nobody used Luthier before 0.5, so nothing reads, migrates or aliases what
an earlier version spelled or left on disk: not 0.4's command names, not
0.2's `envs` directory or the environment an export named, not 0.4's
`luthier-extras` snapshot, not the signer 0.1 recorded. The state, config
and export formats did not change, so a file 0.4 wrote still reads.

### Third-party registries — decided: none

This used to hold four entangled questions — what wins when two sources carry
one ID, whether third-party repositories carry a name prefix, what a user
types to add one, and what the thing is called. The first answer stands for
the two sources that remain: extras is consulted first and wins, because
correcting OAS is what it is for. The rest went away with the decision not to
have third-party sources at all (see *Deliberate ceilings*).

The vocabulary changed after 0.4. A *source* is where Luthier reads manifests
from, and there are two: *extras*, its own, built into it from `extras/` in
this repository, and the Open Audio Stack registry. Up to 0.4 extras was the
bench (`luthier-extras`), a generic name with no use once users could not add
their own. "Registry" in code is the mechanism (`RegistryProvider`,
`RegistryIndex`), which both are read through.
