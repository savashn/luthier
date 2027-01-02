//! The operations a front end performs.
//!
//! This is the whole public surface of the manager (§38). The CLI parses
//! arguments and renders results; every decision about what to do lives here,
//! so a GUI added later reuses it rather than reimplementing it. Results are
//! plain owned, serialisable data — never borrowed from an index — so a caller
//! can render them however it likes, including as JSON (§33).

use crate::archive::{self, ExtractLimits};
use crate::config::{Config, RegistrySource};
use crate::download::{Downloader, Progress};
use crate::engine;
use crate::envfile::EnvFile;
use crate::error::{Error, ExitCode, InstallError, ResolveError, Result, StateError};
use crate::fsutil;
use crate::install::{self, EntryStatus, InstallTransaction};
use crate::layout::{Layout, LocationKind};
use crate::registry::{RefreshOutcome, RegistryIndex};
use crate::resolver::{self, Disposition, Resolution, ResolveRequest};
use crate::scan::{self, DetectedPlugin};
use crate::selfupdate;
use crate::state::{
  ArtifactRecord, InstallReason, InstalledEntry, InstalledPackage, State, StateGuard, StateLock,
};
use jiff::Timestamp;
use luthier_manifest::{Format, PackageId, PackageKind, Target};
use semver::Version;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How long the line about a newer Luthier waits for GitHub.
const NOTICE_TIMEOUT: Duration = Duration::from_secs(3);

/// How old the Open Audio Stack index may get before a command that reads it
/// asks for a newer one first. A day: packages change as their authors
/// publish, and asking costs no bytes when nothing has.
pub const AUTOMATIC_REFRESH_AFTER: jiff::SignedDuration = jiff::SignedDuration::from_hours(24);

/// No packages: what every resolution but an upgrade holds back, and what
/// one with nothing to install looks for on disk.
static NO_PACKAGES: BTreeSet<PackageId> = BTreeSet::new();

/// No version required: what every resolution but an import's demands.
static NO_VERSIONS: BTreeMap<PackageId, Version> = BTreeMap::new();

/// What a resolution is for, which decides what each package is recorded as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Purpose<'h> {
  /// The roots were asked for, and are recorded as explicitly installed
  /// (§24), as the resolver marks them — a dependency installed by name
  /// becomes one the user wants, as apt marks it manual.
  Install,
  /// The roots are being brought to a newer release, so they keep the
  /// reason they were recorded with. Naming a dependency to upgrade it is
  /// not asking to keep it forever. `held` are the roots whose own upgrade
  /// cannot be resolved ([`Session::resolve_upgrade`]): they stay at the
  /// version installed, with what they need.
  Upgrade { held: &'h BTreeSet<PackageId> },
}

impl Purpose<'_> {
  fn held(&self) -> &BTreeSet<PackageId> {
    match self {
      Purpose::Install => &NO_PACKAGES,
      Purpose::Upgrade { held } => held,
    }
  }

  /// Overrides what the resolver says with what state already records.
  ///
  /// The resolver knows only roots and dependencies; it cannot tell a
  /// package the user asked for last week from one another package pulls
  /// in today. So an explicit package is never demoted: upgraded or
  /// reinstalled as someone else's dependency, it stays explicit, or
  /// `autoremove` would delete something asked for by name.
  fn record_reasons(self, resolution: &mut Resolution<'_>, state: &State) {
    for package in &mut resolution.order {
      let Some(installed) = state.get(package.id()) else {
        continue;
      };
      let asked_for = self == Purpose::Install && package.reason == InstallReason::Explicit;
      if !asked_for {
        package.reason = installed.reason;
      }
    }
  }
}

/// What a plan resolves, and what carrying it out resolves again.
#[derive(Clone, Copy)]
struct Request<'r> {
  roots: &'r [PackageId],
  force: bool,
  required_versions: &'r BTreeMap<PackageId, Version>,
  purpose: Purpose<'r>,
  /// Leave installed packages at the version installed where that still
  /// fits ([`ResolveRequest::keep_installed`]): what an import asks.
  keep_installed: bool,
}

impl<'r> Request<'r> {
  fn install(
    roots: &'r [PackageId],
    force: bool,
    required: &'r BTreeMap<PackageId, Version>,
  ) -> Self {
    Self {
      roots,
      force,
      required_versions: required,
      purpose: Purpose::Install,
      keep_installed: false,
    }
  }

  /// An import of `roots`: an install that upgrades nothing already there.
  /// A version the file names still decides, and `upgrade` is what moves
  /// the rest.
  fn import(roots: &'r [PackageId], required: &'r BTreeMap<PackageId, Version>) -> Self {
    Self {
      keep_installed: true,
      ..Self::install(roots, false, required)
    }
  }

  /// An upgrade of `roots`, holding `held` back: the plan and carrying it
  /// out build it the same way, so they cannot resolve differently.
  fn upgrade(roots: &'r [PackageId], held: &'r BTreeSet<PackageId>) -> Self {
    Self {
      roots,
      force: false,
      required_versions: &NO_VERSIONS,
      purpose: Purpose::Upgrade { held },
      keep_installed: false,
    }
  }
}

/// Installed dependencies this resolution records as asked for by name:
/// an install's roots that are there already, whether resolved through a
/// source or kept from the state (see [`resolver::frozen`]).
fn requested_marks(
  resolution: &Resolution<'_>,
  state: &State,
  purpose: Purpose<'_>,
  roots: &[PackageId],
) -> Vec<PackageId> {
  let was_dependency = |id: &PackageId| {
    state
      .get(id)
      .is_some_and(|installed| installed.reason == InstallReason::Dependency)
  };
  let mut marks: Vec<PackageId> = resolution
    .order
    .iter()
    .filter(|package| {
      package.disposition == Disposition::Satisfied
        && package.reason == InstallReason::Explicit
        && was_dependency(package.id())
    })
    .map(|package| package.id().clone())
    .collect();
  if purpose == Purpose::Install {
    marks.extend(
      resolution
        .kept
        .iter()
        .filter(|kept| roots.contains(&kept.id) && was_dependency(&kept.id))
        .map(|kept| kept.id.clone()),
    );
  }
  marks
}

/// Records `requested` as explicitly installed and `dependency` as a
/// dependency, where each is installed and recorded otherwise, and returns
/// what changed. The caller commits.
fn mark(
  state: &mut State,
  requested: &[PackageId],
  dependency: &[PackageId],
) -> Vec<InstalledSummary> {
  let marks = requested
    .iter()
    .map(|id| (id, InstallReason::Explicit))
    .chain(dependency.iter().map(|id| (id, InstallReason::Dependency)));
  let mut marked = Vec::new();
  for (id, reason) in marks {
    if let Some(record) = state.packages.get_mut(id)
      && record.reason != reason
    {
      record.reason = reason;
      marked.push(InstalledSummary::from(&*record));
    }
  }
  marked
}

/// A configured manager.
pub struct Session {
  layout: Layout,
  config: Config,
  /// The locations `config.json` gave when the session started.
  locations_read: crate::layout::Locations,
  target: Target,
  /// Which plugin formats to install packages in ([`Session::formats`]).
  formats: crate::formats::FormatSelection,
  offline: bool,
  /// Carry on past a package that fails ([`Session::keep_going`]).
  keep_going: bool,
  /// Where the latest Luthier release is described.
  releases_api: url::Url,
  /// Which program the session serves ([`Session::program`]).
  program: selfupdate::Program,
  /// The merged index, built at most once per session.
  ///
  /// `install` alone used to ask for it three times — once to report
  /// registry problems, once to plan, once to act — and each time meant
  /// parsing 1.6 MB of JSON and translating 560 packages again.
  index: std::sync::OnceLock<RegistryIndex>,
  /// What is on the machine, looked for at most once per session.
  ///
  /// Both scans walk every package's detect rules across the managed and
  /// system plugin roots, and `install` ran each of them twice — once to
  /// plan and once to act. A session is one command, so the second answer
  /// was the first answer with more stat calls.
  detected_externals: std::sync::OnceLock<BTreeSet<PackageId>>,
  detected_engines: std::sync::OnceLock<BTreeSet<PackageId>>,
  /// The plugins in the system roots: walked once when detection or a plan
  /// first asks, and once more when an install reports second copies. Not
  /// one walk for both — the user answers the plan in between, and the
  /// outcome reports what is there once installed, not what the preview
  /// saw. Detection keeps to the first, as its answers are memoised above.
  first_walk: std::sync::OnceLock<scan::SystemPlugins>,
  walk_after_install: std::sync::OnceLock<scan::SystemPlugins>,
}

impl Session {
  /// A session on `layout`, with its locations applied, as a front end
  /// opens one: reading the configured sources, or under `registry_path`
  /// that directory alone. Which formats to install is the user's
  /// preference whatever is being read, so it is kept either way.
  pub fn open(layout: Layout, registry_path: Option<&Path>) -> Result<Self> {
    let layout = Config::located(layout)?;
    let config = match registry_path {
      Some(path) => Config {
        formats: Config::load(&layout)?.formats,
        ..crate::config::from_path(path)
      },
      None => Config::load(&layout)?,
    };
    Self::new(layout, config)
  }

  pub fn new(layout: Layout, config: Config) -> Result<Self> {
    let target = Target::host().ok_or_else(|| {
      Error::InvalidArgument(format!(
        "unsupported platform {}-{}",
        std::env::consts::OS,
        std::env::consts::ARCH
      ))
    })?;
    let formats = crate::formats::FormatSelection {
      preference: config
        .formats
        .as_ref()
        .map(|formats| formats.iter().cloned().collect()),
      ..crate::formats::FormatSelection::DEFAULT
    };
    Ok(Self {
      locations_read: Config::load(&layout)?.locations,
      layout,
      config,
      target,
      formats,
      offline: false,
      keep_going: false,
      releases_api: url::Url::parse(selfupdate::RELEASES_API).expect("the releases API is a URL"),
      program: selfupdate::Program::CommandLine,
      index: std::sync::OnceLock::new(),
      detected_externals: std::sync::OnceLock::new(),
      detected_engines: std::sync::OnceLock::new(),
      first_walk: std::sync::OnceLock::new(),
      walk_after_install: std::sync::OnceLock::new(),
    })
  }

  /// External packages the machine already provides.
  fn externals_present(&self, index: &RegistryIndex) -> &BTreeSet<PackageId> {
    self
      .detected_externals
      .get_or_init(|| scan::detect_externals(&self.layout, &|| self.walked(), index))
  }

  /// Engines the machine already provides.
  fn engines_present(&self, index: &RegistryIndex) -> &BTreeSet<PackageId> {
    self
      .detected_engines
      .get_or_init(|| scan::detect_engines(&self.layout, &|| self.walked(), index))
  }

  /// Engines the machine would still provide with `going` removed: a copy
  /// one of those installed goes with it, and one a distribution installed
  /// does not.
  fn engines_without(
    &self,
    index: &RegistryIndex,
    state: &State,
    going: &BTreeSet<PackageId>,
  ) -> BTreeSet<PackageId> {
    let files: BTreeSet<&Path> = going
      .iter()
      .filter_map(|id| state.get(id))
      .flat_map(|package| &package.files)
      .map(InstalledEntry::path)
      .collect();
    if files.is_empty() {
      return self.engines_present(index).clone();
    }
    scan::detect_engines_besides(&self.layout, &|| self.walked(), index, &files)
  }

  /// The session's first walk of the system roots, which detection and the
  /// plan both read, so one command holds a plugin present for both or for
  /// neither.
  fn walked(&self) -> &scan::SystemPlugins {
    self.walk(&self.first_walk)
  }

  /// `walk`, walked the first time it is asked for: the one place either
  /// walk is made, so no caller can make a third.
  fn walk<'a>(
    &self,
    walk: &'a std::sync::OnceLock<scan::SystemPlugins>,
  ) -> &'a scan::SystemPlugins {
    walk.get_or_init(|| scan::SystemPlugins::of(&self.layout))
  }

  /// What `rules` would place that a system directory already holds.
  ///
  /// `against` is which walk to ask, `first_walk` or
  /// `walk_after_install`. Nothing is walked for rules that place no plugin
  /// — a sample library's — since no system root holds one.
  fn already_on_system(
    &self,
    against: &std::sync::OnceLock<scan::SystemPlugins>,
    id: &PackageId,
    rules: &[luthier_manifest::InstallRule],
  ) -> Vec<AlreadyOnSystem> {
    if !rules.iter().any(|rule| rule.format.extension().is_some()) {
      return Vec::new();
    }
    AlreadyOnSystem::of(id, rules, self.walk(against), &self.layout)
  }

  pub fn offline(mut self, offline: bool) -> Self {
    self.offline = offline;
    self
  }

  /// The formats this command was told to install in: what the user
  /// chose for the packages it names, or per package from an export
  /// file. The configured preference is kept.
  pub fn formats(
    mut self,
    chosen: Option<BTreeSet<Format>>,
    per_package: BTreeMap<PackageId, BTreeSet<Format>>,
  ) -> Self {
    self.formats.chosen = chosen;
    self.formats.per_package = per_package;
    self
  }

  /// Go on past a package that fails to install, rather than stopping at
  /// it: what it fails for is reported in the outcome
  /// ([`InstallOutcome::failed`]), and what needs it is not tried.
  pub fn keep_going(mut self, keep_going: bool) -> Self {
    self.keep_going = keep_going;
    // A format chosen for one package that its release no longer offers
    // fails that package, not the run.
    self.formats.lenient = keep_going;
    self
  }

  /// Overrides the target. Used by tests and cross-platform inspection.
  pub fn with_target(mut self, target: Target) -> Self {
    self.target = target;
    self
  }

  pub fn layout(&self) -> &Layout {
    &self.layout
  }

  /// Refuses when a location the user chose for one of `kinds` is missing,
  /// or lacks its marker. One chosen before there were markers is given its
  /// own here, once what is in it shows that it is the right one.
  ///
  /// Each operation names only what it touches, so a samples disk left
  /// unplugged does not stop `refresh`, and a missing cache disk does not
  /// stop `remove`. Removal needs its roots present above all: deleting from
  /// a disk that is not there finds every file already gone, and the
  /// package would leave state with its files still on the disk.
  fn require_locations(&self, kinds: &[LocationKind]) -> Result<()> {
    for (kind, path) in self.layout.unavailable_locations() {
      // A format with a directory of its own is part of "the plugins".
      if !kinds.contains(&kind)
        && !(kind.format().is_some() && kinds.contains(&LocationKind::Plugins))
      {
        continue;
      }
      if !is_in_use(kind, &path, &crate::state::load(&self.layout)?) {
        return Err(unavailable(kind, path));
      }
      crate::layout::mark_location(&path)?;
    }
    Ok(())
  }

  pub fn target(&self) -> &Target {
    &self.target
  }

  /// Registries that could not be read, if any.
  ///
  /// A second source the user has not fetched yet does not stop the first
  /// from working, so the absence has to be reported somewhere or a command
  /// silently answers from half the registries it was configured with.
  pub fn registry_problems(&self) -> Vec<String> {
    match self.index() {
      Ok(index) => index.problems.clone(),
      // A total failure is raised by whatever the command does next,
      // with its own hint. Reporting it twice would be noise.
      Err(_) => Vec::new(),
    }
  }

  /// Every configured registry, merged, without touching the network. The
  /// first to claim an ID keeps it, so extras corrects a broader
  /// source rather than colliding with it.
  ///
  /// Built once and reused for the rest of the session. Snapshots only change
  /// during `refresh` and [`Session::refresh_due`], neither of which reads the
  /// index, so there is nothing a later call could see that the first did
  /// not — as long as a command refreshes before it reads.
  pub fn index(&self) -> Result<&RegistryIndex> {
    if let Some(index) = self.index.get() {
      return Ok(index);
    }
    let providers = self.config.providers(&self.layout, self.offline);
    let built = RegistryIndex::merge(providers.iter().map(|provider| provider.load_index()))?;
    Ok(self.index.get_or_init(|| built))
  }

  /// Fetches what `command` will read that a source lists only in summary
  /// ([`crate::registry::IndexEntry::summary`]), before anything reads the
  /// index. A front end names its command; which packages that means, and
  /// how hard to try for each, is decided here:
  ///
  /// - the packages a command names, as given (a name that is not an ID is
  ///   left for the command to refuse), with retries, since someone asked —
  ///   and under `--offline` each is warned about rather than fetched;
  /// - for a command that resolves, every installed package recorded as
  ///   coming from that source: `outdated`, `upgrade` and the resolver's look
  ///   at what stays installed read them all. A fetch no one asked for, so
  ///   one try, given up at the first network failure, and none offline;
  /// - what the release each of those would be brought to needs in turn,
  ///   fetched as the package that needs it was: a dependency a source only
  ///   lists would otherwise fail the install that needs it;
  /// - nothing for `search`, `remove` and `autoremove`, which install
  ///   nothing: a summary describes a package well enough to list or remove.
  ///
  /// Returns a warning per failure, grouped by reason. A package that could
  /// not be fetched stays a summary, which the resolver refuses by name
  /// ([`ResolveError::OnlyListed`]) and holds where it is when installed.
  /// What was fetched is kept beside the snapshot and used while the listing
  /// still names the same version with the same files, so a package costs a
  /// request when first needed and again only once a new release is listed.
  ///
  /// An error once anything has read the index: it is built once per
  /// session, so what this fetched would not be in it. A session is one
  /// command; a front end that runs another builds another session.
  pub async fn prepare(&self, command: Prepare<'_>) -> Result<Vec<String>> {
    if self.index.get().is_some() {
      return Err(Error::InvalidArgument(
        "Session::prepare was called after the index was read; it must come first".into(),
      ));
    }
    let ids = |raw: &mut dyn Iterator<Item = &str>| -> BTreeSet<PackageId> {
      raw.filter_map(|r| PackageId::new(r).ok()).collect()
    };
    let (named, resolves) = match command {
      Prepare::Search | Prepare::Remove | Prepare::Autoremove => (BTreeSet::new(), false),
      Prepare::Info(id) | Prepare::Pin(id) => (ids(&mut std::iter::once(id)), false),
      Prepare::Install(raw) | Prepare::Upgrade(raw) => {
        (ids(&mut raw.iter().map(String::as_str)), true)
      }
      Prepare::Import(file) => (file.packages.iter().map(|p| p.id.clone()).collect(), true),
      Prepare::Outdated | Prepare::Update => (BTreeSet::new(), true),
    };
    let state = if resolves && !self.offline {
      crate::state::load(&self.layout).ok()
    } else {
      None
    };

    let providers = self.config.providers(&self.layout, self.offline);
    let mut failures: Vec<Vec<(PackageId, String)>> = vec![Vec::new(); providers.len()];
    for (provider, failures) in providers.iter().zip(&mut failures) {
      if !named.is_empty() {
        failures.extend(provider.complete(&named, false).await.failures);
      }
      if let Some(state) = &state {
        let installed: BTreeSet<PackageId> = state
          .packages
          .values()
          .filter(|p| p.registry == provider.name() && !named.contains(&p.id))
          .map(|p| p.id.clone())
          .collect();
        if !installed.is_empty() {
          failures.extend(provider.complete(&installed, true).await.failures);
        }
      }
    }
    if resolves {
      let installed: BTreeSet<PackageId> = state
        .iter()
        .flat_map(|state| state.packages.keys().cloned())
        .collect();
      let mut asked: BTreeSet<PackageId> = named.union(&installed).cloned().collect();
      for (from, impatient) in [(&named, false), (&installed, true)] {
        if from.is_empty() {
          continue;
        }
        // Each pass asks for something not asked before, so this ends.
        loop {
          // What could not be read is raised by what reads it next.
          let Ok(index) = RegistryIndex::merge(providers.iter().map(|p| p.load_index())) else {
            break;
          };
          let wanted: BTreeSet<PackageId> =
            resolver::listed_dependencies(&index, from, &self.target)
              .difference(&asked)
              .cloned()
              .collect();
          if wanted.is_empty() {
            break;
          }
          for (provider, failures) in providers.iter().zip(&mut failures) {
            failures.extend(provider.complete(&wanted, impatient).await.failures);
          }
          asked.extend(wanted);
        }
      }
    }
    let mut warnings = Vec::new();
    for (provider, failures) in providers.iter().zip(failures) {
      let mut by_reason: BTreeMap<String, Vec<String>> = BTreeMap::new();
      for (id, reason) in failures {
        by_reason.entry(reason).or_default().push(id.to_string());
      }
      for (reason, ids) in by_reason {
        warnings.push(format!(
          "{}: could not fetch what installing {} needs: {reason}",
          provider.name(),
          ids.join(", ")
        ));
      }
    }
    Ok(warnings)
  }

  // -------------------------------------------------------------- refresh --

  /// Updates every registry (§31; the `update` command).
  pub async fn refresh(&self) -> Result<Vec<RefreshOutcome>> {
    self.require_locations(&[LocationKind::Cache])?;
    // Waits for a refresh another command is making on its own, rather than
    // writing the same snapshots alongside it.
    let _lock = fsutil::Lock::acquire(&self.layout.registries_lock_file())?;

    let mut outcomes = Vec::new();
    let mut first_error = None;
    // A source built into the binary has nothing to fetch, and counting it
    // would make a refresh that reached nothing look like a partial success.
    let providers = self.config.providers(&self.layout, self.offline);
    for provider in providers.iter().filter(|p| !p.is_built_in()) {
      match provider.refresh().await {
        Ok(outcome) => outcomes.push(outcome),
        // One source that cannot be reached does not cost a user the others.
        // A failed refresh leaves that source's previous snapshot alone, so
        // the command answers with what it could update and says what it
        // could not; only nothing at all is an error.
        Err(error) => {
          outcomes.push(RefreshOutcome::failed(provider.name(), error.to_string()));
          first_error.get_or_insert(error);
        }
      }
    }

    match first_error {
      Some(error) if outcomes.iter().all(|o| o.failure.is_some()) => Err(error),
      _ => Ok(outcomes),
    }
  }

  /// Refreshes, before a command reads them, the registries that keep
  /// themselves fresh and are due: never fetched, or last asked more than
  /// [`AUTOMATIC_REFRESH_AFTER`] ago. Returns what was attempted.
  ///
  /// Never an error: a source that cannot be reached keeps the snapshot on
  /// disk, and its outcome says why, for the command to warn with. Nothing
  /// is attempted under `--offline`, nor while another Luthier is refreshing
  /// the same snapshots, which leaves them as fresh as this would.
  pub async fn refresh_due(&self) -> Vec<RefreshOutcome> {
    if self.offline || self.index.get().is_some() {
      return Vec::new();
    }
    // The registries' lock, not the state's: a command that only reads
    // packages must not stop an install in another terminal from starting.
    let _lock = match fsutil::Lock::try_acquire(&self.layout.registries_lock_file()) {
      Ok(Some(lock)) => lock,
      Ok(None) => return Vec::new(),
      Err(error) => return vec![RefreshOutcome::failed("registries", error.to_string())],
    };
    let mut outcomes = Vec::new();
    for provider in self.config.providers(&self.layout, self.offline) {
      match provider.refresh_if_due(AUTOMATIC_REFRESH_AFTER).await {
        Some(Ok(outcome)) => outcomes.push(outcome),
        Some(Err(error)) => {
          outcomes.push(RefreshOutcome::failed(provider.name(), error.to_string()))
        }
        None => {}
      }
    }
    outcomes
  }

  // --------------------------------------------------------------- search --

  pub fn search(&self, query: &str) -> Result<Vec<SearchResult>> {
    self.search_filtered(query, &SearchFilter::default())
  }

  /// [`Session::search`], keeping only what `filter` keeps.
  pub fn search_filtered(&self, query: &str, filter: &SearchFilter) -> Result<Vec<SearchResult>> {
    let index = self.index()?;
    let state = crate::state::load(&self.layout)?;
    Ok(
      index
        .search(query)
        .into_iter()
        .map(|hit| {
          let manifest = &hit.entry.manifest;
          SearchResult {
            id: manifest.id.to_string(),
            name: manifest.name.clone(),
            kind: manifest.kind.to_string(),
            category: manifest.category.to_string(),
            tags: manifest.tags.clone(),
            description: manifest.description.clone(),
            version: self
              .release_to_get(manifest, state.get(&manifest.id))
              .map(|r| r.version.to_string()),
            installed: state.get(&manifest.id).map(|p| p.version.to_string()),
            formats: hit
              .entry
              .formats_for(&self.target)
              .iter()
              .map(Format::to_string)
              .collect(),
          }
        })
        .filter(|result| filter.keeps(result))
        .collect(),
    )
  }

  /// The release an install would bring here, which is the one to show: a
  /// newer one built for other machines only would be promised and then not
  /// installed. The latest of any, for a package with nothing to install
  /// here or listed without what would say so.
  fn release_to_get<'m>(
    &self,
    manifest: &'m luthier_manifest::Manifest,
    installed: Option<&InstalledPackage>,
  ) -> Option<&'m luthier_manifest::Release> {
    resolver::newest_installable(manifest, &self.target, installed.map(|p| &p.version))
      .or_else(|| manifest.latest_release())
  }

  // ----------------------------------------------------------------- info --

  pub fn info(&self, id: &PackageId) -> Result<PackageInfo> {
    let index = self.index()?;
    let entry = index.get(id)?;
    let manifest = &entry.manifest;
    let state = crate::state::load(&self.layout)?;
    let installed = state.get(id);
    let plugins = |formats: &mut dyn Iterator<Item = &Format>| -> BTreeSet<Format> {
      formats
        .filter(|f| crate::formats::is_choosable(f))
        .cloned()
        .collect()
    };
    let shown_formats = crate::formats::shown(
      &plugins(&mut entry.formats_for(&self.target).iter()),
      &plugins(&mut installed.iter().flat_map(|p| p.formats.iter())),
      self.formats.preference.as_ref(),
    );

    Ok(PackageInfo {
      id: manifest.id.to_string(),
      name: manifest.name.clone(),
      kind: manifest.kind.to_string(),
      description: manifest.description.clone(),
      category: manifest.category.to_string(),
      tags: manifest.tags.clone(),
      license: manifest.license.display(),
      license_kind: manifest.license.kind.to_string(),
      homepage: manifest.homepage.as_ref().map(ToString::to_string),
      repository: manifest.repository.as_ref().map(ToString::to_string),
      documentation: manifest.documentation.as_ref().map(ToString::to_string),
      authors: manifest.authors.clone(),
      latest_version: self
        .release_to_get(manifest, installed)
        .map(|r| r.version.to_string()),
      available_versions: manifest
        .releases_newest_first()
        .iter()
        .map(|r| r.version.to_string())
        .collect(),
      formats: entry
        .formats_for(&self.target)
        .iter()
        .map(Format::to_string)
        .collect(),
      target: self.target.to_string(),
      registry: entry.registry.clone(),
      installed_version: installed.map(|p| p.version.to_string()),
      image: entry.manifest.image.as_ref().map(ToString::to_string),
      installed_formats: installed
        .map(|p| p.formats.iter().map(ToString::to_string).collect())
        .unwrap_or_default(),
      shown_formats: shown_formats.iter().map(ToString::to_string).collect(),
      files: installed
        .map(|p| {
          p.files
            .iter()
            .map(|f| f.path().display().to_string())
            .collect()
        })
        .unwrap_or_default(),
      // An `external` package is never installed *by us*, so
      // `installed_version` is permanently None for it and reporting only
      // that would say "no" about software sitting in /usr/lib.
      detected_at: scan::locate_external(&self.layout, &|| self.walked(), manifest)
        .map(|p| p.display().to_string()),
      pinned: installed.and_then(|p| p.pin.as_ref().map(ToString::to_string)),
      dependencies: self
        .release_to_get(manifest, installed)
        .map(|r| r.dependencies.iter().map(|d| d.id.to_string()).collect())
        .unwrap_or_default(),
      content: manifest
        .content
        .iter()
        .map(|c| c.label().to_owned())
        .collect(),
      played_by: {
        let mut engines: Vec<String> = Vec::new();
        for content in &manifest.content {
          for engine in index.engines_for(content) {
            let id = engine.package.to_string();
            if !engines.contains(&id) {
              engines.push(id);
            }
          }
        }
        engines
      },
      // Read from the release a user would actually get, and left unanswered
      // for a package with no artifact for this target at all — `external`
      // and `pack` install nothing, so there is nothing to have reviewed.
      rules_reviewed: self
        .release_to_get(manifest, installed)
        .and_then(|release| release.artifacts_for(&self.target).next())
        .map(|artifact| !artifact.derive_install),
      provisioning_hint: manifest.provisioning_hint.clone(),
      unknown_fields: entry.unknown_fields.clone(),
    })
  }

  // ----------------------------------------------------------------- list --

  /// A picture of package `id`, fetched once and kept in the cache: where
  /// it is on disk, or `None` when the package has none, the session is
  /// offline and none is kept, or what arrived is not a picture.
  ///
  /// Nothing checks it against a digest, since no source publishes one: it
  /// is shown and never installed. So it is bounded in size, asked for once
  /// and impatiently, and kept only if its first bytes say PNG, JPEG, GIF or
  /// WebP — never SVG, which is a document rather than a picture.
  pub async fn image(&self, id: &PackageId) -> Result<Option<PathBuf>> {
    const MAX_IMAGE_BYTES: u64 = 4 * 1024 * 1024;
    let index = self.index()?;
    let Some(url) = index.get(id)?.manifest.image.clone() else {
      return Ok(None);
    };
    if url.scheme() != "https" {
      return Ok(None);
    }
    // Nothing is fetched to, or created under, a cache on a disk that is
    // not there: that would fill the disk underneath its mount point.
    if self.require_locations(&[LocationKind::Cache]).is_err() {
      return Ok(None);
    }
    let name = {
      use sha2::Digest;
      luthier_manifest::Sha256Hash::from_bytes(sha2::Sha256::digest(url.as_str().as_bytes()).into())
        .to_string()
    };
    let dir = self.layout.image_cache_dir();
    // Named with the extension of what it is: a reader that picks its
    // decoder by the name, as Slint's does, opens nothing without one.
    if let Some(kept) = PICTURE_EXTENSIONS
      .iter()
      .map(|extension| dir.join(format!("{name}.{extension}")))
      .find(|path| path.is_file())
    {
      return Ok(Some(kept));
    }
    if self.offline {
      return Ok(None);
    }
    let bytes = Downloader::new(self.layout.artifact_cache_dir())
      .impatient()
      .get(&url, MAX_IMAGE_BYTES)
      .await?;
    let Some(extension) = picture_extension(&bytes) else {
      return Ok(None);
    };
    let path = dir.join(format!("{name}.{extension}"));
    fsutil::ensure_dir(&dir)?;
    fsutil::write_atomic(&path, &bytes)?;
    Ok(Some(path))
  }

  pub fn list(&self) -> Result<Vec<InstalledSummary>> {
    let state = crate::state::load(&self.layout)?;
    Ok(
      state
        .packages
        .values()
        .map(InstalledSummary::from)
        .collect(),
    )
  }

  /// The named packages as installed, in the order named, each once.
  ///
  /// What `luthier list <package>` prints the files of. A package that is
  /// not installed is an error rather than an empty answer, so a script
  /// asking where something is cannot mistake a typo for "nowhere".
  pub fn installed(&self, ids: &[PackageId]) -> Result<Vec<InstalledSummary>> {
    let state = crate::state::load(&self.layout)?;
    let mut seen = BTreeSet::new();
    ids
      .iter()
      .filter(|id| seen.insert(*id))
      .map(|id| {
        state
          .get(id)
          .map(InstalledSummary::from)
          .ok_or_else(|| Error::State(StateError::NotInstalled { id: id.clone() }))
      })
      .collect()
  }

  /// Plugins on disk, whether or not Luthier installed them (§29).
  pub fn scan(&self) -> Result<Vec<DetectedPlugin>> {
    let state = crate::state::load(&self.layout)?;
    scan::scan(&self.layout, &state)
  }

  // -------------------------------------------------------------- install --

  /// Works out what installing `ids` would do, without changing anything.
  pub fn plan_install(&self, ids: &[PackageId], force: bool) -> Result<InstallPlan> {
    self.plan_install_at(ids, force, &BTreeMap::new())
  }

  /// [`Session::plan_install`], with versions the resolution must land on.
  ///
  /// Used by `env import`, where the whole point is to reproduce an exact
  /// set rather than take whatever is newest (§51).
  pub fn plan_install_at(
    &self,
    ids: &[PackageId],
    force: bool,
    required_versions: &BTreeMap<PackageId, Version>,
  ) -> Result<InstallPlan> {
    self.require_locations(&LocationKind::ALL)?;
    self.recover_before_planning();
    let state = crate::state::load(&self.layout)?;
    self.plan_for(
      &Request::install(ids, force, required_versions),
      false,
      &state,
    )
  }

  /// What [`Session::upgrade`] would do with `ids`: the named packages, or
  /// with none named every explicitly installed one, and what it leaves
  /// where it is (`held_back`).
  pub fn plan_upgrade(&self, ids: &[PackageId]) -> Result<InstallPlan> {
    self.require_locations(&LocationKind::ALL)?;
    self.recover_before_planning();
    let state = crate::state::load(&self.layout)?;
    let upgrade = self.upgrade_roots(ids, &state)?;
    let request = Request::upgrade(&upgrade.roots, &upgrade.holding);
    let mut plan = match upgrade.resolution {
      Some(resolution) => self.plan_from(resolution, &request, BTreeSet::new(), false, &state)?,
      None => self.plan_for(&request, false, &state)?,
    };
    plan.held_back = upgrade.held_back;
    Ok(plan)
  }

  fn plan_for(&self, request: &Request<'_>, prune: bool, state: &State) -> Result<InstallPlan> {
    let Request {
      roots: ids,
      force,
      required_versions,
      purpose,
      keep_installed,
    } = *request;
    let index = self.index()?;
    // Nothing to install needs nothing looked for on disk.
    let detected = if ids.is_empty() {
      &NO_PACKAGES
    } else {
      self.externals_present(index)
    };
    let leaving = if prune {
      self.import_leaving(ids, required_versions, state)?
    } else {
      BTreeSet::new()
    };
    let resolution = resolver::resolve(
      index,
      &ResolveRequest {
        roots: ids,
        target: &self.target,
        state,
        detected_externals: detected,
        hold_others: true,
        force,
        required_versions,
        leaving: &leaving,
        held: purpose.held(),
        keep_installed,
        formats: &self.formats,
      },
    )?;
    self.plan_from(resolution, request, leaving, prune, state)
  }

  /// The plan `resolution` makes: what `request` resolved to, with
  /// `leaving` what an `import --prune` removes.
  fn plan_from(
    &self,
    mut resolution: Resolution<'_>,
    request: &Request<'_>,
    leaving: BTreeSet<PackageId>,
    prune: bool,
    state: &State,
  ) -> Result<InstallPlan> {
    let Request {
      roots: ids,
      force,
      purpose,
      ..
    } = *request;
    let index = self.index()?;
    purpose.record_reasons(&mut resolution, state);

    let unplayable = self.unplayable(&resolution, index, state, &leaving);
    let sizes = ArtifactSizes::of(&resolution, &self.layout);
    let space = self.space_needed(&sizes);

    // The typed refusal is decided here, from the resolution this plan was
    // built out of, so a front end refuses the plan it showed the user rather
    // than relying on the installer to derive the same verdict a second time
    // from freshly-read state. Two derivations can disagree; the one the user
    // was shown is the one that must decide.
    // Under `--keep-going` a package with changes fails by itself.
    let local_changes = self.local_changes(&resolution, state, force || self.keep_going)?;
    let blocked = resolution
      .missing_externals()
      .next()
      .map(|external| BlockedReason::MissingExternal {
        id: external.id.clone(),
        provisioning_hint: external.provisioning_hint.clone(),
      })
      .or_else(|| local_changes.map(|(id, changes)| BlockedReason::LocalChanges { id, changes }))
      .or_else(|| {
        space
          .iter()
          .find(|s| s.is_short())
          .map(|short| BlockedReason::NotEnoughSpace {
            path: short.path.clone(),
            required: short.required_bytes,
            available: short.available_bytes,
          })
      });

    Ok(InstallPlan {
      steps: resolution
        .order
        .iter()
        .map(|package| InstallStep {
          id: package.id().to_string(),
          name: package.entry.manifest.name.clone(),
          version: package.version.to_string(),
          action: match &package.disposition {
            Disposition::Install => "install".into(),
            Disposition::Upgrade { from } if *from > package.version => {
              format!("downgrade from {from}")
            }
            Disposition::Upgrade { from } => format!("upgrade from {from}"),
            Disposition::Reinstall => "reinstall".into(),
            Disposition::Satisfied => "already installed".into(),
            Disposition::Reformat => "reinstall in other formats".into(),
          },
          reason: match package.reason {
            InstallReason::Explicit => "requested",
            InstallReason::Dependency => "dependency",
          }
          .into(),
          download_bytes: package.artifact.and_then(|a| a.size),
          formats: package
            .formats
            .install
            .iter()
            .map(Format::to_string)
            .collect(),
          offered: package
            .artifact
            .map(|a| {
              crate::formats::offered(a)
                .iter()
                .filter(|f| crate::formats::is_choosable(f))
                .map(Format::to_string)
                .collect()
            })
            .unwrap_or_default(),
        })
        .collect(),
      missing_externals: resolution
        .missing_externals()
        .map(|external| MissingExternal {
          id: external.id.to_string(),
          name: external.name.clone(),
          provisioning_hint: external.provisioning_hint.clone(),
        })
        .collect(),
      unplayable: unplayable
        .into_iter()
        .map(|found| self.describe_unplayable(found, index))
        .collect(),
      on_system: if blocked.is_none() {
        self.on_system(&resolution)
      } else {
        Vec::new()
      },
      blocked,
      space,
      marked_requested: requested_marks(&resolution, state, purpose, ids),
      kept: resolution.kept.iter().map(|kept| kept.id.clone()).collect(),
      prune: leaving.into_iter().collect(),
      prune_withheld: if prune { self.prune_withheld()? } else { None },
      marked_dependency: Vec::new(),
      pins: Vec::new(),
      roots: ids.to_vec(),
      holding: purpose.held().clone(),
      held_back: Outdated::default(),
    })
  }

  /// The plugins `resolution` places whose names its manifests give, and
  /// that a system directory already holds.
  ///
  /// A release whose rules come from its archive names nothing until the
  /// archive is open; `install_package` checks every release there.
  fn on_system(&self, resolution: &Resolution<'_>) -> Vec<AlreadyOnSystem> {
    resolution
      .to_install()
      .filter_map(|package| Some((package, package.artifact?)))
      // The installer's own choice of rules: an artifact that defers to its
      // archive installs what the archive holds, whatever it declares.
      .filter(|(_, artifact)| !artifact.derive_install)
      .flat_map(|(package, artifact)| {
        // Only what it installs in: a copy of a format nobody chose is no
        // second copy.
        let rules: Vec<luthier_manifest::InstallRule> = artifact
          .install
          .iter()
          .filter(|rule| package.formats.installs(&rule.format))
          .cloned()
          .collect();
        self.already_on_system(&self.first_walk, package.id(), &rules)
      })
      .collect()
  }

  /// The first package this resolution would replace whose files someone
  /// changed or added to since it was installed, and what changed.
  ///
  /// Replacing a package moves its old files aside and deletes them when the
  /// new ones are in place, so an upgrade would throw away exactly what
  /// `remove` is careful to keep: a preset edited inside a bundle, or an
  /// `.sfz` a user wrote into a library's directory. `force` is the user
  /// saying they know, and is what `verify` already tells them to use to
  /// repair a package, which is the same act.
  fn local_changes(
    &self,
    resolution: &Resolution<'_>,
    state: &State,
    force: bool,
  ) -> Result<Option<(PackageId, Vec<String>)>> {
    if force {
      return Ok(None);
    }
    for package in &resolution.order {
      if let Some(changes) = Self::changes_lost(package, state)? {
        return Ok(Some((package.id().clone(), changes)));
      }
    }
    Ok(None)
  }

  /// What replacing `package` would throw away of what someone changed.
  fn changes_lost(
    package: &resolver::ResolvedPackage<'_>,
    state: &State,
  ) -> Result<Option<Vec<String>>> {
    // A change of formats places the package again too, replacing the
    // bundles it keeps along with adding or dropping the others.
    if !matches!(
      package.disposition,
      Disposition::Upgrade { .. } | Disposition::Reinstall | Disposition::Reformat
    ) {
      return Ok(None);
    }
    let Some(installed) = state.get(package.id()) else {
      return Ok(None);
    };
    let mut changes = Vec::new();
    for entry in &installed.files {
      if let EntryStatus::Modified { detail } = install::verify_entry(entry)? {
        changes.push(format!("{}: {detail}", entry.path().display()));
      }
    }
    Ok((!changes.is_empty()).then_some(changes))
  }

  /// What carrying out a plan would ask of each filesystem involved.
  ///
  /// Three copies of an artifact exist at once at the worst moment: the
  /// archive in the cache, the extracted tree in the transaction workspace,
  /// and the files being copied into place. Sample content is the case that
  /// makes this matter and also the least compressible, so the extracted size
  /// is estimated as the archive's rather than as some fraction of it.
  ///
  /// Only the workspace copy is transient: `install_at` runs one transaction
  /// per package and `commit` deletes the workspace before the next begins,
  /// so what the workspace has to hold is the *largest* package, not the sum
  /// of all of them. Charging the whole plan there three times over refuses
  /// installs that would fit with room to spare — the same over-conservative
  /// arithmetic that once made a 5 GiB kit uninstallable everywhere.
  ///
  /// The cache and the install roots are often the same filesystem and
  /// sometimes not — a user can put either on another disk — so the
  /// requirement is summed per device rather than checked twice against the
  /// same free space, and each package is charged to the root it lands in.
  fn space_needed(&self, sizes: &ArtifactSizes) -> Vec<SpaceRequirement> {
    if sizes.total == 0 {
      return Vec::new();
    }
    let cache = self.layout.artifact_cache_dir();
    let workspace = self.layout.transactions_dir();

    let mut by_device: BTreeMap<Option<u64>, (PathBuf, u64)> = BTreeMap::new();
    // Directories sharing a device share one requirement, and only one path
    // can name it. They are visited in the order a user would act on them —
    // the install root, then the cache, then the workspace — so the name a
    // shortage carries is the one worth freeing space in, rather than
    // whichever directory happened to be listed first.
    let installs = sizes
      .by_root
      .iter()
      .map(|(root, bytes)| (root.clone(), *bytes));
    for (path, needed) in installs.chain([(cache, sizes.to_fetch), (workspace, sizes.largest)]) {
      let device = fsutil::filesystem_id(&path);
      let entry = by_device.entry(device).or_insert((path, 0));
      entry.1 += needed;
    }

    by_device
      .into_values()
      .filter_map(|(path, required_bytes)| {
        // Not knowing how much room there is is not the same as knowing
        // there is none: an unanswerable filesystem is left alone.
        let available_bytes = fsutil::available_bytes(&path)?;
        Some(SpaceRequirement {
          path,
          required_bytes,
          available_bytes,
        })
      })
      .collect()
  }

  /// Content in `resolution` that nothing on this machine could play.
  fn unplayable(
    &self,
    resolution: &Resolution<'_>,
    index: &RegistryIndex,
    state: &State,
    leaving: &BTreeSet<PackageId>,
  ) -> Vec<engine::Unplayable> {
    let present = self.engines_without(index, state, leaving);
    engine::unplayable(resolution, index, state, &present, leaving)
  }

  fn describe_unplayable(
    &self,
    found: engine::Unplayable,
    index: &RegistryIndex,
  ) -> UnplayableContent {
    let package = index.packages.get(&found.package);
    UnplayableContent {
      id: found.package.to_string(),
      name: package
        .map(|entry| entry.manifest.name.clone())
        .unwrap_or_else(|| found.package.to_string()),
      content: found.content.label().to_owned(),
      played_by: found.content.played_by(),
      engines: found
        .engines
        .iter()
        .map(|id| match index.packages.get(id) {
          Some(entry) => EngineChoice {
            id: id.to_string(),
            name: entry.manifest.name.clone(),
            installable: !entry.manifest.is_external()
              && entry.manifest.releases.iter().any(|release| {
                release
                  .artifacts_for(&self.target)
                  .any(install::installable)
              }),
            provisioning_hint: entry.manifest.provisioning_hint.clone(),
          },
          // Named by a source but carried by no configured registry: it
          // can still be detected, just not offered.
          None => EngineChoice {
            id: id.to_string(),
            name: id.to_string(),
            installable: false,
            provisioning_hint: None,
          },
        })
        .collect(),
    }
  }

  /// Downloads, verifies, extracts and installs `ids` and their dependencies.
  pub async fn install(
    &self,
    ids: &[PackageId],
    force: bool,
    progress: &mut dyn Progress,
  ) -> Result<InstallOutcome> {
    self
      .install_at(ids, force, &BTreeMap::new(), progress)
      .await
  }

  /// [`Session::install`], with versions the resolution must land on.
  pub async fn install_at(
    &self,
    ids: &[PackageId],
    force: bool,
    required_versions: &BTreeMap<PackageId, Version>,
    progress: &mut dyn Progress,
  ) -> Result<InstallOutcome> {
    self
      .install_for(&Request::install(ids, force, required_versions), progress)
      .await
  }

  /// Carries out an upgrade [`Session::plan_upgrade`] planned: the packages
  /// it resolved, and their dependencies, to their newest compatible
  /// releases.
  ///
  /// The plan's roots, not ones worked out again: a package installed in
  /// another terminal while the user read the plan is not upgraded by an
  /// answer to a question that never named it, and one removed meanwhile
  /// is not installed again (`InstallOutcome::no_longer_installed`). What
  /// the plan held back stays held. Unlike an install, it records every
  /// package as what it already was: a dependency upgraded by name is still
  /// a dependency, and `autoremove` still collects it once nothing needs it
  /// (§24).
  pub async fn upgrade(
    &self,
    plan: &InstallPlan,
    progress: &mut dyn Progress,
  ) -> Result<InstallOutcome> {
    self
      .install_for(&Request::upgrade(&plan.roots, &plan.holding), progress)
      .await
  }

  /// Records what the plan marks: `marked_requested` as explicitly
  /// installed, `marked_dependency` as a dependency. For a plan that
  /// [`InstallPlan::only_marks`]; carrying out one that does more records
  /// them as it goes.
  ///
  /// No confirmation is wanted for it, as apt asks none: it places nothing.
  /// Marking a package requested only keeps `autoremove` from removing what
  /// the user just asked for; marking one a dependency comes only from an
  /// `import --prune` file, which describes the installation.
  ///
  /// So with the pins an import's file carries (`pins`).
  pub fn record_marks(&self, plan: &InstallPlan) -> Result<Vec<InstalledSummary>> {
    if !plan.pins.is_empty() {
      let mut guard = StateGuard::acquire(&self.layout)?;
      for change in &plan.pins {
        if let Some(installed) = guard.state_mut().packages.get_mut(&change.id) {
          installed.pin = change.pin.clone();
        }
      }
      guard.commit()?;
    }
    self.apply_marks(&plan.marked_requested, &plan.marked_dependency)
  }

  fn apply_marks(
    &self,
    requested: &[PackageId],
    dependency: &[PackageId],
  ) -> Result<Vec<InstalledSummary>> {
    if requested.is_empty() && dependency.is_empty() {
      return Ok(Vec::new());
    }
    let mut guard = StateGuard::acquire(&self.layout)?;
    let marked = mark(guard.state_mut(), requested, dependency);
    if !marked.is_empty() {
      guard.commit()?;
    }
    Ok(marked)
  }

  /// The state lock, for a command that changes what is on disk, with any
  /// install an earlier run left half done dealt with first. Every such
  /// command takes it this way: a removal decided against the files of an
  /// interrupted upgrade would forget the package, and the journal would
  /// bring its old files back later.
  fn lock_for_changes(&self) -> Result<StateGuard> {
    let guard = StateGuard::acquire(&self.layout)?;
    // Where things go was read when the session started, and `location set`
    // may have moved it since: what this placed in the old place could
    // never be removed.
    if Config::load(&self.layout)?.locations != self.locations_read {
      return Err(Error::InvalidArgument(
        "a location was changed while this command was starting; run it again".into(),
      ));
    }
    let recovered = install::recover_interrupted(&self.layout, guard.state())?;
    if !recovered.is_empty() {
      tracing::info!(
        count = recovered.len(),
        "rolled back interrupted installations"
      );
    }
    Ok(guard)
  }

  /// Rolls back an interrupted install before a plan compares what is on
  /// disk with the state, or its files read as the user's own changes and
  /// the plan refuses the very command that would have put it right.
  ///
  /// Only where there is something to do, and never a failure of the plan:
  /// another Luthier at work is why a journal may be there, and the command
  /// that carries the plan out raises what stops it.
  fn recover_before_planning(&self) {
    let pending = std::fs::read_dir(self.layout.transactions_dir())
      .is_ok_and(|mut entries| entries.next().is_some());
    if pending
      && let Err(error) = self
        .require_locations(&LocationKind::ALL)
        .and_then(|()| self.lock_for_changes())
    {
      tracing::debug!(%error, "interrupted installations were not looked at");
    }
  }

  async fn install_for(
    &self,
    request: &Request<'_>,
    progress: &mut dyn Progress,
  ) -> Result<InstallOutcome> {
    self.require_locations(&LocationKind::ALL)?;
    let mut guard = self.lock_for_changes()?;
    self
      .install_locked(&mut guard, request, &BTreeSet::new(), progress)
      .await
  }

  /// Installs what `request` resolves to, under the lock the caller holds.
  /// `leaving` is what an `import --prune` is about to remove, which holds
  /// nothing ([`ResolveRequest::leaving`]).
  async fn install_locked(
    &self,
    guard: &mut StateGuard,
    request: &Request<'_>,
    leaving: &BTreeSet<PackageId>,
    progress: &mut dyn Progress,
  ) -> Result<InstallOutcome> {
    let Request {
      roots: ids,
      force,
      required_versions,
      purpose,
      keep_installed,
    } = *request;

    // An upgrade's roots come from a plan the user read, and a root another
    // command removed meanwhile is not brought back, as explicitly
    // installed, by an answer to a question about upgrading it. It is said
    // to be gone, or the command would claim to have upgraded it.
    let (ids, no_longer_installed): (Vec<PackageId>, Vec<PackageId>) = match purpose {
      Purpose::Install => (ids.to_vec(), Vec::new()),
      Purpose::Upgrade { .. } => ids
        .iter()
        .cloned()
        .partition(|id| guard.state().is_installed(id)),
    };
    let ids = ids.as_slice();

    let index = self.index()?;
    let detected = self.externals_present(index);
    let mut resolution = resolver::resolve(
      index,
      &ResolveRequest {
        roots: ids,
        target: &self.target,
        state: guard.state(),
        detected_externals: detected,
        hold_others: true,
        force,
        required_versions,
        leaving,
        held: purpose.held(),
        keep_installed,
        formats: &self.formats,
      },
    )?;
    purpose.record_reasons(&mut resolution, guard.state());

    // An external dependency cannot be installed for the user, so stop
    // before downloading anything rather than half-installing.
    if let Some(missing) = resolution.missing_externals().next() {
      return Err(Error::Resolve(ResolveError::ExternalMissing {
        id: missing.id.clone(),
        provisioning_hint: missing.provisioning_hint.clone(),
      }));
    }

    // Checked before the download for the same reason, and by the same
    // function as the plan, so the two cannot disagree about it.
    // Under `--keep-going` it is that package's failure, found below.
    if let Some((id, changes)) =
      self.local_changes(&resolution, guard.state(), force || self.keep_going)?
    {
      return Err(Error::Install(InstallError::LocalChanges { id, changes }));
    }

    // Running out of disk is refused here too, and for the same reason:
    // discovering it mid-extraction leaves a rolled-back transaction and a
    // cache full of bytes the user waited an hour for.
    if let Some(short) = self
      .space_needed(&ArtifactSizes::of(&resolution, &self.layout))
      .into_iter()
      .find(SpaceRequirement::is_short)
    {
      return Err(Error::Install(InstallError::NotEnoughSpace {
        path: short.path,
        required: short.required_bytes,
        available: short.available_bytes,
      }));
    }

    let downloader = Downloader::new(self.layout.artifact_cache_dir()).offline(self.offline);
    let mut installed = Vec::new();
    let mut skipped = Vec::new();
    let mut warnings = Vec::new();
    let mut on_system = Vec::new();
    let mut unsaved = false;
    let mut failed = Vec::new();
    let mut not_attempted = Vec::new();
    // What failed, and what was not tried because of it.
    let mut broken: BTreeSet<PackageId> = BTreeSet::new();
    // The package whose failure every one after it would share — a full or
    // read-only disk — once one has failed that way under `--keep-going`.
    let mut stopped_at: Option<PackageId> = None;

    // Before anything is fetched, and in one write: a dependency asked for
    // by name is one the user wants, whether or not a later download in
    // this command fails, and whether it resolved through a source or
    // was kept from the state.
    let requested = requested_marks(&resolution, guard.state(), purpose, ids);
    if !mark(guard.state_mut(), &requested, &[]).is_empty() {
      guard.commit()?;
    }

    for package in &resolution.order {
      if package.disposition == Disposition::Satisfied {
        let record = guard
          .state_mut()
          .packages
          .get_mut(package.id())
          .expect("satisfied means installed");
        // A record from before content was recorded learns it here, while
        // the manifest is at hand.
        let learned = record.content.is_empty() && !package.entry.manifest.content.is_empty();
        if learned {
          record.content = package.entry.manifest.content.clone();
        }
        let summary = InstalledSummary::from(&*record);
        // Written with the next package, or once after the last: a state
        // write per record would rewrite the whole file for each, and
        // losing this to a later failure only means learning it again.
        unsaved |= learned;
        skipped.push(summary);
        continue;
      }

      if let Some(at) = &stopped_at {
        not_attempted.push(NotAttempted {
          id: package.id().to_string(),
          version: package.version.to_string(),
          because: at.to_string(),
          stopped: true,
        });
        continue;
      }

      // Not tried when something it needs failed: it would be installed
      // against what is not there. The order is dependencies first, so
      // whatever failed has been reached by now.
      if let Some(because) = package.dependencies.iter().find(|d| broken.contains(*d)) {
        not_attempted.push(NotAttempted {
          id: package.id().to_string(),
          version: package.version.to_string(),
          because: because.to_string(),
          stopped: false,
        });
        broken.insert(package.id().clone());
        continue;
      }

      // A pack installs nothing of its own; it is recorded so that it can
      // be removed and so its members become orphans when it goes (§49).
      let Some(artifact) = package.artifact else {
        let superseded = guard
          .state()
          .get(package.id())
          .map(|previous| previous.files.clone())
          .unwrap_or_default();
        let record = InstalledPackage {
          chosen_formats: None,
          id: package.id().clone(),
          name: package.entry.manifest.name.clone(),
          version: package.version.clone(),
          registry: package.entry.registry.clone(),
          manifest_digest: package.entry.digest,
          reason: package.reason,
          pin: guard.state().get(package.id()).and_then(|p| p.pin.clone()),
          installed_at: Timestamp::now(),
          formats: Vec::new(),
          content: package.entry.manifest.content.clone(),
          artifacts: Vec::new(),
          dependencies: package.dependencies.clone(),
          files: Vec::new(),
        };
        installed.push(InstalledSummary::from(&record));
        guard
          .state_mut()
          .packages
          .insert(package.id().clone(), record);
        guard.commit()?;
        // What it installed before it became a pack.
        for kept in self.delete_entries(&superseded) {
          warnings.push(format!(
            "{}: kept {} ({})",
            package.id(),
            kept.path,
            kept.reason
          ));
        }
        continue;
      };

      let changes = if self.keep_going && !force {
        Self::changes_lost(package, guard.state())?
      } else {
        None
      };
      let placed = match changes {
        Some(changes) => Err(Error::Install(InstallError::LocalChanges {
          id: package.id().clone(),
          changes,
        })),
        None => {
          self
            .install_package(
              package,
              artifact,
              guard.state(),
              &downloader,
              progress,
              &mut warnings,
            )
            .await
        }
      };
      let placed = placed
        // Recorded before the transaction lets go of what undoes it, so a
        // state that cannot be written costs the package, not the record of
        // files that stay on disk.
        .and_then(|(record, found, transaction)| {
          Ok((record_placed(guard, record, transaction)?, found))
        });
      let (superseded, found) = match placed {
        Ok(placed) => placed,
        // Under `--keep-going` a package's own failure is said and the
        // rest go ahead. The Home Manager module applies a declaration
        // unattended, and one archive that could not be read kept
        // everything after it from ever being installed.
        // A full or read-only disk is not this package's failure: every
        // one after it would report the same, so nothing more is tried.
        // The outcome is still returned rather than this error, or what
        // failed before it would go unreported.
        Err(error) if self.keep_going => {
          failed.push(PackageFailure::of(package, &error));
          broken.insert(package.id().clone());
          if error.affects_every_package() {
            stopped_at = Some(package.id().clone());
          }
          continue;
        }
        Err(error) => return Err(error),
      };

      installed.push(InstalledSummary::from(
        guard.state().get(package.id()).expect("just recorded"),
      ));
      on_system.extend(found);
      // What the package had and no longer installs: a format no longer
      // chosen, or a file a new release renamed. Placing the new files
      // replaced only what they overwrite, so the rest would stay on disk
      // with nothing recording it. Deleted the way `remove` deletes, after
      // the new record is committed, so a failure here costs a stray file
      // rather than the package.
      for kept in self.delete_entries(&superseded) {
        warnings.push(format!(
          "{}: kept {} ({})",
          package.id(),
          kept.path,
          kept.reason
        ));
      }
    }

    if unsaved {
      // Only content learned for a record, which the next command learns
      // again: not worth losing the report of a disk that filled up.
      if stopped_at.is_some() {
        if let Err(error) = guard.commit() {
          tracing::warn!(%error, "could not record what installed packages contain");
        }
      } else {
        guard.commit()?;
      }
    }

    Ok(InstallOutcome {
      installed,
      skipped,
      warnings,
      on_system,
      no_longer_installed: no_longer_installed
        .iter()
        .map(ToString::to_string)
        .collect(),
      failed,
      not_attempted,
    })
  }

  /// Deletes `entries` the way `remove` does, last first, and says what it
  /// kept: anything changed since it was installed, and anything recorded
  /// outside a managed directory, which a damaged state file could name.
  /// Best effort: these are files a package no longer has, and failing to
  /// delete one is reported, not raised.
  fn delete_entries(&self, entries: &[InstalledEntry]) -> Vec<KeptFile> {
    let mut kept = Vec::new();
    for entry in entries.iter().rev() {
      let path = entry.path();
      let outside = !self.layout.is_managed_location(path)
        || matches!(entry, InstalledEntry::Bundle { contents, .. }
          if contents.iter().any(|f| !install::is_plain_relative(&f.path)));
      if outside {
        kept.push(KeptFile {
          path: path.display().to_string(),
          reason: "outside every managed directory".into(),
        });
        continue;
      }
      match install::remove_entry(entry) {
        Ok(left) => kept.extend(left.into_iter().map(|k| KeptFile {
          path: k.path.display().to_string(),
          reason: k.reason,
        })),
        Err(error) => kept.push(KeptFile {
          path: path.display().to_string(),
          reason: error.to_string(),
        }),
      }
    }
    kept
  }

  /// Fetches, unpacks and places one package in a transaction of its own,
  /// and returns what to record, with what of it a system directory already
  /// holds. What fails in here fails for this package alone — the
  /// transaction leaves it as it was — which is what lets `--keep-going`
  /// carry on past it. The transaction comes back open: dropped, it undoes
  /// all of it, and [`record_placed`] is what makes it permanent.
  async fn install_package(
    &self,
    package: &resolver::ResolvedPackage<'_>,
    artifact: &luthier_manifest::Artifact,
    state: &State,
    downloader: &Downloader,
    progress: &mut dyn Progress,
    warnings: &mut Vec<String>,
  ) -> Result<(InstalledPackage, Vec<AlreadyOnSystem>, InstallTransaction)> {
    // Let through by `--keep-going` to fail here, alone and before its
    // download, rather than the whole resolution.
    if package.formats.matches_nothing(artifact) {
      return Err(Error::Resolve(ResolveError::NoChosenFormat {
        id: package.id().clone(),
        offered: crate::formats::offered(artifact)
          .into_iter()
          .filter(crate::formats::is_choosable)
          .collect(),
      }));
    }
    let fetched = downloader
      .fetch(
        &artifact.source.url,
        &artifact.checksum.sha256,
        artifact.size,
        progress,
      )
      .await
      .inspect_err(|error| {
        use crate::error::DownloadError;
        if matches!(
          error,
          Error::Download(
            DownloadError::ChecksumMismatch { .. }
              | DownloadError::SizeMismatch { .. }
              | DownloadError::HttpStatus {
                status: 404 | 410,
                ..
              }
          )
        ) {
          for provider in self.config.providers(&self.layout, self.offline) {
            if provider.name() == package.entry.registry {
              provider.distrust(package.entry);
            }
          }
        }
      })?;

    // One transaction per package: a failure part-way through a batch
    // leaves earlier packages properly installed and recorded, and this
    // package as it was.
    let mut transaction = InstallTransaction::begin(&self.layout, package.id())?;
    // What went wrong with an archive names the package it was for: an
    // import of twenty that stops on one must say which.
    let named = |error: Error| match error {
      Error::Archive(error) => Error::PackageArchive {
        id: package.id().clone(),
        version: package.version.clone(),
        error: Box::new(error),
      },
      other => other,
    };
    let extract_root = transaction.workspace().join("extract");
    fsutil::ensure_dir(&extract_root)?;
    archive::unpack(
      &fetched.path,
      &artifact.archive,
      &published_name(&artifact.source.url),
      &extract_root,
      ExtractLimits::for_download(fetched.bytes),
    )
    .map_err(|e| named(e.into()))?;

    // A source that carries no install rules hands over bytes and a
    // checksum and nothing else. The rules are then read from the
    // archive that checksum just verified, by the same code
    // `luthier-registry inspect` shows a contributor — one
    // implementation, so what the tool promises is what happens here.
    let derived;
    // Content is installed only where the artifact says it holds some.
    // Reading it out of the shape of any archive that happened to carry
    // no plugin would install a broken plugin release as a folder of
    // samples, which is a guess, and the wrong one.
    let mut content = None;
    let rules: &[luthier_manifest::InstallRule] = if artifact.derive_install {
      derived = install::derive::from_tree(&extract_root)?;
      if artifact.provides.contains(&Format::Library) {
        content = derived.content.clone();
      }
      if derived.rules.is_empty() && content.is_none() {
        return Err(Error::Install(InstallError::NothingToInstall {
          id: package.id().clone(),
          version: package.version.clone(),
        }));
      }
      // The source's `provides` was its own claim about the archive,
      // and a source that carries no install rules is a source whose
      // claim nothing has ever checked. Now that the real contents
      // are known, disagreement is worth saying out loud: it means
      // upstream metadata is wrong, which is a thing to fix there
      // rather than absorb here.
      for missing in missing_formats(&artifact.provides, &derived.rules) {
        if missing == Format::Library && content.is_some() {
          continue;
        }
        warnings.push(format!(
          "{} {} claims to provide {missing}, and the archive holds none",
          package.id(),
          package.version
        ));
      }
      &derived.rules
    } else {
      &artifact.install
    };

    // Only the formats chosen for it, where anything chose; a package
    // nobody narrowed installs every rule, including a format its source
    // did not claim. A release whose rules are read from its archive may
    // not hold one that was chosen: then it is refused rather than
    // recorded as a package of nothing.
    let chosen: Vec<luthier_manifest::InstallRule> = rules
      .iter()
      .filter(|rule| package.formats.installs(&rule.format))
      .cloned()
      .collect();
    // A preference the archive turns out not to meet is no reason to refuse
    // it, as one its source does not claim is not; only a choice is.
    let narrowed_by_choice = package.formats.keep == package.formats.chosen;
    let chosen = if chosen.is_empty() && !narrowed_by_choice {
      rules.to_vec()
    } else {
      chosen
    };
    let chosen = if artifact.derive_install {
      install::derive::for_this_machine(&extract_root, chosen)
    } else {
      chosen
    };
    if chosen.is_empty() && !rules.is_empty() && content.is_none() {
      let mut offered: Vec<Format> = rules.iter().map(|rule| rule.format.clone()).collect();
      offered.sort();
      offered.dedup();
      return Err(Error::Resolve(ResolveError::NoChosenFormat {
        id: package.id().clone(),
        offered,
      }));
    }
    let rules = chosen.as_slice();

    let mut items =
      install::plan(&self.layout, &extract_root, rules, package.id(), state).map_err(named)?;
    if let Some(content) = &content {
      items.push(
        install::plan_content(&self.layout, &extract_root, content, package.id(), state)
          .map_err(named)?,
      );
    }

    let mut files: Vec<InstalledEntry> = Vec::new();
    for item in &items {
      files.push(transaction.place(item)?);
    }

    // Only once it is installed, or a failure under `--keep-going` would
    // still report a second copy of what never arrived. Every rule, not
    // only those read from the archive: the plan's preview may be silent
    // (`--json`), or out of date by the time the user answered it.
    let on_system = self.already_on_system(&self.walk_after_install, package.id(), rules);

    let record = InstalledPackage {
      id: package.id().clone(),
      name: package.entry.manifest.name.clone(),
      version: package.version.clone(),
      registry: package.entry.registry.clone(),
      manifest_digest: package.entry.digest,
      reason: package.reason,
      pin: state.get(package.id()).and_then(|p| p.pin.clone()),
      installed_at: Timestamp::now(),
      formats: {
        // One entry per distinct format: Dragonfly ships four CLAPs
        // and four VST3s, which is still just "clap, vst3".
        let mut formats: Vec<Format> = items.iter().map(|i| i.format.clone()).collect();
        formats.sort();
        formats.dedup();
        formats
      },
      chosen_formats: package
        .formats
        .chosen
        .as_ref()
        .map(|chosen| chosen.iter().cloned().collect()),
      content: package.entry.manifest.content.clone(),
      artifacts: vec![ArtifactRecord {
        url: artifact.source.url.to_string(),
        sha256: artifact.checksum.sha256,
      }],
      dependencies: package.dependencies.clone(),
      files,
    };
    Ok((record, on_system, transaction))
  }

  // --------------------------------------------------------------- remove --

  /// Describes what removing `ids` would do, including why a dependency is kept.
  pub fn plan_remove(&self, ids: &[PackageId]) -> Result<RemovalPlan> {
    self.plan_removal(ids, false)
  }

  /// What an `import --prune` removes, `plan`'s [`InstallPlan::prune`]:
  /// each package whole, whatever formats the file gives for it.
  pub fn plan_prune(&self, plan: &InstallPlan) -> Result<RemovalPlan> {
    self.plan_removal(&plan.prune, true)
  }

  fn plan_removal(&self, ids: &[PackageId], whole: bool) -> Result<RemovalPlan> {
    self.require_locations(&[LocationKind::Libraries, LocationKind::Plugins])?;
    self.recover_before_planning();
    let state = crate::state::load(&self.layout)?;
    let mut packages = Vec::new();
    // Only what goes entirely strands anything: a package that keeps some
    // formats keeps playing, as `remove` finds again.
    let mut full = Vec::new();

    for id in ids {
      let installed = state
        .get(id)
        .ok_or_else(|| Error::State(StateError::NotInstalled { id: id.clone() }))?;
      let partial = if whole {
        None
      } else {
        self.removing_formats(installed)?
      };
      if partial.is_none() {
        full.push(id.clone());
      }
      // Taking some formats leaves the package for whatever needs it.
      let dependents: Vec<PackageId> = if partial.is_some() {
        Vec::new()
      } else {
        state
          .dependents_of(id)
          .into_iter()
          .filter(|d| !ids.contains(d))
          .collect()
      };

      packages.push(RemovalTarget {
        id: id.to_string(),
        name: installed.name.clone(),
        version: installed.version.to_string(),
        files: installed
          .files
          .iter()
          .filter(|entry| match &partial {
            Some(formats) => self
              .entry_format(entry)
              .is_some_and(|format| formats.contains(&format)),
            None => true,
          })
          .map(|f| f.path().display().to_string())
          .collect(),
        formats: installed
          .formats
          .iter()
          .filter(|f| crate::formats::is_choosable(f))
          .map(ToString::to_string)
          .collect(),
        removing: partial.iter().flatten().map(ToString::to_string).collect(),
        blocked_by: dependents.iter().map(ToString::to_string).collect(),
      });
    }

    let stranded = self.stranded_by_removing(&full, &state);
    Ok(RemovalPlan {
      packages,
      stranded,
      kept: Vec::new(),
      ids: ids.to_vec(),
    })
  }

  /// Installed content that removing `ids` would leave with no engine.
  ///
  /// A warning, never a refusal: the user may be about to install an engine
  /// from their distribution, or may be removing the kit next. Silence with
  /// no explanation is the only outcome worth preventing.
  fn stranded_by_removing(&self, ids: &[PackageId], state: &State) -> Vec<StrandedContent> {
    let Ok(index) = self.index() else {
      return Vec::new();
    };
    let removing: BTreeSet<PackageId> = ids.iter().cloned().collect();
    let detected = self.engines_without(index, state, &removing);
    engine::stranded_by_removal(index, state, &removing, &detected)
      .into_iter()
      .map(|found| StrandedContent {
        id: found.package.to_string(),
        content: found.content.label().to_owned(),
        engines: found.engines.iter().map(ToString::to_string).collect(),
      })
      .collect()
  }

  /// Which plugin format `entry` was installed as, from the root it sits
  /// under. Content and anything outside the plugin roots is none.
  fn entry_format(&self, entry: &InstalledEntry) -> Option<Format> {
    self
      .layout
      .plugin_roots()
      .find(|(_, root)| entry.path().strip_prefix(root).is_ok())
      .map(|(format, _)| format.clone())
  }

  /// The formats a removal takes from `installed`: `None` for all of it,
  /// which is a removal of the package. Taken from the formats the user
  /// chose for the command ([`Session::formats`]); naming every format it
  /// has, or none, removes the package.
  fn removing_formats(&self, installed: &InstalledPackage) -> Result<Option<BTreeSet<Format>>> {
    let Some(chosen) = self
      .formats
      .per_package
      .get(&installed.id)
      .or(self.formats.chosen.as_ref())
      .filter(|chosen| !chosen.is_empty())
    else {
      return Ok(None);
    };
    let has: BTreeSet<Format> = installed
      .formats
      .iter()
      .filter(|f| crate::formats::is_choosable(f))
      .cloned()
      .collect();
    // Formats were named for a package that has none to take, a library or
    // a pack: removing all of it is not what was asked.
    if has.is_empty() {
      return Err(Error::InvalidArgument(format!(
        "{} is installed in no plugin format, so none can be taken from it; remove it whole",
        installed.id
      )));
    }
    let taking: BTreeSet<Format> = has.intersection(chosen).cloned().collect();
    if taking.is_empty() {
      return Err(Error::InvalidArgument(format!(
        "{} is not installed as {}; it is installed as {}",
        installed.id,
        join_formats(chosen),
        join_formats(&has)
      )));
    }
    Ok((taking != has && !taking.is_empty()).then_some(taking))
  }

  /// Removes packages, deleting only files it recorded installing (§20, §21).
  ///
  /// Every refusal is decided before the first file is deleted, and the state
  /// file is committed after each package. Deleting first and checking later
  /// would mean a refusal halfway down the list leaving earlier packages gone
  /// from disk and still recorded as installed — the state file claiming files
  /// that are not there, which `verify` reports and `install` declines to fix
  /// because it reads the package as satisfied.
  pub fn remove(&self, ids: &[PackageId], force: bool) -> Result<RemoveOutcome> {
    self.require_locations(&[LocationKind::Libraries, LocationKind::Plugins])?;
    let mut guard = self.lock_for_changes()?;
    self.remove_locked(&mut guard, ids, force, false)
  }

  /// [`Session::remove`], under the lock the caller holds; `whole` for
  /// packages that go entirely, whatever formats the command was told.
  fn remove_locked(
    &self,
    guard: &mut StateGuard,
    ids: &[PackageId],
    force: bool,
    whole: bool,
  ) -> Result<RemoveOutcome> {
    let mut removed = Vec::new();
    let mut kept_files = Vec::new();

    // Named twice on one command line is one removal, not two: the second
    // pass would find the package already gone from state and fail, after
    // the first had deleted its files.
    let mut targets: Vec<&PackageId> = Vec::new();
    for id in ids {
      if !targets.contains(&id) {
        targets.push(id);
      }
    }

    // Computed against the state as it stands, because the question is what
    // this removal takes away. Once the loop below has run, the engine is
    // already gone from state and there is nothing left to notice.
    let stranded = self.stranded_by_removing(ids, guard.state());

    // Checked over every target first. Each of these is a refusal, and a
    // refusal has to happen while nothing has been deleted yet.
    let mut planned = Vec::new();
    for id in &targets {
      let installed = guard
        .state()
        .get(id)
        .cloned()
        .ok_or_else(|| Error::State(StateError::NotInstalled { id: (*id).clone() }))?;

      // Taking some of its formats leaves the package installed, so
      // nothing that needs it loses it.
      let partial = if whole {
        None
      } else {
        self.removing_formats(&installed)?
      };
      // §23: never take a package that something else still needs.
      let dependents: Vec<PackageId> = guard
        .state()
        .dependents_of(id)
        .into_iter()
        .filter(|d| !targets.contains(&d))
        .collect();
      if partial.is_none() && !dependents.is_empty() && !force {
        return Err(Error::State(StateError::StillRequired {
          id: (*id).clone(),
          dependents,
        }));
      }

      // A guard against a corrupted or hand-edited state file turning
      // removal into arbitrary deletion. Checked again below, immediately
      // before each delete, because this one is about refusing the whole
      // operation and that one is about never writing outside the roots.
      for entry in &installed.files {
        let path = entry.path();
        if !self.layout.is_managed_location(path) {
          return Err(Error::Install(InstallError::OutsideManagedRoot {
            path: path.to_path_buf(),
          }));
        }
        // A bundle's recorded contents are joined onto its root and
        // deleted one by one, so they are checked here too.
        if let InstalledEntry::Bundle { contents, .. } = entry
          && let Some(bad) = contents
            .iter()
            .find(|f| !install::is_plain_relative(&f.path))
        {
          return Err(Error::Install(InstallError::OutsideManagedRoot {
            path: path.join(&bad.path),
          }));
        }
      }

      planned.push((installed, partial));
    }

    // A package that keeps some formats stays installed, and with it
    // whatever it plays.
    let full: Vec<PackageId> = planned
      .iter()
      .filter(|(_, partial)| partial.is_none())
      .map(|(installed, _)| installed.id.clone())
      .collect();
    let stranded = if full.len() == planned.len() {
      stranded
    } else {
      self.stranded_by_removing(&full, guard.state())
    };

    let mut reduced = Vec::new();
    for (installed, partial) in planned {
      let (going, staying): (Vec<&InstalledEntry>, Vec<&InstalledEntry>) =
        installed.files.iter().partition(|entry| match &partial {
          Some(formats) => self
            .entry_format(entry)
            .is_some_and(|format| formats.contains(&format)),
          None => true,
        });
      for entry in going.into_iter().rev() {
        let path = entry.path();

        if !self.layout.is_managed_location(path) {
          return Err(Error::Install(InstallError::OutsideManagedRoot {
            path: path.to_path_buf(),
          }));
        }

        // Whatever someone changed or added after we installed it is
        // their work, not ours to throw away.
        for kept in install::remove_entry(entry)? {
          kept_files.push(KeptFile {
            path: kept.path.display().to_string(),
            reason: kept.reason,
          });
        }
      }

      if let Some(formats) = &partial {
        let mut left = installed.clone();
        left.files = staying.into_iter().cloned().collect();
        left.formats.retain(|format| !formats.contains(format));
        // What is left is what the user now has chosen: an upgrade must
        // not bring back what they just removed.
        left.chosen_formats = Some(
          left
            .formats
            .iter()
            .filter(|f| crate::formats::is_choosable(f))
            .cloned()
            .collect(),
        );
        reduced.push(InstalledSummary::from(&left));
        guard.state_mut().packages.insert(left.id.clone(), left);
        guard.commit()?;
        continue;
      }
      removed.push(InstalledSummary::from(&installed));
      guard.state_mut().packages.remove(&installed.id);
      // Committed per package, as `install_at` does and for the same
      // reason: an interruption must not lose the record of what is
      // genuinely on disk, in either direction.
      guard.commit()?;
    }

    Ok(RemoveOutcome {
      removed,
      reduced,
      kept_files,
      stranded,
      no_longer_installed: Vec::new(),
    })
  }

  // --------------------------------------------------------------- verify --

  /// Checks installed files still match what was recorded (§31).
  pub fn verify(&self, ids: &[PackageId]) -> Result<Vec<VerifyResult>> {
    // Otherwise an unmounted disk reads as every file on it gone.
    self.require_locations(&[LocationKind::Libraries, LocationKind::Plugins])?;
    let state = crate::state::load(&self.layout)?;
    let targets: Vec<&InstalledPackage> = if ids.is_empty() {
      state.packages.values().collect()
    } else {
      ids
        .iter()
        .map(|id| {
          state
            .get(id)
            .ok_or_else(|| Error::State(StateError::NotInstalled { id: id.clone() }))
        })
        .collect::<Result<_>>()?
    };

    let mut results = Vec::new();
    for package in targets {
      let mut problems = Vec::new();
      for entry in &package.files {
        match install::verify_entry(entry)? {
          EntryStatus::Intact => {}
          EntryStatus::Missing => problems.push(FileProblem {
            path: entry.path().display().to_string(),
            problem: "missing".into(),
          }),
          EntryStatus::Modified { detail } => problems.push(FileProblem {
            path: entry.path().display().to_string(),
            problem: detail,
          }),
        }
      }
      results.push(VerifyResult {
        id: package.id.to_string(),
        name: package.name.clone(),
        version: package.version.to_string(),
        ok: problems.is_empty(),
        problems,
      });
    }
    Ok(results)
  }

  // --------------------------------------------------------------- update --

  /// What `outdated` reports (§26): the packages `upgrade` would bring to a
  /// newer release, and those it would leave where they are, with why.
  /// Changes nothing.
  pub fn outdated(&self) -> Result<Outdated> {
    let state = crate::state::load(&self.layout)?;
    // Whether an external is present changes no version, so none is
    // looked for: `outdated` reads the index and the state, not the disk.
    let scope = Scope::Everything {
      detected: &NO_PACKAGES,
    };
    Ok(self.survey(&state, scope)?.0.outdated)
  }

  /// Works out, once, what `outdated` says and what `upgrade` resolves, so
  /// the two cannot disagree.
  ///
  /// `upgrade` with nothing named resolves every explicit package. What no
  /// source can supply any more, what `upgrade` holds back because its own
  /// upgrade cannot be resolved, and what either needs, the resolver keeps
  /// where it is ([`resolver::frozen`]), so this reads the same list rather
  /// than predicting it. The update listed is the version that resolution
  /// lands on, so a requirement that holds a dependency back holds it back
  /// here too ([`Self::resolve_upgrade`]). An update is listed where an
  /// explicit package reaches it; one nothing explicit reaches is an
  /// orphan's, which only `upgrade <package>` brings.
  ///
  /// With [`Scope::Everything`] the resolution is returned too, for the
  /// plan to be built from rather than resolved again.
  fn survey(&self, state: &State, scope: Scope<'_>) -> Result<(Survey, Option<Resolution<'_>>)> {
    let index = self.index()?;
    // A source that could not be read may well carry what is missing.
    let complete = index.problems.is_empty();
    let mut survey = Survey::default();

    let explicit = state
      .packages
      .values()
      .filter(|package| package.reason == InstallReason::Explicit)
      .map(|package| &package.id);
    let reach = state.reachable_from(explicit.clone());
    survey.roots = explicit.cloned().collect();
    let (resolution, holding) = match scope {
      Scope::Everything { detected } => {
        self.resolve_upgrade(index, state, &survey.roots, detected)?
      }
      Scope::Named => (None, BTreeMap::new()),
    };
    let resolved: BTreeMap<&PackageId, &Version> = resolution
      .iter()
      .flat_map(|resolution| &resolution.order)
      .map(|package| (package.id(), &package.version))
      .collect();
    survey.holding = holding.keys().cloned().collect();
    let frozen = resolver::frozen(
      index,
      state,
      &self.target,
      &BTreeSet::new(),
      &[],
      &survey.holding,
      &NO_VERSIONS,
    );

    for package in state.packages.values() {
      let newest = self.newest_release(index, package);
      // What keeps it where it is, if anything: why, who, and what the
      // resolver said. One a package needs is said to be held only where
      // there is something newer to be held from.
      let (reason, by, detail) = match frozen.get(&package.id) {
        // A pin holds it, which is said as for any pinned package.
        None | Some(resolver::Frozen::Pinned) => (None, None, None),
        Some(resolver::Frozen::NotCarried) if complete => {
          (Some(UnavailableReason::NotCarried), None, None)
        }
        Some(resolver::Frozen::NotCarried | resolver::Frozen::Unread) => {
          (Some(UnavailableReason::SourceUnreadable), None, None)
        }
        Some(resolver::Frozen::NoReleaseForTarget) => {
          (Some(UnavailableReason::NoReleaseForTarget), None, None)
        }
        Some(resolver::Frozen::HeldBack) => {
          let held = &holding[&package.id];
          // Missing while a source could not be read: that source may
          // well carry it, and `update` be all it takes.
          let reason = if !complete && held.not_found {
            UnavailableReason::SourceUnreadable
          } else {
            UnavailableReason::Unresolvable
          };
          (Some(reason), None, Some(held.detail.clone()))
        }
        Some(resolver::Frozen::NeededBy(by)) => (
          newest
            .is_some()
            .then_some(UnavailableReason::NeededByUnavailable),
          Some(by),
          None,
        ),
        Some(resolver::Frozen::HeldBy(by)) => (
          newest
            .is_some()
            .then_some(UnavailableReason::NeededByHeldBack),
          Some(by),
          None,
        ),
      };
      let held = reason.map(|reason| {
        let mut held = Unavailable::of(package, reason, by, newest.as_ref());
        held.detail = detail;
        held
      });
      let stays = frozen
        .get(&package.id)
        .is_some_and(|why| *why != resolver::Frozen::Pinned);
      if stays {
        survey.held.insert(package.id.clone());
      }
      // A pack has no release of its own worth a line: its members' are.
      let is_pack = index
        .packages
        .get(&package.id)
        .is_some_and(|entry| entry.manifest.kind == PackageKind::Pack);
      if let Some(held) = held {
        survey.outdated.unavailable.push(held);
      } else if !stays
        && !is_pack
        && reach.contains(&package.id)
        && let Some(version) = resolved
          .get(&package.id)
          .filter(|version| ***version != package.version)
      {
        // The release the resolution lands on, whichever way it lies: a pin
        // to another version moves it there, and a release its source
        // withdrew is left even for an older one. Where what stays
        // installed requires an older release, `upgrade` leaves it, and so
        // does this.
        let mut update = AvailableUpdate::of(package, version);
        update.pinned = None;
        survey.outdated.updates.push(update);
      } else if let Some(available) = &newest
        && !stays
      {
        if reach.contains(&package.id) {
          // §27: a pinned package stays at its pin, and the release it is
          // held from is reported, not hidden.
          if package.pin.as_ref() == Some(&package.version) {
            survey
              .outdated
              .updates
              .push(AvailableUpdate::of(package, available));
          }
        } else {
          survey.outdated.unavailable.push(Unavailable::of(
            package,
            UnavailableReason::Orphaned,
            None,
            Some(available),
          ));
        }
      }
      if let Some(available) = newest {
        survey.newest.insert(package.id.clone(), available);
      }
    }
    Ok((survey, resolution))
  }

  /// The newest release of `package` built for this machine, where it is
  /// newer than the one installed.
  fn newest_release(&self, index: &RegistryIndex, package: &InstalledPackage) -> Option<Version> {
    let entry = index.packages.get(&package.id)?;
    // A pack has no artifacts; resolving it is what brings its members up
    // to date.
    if entry.manifest.kind == PackageKind::Pack {
      return None;
    }
    // The resolver's own choice, so this never names a release it would
    // pass over.
    resolver::newest_installable(&entry.manifest, &self.target, Some(&package.version))
      .map(|release| release.version.clone())
      .filter(|version| version > &package.version)
  }

  /// How upgrading every one of `roots` resolves, and the roots it holds
  /// back, with why. `None` when even holding every root back resolves
  /// nothing: what is installed cannot be resolved any more, and `upgrade`
  /// says why when it tries.
  ///
  /// A root whose own upgrade cannot be resolved — it needs a newer release
  /// of something kept where it is, say — must not stop every other package
  /// from moving, so it is held back, as apt keeps back a package: it stays
  /// at the version installed, and so does what it needs
  /// ([`ResolveRequest::held`]), so nothing else moves past what its
  /// installed release requires. Held back is each root that fails to
  /// resolve on its own, given what is held already, until the whole set
  /// resolves — a property of the root, not of where its ID sorts. Where
  /// every root resolves alone, they clash with one another, and a
  /// minimal set of them that will not resolve together, found in order
  /// of ID, is held back whole, each with the clash: which of them should move is the user's
  /// call, and `upgrade <package>` makes it. Then the next, so one clash
  /// holds back only the packages in it. What succeeds at once costs one
  /// resolution.
  ///
  /// A release that newly needs software missing from this machine fails
  /// here too, though it resolves: the plan would be refused for it, and
  /// with it every other package's upgrade.
  fn resolve_upgrade<'a>(
    &self,
    index: &'a RegistryIndex,
    state: &State,
    roots: &[PackageId],
    detected: &BTreeSet<PackageId>,
  ) -> Result<(Option<Resolution<'a>>, BTreeMap<PackageId, HeldBack>)> {
    let resolve = |roots: &[PackageId], held: &BTreeSet<PackageId>| {
      resolver::resolve(
        index,
        &ResolveRequest {
          roots,
          target: &self.target,
          state,
          detected_externals: detected,
          hold_others: false,
          force: false,
          required_versions: &NO_VERSIONS,
          leaving: &NO_PACKAGES,
          held,
          keep_installed: false,
          formats: &self.formats,
        },
      )
      .and_then(|resolution| {
        if let Some(missing) = resolution.missing_externals().next() {
          return Err(Error::Resolve(ResolveError::ExternalMissing {
            id: missing.id.clone(),
            provisioning_hint: missing.provisioning_hint.clone(),
          }));
        }
        Ok(resolution)
      })
    };
    // Whether `roots` resolve with `held` held: the error if not.
    let clashes = |roots: &[PackageId], held: &BTreeSet<PackageId>| match resolve(roots, held) {
      Ok(_) => Ok(None),
      Err(Error::Resolve(error)) => Ok(Some(error)),
      Err(other) => Err(other),
    };
    let mut holding: BTreeMap<PackageId, HeldBack> = BTreeMap::new();
    loop {
      let held: BTreeSet<PackageId> = holding.keys().cloned().collect();
      let failure = match resolve(roots, &held) {
        Ok(resolution) => return Ok((Some(resolution), holding)),
        Err(Error::Resolve(error)) => error,
        Err(other) => return Err(other),
      };
      let (base, moving): (Vec<PackageId>, Vec<PackageId>) =
        roots.iter().cloned().partition(|root| held.contains(root));
      // What is held back fails even held: what is installed cannot be
      // resolved any more, and no root still moving is to blame for it.
      if moving.is_empty() || (!base.is_empty() && clashes(&base, &held)?.is_some()) {
        return Ok((None, holding));
      }
      let mut failing = BTreeMap::new();
      for root in &moving {
        if let Some(error) = clashes(std::slice::from_ref(root), &held)? {
          failing.insert(root.clone(), HeldBack::of(&error));
        }
      }
      if failing.is_empty() {
        let with = |part: &[PackageId]| [&base[..], part].concat();
        // The shortest run of roots, in order of ID, that clashes — the
        // whole run does, as just seen — whose last one takes part in the
        // clash. Then each earlier one the clash does without is let go,
        // which leaves a minimal set: every root in it is needed for it.
        let mut found = None;
        for end in 1..moving.len() {
          if let Some(error) = clashes(&with(&moving[..end]), &held)? {
            found = Some((end - 1, error));
            break;
          }
        }
        let (last, mut clash) = found.unwrap_or((moving.len() - 1, failure));
        let mut part: Vec<PackageId> = Vec::new();
        for (i, root) in moving[..last].iter().enumerate() {
          let without: Vec<PackageId> = part.iter().chain(&moving[i + 1..=last]).cloned().collect();
          match clashes(&with(&without), &held)? {
            Some(error) => clash = error,
            None => part.push(root.clone()),
          }
        }
        part.push(moving[last].clone());
        for root in part {
          failing.insert(root, HeldBack::of(&clash));
        }
      }
      holding.extend(failing);
    }
  }

  /// What `upgrade` resolves, what it says it leaves, and what it holds
  /// back: the named packages, or with none named every explicit one.
  ///
  /// A named package has to be installed already. Upgrading something that
  /// is not there is an install, and saying so beats doing one unasked. A
  /// named package is never held back: one that cannot be upgraded is
  /// refused, with why.
  fn upgrade_roots(&self, ids: &[PackageId], state: &State) -> Result<UpgradeRoots<'_>> {
    if let Some(missing) = ids.iter().find(|id| !state.is_installed(id)) {
      return Err(Error::State(StateError::NotInstalled {
        id: missing.clone(),
      }));
    }
    let anything_explicit = state
      .packages
      .values()
      .any(|package| package.reason == InstallReason::Explicit);
    let scope = if !ids.is_empty() {
      Scope::Named
    } else if anything_explicit {
      Scope::Everything {
        detected: self.externals_present(self.index()?),
      }
    } else {
      // Nothing to resolve needs nothing looked for on disk.
      Scope::Everything {
        detected: &NO_PACKAGES,
      }
    };
    let (survey, resolution) = self.survey(state, scope)?;
    let named = |id: &str| ids.is_empty() || ids.iter().any(|named| named.as_str() == id);
    // §27: a pin is a decision to stay put, and is reported rather than
    // silently obeyed; so is what the resolver will keep where it is. An
    // orphan's update is only left behind when nothing is named, since
    // naming it is what upgrades it.
    let mut held = Outdated {
      updates: survey
        .outdated
        .updates
        .iter()
        .filter(|update| update.pinned.is_some() && named(&update.id))
        .cloned()
        .collect(),
      unavailable: survey
        .outdated
        .unavailable
        .iter()
        .filter(|package| {
          named(&package.id) && (ids.is_empty() || package.reason != UnavailableReason::Orphaned)
        })
        .cloned()
        .collect(),
    };
    // A named orphan that is pinned is held by its pin, which `updates`
    // does not list, since nothing explicit reaches it.
    for id in ids {
      let package = state.get(id).expect("checked above");
      if package.pin.as_ref() == Some(&package.version)
        && !survey.held.contains(id)
        && !held.updates.iter().any(|update| update.id == id.as_str())
        && let Some(available) = survey.newest.get(id)
      {
        held.updates.push(AvailableUpdate::of(package, available));
      }
    }
    let roots = if ids.is_empty() {
      survey.roots
    } else {
      ids.to_vec()
    };
    Ok(UpgradeRoots {
      roots,
      held_back: held,
      holding: survey.holding,
      resolution,
    })
  }

  // ----------------------------------------------------------- autoremove --

  /// What `autoremove` removes: packages installed as dependencies that
  /// nothing explicitly installed needs any more (§24). Changes nothing.
  ///
  /// Except an engine that is the last thing able to play content that
  /// stays installed. Content does not depend on an engine — any one of
  /// several plays it — so a library never makes its player reachable, and
  /// the player of a kit could otherwise be collected the moment the pack
  /// that brought it went. Kept with whatever it needs in turn, and every
  /// engine that could play the content is kept, not one picked: choosing
  /// between players is the user's call, and `remove` makes it.
  ///
  /// The plan is a removal plan, with `kept` filled in. A front end shows
  /// it and, once confirmed, hands it to [`Session::autoremove`].
  pub fn plan_autoremove(&self) -> Result<RemovalPlan> {
    let state = crate::state::load(&self.layout)?;
    let (remove, kept) = self.autoremove_candidates(&state)?;
    let mut plan = self.plan_removal(&remove, true)?;
    plan.kept = kept;
    Ok(plan)
  }

  /// Removes what [`Session::plan_autoremove`] listed: that list, not one
  /// worked out again after the user answered, which could hold something
  /// nobody was shown.
  ///
  /// Refused, before anything is deleted, if one of them is no longer
  /// something `autoremove` would take: in between, another command may
  /// have asked for it by name, installed something that needs it, or
  /// installed content only it plays. Checking for dependents alone, as
  /// `remove` does, would delete the first and the last. One another
  /// command removed meanwhile is already gone, which is what was asked:
  /// it is skipped, and said to be (`no_longer_installed`).
  pub fn autoremove(&self, plan: &RemovalPlan) -> Result<RemoveOutcome> {
    self.require_locations(&[LocationKind::Libraries, LocationKind::Plugins])?;
    let mut guard = self.lock_for_changes()?;
    let (present, gone): (Vec<PackageId>, Vec<PackageId>) = plan
      .ids
      .iter()
      .cloned()
      .partition(|id| guard.state().is_installed(id));
    let (still, _) = self.autoremove_candidates(guard.state())?;
    if let Some(id) = present.iter().find(|id| !still.contains(id)) {
      return Err(Error::State(StateError::NoLongerUnneeded {
        id: id.clone(),
      }));
    }
    let mut outcome = self.remove_locked(&mut guard, &present, false, true)?;
    outcome.no_longer_installed = gone.iter().map(ToString::to_string).collect();
    Ok(outcome)
  }

  fn autoremove_candidates(&self, state: &State) -> Result<(Vec<PackageId>, Vec<KeptEngine>)> {
    let mut remove: BTreeSet<PackageId> = state.orphans().into_iter().collect();
    if remove.is_empty() {
      return Ok((Vec::new(), Vec::new()));
    }
    let index = self.index()?;

    let mut kept = Vec::new();
    // Each pass takes at least one package out of `remove`, so this ends.
    loop {
      let detected = self.engines_without(index, state, &remove);
      let stranded = engine::stranded_by_removal(index, state, &remove, &detected);
      let mut keeping: BTreeSet<&PackageId> = BTreeSet::new();
      for found in &stranded {
        for engine in found.engines.iter().filter(|e| remove.contains(*e)) {
          keeping.insert(engine);
          kept.push(KeptEngine {
            id: engine.to_string(),
            plays: found.content.label().to_owned(),
            for_package: found.package.to_string(),
          });
        }
      }
      if keeping.is_empty() {
        break;
      }
      let needed: BTreeSet<PackageId> =
        state.reachable_from(keeping).into_iter().cloned().collect();
      remove.retain(|id| !needed.contains(id));
    }

    Ok((remove.into_iter().collect(), kept))
  }

  // -------------------------------------------------------------- sources --

  /// The sources this build reads, highest priority first.
  ///
  /// A fixed list: extras, then the Open Audio Stack registry it
  /// corrects. Order is the whole mechanism behind that correction, so it is
  /// what this reports: the first source to claim an ID keeps it.
  ///
  /// The built-in list rather than this session's, so that a session started
  /// with `--registry-path` still says where manifests normally come from.
  pub fn sources(&self) -> Vec<SourceSummary> {
    Self::summarise(&Config::default())
  }

  fn summarise(config: &Config) -> Vec<SourceSummary> {
    config
      .registries
      .iter()
      .enumerate()
      .map(|(i, registry)| SourceSummary {
        priority: i + 1,
        name: registry.name.clone(),
        kind: match registry.source {
          RegistrySource::BuiltIn => "built-in",
          RegistrySource::Path { .. } => "path",
          RegistrySource::Snapshot { .. } => "snapshot",
          RegistrySource::Oas { .. } => "oas",
        }
        .into(),
        location: match &registry.source {
          // Where it is: in this version of Luthier.
          RegistrySource::BuiltIn => format!("luthier {}", crate::selfupdate::this_version()),
          RegistrySource::Path { path } => path.display().to_string(),
          RegistrySource::Snapshot { url } => url.to_string(),
          RegistrySource::Oas { url } => url.to_string(),
        },
      })
      .collect()
  }

  // ---------------------------------------------------------------- cache --

  /// Every artifact in the download cache, and whether anything still needs it.
  ///
  /// The cache is content-addressed, so an entry's filename is its digest and
  /// deciding whether it is still wanted is an exact question rather than a
  /// guess at a name: it is wanted if some installed package recorded that
  /// digest among its artifacts.
  pub fn cache_entries(&self) -> Result<Vec<CacheEntry>> {
    let state = crate::state::load(&self.layout)?;
    self.cache_entries_of(&state)
  }

  /// The listing, against a state the caller already holds.
  ///
  /// `clean_cache` needs it under its lock: deciding what to delete from a
  /// state read before the lock was taken would be deciding from a state
  /// another process may already have moved on from.
  fn cache_entries_of(&self, state: &State) -> Result<Vec<CacheEntry>> {
    let mut wanted: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for package in state.packages.values() {
      for artifact in &package.artifacts {
        wanted
          .entry(artifact.sha256.to_string())
          .or_default()
          .push(package.id.to_string());
      }
    }

    let dir = self.layout.artifact_cache_dir();
    let entries = std::fs::read_dir(&dir).into_iter().flatten();

    let mut out = Vec::new();
    for entry in entries.flatten() {
      let path = entry.path();
      let Ok(metadata) = entry.metadata() else {
        continue;
      };
      if !metadata.is_file() {
        continue;
      }
      let name = entry.file_name().to_string_lossy().into_owned();
      // A `.part` is an interrupted download, not a cached artifact. It is
      // listed so the space shows up, and it is never held by a package: its
      // digest is what the *finished* file will hash to, not what these
      // bytes are, and an installed package recording that digest is holding
      // the complete artifact rather than this fragment. Matching the two up
      // would report a truncated file as in use and keep `cache clean` from
      // ever collecting it.
      let partial = name.ends_with(".part");
      let digest = name.strip_suffix(".part").unwrap_or(&name).to_owned();
      out.push(CacheEntry {
        sha256: digest.clone(),
        path,
        bytes: metadata.len(),
        partial,
        used_by: if partial {
          Vec::new()
        } else {
          wanted.get(&digest).cloned().unwrap_or_default()
        },
        picture: false,
      });
    }
    // Packages' pictures, which no package holds: shown, never installed,
    // and fetched again when next shown.
    if let Ok(pictures) = std::fs::read_dir(self.layout.image_cache_dir()) {
      for entry in pictures.flatten() {
        let Ok(metadata) = entry.metadata() else {
          continue;
        };
        if !metadata.is_file() {
          continue;
        }
        let path = entry.path();
        out.push(CacheEntry {
          sha256: path
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_default(),
          path,
          bytes: metadata.len(),
          partial: false,
          used_by: Vec::new(),
          picture: true,
        });
      }
    }
    out.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.sha256.cmp(&b.sha256)));
    Ok(out)
  }

  /// Deletes cached artifacts no installed package recorded.
  ///
  /// Safe by construction: an entry kept is one some package names by digest,
  /// and the worst an over-eager deletion could cost is a re-download — but
  /// `--offline` reinstall depends on the cache (§28), so what is in use stays.
  /// Interrupted `.part` files are removed too, since a download resumes only
  /// while the command that started it is still running or the user runs it
  /// again, and an abandoned one is pure occupancy.
  pub fn clean_cache(&self, dry_run: bool) -> Result<CacheCleaned> {
    self.require_locations(&[LocationKind::Cache])?;
    // Under the state lock, like every other operation that deletes
    // something. Without it this races an install running in another
    // terminal and unlinks the `.part` it is writing, or the verified
    // artifact it is about to extract, neither of which belongs to an
    // installed package yet.
    let guard = StateGuard::acquire(&self.layout)?;
    let entries = self.cache_entries_of(guard.state())?;
    let mut removed = Vec::new();
    let mut bytes = 0;
    for entry in entries {
      if !entry.used_by.is_empty() {
        continue;
      }
      if !dry_run {
        fsutil::remove_any(&entry.path)?;
      }
      bytes += entry.bytes;
      removed.push(entry);
    }
    Ok(CacheCleaned {
      dry_run,
      bytes,
      removed,
    })
  }

  // ------------------------------------------------------------------ pin --

  /// Reapplies the pins an environment file carried, reporting what it could
  /// not apply.
  ///
  /// One lock and one commit for the whole set, rather than a lock cycle and
  /// two atomic writes per pin with the file unlocked in between. A pin that
  /// names a package this import did not install is reported rather than
  /// dropped: the file exists to reproduce an installation, so losing the
  /// pins that make it reproducible is exactly the thing worth saying out
  /// loud.
  fn reapply_pins(
    &self,
    pins: Vec<(PackageId, Version)>,
    lifted: &[PackageId],
  ) -> Result<(Vec<String>, Vec<String>)> {
    if pins.is_empty() && lifted.is_empty() {
      return Ok((Vec::new(), Vec::new()));
    }
    let mut guard = StateGuard::acquire(&self.layout)?;
    let mut applied = Vec::new();
    let mut skipped = Vec::new();
    for (id, version) in pins {
      match guard.state_mut().packages.get_mut(&id) {
        Some(installed) => {
          installed.pin = Some(version.clone());
          applied.push(format!("{id} {version}"));
        }
        None => skipped.push(format!("{id} {version} (not installed)")),
      }
    }
    for id in lifted {
      if let Some(installed) = guard.state_mut().packages.get_mut(id) {
        installed.pin = None;
      }
    }
    guard.commit()?;
    Ok((applied, skipped))
  }

  /// The pins an import of `file` changes among the packages `state` has:
  /// those the file carries, and one at another version than the file asks
  /// for and does not pin. That pin lost to the file, and left in place the
  /// next `upgrade` would move the package back to it.
  fn import_pins(file: &EnvFile, state: &State) -> Vec<PinChange> {
    file
      .packages
      .iter()
      .filter_map(|entry| {
        let installed = state.get(&entry.id)?;
        let pin = match (&entry.pin, &entry.version, &installed.pin) {
          (Some(pin), _, _) => Some(pin.clone()),
          (None, Some(wanted), Some(pin)) if wanted != pin => None,
          _ => return None,
        };
        (pin != installed.pin).then(|| PinChange {
          id: entry.id.clone(),
          pin,
        })
      })
      .collect()
  }

  /// Holds a package at its installed version, or at a named one (§27).
  ///
  /// A named version has to be one the registry actually carries, or the
  /// installed one. A pin is read back by every later resolution, so an
  /// invented version is not a harmless note: it makes `outdated` report a
  /// package held above the newest release that exists, and hands
  /// `select_version` a requirement nothing can satisfy.
  pub fn pin(&self, id: &PackageId, version: Option<Version>) -> Result<InstalledSummary> {
    let mut guard = StateGuard::acquire(&self.layout)?;
    let installed = guard
      .state()
      .get(id)
      .cloned()
      .ok_or_else(|| Error::State(StateError::NotInstalled { id: id.clone() }))?;

    let pin = match version {
      None => installed.version.clone(),
      Some(wanted) if wanted == installed.version => wanted,
      Some(wanted) => {
        let entry = self.index()?.get(id)?;
        let known: Vec<String> = entry
          .manifest
          .releases
          .iter()
          .map(|release| release.version.to_string())
          .collect();
        if !known.contains(&wanted.to_string()) {
          return Err(Error::InvalidArgument(format!(
            "{id} has no version {wanted}; the registry carries {}",
            known.join(", ")
          )));
        }
        wanted
      }
    };

    let installed = guard
      .state_mut()
      .packages
      .get_mut(id)
      .ok_or_else(|| Error::State(StateError::NotInstalled { id: id.clone() }))?;
    installed.pin = Some(pin);
    let summary = InstalledSummary::from(&*installed);
    guard.commit()?;
    Ok(summary)
  }

  pub fn unpin(&self, id: &PackageId) -> Result<InstalledSummary> {
    let mut guard = StateGuard::acquire(&self.layout)?;
    let installed = guard
      .state_mut()
      .packages
      .get_mut(id)
      .ok_or_else(|| Error::State(StateError::NotInstalled { id: id.clone() }))?;
    installed.pin = None;
    let summary = InstalledSummary::from(&*installed);
    guard.commit()?;
    Ok(summary)
  }

  // -------------------------------------------------- export and import --

  /// Captures what is installed as a portable file (§51).
  ///
  /// `pinned` records the exact version of every package, including ones
  /// that arrived as dependencies, so the file reproduces an installation
  /// rather than merely listing it. `false` produces the `--loose` shape.
  pub fn export(&self, pinned: bool) -> Result<EnvFile> {
    let state = crate::state::load(&self.layout)?;
    Ok(EnvFile::from_state(&state, pinned))
  }

  /// Installs everything an exported file describes, then reapplies its
  /// pins.
  ///
  /// Only `explicit` entries become roots; dependency versions are supplied
  /// to the resolver as requirements so the same graph comes back, and are
  /// recorded as dependencies, eligible for `autoremove` — with `prune`,
  /// even one installed by name here before ([`Session::plan_import`]).
  ///
  /// With `prune`, the import converges rather than adds: once what the file
  /// names is installed, every package it neither names nor needs is
  /// removed (`InstallPlan::prune`). That is what makes the file a
  /// description of the installation rather than a lower bound on it, and
  /// what a declarative front end — the Home Manager module — relies on.
  /// A file naming nothing is refused without `prune`, since it would do
  /// nothing; with it, it removes everything.
  ///
  /// `plan` is what [`Session::plan_import`] showed the user, and only what
  /// its `prune` lists is removed, where it is still unneeded: a package
  /// installed in another terminal since then is not taken unseen, and one
  /// something installed since needs is kept, with what it needs. The
  /// install and the removal happen under one lock, so nothing changes in
  /// between.
  pub async fn import(
    &self,
    file: &EnvFile,
    prune: bool,
    plan: &InstallPlan,
    progress: &mut dyn Progress,
  ) -> Result<ImportOutcome> {
    let roots = file.roots();
    if roots.is_empty() && !prune {
      return Err(Error::InvalidArgument(
        "the file lists no explicitly installed packages".into(),
      ));
    }
    let required = file.required_versions();
    // A file naming nothing installs nothing, and needs only the locations
    // a removal does.
    if roots.is_empty() {
      self.require_locations(&[LocationKind::Libraries, LocationKind::Plugins])?;
    } else {
      self.require_locations(&LocationKind::ALL)?;
    }
    let prune_withheld = if prune { self.prune_withheld()? } else { None };

    let (outcome, pruned, prune_kept, prune_held_for_failures) = {
      let mut guard = self.lock_for_changes()?;
      // From the state under the lock, so what an `import --prune` frees
      // is worked out from the state it then changes. Only what is then
      // removed holds nothing while the install resolves: a package it
      // keeps, shown or not, stays, and so must what it needs.
      let removing: BTreeSet<PackageId> = if prune {
        let leaving = self.import_leaving(&roots, &required, guard.state())?;
        Self::shown_and_unneeded(&plan.prune, &leaving, guard.state())
      } else {
        BTreeSet::new()
      };
      let outcome = if roots.is_empty() {
        InstallOutcome::default()
      } else {
        self
          .install_locked(
            &mut guard,
            &Request::import(&roots, &required),
            &removing,
            progress,
          )
          .await?
      };
      // Nor after a package failed under `--keep-going`, for the same
      // reason: the file is not what is installed yet.
      let prune_held_for_failures = prune
        && prune_withheld.is_none()
        && !(outcome.failed.is_empty() && outcome.not_attempted.is_empty());
      // After the install, not before: a failed install then leaves what
      // was there in place instead of an environment with things removed
      // and nothing added. Asked again of the state the install left, in
      // case a release it kept at the version installed still needs one.
      let removing = Self::still_unneeded(removing, guard.state());
      let pruned = if prune_withheld.is_none() && !prune_held_for_failures && !removing.is_empty() {
        Some(self.remove_locked(&mut guard, &removing, false, true)?)
      } else {
        None
      };
      // Shown as removed and still here: a package that stays needs it.
      // Said, so an unattended import does not read as having converged
      // on the file.
      let prune_kept: Vec<String> = if prune && prune_withheld.is_none() && !prune_held_for_failures
      {
        plan
          .prune
          .iter()
          .filter(|id| guard.state().is_installed(id))
          .map(ToString::to_string)
          .collect()
      } else {
        Vec::new()
      };
      (outcome, pruned, prune_kept, prune_held_for_failures)
    };

    // Pins are reapplied afterwards: a pin is state about the user's
    // intent, and applying it before the package exists would be writing
    // state for something not installed.
    let state = crate::state::load(&self.layout)?;
    let lifted: Vec<PackageId> = Self::import_pins(file, &state)
      .into_iter()
      .filter(|change| change.pin.is_none())
      // Still where the pin held it, when its install failed.
      .filter(|change| state.get(&change.id).map(|p| &p.version) == required.get(&change.id))
      .map(|change| change.id)
      .collect();
    let (reapplied_pins, skipped_pins) = self.reapply_pins(file.pins(), &lifted)?;
    let state = crate::state::load(&self.layout)?;
    let (requested, dependency) = Self::import_marks(file, prune, &state);
    self.apply_marks(&requested, &dependency)?;

    Ok(ImportOutcome {
      installed: outcome,
      reapplied_pins,
      skipped_pins,
      lifted_pins: lifted.iter().map(ToString::to_string).collect(),
      pruned,
      prune_withheld,
      prune_kept,
      prune_held_for_failures,
    })
  }

  /// What of `shown`, the prune the user confirmed, an import removes
  /// before it installs: what `leaving` still holds, less what a package
  /// in `leaving` the plan did not show needs. That one was installed
  /// since the plan, and stays, so what it needs stays too. A package the
  /// resolution reaches is not asked: its new release decides what it
  /// needs, and `leaving` holds nothing it does.
  fn shown_and_unneeded(
    shown: &[PackageId],
    leaving: &BTreeSet<PackageId>,
    state: &State,
  ) -> BTreeSet<PackageId> {
    let unshown = leaving.iter().filter(|id| !shown.contains(id));
    let needed: BTreeSet<PackageId> = state.reachable_from(unshown).into_iter().cloned().collect();
    shown
      .iter()
      .filter(|id| leaving.contains(*id) && !needed.contains(*id))
      .cloned()
      .collect()
  }

  /// What of `removing` nothing outside it needs, asked again of the state
  /// an install left: a release it kept at the version installed may still
  /// need one. Removing that would be refused as still required, after the
  /// install had already gone ahead, and the Home Manager module runs this
  /// unattended.
  fn still_unneeded(mut removing: BTreeSet<PackageId>, state: &State) -> Vec<PackageId> {
    removing.retain(|id| state.is_installed(id));
    loop {
      let needed: Vec<PackageId> = removing
        .iter()
        .filter(|id| {
          state
            .dependents_of(id)
            .iter()
            .any(|dependent| !removing.contains(dependent))
        })
        .cloned()
        .collect();
      if needed.is_empty() {
        return removing.into_iter().collect();
      }
      for id in needed {
        removing.remove(&id);
      }
    }
  }

  /// What an import of `file` marks among the packages already installed:
  /// those it asks for by name, as requested, and with `prune` those it
  /// lists as dependencies, as dependencies.
  ///
  /// Without `prune` an import adds to what is there, and demoting
  /// something the user asked for by name would hand it to the next
  /// `autoremove`; with it the file is the description of the
  /// installation.
  fn import_marks(file: &EnvFile, prune: bool, state: &State) -> (Vec<PackageId>, Vec<PackageId>) {
    let mut requested = Vec::new();
    let mut dependency = Vec::new();
    for entry in &file.packages {
      let Some(record) = state.get(&entry.id) else {
        continue;
      };
      match entry.reason {
        InstallReason::Explicit if record.reason == InstallReason::Dependency => {
          requested.push(entry.id.clone());
        }
        InstallReason::Dependency if prune && record.reason == InstallReason::Explicit => {
          dependency.push(entry.id.clone());
        }
        _ => {}
      }
    }
    (requested, dependency)
  }

  /// Why `import --prune` must remove nothing now, if it must: a source
  /// could not be read. A package that source carries would be missing
  /// from the resolution, which is how a package the file does not need
  /// looks, and the Home Manager module runs `import --prune` unattended.
  fn prune_withheld(&self) -> Result<Option<String>> {
    Ok(self.index()?.problems.first().cloned())
  }

  /// What an `import --prune` of `file` removes: the installed packages the
  /// resolution of its roots neither reaches nor keeps from the state, nor
  /// reaches through what it keeps. Empty while [`Self::prune_withheld`].
  ///
  /// The same set is what the resolution frees from holding anything at
  /// the version installed ([`ResolveRequest::leaving`](resolver::ResolveRequest)),
  /// or a file that drops a package no source carries, and moves what it
  /// needed, could never be imported. The two depend on each other — a
  /// lifted hold can change what a root's new release reaches — so this
  /// starts from everything but what the file names, and resolves until
  /// the set stops changing: what a resolution reaches comes back, holds
  /// and all. Not from what the file reaches through the state, which is
  /// the graph before the upgrade: a release that dropped a gone package
  /// would be held by it and refuse.
  fn import_leaving(
    &self,
    roots: &[PackageId],
    required: &BTreeMap<PackageId, Version>,
    state: &State,
  ) -> Result<BTreeSet<PackageId>> {
    if self.prune_withheld()?.is_some() {
      return Ok(BTreeSet::new());
    }
    let index = self.index()?;
    let detected = self.externals_present(index);
    let mut leaving: BTreeSet<PackageId> = state
      .packages
      .keys()
      .filter(|id| !roots.contains(id))
      .cloned()
      .collect();
    // Bounded: each pass that changes the set is a different resolution,
    // and there are only so many packages to free or hold.
    for _ in 0..=state.packages.len() {
      let unreached: BTreeSet<PackageId> = if roots.is_empty() {
        state.packages.keys().cloned().collect()
      } else {
        let resolution = resolver::resolve(
          index,
          &ResolveRequest {
            roots,
            target: &self.target,
            state,
            detected_externals: detected,
            hold_others: true,
            force: false,
            required_versions: required,
            leaving: &leaving,
            held: &NO_PACKAGES,
            keep_installed: true,
            formats: &self.formats,
          },
        )?;
        let mut reached: BTreeSet<&PackageId> = resolution
          .order
          .iter()
          .map(|package| package.id())
          .collect();
        reached.extend(state.reachable_from(resolution.kept.iter().map(|kept| &kept.id)));
        state
          .packages
          .keys()
          .filter(|id| !reached.contains(id))
          .cloned()
          .collect()
      };
      if unreached == leaving {
        break;
      }
      leaving = unreached;
    }
    Ok(leaving)
  }

  /// Reports what importing `file` would do, without changing anything:
  /// what it installs, what it marks, and with `prune` what it removes.
  pub fn plan_import(&self, file: &EnvFile, prune: bool) -> Result<InstallPlan> {
    let roots = file.roots();
    if roots.is_empty() && !prune {
      return Err(Error::InvalidArgument(
        "the file lists no explicitly installed packages".into(),
      ));
    }
    self.recover_before_planning();
    let state = crate::state::load(&self.layout)?;
    // A file naming nothing installs nothing, and needs only the locations
    // `remove` does, which it checks itself.
    if !roots.is_empty() {
      self.require_locations(&LocationKind::ALL)?;
    }
    let required = file.required_versions();
    let mut plan = self.plan_for(&Request::import(&roots, &required), prune, &state)?;
    let (requested, dependency) = Self::import_marks(file, prune, &state);
    plan.marked_requested = requested;
    plan.marked_dependency = dependency;
    plan.pins = Self::import_pins(file, &state);
    Ok(plan)
  }

  // ---------------------------------------------------------- self-update --

  /// Which of Luthier's programs this session runs in; the command line
  /// unless a front end says otherwise. It decides what updating Luthier
  /// replaces: the desktop app's own AppImage, never the command line's
  /// tarball.
  pub fn program(mut self, program: selfupdate::Program) -> Self {
    self.program = program;
    self
  }

  /// Asks `url` for the latest release instead of GitHub; the suite's
  /// `file://` one, so no test depends on the network.
  pub fn releases_api(mut self, url: &str) -> Result<Self> {
    self.releases_api = url::Url::parse(url)
      .map_err(|e| Error::InvalidArgument(format!("--releases-api {url}: {e}")))?;
    Ok(self)
  }

  /// The latest release. Read fresh each time and in one request: it is the
  /// answer to "is there a newer Luthier", so a cached one would be no
  /// answer.
  pub async fn latest_release(&self) -> Result<selfupdate::Release> {
    let body = Downloader::new(self.layout.self_update_dir())
      .offline(self.offline)
      .get(&self.releases_api, selfupdate::RELEASE_DESCRIPTION_LIMIT)
      .await?;
    selfupdate::parse_release(&body)
  }

  /// A newer release than this one, if there is one and the answer comes
  /// quickly; for the line after `update` and `outdated`.
  ///
  /// Never an error, and never a wait: the command has done its work by
  /// then, so no answer from GitHub within [`NOTICE_TIMEOUT`], or none at
  /// all under `--offline`, leaves the line out. Nor is one given for a
  /// Luthier in the Nix store, whose version whatever installs it there
  /// decides, and which would otherwise be told on every rebuild; or under
  /// `--root` for a binary outside the root, which it could not update.
  pub async fn newer_luthier(&self) -> Option<selfupdate::NewerLuthier> {
    if self.offline {
      return None;
    }
    let binary = selfupdate::running_binary().ok()?;
    let installation = selfupdate::Installation::of(&binary, self.program);
    if installation == selfupdate::Installation::Nix || self.outside_root(&installation).is_some() {
      return None;
    }
    let release = match tokio::time::timeout(NOTICE_TIMEOUT, self.latest_release()).await {
      Ok(Ok(release)) => release,
      Ok(Err(error)) => {
        tracing::debug!("could not check for a newer Luthier: {error}");
        return None;
      }
      Err(_) => {
        tracing::debug!("no answer about a newer Luthier within {NOTICE_TIMEOUT:?}");
        return None;
      }
    };
    let current = selfupdate::this_version();
    (release.version > current).then(|| selfupdate::NewerLuthier {
      current,
      latest: release.version,
      updated_by: installation.updated_by(),
    })
  }

  /// What updating the running binary to `release` would do, without doing
  /// it.
  ///
  /// Under `--root`, which confines everything Luthier writes, only a binary
  /// inside the root is updated: a package install writes system
  /// directories, and anything else is outside it.
  pub fn plan_self_update(
    &self,
    release: &selfupdate::Release,
  ) -> Result<selfupdate::SelfUpdatePlan> {
    let binary = selfupdate::running_binary()?;
    let installation = selfupdate::Installation::of(&binary, self.program);
    let current = selfupdate::this_version();
    // Already the latest is an answer wherever the binary is.
    if release.version > current
      && let Some(root) = self.outside_root(&installation)
    {
      let binary = installation
        .replaced_in_place()
        .map_or(binary, Path::to_path_buf);
      return Err(Error::SelfUpdate(
        crate::error::SelfUpdateError::OutsideRoot { binary, root },
      ));
    }
    selfupdate::plan(
      release,
      &current,
      installation,
      &selfupdate::Host::this_machine(),
    )
  }

  /// The `--root` directory, when what an update would replace is outside
  /// it: only a standalone binary or an AppImage inside the root may be
  /// replaced, because a package install writes system directories.
  fn outside_root(&self, installation: &selfupdate::Installation) -> Option<PathBuf> {
    let root = self.layout.root()?;
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let inside = installation
      .replaced_in_place()
      .is_some_and(|file| file.starts_with(&root));
    (!inside).then_some(root)
  }

  /// Carries out a [`Session::plan_self_update`] plan. The download is
  /// checked against the SHA-256 GitHub publishes for it, kept apart from
  /// the artifact cache, which holds only what packages name, and removed
  /// afterwards whether the update went through or not.
  pub async fn self_update(
    &self,
    plan: &selfupdate::SelfUpdatePlan,
    progress: &mut dyn Progress,
  ) -> Result<()> {
    self.require_locations(&[LocationKind::Cache])?;
    // Under the state lock, like everything else that writes: a second
    // `upgrade --self`, or the cache being moved by `location`, would
    // otherwise pull the download out from under this one. The lock alone:
    // a state file this build cannot read must not stop the update that
    // would read it.
    let _lock = StateLock::acquire(&self.layout)?;
    let dir = self.layout.self_update_dir();
    let downloader = Downloader::new(&dir).offline(self.offline);
    let applied = selfupdate::apply(plan, &downloader, &dir, progress).await;
    let removed = fsutil::remove_any(&dir);
    applied.and(removed)
  }

  /// Resolves a user-supplied name to a package ID, with a useful error.
  pub fn parse_id(&self, raw: &str) -> Result<PackageId> {
    PackageId::new(raw).map_err(|e| Error::InvalidArgument(e.to_string()))
  }

  /// External packages detected on this machine.
  pub fn detected_externals(&self) -> Result<BTreeSet<PackageId>> {
    Ok(self.externals_present(self.index()?).clone())
  }
}

// -------------------------------------------------------------- locations --

/// Where the parts a user may move to another disk are, and moving them.
///
/// Apart from [`Session`] because a session's layout already has the
/// locations applied, while changing a location needs the layout from before
/// — a reset has to know what the default was.
pub struct Storage {
  /// The layout with no location applied.
  home: Layout,
}

/// One movable part, as `location show` reports it.
#[derive(Debug, Clone, Serialize)]
pub struct LocationSummary {
  pub kind: LocationKind,
  /// The directories in use: one, or one per plugin format.
  pub paths: Vec<PathBuf>,
  /// What the user chose, when it is not the default.
  pub configured: Option<PathBuf>,
  /// False when the chosen directory is not there — a disk not mounted.
  pub available: bool,
}

impl Storage {
  /// `home` is the base layout, before [`Config::located`] and before any
  /// environment redirect.
  pub fn new(home: Layout) -> Self {
    Self { home }
  }

  fn located(&self, config: &Config) -> Layout {
    self.home.clone().with_locations(&config.locations)
  }

  /// The plugin formats installed when nothing else decides, as
  /// `config.json` holds them: `None` for every format a package offers.
  pub fn formats(&self) -> Result<Option<Vec<Format>>> {
    Ok(Config::load(&self.home)?.formats)
  }

  /// Sets the formats installed when nothing else decides, or with `None`
  /// goes back to every format offered. Changes nothing installed: a
  /// package keeps its formats until it is installed again.
  pub fn set_formats(&self, formats: Option<BTreeSet<Format>>) -> Result<Option<Vec<Format>>> {
    // Under the same lock as a location: both are written to one file.
    let _guard = StateGuard::acquire(&self.home)?;
    let mut config = Config::load(&self.home)?;
    config.formats = formats.map(|formats| formats.into_iter().collect());
    config.save(&self.home)?;
    Ok(config.formats)
  }

  /// Every movable part and where it is now.
  pub fn show(&self) -> Result<Vec<LocationSummary>> {
    let config = Config::load(&self.home)?;
    Ok(Self::summarise(
      &self.located(&config),
      &crate::state::load(&self.home)?,
    ))
  }

  fn summarise(layout: &Layout, state: &State) -> Vec<LocationSummary> {
    let mut missing = layout.unavailable_locations();
    missing.retain(|(kind, path)| !is_in_use(*kind, path, state));
    LocationKind::ALL
      .into_iter()
      .map(|kind| LocationSummary {
        kind,
        paths: Self::roots(layout, kind),
        configured: layout.locations().get(kind).map(PathBuf::from),
        available: !missing.iter().any(|(k, _)| *k == kind),
      })
      .collect()
  }

  /// The directories `kind` names in `layout`.
  fn roots(layout: &Layout, kind: LocationKind) -> Vec<PathBuf> {
    match kind {
      LocationKind::Cache => vec![layout.cache_dir().to_path_buf()],
      LocationKind::Libraries => vec![layout.library_root().to_path_buf()],
      // Less any format that has a directory of its own: moving the rest
      // does not move it.
      LocationKind::Plugins => layout
        .plugin_roots()
        .filter(|(format, _)| {
          !LocationKind::ALL.into_iter().any(|kind| {
            kind.format().as_ref() == Some(*format) && layout.locations().get(kind).is_some()
          })
        })
        .map(|(_, root)| root.to_path_buf())
        .collect(),
      LocationKind::Clap | LocationKind::Vst3 | LocationKind::Lv2 => kind
        .format()
        .and_then(|format| layout.plugin_root(&format).map(Path::to_path_buf))
        .into_iter()
        .collect(),
    }
  }

  /// Puts `kind` in `path` from now on.
  ///
  /// `path` must be a directory that exists: this is the moment to find out
  /// that a disk is not mounted, rather than after an install has filled the
  /// empty mount point underneath it. It is given the marker that tells it
  /// from that mount point afterwards, unless it is the location already and
  /// has lost it: the disk may be unmounted now, and the Home Manager module
  /// sets its locations again at every switch. Nothing already installed is moved,
  /// and so nothing installed may be left behind either — see
  /// [`Storage::refuse_stranding`].
  pub fn set(&self, kind: LocationKind, path: &Path) -> Result<Vec<LocationSummary>> {
    if !path.is_absolute()
      || path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
      return Err(Error::InvalidArgument(format!(
        "{} is not an absolute path without `..`",
        path.display()
      )));
    }
    if !path.is_dir() {
      return Err(Error::InvalidArgument(format!(
        "{} is not a directory; create it first (and check that its disk is mounted)",
        path.display()
      )));
    }
    self.change(kind, Some(path.to_path_buf()))
  }

  /// Puts `kind` back where it is by default.
  pub fn reset(&self, kind: LocationKind) -> Result<Vec<LocationSummary>> {
    self.change(kind, None)
  }

  fn change(&self, kind: LocationKind, path: Option<PathBuf>) -> Result<Vec<LocationSummary>> {
    // Under the state lock, so an install in another terminal cannot land
    // in the old location between the check and the save, and read under
    // it, so a change made in another terminal is not undone.
    let guard = StateGuard::acquire(&self.home)?;
    let before_config = Config::load(&self.home)?;
    let before = self.located(&before_config);

    let mut config = before_config.clone();
    let old = config.locations.get(kind).map(Path::to_path_buf);
    config.locations.set(kind, path);
    let after = self.located(&config);

    if Self::roots(&before, kind) != Self::roots(&after, kind) {
      self.refuse_nesting(&after, kind)?;
      Self::refuse_stranding(&before, kind, guard.state())?;
    }
    let new = after.locations().get(kind);
    if let Some(new) = new
      && after
        .unavailable_locations()
        .iter()
        .any(|(unmarked, _)| *unmarked == kind)
    {
      if old.as_deref() == Some(new) && !is_in_use(kind, new, guard.state()) {
        return Err(unavailable(kind, new.to_path_buf()));
      }
      crate::layout::mark_location(new)?;
    }
    config.save(&self.home)?;
    // No longer ours to mark. Left where the disk is not there to clean.
    if let Some(old) = old.filter(|old| Some(old.as_path()) != new) {
      let _ = std::fs::remove_file(old.join(crate::layout::LOCATION_MARKER));
    }
    Ok(Self::summarise(&after, guard.state()))
  }

  /// A location inside another, or around one, would let a package ID name
  /// a directory the manager keeps something else in: libraries in
  /// `/mnt/x` and the cache in `/mnt/x/cache`, then a package called
  /// `cache`. The manager's own data and configuration are off limits for
  /// the same reason.
  fn refuse_nesting(&self, after: &Layout, kind: LocationKind) -> Result<()> {
    let Some(chosen) = after.locations().get(kind) else {
      // Back at its default, which another location may have been put
      // around or inside meanwhile. Only what the user chose: the defaults
      // are laid out beside one another.
      let defaults = Self::roots(after, kind);
      for other in LocationKind::ALL.into_iter().filter(|other| *other != kind) {
        let Some(other) = after.locations().get(other) else {
          continue;
        };
        if let Some(default) = defaults
          .iter()
          .find(|default| default.starts_with(other) || other.starts_with(default))
        {
          return Err(Error::InvalidArgument(format!(
            "the default {kind} location, {}, overlaps {}, which Luthier now uses for something \
             else; move that first",
            default.display(),
            other.display()
          )));
        }
      }
      return Ok(());
    };
    // A format with no directory of its own is part of `plugins`, not a
    // location beside it.
    let others = LocationKind::ALL
      .into_iter()
      .filter(|other| *other != kind)
      .filter(|other| other.format().is_none() || after.locations().get(*other).is_some())
      .flat_map(|other| Self::roots(after, other))
      .chain([
        after.data_dir().to_path_buf(),
        after.config_dir().to_path_buf(),
      ]);
    for other in others {
      if chosen.starts_with(&other) || other.starts_with(chosen) {
        return Err(Error::InvalidArgument(format!(
          "{} overlaps {}, which Luthier already uses; choose a directory of its own",
          chosen.display(),
          other.display()
        )));
      }
    }
    Ok(())
  }

  /// Refuses to move a root that packages are installed under.
  ///
  /// State records absolute paths and removal deletes only inside the
  /// current roots, so a package left in the old place could never be
  /// removed. The cache is exempt: everything in it can be fetched again,
  /// and nothing records a path into it.
  fn refuse_stranding(before: &Layout, kind: LocationKind, state: &State) -> Result<()> {
    if kind == LocationKind::Cache {
      return Ok(());
    }
    let roots = Self::roots(before, kind);
    let stranded: Vec<String> = state
      .packages
      .values()
      .filter(|package| {
        package
          .files
          .iter()
          .any(|file| roots.iter().any(|root| file.path().starts_with(root)))
      })
      .map(|package| package.id.to_string())
      .collect();
    if stranded.is_empty() {
      return Ok(());
    }
    let list = stranded.join(" ");
    Err(Error::InvalidArgument(format!(
      "{} package(s) are installed in the current {kind} location: {list}. \
       Remove them first (`luthier remove {list}`), change the location, then install them again",
      stranded.len()
    )))
  }

  /// The exports that let hosts find plugins in a location the user chose.
  pub fn search_path(&self) -> Result<crate::layout::SearchPath> {
    let config = Config::load(&self.home)?;
    Ok(crate::layout::search_path(
      &self.home,
      &self.located(&config),
      |var| std::env::var_os(var),
    ))
  }
}

/// Whether `path`, without a marker, is all the same the location in use: it
/// was chosen before there were markers. Everything recorded below it has to
/// be there, since a mount point an older version wrote into holds only a
/// part. Nothing records what the cache holds, and a wrong one costs only
/// its space.
fn is_in_use(kind: LocationKind, path: &Path, state: &State) -> bool {
  if kind == LocationKind::Cache {
    return path.join("artifacts").is_dir();
  }
  let mut recorded = state
    .packages
    .values()
    .flat_map(|package| &package.files)
    .map(|file| file.path())
    .filter(|file| file.starts_with(path))
    .peekable();
  recorded.peek().is_some() && recorded.all(|file| file.symlink_metadata().is_ok())
}

fn unavailable(kind: LocationKind, path: PathBuf) -> Error {
  Error::LocationUnavailable {
    kind,
    unmarked: path.is_dir(),
    path,
  }
}

// ------------------------------------------------------------------ results --

/// What a resolution would download, summed and at its peak.
///
/// One value computed once: the planner and the installer have to agree about
/// which packages need work, and about how many bytes that is, or the plan the
/// user approved is not the plan that runs.
struct ArtifactSizes {
  /// Every artifact that would be installed.
  total: u64,
  /// What of it the cache does not hold yet, all of it or the start.
  to_fetch: u64,
  /// The largest single one, which is all the workspace ever holds at once.
  largest: u64,
  /// The same bytes, by the root each package is installed under.
  by_root: BTreeMap<PathBuf, u64>,
}

impl ArtifactSizes {
  fn of(resolution: &Resolution<'_>, layout: &Layout) -> Self {
    let mut total = 0;
    let mut to_fetch = 0;
    let mut largest = 0;
    let cache = layout.artifact_cache_dir();
    let held = |name: String| std::fs::metadata(cache.join(name)).map_or(0, |m| m.len());
    let mut by_root = BTreeMap::new();
    for package in resolution.to_install() {
      let Some((artifact, size)) = package.artifact.and_then(|a| Some((a, a.size?))) else {
        continue;
      };
      total += size;
      let sha256 = &artifact.checksum.sha256;
      let have = held(sha256.to_string()).max(held(format!("{sha256}.part")));
      to_fetch += size.saturating_sub(have);
      largest = largest.max(size);
      *by_root
        .entry(Self::root_of(&package.formats.install, layout))
        .or_default() += size;
    }
    Self {
      total,
      to_fetch,
      largest,
      by_root,
    }
  }

  /// Where most of a package installed in `formats` lands. Content goes to
  /// the library root; a plugin to the root of the first format it is
  /// installed in, which may be on a disk of its own.
  fn root_of(formats: &BTreeSet<Format>, layout: &Layout) -> PathBuf {
    if formats.contains(&Format::Library) {
      return layout.library_root().to_path_buf();
    }
    formats
      .iter()
      .find_map(|format| layout.plugin_root(format))
      .unwrap_or(layout.data_dir())
      .to_path_buf()
  }
}

/// Why a plan cannot be carried out.
///
/// Kept in typed form rather than as rendered text so the refusal a front end
/// raises from a plan is the same error, with the same hint and exit code,
/// that the installer would raise for it.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "reason", rename_all = "kebab-case")]
pub enum BlockedReason {
  MissingExternal {
    id: PackageId,
    provisioning_hint: Option<String>,
  },
  NotEnoughSpace {
    path: PathBuf,
    required: u64,
    available: u64,
  },
  LocalChanges {
    id: PackageId,
    changes: Vec<String>,
  },
}

impl BlockedReason {
  /// The error an installer would raise for this, built once so the two
  /// cannot drift apart.
  pub fn to_error(&self) -> Error {
    match self {
      BlockedReason::MissingExternal {
        id,
        provisioning_hint,
      } => Error::Resolve(ResolveError::ExternalMissing {
        id: id.clone(),
        provisioning_hint: provisioning_hint.clone(),
      }),
      BlockedReason::NotEnoughSpace {
        path,
        required,
        available,
      } => Error::Install(InstallError::NotEnoughSpace {
        path: path.clone(),
        required: *required,
        available: *available,
      }),
      BlockedReason::LocalChanges { id, changes } => Error::Install(InstallError::LocalChanges {
        id: id.clone(),
        changes: changes.clone(),
      }),
    }
  }
}

#[derive(Debug, Clone, Serialize)]
pub struct ImportOutcome {
  pub installed: InstallOutcome,
  /// Pins carried over from the file, as `"<id> <version>"`.
  pub reapplied_pins: Vec<String>,
  /// Pins the file carried for packages this import did not install.
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub skipped_pins: Vec<String>,
  /// Packages whose pin, to another version than the file asks for, was
  /// lifted.
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub lifted_pins: Vec<String>,
  /// What `--prune` removed, when it removed anything.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub pruned: Option<RemoveOutcome>,
  /// Why `--prune` removed nothing this time: a source could not be read.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub prune_withheld: Option<String>,
  /// What the plan said `--prune` would remove and it kept: a package that
  /// stays still needs it — one installed after the plan was made, or one
  /// the install kept at the version installed.
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub prune_kept: Vec<String>,
  /// `--prune` removed nothing because a package failed to install under
  /// `--keep-going`: the installation does not hold what the file asks
  /// for yet, and this runs unattended.
  #[serde(default, skip_serializing_if = "std::ops::Not::not")]
  pub prune_held_for_failures: bool,
}

/// The name an artifact was published under: the last segment of its URL,
/// decoded.
///
/// The cache names a file by its digest, which is right for the cache and
/// wrong for a bare file, whose name is the only thing that says what it is —
/// `LibreKick_linux_x86_64.clap` is a CLAP because of the name it was given.
/// Whatever comes back is untrusted: `archive::place` holds it to the same
/// rules as an archive entry.
fn published_name(url: &url::Url) -> String {
  let last = url
    .path_segments()
    .and_then(|mut segments| segments.rfind(|s| !s.is_empty()))
    .unwrap_or_default();
  percent_encoding::percent_decode_str(last)
    .decode_utf8_lossy()
    .into_owned()
}

/// The command a session is about to run, as [`Session::prepare`] needs to
/// know it. Packages are as the user gave them.
#[derive(Debug, Clone, Copy)]
pub enum Prepare<'a> {
  Search,
  Info(&'a str),
  /// `pin` at a named version, which has to be one its source publishes.
  Pin(&'a str),
  Install(&'a [String]),
  /// `upgrade`; the packages named, or none for everything.
  Upgrade(&'a [String]),
  Import(&'a EnvFile),
  Outdated,
  Update,
  Remove,
  Autoremove,
}

/// What a search keeps besides matching its query. Each set left empty
/// keeps everything; within a set any one value is enough.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchFilter {
  /// Offers at least one of these formats for this machine.
  pub formats: BTreeSet<Format>,
  pub categories: BTreeSet<luthier_manifest::Category>,
  pub kinds: BTreeSet<luthier_manifest::PackageKind>,
  /// Installed (`true`) or not (`false`).
  pub installed: Option<bool>,
}

impl SearchFilter {
  pub fn keeps(&self, result: &SearchResult) -> bool {
    let any = |wanted: &[String], have: &[String]| {
      wanted.is_empty() || have.iter().any(|h| wanted.contains(h))
    };
    let formats: Vec<String> = self.formats.iter().map(ToString::to_string).collect();
    let categories: Vec<String> = self.categories.iter().map(ToString::to_string).collect();
    let kinds: Vec<String> = self.kinds.iter().map(ToString::to_string).collect();
    any(&formats, &result.formats)
      && any(&categories, std::slice::from_ref(&result.category))
      && any(&kinds, std::slice::from_ref(&result.kind))
      && self
        .installed
        .is_none_or(|installed| installed == result.installed.is_some())
  }

  /// Every value each set can hold, for a front end to offer.
  pub fn choices() -> SearchChoices {
    SearchChoices {
      formats: [Format::Clap, Format::Vst3, Format::Lv2, Format::Library]
        .iter()
        .map(ToString::to_string)
        .collect(),
      categories: luthier_manifest::Category::KNOWN
        .iter()
        .map(ToString::to_string)
        .collect(),
      kinds: luthier_manifest::PackageKind::KNOWN
        .iter()
        .map(ToString::to_string)
        .collect(),
    }
  }
}

/// What [`SearchFilter`] can filter on, by name.
#[derive(Debug, Clone, Serialize)]
pub struct SearchChoices {
  pub formats: Vec<String>,
  pub categories: Vec<String>,
  pub kinds: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SearchResult {
  pub id: String,
  pub name: String,
  pub kind: String,
  pub category: String,
  pub tags: Vec<String>,
  pub description: Option<String>,
  pub version: Option<String>,
  pub formats: Vec<String>,
  /// The version installed, when it is.
  pub installed: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PackageInfo {
  pub id: String,
  pub name: String,
  pub kind: String,
  pub description: Option<String>,
  pub category: String,
  pub tags: Vec<String>,
  pub license: String,
  pub license_kind: String,
  pub homepage: Option<String>,
  pub repository: Option<String>,
  pub documentation: Option<String>,
  pub authors: Vec<String>,
  pub latest_version: Option<String>,
  pub available_versions: Vec<String>,
  pub formats: Vec<String>,
  /// A picture of it, to fetch with [`Session::image`].
  pub image: Option<String>,
  pub target: String,
  pub registry: String,
  pub installed_version: Option<String>,
  /// The formats it is installed in, when it is.
  pub installed_formats: Vec<String>,
  /// The plugin formats a front end shows as chosen
  /// ([`crate::formats::shown`]), to hand back with what the user ticked
  /// to [`crate::formats::from_ticks`].
  pub shown_formats: Vec<String>,
  /// Where Luthier put it: one path per file or bundle it installed. Empty
  /// when it is not installed. Sample libraries live in a hidden directory,
  /// and this is how a user finds the folder to open in a player.
  pub files: Vec<String>,
  /// Where an `external` package was found on this machine, if it is present.
  pub detected_at: Option<String>,
  pub pinned: Option<String>,
  pub dependencies: Vec<String>,
  /// What the package holds that needs an engine, e.g. `SFZ`.
  pub content: Vec<String>,
  /// Engines that play that content, by package ID. Any one is enough.
  pub played_by: Vec<String>,
  /// Whether the install rules were written and reviewed, or read out of the
  /// archive at install time.
  ///
  /// Over four hundred packages reach the manager from a source that says
  /// which formats an archive holds but never which entry is which, so their
  /// rules are derived and nobody has looked at them. That is a deliberate
  /// trade for breadth, and a user is entitled to know which kind they have.
  pub rules_reviewed: Option<bool>,
  pub provisioning_hint: Option<String>,
  pub unknown_fields: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct InstalledSummary {
  pub id: String,
  pub name: String,
  pub version: String,
  pub formats: Vec<String>,
  pub reason: String,
  pub pinned: Option<String>,
  pub installed_at: String,
  pub files: Vec<String>,
}

impl From<&InstalledPackage> for InstalledSummary {
  fn from(package: &InstalledPackage) -> Self {
    Self {
      id: package.id.to_string(),
      name: package.name.clone(),
      version: package.version.to_string(),
      formats: package.formats.iter().map(Format::to_string).collect(),
      reason: match package.reason {
        InstallReason::Explicit => "explicit",
        InstallReason::Dependency => "dependency",
      }
      .into(),
      pinned: package.pin.as_ref().map(ToString::to_string),
      installed_at: package.installed_at.to_string(),
      files: package
        .files
        .iter()
        .map(|f| f.path().display().to_string())
        .collect(),
    }
  }
}

#[derive(Debug, Clone, Serialize)]
pub struct InstallStep {
  pub id: String,
  pub name: String,
  pub version: String,
  pub action: String,
  pub reason: String,
  pub download_bytes: Option<u64>,
  /// The formats it installs in: what was chosen, or kept, or offered.
  pub formats: Vec<String>,
  /// The plugin formats its release offers, which a front end asks the
  /// user to choose from when there is more than one.
  pub offered: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MissingExternal {
  pub id: String,
  pub name: String,
  pub provisioning_hint: Option<String>,
}

/// A package whose content nothing on this machine appears to play.
///
/// Reported, never refused. What a user does with a folder of samples is
/// their business, and a registry that names no engine for a format is this
/// manager being ignorant rather than the machine being unable — which is
/// exactly the case with a registry that has no field for what plays what.
#[derive(Debug, Clone, Serialize)]
pub struct UnplayableContent {
  pub id: String,
  pub name: String,
  pub content: String,
  /// What kind of software plays this format, in prose. True whatever any
  /// registry knows, so the warning is useful even with an empty `engines`.
  pub played_by: String,
  /// Any one of these would do, in the order the registries list them.
  pub engines: Vec<EngineChoice>,
}

/// An engine that would make some content playable.
#[derive(Debug, Clone, Serialize)]
pub struct EngineChoice {
  pub id: String,
  pub name: String,
  /// Whether this manager can install it for this platform.
  pub installable: bool,
  /// Where to get it otherwise, for an `external` engine.
  pub provisioning_hint: Option<String>,
}

/// A plugin an install places that a system plugin directory already holds
/// under the same name: put there by the distribution, Nix or by hand.
///
/// Reported, never refused. The user may want the newer build, and removing
/// the other copy is their package manager's job, not this one's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AlreadyOnSystem {
  pub id: String,
  pub format: String,
  /// The file or bundle name both copies share, e.g. `lsp-plugins.lv2`.
  pub plugin: String,
  /// The copy already there.
  pub path: PathBuf,
}

impl AlreadyOnSystem {
  /// What system directories hold of what `rules` install, one entry per
  /// copy.
  fn of(
    id: &PackageId,
    rules: &[luthier_manifest::InstallRule],
    plugins: &scan::SystemPlugins,
    layout: &Layout,
  ) -> Vec<Self> {
    rules
      .iter()
      .flat_map(|rule| {
        let plugin = rule.installed_name();
        plugins
          .copies_of(layout, &rule.format, plugin)
          .into_iter()
          .map(move |path| Self {
            id: id.to_string(),
            format: rule.format.to_string(),
            plugin: plugin.to_string(),
            path,
          })
      })
      .collect()
  }
}

impl std::fmt::Display for AlreadyOnSystem {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    let directory = self.path.parent().unwrap_or(&self.path);
    write!(
      f,
      "{} installs {}, which {} already holds; a host may list the plugin twice, or \
       load whichever copy it finds first",
      self.id,
      self.plugin,
      directory.display()
    )
  }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct InstallPlan {
  pub steps: Vec<InstallStep>,
  pub missing_externals: Vec<MissingExternal>,
  /// Installing is refused while this is non-empty.
  pub unplayable: Vec<UnplayableContent>,
  /// Plugins it installs that a system directory already holds. Only those
  /// a manifest names: a release whose rules are read from its archive
  /// names nothing until the archive is open. Empty for a plan that is
  /// blocked, which installs nothing.
  ///
  /// A preview. [`InstallOutcome::on_system`] has every one still true once
  /// installed, and [`InstallOutcome::not_previewed`] those this did not
  /// show, which a front end that showed it says next.
  #[serde(skip_serializing_if = "Vec::is_empty")]
  pub on_system: Vec<AlreadyOnSystem>,
  /// Why this plan cannot be carried out, if it cannot.
  ///
  /// The lists above describe the obstacle for a reader; this carries the
  /// refusal itself, so a front end raises the installer's own error rather
  /// than approximating it.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub blocked: Option<BlockedReason>,
  /// What each filesystem involved would have to provide, and what it has.
  ///
  /// Empty when nothing would be downloaded, or when free space could not be
  /// determined.
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub space: Vec<SpaceRequirement>,
  /// Packages installed as dependencies and now asked for by name: nothing
  /// is placed for them, and they are recorded as explicitly installed, so
  /// `autoremove` keeps them.
  #[serde(skip_serializing_if = "Vec::is_empty")]
  pub marked_requested: Vec<PackageId>,
  /// Packages installed by name and now, by an `import --prune` file,
  /// recorded as dependencies.
  #[serde(skip_serializing_if = "Vec::is_empty")]
  pub marked_dependency: Vec<PackageId>,
  /// For an import, the pins of packages already installed it sets or
  /// lifts.
  #[serde(skip_serializing_if = "Vec::is_empty")]
  pub pins: Vec<PinChange>,
  /// Installed packages it leaves exactly as they are, resolved from the
  /// state because no source can supply them, or because one of those
  /// needs them at the version installed.
  #[serde(skip_serializing_if = "Vec::is_empty")]
  pub kept: Vec<PackageId>,
  /// For `import --prune`, the installed packages it removes once the file
  /// is installed: those the file neither names nor needs.
  #[serde(skip_serializing_if = "Vec::is_empty")]
  pub prune: Vec<PackageId>,
  /// Why `import --prune` removes nothing this time: a source could not be
  /// read. The install still goes ahead.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub prune_withheld: Option<String>,
  /// What the plan resolved, which is what carrying it out resolves again:
  /// for an upgrade with nothing named, the explicit packages as they were
  /// when the plan was made, not as they are once the user has answered.
  #[serde(skip)]
  pub roots: Vec<PackageId>,
  /// For an upgrade with nothing named, the explicit packages it holds
  /// back at the version installed, with what they need, since their own
  /// upgrade cannot be resolved; carrying the plan out holds the same ones.
  #[serde(skip)]
  pub holding: BTreeSet<PackageId>,
  /// For an upgrade, what it leaves where it is: updates a pin holds back,
  /// and packages nothing can upgrade any more.
  #[serde(skip_serializing_if = "Outdated::is_empty")]
  pub held_back: Outdated,
}

/// A pin an import sets, or with `None` lifts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PinChange {
  pub id: PackageId,
  pub pin: Option<Version>,
}

/// One source, and where it sits in the precedence order.
#[derive(Debug, Clone, Serialize)]
pub struct SourceSummary {
  /// 1 is consulted first and wins any ID two sources both carry.
  pub priority: usize,
  pub name: String,
  pub kind: String,
  pub location: String,
}

/// One file in the download cache.
#[derive(Debug, Clone, Serialize)]
pub struct CacheEntry {
  pub sha256: String,
  pub path: PathBuf,
  pub bytes: u64,
  /// True for an interrupted download rather than a verified artifact.
  pub partial: bool,
  /// Installed packages that recorded this digest. Empty means nothing wants it.
  pub used_by: Vec<String>,
  /// A package's picture, named by the digest of its URL, which nothing
  /// holds.
  #[serde(default, skip_serializing_if = "std::ops::Not::not")]
  pub picture: bool,
}

/// What `clean_cache` removed, or would have.
#[derive(Debug, Clone, Serialize)]
pub struct CacheCleaned {
  pub dry_run: bool,
  pub bytes: u64,
  pub removed: Vec<CacheEntry>,
}

/// Room needed on one filesystem, against room available.
#[derive(Debug, Clone, Serialize)]
pub struct SpaceRequirement {
  /// A directory on the filesystem in question.
  pub path: PathBuf,
  pub required_bytes: u64,
  pub available_bytes: u64,
}

impl SpaceRequirement {
  pub fn is_short(&self) -> bool {
    self.available_bytes < self.required_bytes
  }
}

impl InstallPlan {
  /// Whether installing would be refused before anything is downloaded:
  /// something required cannot be installed by this manager, content would
  /// arrive with nothing to play it, or the disk could not hold it.
  pub fn is_blocked(&self) -> bool {
    self.blocked.is_some()
  }

  /// The error to raise instead of carrying this plan out.
  ///
  /// A front end that has shown a plan refuses it with this, rather than
  /// calling `install` and letting the installer decide again from state it
  /// reads afresh: the second derivation can disagree with the first, and
  /// then something the user was never asked about gets installed.
  pub fn refusal(&self) -> Option<Error> {
    self.blocked.as_ref().map(BlockedReason::to_error)
  }

  /// Filesystems that could not hold what this plan would write.
  pub fn short_of_space(&self) -> impl Iterator<Item = &SpaceRequirement> {
    self.space.iter().filter(|s| s.is_short())
  }

  /// Steps that would actually change something.
  pub fn actionable(&self) -> impl Iterator<Item = &InstallStep> {
    self
      .steps
      .iter()
      .filter(|s| s.action != "already installed")
  }

  /// Whether recording what it marks is all this plan does: nothing to
  /// place or remove, nothing refused, and a package to mark as asked for
  /// by name or as a dependency. Such a plan is carried out by
  /// [`Session::record_marks`], with no confirmation, since nothing on disk
  /// changes. Every front end asks this rather than working it out.
  pub fn only_marks(&self) -> bool {
    !self.is_blocked()
      && self.actionable().next().is_none()
      && self.prune.is_empty()
      && !(self.marked_requested.is_empty()
        && self.marked_dependency.is_empty()
        && self.pins.is_empty())
  }

  pub fn total_download_bytes(&self) -> u64 {
    self.actionable().filter_map(|s| s.download_bytes).sum()
  }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct InstallOutcome {
  pub installed: Vec<InstalledSummary>,
  pub skipped: Vec<InstalledSummary>,
  /// Things that were true but not fatal: upstream metadata that did not
  /// match what the archive turned out to hold.
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub warnings: Vec<String>,
  /// Plugins installed that a system directory already holds, for the
  /// packages that installed, whether or not the plan foresaw them.
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub on_system: Vec<AlreadyOnSystem>,
  /// Packages an upgrade plan named that another command removed before
  /// the user answered, and that were therefore not upgraded.
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub no_longer_installed: Vec<String>,
  /// Packages that failed to install, under `--keep-going`; without it the
  /// first failure is the command's error.
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub failed: Vec<PackageFailure>,
  /// Packages not tried because something they need failed.
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub not_attempted: Vec<NotAttempted>,
}

impl InstallOutcome {
  /// The system copies `previewed` — the plan the user was shown before
  /// answering — did not name: one only the archive named, or one that
  /// appeared while the user read the plan. A front end that showed the
  /// preview says these, and only these, so nothing is said twice and
  /// nothing not at all.
  pub fn not_previewed<'a>(
    &'a self,
    previewed: &'a InstallPlan,
  ) -> impl Iterator<Item = &'a AlreadyOnSystem> {
    self
      .on_system
      .iter()
      .filter(|found| !previewed.on_system.contains(found))
  }

  /// The error the command ends with when a package failed: the outcome
  /// is reported first, then this decides the exit status.
  pub fn incomplete(&self) -> Option<Error> {
    let first = self.failed.first()?;
    // A download that did not match its checksum may have been tampered
    // with, and says so with its own status even among other failures.
    let exit = if self
      .failed
      .iter()
      .any(|f| f.exit == ExitCode::VerificationFailed)
    {
      ExitCode::VerificationFailed
    } else {
      first.exit
    };
    Some(Error::Incomplete {
      failed: self.failed.len(),
      not_attempted: self.not_attempted.len(),
      exit,
    })
  }
}

/// A package that failed to install, and why.
#[derive(Debug, Clone, Serialize)]
pub struct PackageFailure {
  pub id: String,
  pub version: String,
  pub error: String,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub hint: Option<String>,
  #[serde(skip)]
  exit: ExitCode,
}

impl PackageFailure {
  fn of(package: &resolver::ResolvedPackage<'_>, error: &Error) -> Self {
    Self {
      id: package.id().to_string(),
      version: package.version.to_string(),
      error: failure_text(package.id(), &package.version, error),
      hint: error.hint(),
      exit: error.exit_code(),
    }
  }
}

/// `error`'s message, to be said under the package's name and version: an
/// error that opens with them, as an archive's does, loses them here, or
/// they would be said twice.
fn failure_text(id: &PackageId, version: &Version, error: &Error) -> String {
  let message = error.to_string();
  match message.strip_prefix(&format!("{id} {version}: ")) {
    Some(rest) => rest.to_owned(),
    None => message,
  }
}

/// A package not tried because `because` failed: a package it needs, or,
/// when `stopped`, one whose failure every package after it would share.
#[derive(Debug, Clone, Serialize)]
pub struct NotAttempted {
  pub id: String,
  pub version: String,
  pub because: String,
  #[serde(skip_serializing_if = "std::ops::Not::not")]
  pub stopped: bool,
}

/// Formats a source claimed that the archive did not actually deliver.
fn missing_formats(claimed: &[Format], rules: &[luthier_manifest::InstallRule]) -> Vec<Format> {
  let produced: BTreeSet<&Format> = rules.iter().map(|rule| &rule.format).collect();
  claimed
    .iter()
    .filter(|format| !produced.contains(format))
    .cloned()
    .collect()
}

#[derive(Debug, Clone, Serialize)]
pub struct RemovalTarget {
  pub id: String,
  pub name: String,
  pub version: String,
  pub files: Vec<String>,
  /// The plugin formats it is installed in, which a front end asks the user
  /// to choose from when there is more than one.
  pub formats: Vec<String>,
  /// The formats this removal takes, when it takes only some: the package
  /// stays installed in the rest. Empty when it goes entirely.
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub removing: Vec<String>,
  /// Installed packages that still need this one.
  pub blocked_by: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RemovalPlan {
  pub packages: Vec<RemovalTarget>,
  /// Installed content this removal would leave with nothing to play it.
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub stranded: Vec<StrandedContent>,
  /// For `autoremove`, the orphans it keeps because content still
  /// installed needs them.
  #[serde(skip_serializing_if = "Vec::is_empty")]
  pub kept: Vec<KeptEngine>,
  /// The packages this plan removes, as [`Session::remove`] takes them.
  #[serde(skip)]
  pub ids: Vec<PackageId>,
}

/// An orphan `autoremove` keeps: the last engine for content still installed.
#[derive(Debug, Clone, Serialize)]
pub struct KeptEngine {
  pub id: String,
  /// The content it plays, as `sfz`.
  pub plays: String,
  /// The installed package holding that content.
  pub for_package: String,
}

/// A library that would be left silent, and what would have played it.
#[derive(Debug, Clone, Serialize)]
pub struct StrandedContent {
  pub id: String,
  pub content: String,
  pub engines: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct KeptFile {
  pub path: String,
  pub reason: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct RemoveOutcome {
  pub removed: Vec<InstalledSummary>,
  /// Packages that lost some formats and stay installed in the rest, as
  /// they now are.
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub reduced: Vec<InstalledSummary>,
  /// Files left in place because they were changed, added or replaced after
  /// installation. Only those: the rest of a bundle they sit in is removed.
  pub kept_files: Vec<KeptFile>,
  /// Installed content this removal left with nothing to play it.
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub stranded: Vec<StrandedContent>,
  /// Packages `autoremove` listed that another command removed before the
  /// user answered: nothing was left to remove.
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub no_longer_installed: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FileProblem {
  pub path: String,
  pub problem: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct VerifyResult {
  pub id: String,
  pub name: String,
  pub version: String,
  pub ok: bool,
  pub problems: Vec<FileProblem>,
}

/// What [`Session::outdated`] found.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Outdated {
  /// Packages `upgrade` brings to a newer release, pinned ones included.
  pub updates: Vec<AvailableUpdate>,
  /// Packages that stay at the version installed, and why.
  pub unavailable: Vec<Unavailable>,
}

impl Outdated {
  pub fn is_empty(&self) -> bool {
    self.updates.is_empty() && self.unavailable.is_empty()
  }

  /// How many of the updates an upgrade of everything would make: a pinned
  /// package is listed as having one, and stays where it is.
  pub fn movable(&self) -> usize {
    self
      .updates
      .iter()
      .filter(|update| update.pinned.is_none())
      .count()
  }
}

#[derive(Debug, Clone, Serialize)]
pub struct AvailableUpdate {
  pub id: String,
  pub name: String,
  pub installed: String,
  pub available: String,
  pub pinned: Option<String>,
}

impl AvailableUpdate {
  fn of(package: &InstalledPackage, available: &Version) -> Self {
    Self {
      id: package.id.to_string(),
      name: package.name.clone(),
      installed: package.version.to_string(),
      available: available.to_string(),
      // §27: a pin is a decision to stay put, and is reported rather
      // than silently overridden.
      pinned: package.pin.as_ref().map(ToString::to_string),
    }
  }
}

/// An installed package `upgrade` leaves at the version installed. It
/// keeps working; it is reported so that it does not fall silently behind.
#[derive(Debug, Clone, Serialize)]
pub struct Unavailable {
  pub id: String,
  pub name: String,
  pub installed: String,
  /// A newer release, when there is one it is held back from.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub available: Option<String>,
  pub reason: UnavailableReason,
  /// For [`UnavailableReason::NeededByUnavailable`] and
  /// [`UnavailableReason::NeededByHeldBack`], the package that needs it.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub because_of: Option<String>,
  /// For [`UnavailableReason::Unresolvable`], what the resolver said.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub detail: Option<String>,
}

impl Unavailable {
  fn of(
    package: &InstalledPackage,
    reason: UnavailableReason,
    because_of: Option<&PackageId>,
    available: Option<&Version>,
  ) -> Self {
    Self {
      id: package.id.to_string(),
      name: package.name.clone(),
      installed: package.version.to_string(),
      available: available.map(ToString::to_string),
      reason,
      because_of: because_of.map(ToString::to_string),
      detail: None,
    }
  }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum UnavailableReason {
  /// Neither source carries the package any more.
  NotCarried,
  /// It is missing from the sources that could be read, and one could not
  /// be: that one may well still carry it.
  SourceUnreadable,
  /// A source carries it, with no release built for this machine.
  NoReleaseForTarget,
  /// A package nothing can upgrade needs it, so it is kept at the version
  /// installed rather than moved past what that package supports.
  NeededByUnavailable,
  /// Explicitly installed, and upgrading it cannot be resolved with what
  /// else is installed, so `upgrade` leaves it, and what it needs, where
  /// they are and upgrades the rest. `detail` says why.
  Unresolvable,
  /// A package held back as [`UnavailableReason::Unresolvable`] needs it,
  /// so it stays at the version installed with that package.
  NeededByHeldBack,
  /// Installed as a dependency, and nothing explicitly installed needs it
  /// now, so upgrading everything never reaches it. `autoremove` removes
  /// it; `upgrade <package>` upgrades it.
  Orphaned,
}

/// What [`Session::survey`] resolves.
#[derive(Clone, Copy)]
enum Scope<'d> {
  /// Only what is named, as `upgrade <package>` resolves: nothing else is
  /// resolved, and the updates listed are only those a pin holds back.
  Named,
  /// Every explicit package, as `upgrade` with nothing named resolves,
  /// with `detected` the externals present.
  Everything { detected: &'d BTreeSet<PackageId> },
}

/// What [`Session::upgrade_roots`] works out for a plan.
struct UpgradeRoots<'a> {
  roots: Vec<PackageId>,
  held_back: Outdated,
  holding: BTreeSet<PackageId>,
  /// How those roots resolve, with nothing named: the plan is built from
  /// it rather than resolving the same request again.
  resolution: Option<Resolution<'a>>,
}

/// Why `upgrade` holds a root back ([`Session::resolve_upgrade`]).
struct HeldBack {
  /// What the resolver said.
  detail: String,
  /// Something it needs was found in no source.
  not_found: bool,
}

impl HeldBack {
  fn of(error: &ResolveError) -> Self {
    Self {
      detail: match error {
        // What to do about it is known, and is not in the message itself.
        ResolveError::ExternalMissing {
          provisioning_hint: Some(hint),
          ..
        } => format!("{error}. {hint}"),
        _ => error.to_string(),
      },
      not_found: matches!(error, ResolveError::NotFound { .. }),
    }
  }
}

/// What [`Session::survey`] worked out.
#[derive(Default)]
struct Survey {
  outdated: Outdated,
  /// The explicit packages `upgrade` with nothing named resolves.
  roots: Vec<PackageId>,
  /// The explicit packages it holds back at the version installed
  /// ([`Session::resolve_upgrade`]).
  holding: BTreeSet<PackageId>,
  /// The newest release built for this machine, where it is newer.
  newest: BTreeMap<PackageId, Version>,
  /// What the resolver keeps where it is.
  held: BTreeSet<PackageId>,
}

/// Writes `record` to the state, then lets `transaction` go: what it placed
/// is permanent from then on. Returns what the package had and no longer
/// does. A state that cannot be written undoes the placing and leaves the
/// package as it was.
fn record_placed(
  guard: &mut StateGuard,
  record: InstalledPackage,
  mut transaction: InstallTransaction,
) -> Result<Vec<InstalledEntry>> {
  transaction.seal(record.installed_at)?;
  let id = record.id.clone();
  let files = record.files.clone();
  let previous = guard.state_mut().packages.insert(id.clone(), record);
  if let Err(error) = guard.commit() {
    match previous {
      Some(previous) => guard.state_mut().packages.insert(id, previous),
      None => guard.state_mut().packages.remove(&id),
    };
    return Err(error);
  }
  if let Err(error) = transaction.commit() {
    tracing::warn!(%error, package = %id, "could not delete what the install left behind");
  }
  Ok(
    previous
      .map(|previous| superseded_entries(previous.files, &files))
      .unwrap_or_default(),
  )
}

/// The entries of `previous` that `current` no longer records, by path.
fn superseded_entries(
  previous: Vec<InstalledEntry>,
  current: &[InstalledEntry],
) -> Vec<InstalledEntry> {
  let kept: BTreeSet<&Path> = current.iter().map(InstalledEntry::path).collect();
  previous
    .into_iter()
    .filter(|entry| !kept.contains(entry.path()))
    .collect()
}

fn join_formats(formats: &BTreeSet<Format>) -> String {
  formats
    .iter()
    .map(ToString::to_string)
    .collect::<Vec<_>>()
    .join(", ")
}
/// The extensions [`picture_extension`] gives.
const PICTURE_EXTENSIONS: [&str; 4] = ["png", "jpg", "gif", "webp"];

/// The extension of the picture `bytes` start as, PNG, JPEG, GIF or WebP;
/// `None` for anything else.
fn picture_extension(bytes: &[u8]) -> Option<&'static str> {
  if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
    Some("png")
  } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
    Some("jpg")
  } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
    Some("gif")
  } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
    Some("webp")
  } else {
    None
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn update(pinned: Option<&str>) -> AvailableUpdate {
    AvailableUpdate {
      id: "kick".into(),
      name: "Kick".into(),
      installed: "1.0.0".into(),
      available: "1.1.0".into(),
      pinned: pinned.map(str::to_owned),
    }
  }

  #[test]
  fn a_pinned_update_is_not_one_an_upgrade_moves() {
    let outdated = Outdated {
      updates: vec![update(None), update(Some("1.0.0")), update(None)],
      unavailable: Vec::new(),
    };
    assert_eq!(outdated.movable(), 2);
  }

  #[test]
  fn nothing_outdated_moves_nothing() {
    assert_eq!(Outdated::default().movable(), 0);
  }

  #[test]
  fn a_picture_is_named_by_what_it_is() {
    assert_eq!(picture_extension(b"\x89PNG\r\n\x1a\nrest"), Some("png"));
    assert_eq!(picture_extension(&[0xff, 0xd8, 0xff, 0xe0]), Some("jpg"));
    assert_eq!(picture_extension(b"GIF89a..."), Some("gif"));
    assert_eq!(picture_extension(b"RIFF\0\0\0\0WEBPVP8 "), Some("webp"));
  }

  /// A step of `action`, for a plan built by hand.
  fn step(action: &str) -> InstallStep {
    InstallStep {
      id: "kick".into(),
      name: "Kick".into(),
      version: "1.0.0".into(),
      action: action.into(),
      reason: "requested".into(),
      download_bytes: None,
      formats: vec!["clap".into()],
      offered: vec!["clap".into()],
    }
  }

  /// A plan that places nothing and marks `lib` as asked for by name.
  fn marking() -> InstallPlan {
    InstallPlan {
      marked_requested: vec![PackageId::new("lib").unwrap()],
      ..InstallPlan::default()
    }
  }

  #[test]
  fn a_plan_that_places_nothing_and_marks_only_marks() {
    assert!(marking().only_marks());
  }

  #[test]
  fn a_plan_that_marks_a_dependency_only_marks() {
    let plan = InstallPlan {
      marked_dependency: vec![PackageId::new("lib").unwrap()],
      ..InstallPlan::default()
    };
    assert!(plan.only_marks());
  }

  #[test]
  fn a_plan_whose_packages_are_all_installed_only_marks() {
    let plan = InstallPlan {
      steps: vec![step("already installed")],
      ..marking()
    };
    assert!(plan.only_marks());
  }

  #[test]
  fn a_plan_with_nothing_to_do_does_not_only_mark() {
    assert!(!InstallPlan::default().only_marks());
  }

  #[test]
  fn a_plan_that_places_a_package_does_more_than_mark() {
    for action in ["install", "reinstall", "upgrade from 0.9.0"] {
      let plan = InstallPlan {
        steps: vec![step(action)],
        ..marking()
      };
      assert!(!plan.only_marks(), "{action}");
    }
  }

  #[test]
  fn a_plan_that_prunes_does_more_than_mark() {
    let plan = InstallPlan {
      prune: vec![PackageId::new("old").unwrap()],
      ..marking()
    };
    assert!(!plan.only_marks());
  }

  #[test]
  fn a_refused_plan_does_not_only_mark() {
    let plan = InstallPlan {
      blocked: Some(BlockedReason::LocalChanges {
        id: PackageId::new("kick").unwrap(),
        changes: vec!["kick.clap: modified".into()],
      }),
      ..marking()
    };
    assert!(!plan.only_marks());
  }

  #[test]
  fn anything_but_a_picture_has_no_picture_extension() {
    assert_eq!(
      picture_extension(b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>"),
      None
    );
    assert_eq!(picture_extension(b"<!doctype html>"), None);
    assert_eq!(picture_extension(b"RIFF\0\0\0\0WAVE"), None);
    assert_eq!(picture_extension(b""), None);
  }
  use crate::config::RegistryConfig;
  use luthier_manifest::Sha256Hash;

  /// A session over `sources`, with `gone` installed and carried by none.
  fn session_with(dir: &Path, sources: Vec<RegistryConfig>) -> Session {
    let layout = Layout::rooted_at(dir);
    record(&layout, "gone", InstallReason::Explicit);
    let config = Config {
      registries: sources,
      ..Config::default()
    };
    Session::new(layout, config).unwrap()
  }

  /// Records `id` as installed, with no files, as another command would.
  fn record(layout: &Layout, id: &str, reason: InstallReason) {
    record_needing(layout, id, reason, &[]);
  }

  /// [`record`], needing `dependencies`.
  fn record_needing(layout: &Layout, id: &str, reason: InstallReason, dependencies: &[&str]) {
    let mut guard = StateGuard::acquire(layout).unwrap();
    let id = PackageId::new(id).unwrap();
    guard.state_mut().packages.insert(
      id.clone(),
      InstalledPackage {
        chosen_formats: None,
        name: id.to_string(),
        id,
        version: Version::new(1, 0, 0),
        registry: "second".into(),
        manifest_digest: Sha256Hash::from_bytes([0; 32]),
        reason,
        pin: None,
        installed_at: Timestamp::UNIX_EPOCH,
        formats: vec![Format::Clap],
        content: vec![],
        artifacts: vec![],
        dependencies: dependencies
          .iter()
          .map(|d| PackageId::new(*d).unwrap())
          .collect(),
        files: vec![],
      },
    );
    guard.commit().unwrap();
  }

  fn installed_ids(session: &Session) -> Vec<String> {
    crate::state::load(session.layout())
      .unwrap()
      .packages
      .keys()
      .map(ToString::to_string)
      .collect()
  }

  /// A session over one readable source, empty or holding `manifests`.
  fn session_reading(dir: &Path, manifests: &[(&str, &str)]) -> Session {
    let readable = dir.join("readable");
    std::fs::create_dir_all(&readable).unwrap();
    for (name, text) in manifests {
      std::fs::write(readable.join(name), text).unwrap();
    }
    session_with(
      dir,
      vec![RegistryConfig::new(
        "first",
        RegistrySource::Path { path: readable },
      )],
    )
  }

  fn empty_env_file() -> EnvFile {
    EnvFile::from_toml(
      "[meta]\nschema = 1\nluthier = \"0.4.0\"\nexported = \"2026-09-27T00:00:00Z\"\n\
       pinned = false\n",
      "empty.toml",
    )
    .unwrap()
  }

  #[test]
  fn autoremove_refuses_what_was_asked_for_after_it_was_listed() {
    // `dep` is an orphan when the plan is made; by the time the user
    // answers, `install dep` in another terminal has made it explicit.
    // Nothing it has no dependents for would stop `remove`.
    let dir = tempfile::tempdir().unwrap();
    let session = session_reading(dir.path(), &[]);
    record(session.layout(), "dep", InstallReason::Dependency);
    let plan = session.plan_autoremove().unwrap();
    assert_eq!(plan.ids, [PackageId::new("dep").unwrap()]);

    record(session.layout(), "dep", InstallReason::Explicit);
    let refused = session.autoremove(&plan).unwrap_err();
    assert!(
      matches!(
        refused,
        Error::State(StateError::NoLongerUnneeded { ref id }) if id.as_str() == "dep"
      ),
      "{refused:?}"
    );
    assert_eq!(installed_ids(&session), ["dep", "gone"]);

    // Still unneeded, it goes.
    record(session.layout(), "dep", InstallReason::Dependency);
    let plan = session.plan_autoremove().unwrap();
    session.autoremove(&plan).unwrap();
    assert_eq!(installed_ids(&session), ["gone"]);
  }

  #[test]
  fn autoremove_skips_what_another_command_removed_after_it_was_listed() {
    // Gone already is what was asked: the rest still goes, and that one
    // is said to have gone meanwhile.
    let dir = tempfile::tempdir().unwrap();
    let session = session_reading(dir.path(), &[]);
    record(session.layout(), "a", InstallReason::Dependency);
    record(session.layout(), "b", InstallReason::Dependency);
    let plan = session.plan_autoremove().unwrap();
    assert_eq!(plan.ids.len(), 2);

    session
      .remove(&[PackageId::new("a").unwrap()], false)
      .unwrap();
    let outcome = session.autoremove(&plan).unwrap();
    let removed: Vec<&str> = outcome.removed.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(removed, ["b"]);
    assert_eq!(outcome.no_longer_installed, ["a"]);
    assert_eq!(installed_ids(&session), ["gone"]);
  }

  #[tokio::test]
  async fn import_prune_removes_only_what_its_plan_showed() {
    // The plan removes `gone`. A package installed in another terminal
    // before the user answered is not in the file either, and was never
    // shown: it stays.
    let dir = tempfile::tempdir().unwrap();
    let session = session_reading(dir.path(), &[]);
    let file = empty_env_file();
    let plan = session.plan_import(&file, true).unwrap();
    assert_eq!(plan.prune, [PackageId::new("gone").unwrap()]);

    record(session.layout(), "late", InstallReason::Explicit);
    let outcome = session
      .import(&file, true, &plan, &mut crate::download::NoProgress)
      .await
      .unwrap();
    let pruned: Vec<String> = outcome
      .pruned
      .unwrap()
      .removed
      .iter()
      .map(|p| p.id.clone())
      .collect();
    assert_eq!(pruned, ["gone"]);
    assert_eq!(installed_ids(&session), ["late"]);
  }

  #[tokio::test]
  async fn import_prune_keeps_what_was_shown_once_something_needs_it_again() {
    // `late`, installed after the plan, needs `gone`. Removing `gone` would
    // be refused as still required after the install had gone ahead, and
    // the Home Manager module runs this unattended: it is kept instead.
    let dir = tempfile::tempdir().unwrap();
    let session = session_reading(dir.path(), &[]);
    let file = empty_env_file();
    let plan = session.plan_import(&file, true).unwrap();
    assert_eq!(plan.prune, [PackageId::new("gone").unwrap()]);

    record_needing(session.layout(), "late", InstallReason::Explicit, &["gone"]);
    let outcome = session
      .import(&file, true, &plan, &mut crate::download::NoProgress)
      .await
      .unwrap();
    assert!(outcome.pruned.is_none(), "{:?}", outcome.pruned);
    assert_eq!(outcome.prune_kept, ["gone"]);
    assert_eq!(installed_ids(&session), ["gone", "late"]);
  }

  #[tokio::test]
  async fn upgrade_does_not_install_a_root_removed_after_the_plan() {
    // `fresh` was installed when the plan was made, and removed before the
    // user answered. Upgrading it must not put it back: nothing is fetched,
    // and the artifact here could not be.
    let manifest = format!(
      "schema = 1\nid = \"fresh\"\nname = \"Fresh\"\nkind = \"plugin\"\n\
       category = \"instrument\"\ntags = [\"synthesizer\"]\n\
       description = \"Test package fresh.\"\n\
       license = {{ kind = \"open-source\", spdx = \"GPL-3.0-or-later\" }}\n\
       \n[[releases]]\nversion = \"2.0.0\"\n\
       \n[[releases.artifacts]]\n\
       target = {{ os = \"linux\", arch = \"{}\" }}\n\
       source = {{ type = \"file\", url = \"file:///nonexistent/fresh.tar.gz\" }}\n\
       archive = \"tar.gz\"\nsize = 1\n\
       checksum = {{ sha256 = \"{}\" }}\n\
       provides = [\"clap\"]\n\
       install = [{{ format = \"clap\", source = \"Fresh.clap\", kind = \"file\" }}]\n",
      std::env::consts::ARCH,
      "0".repeat(64),
    );
    let dir = tempfile::tempdir().unwrap();
    let session = session_reading(dir.path(), &[("fresh.toml", &manifest)]);
    assert!(
      session
        .index()
        .unwrap()
        .packages
        .contains_key(&PackageId::new("fresh").unwrap())
    );
    let plan = InstallPlan {
      roots: vec![PackageId::new("fresh").unwrap()],
      ..InstallPlan::default()
    };
    let outcome = session
      .upgrade(&plan, &mut crate::download::NoProgress)
      .await
      .unwrap();
    assert!(outcome.installed.is_empty(), "{outcome:?}");
    assert_eq!(outcome.no_longer_installed, ["fresh"]);
    assert_eq!(installed_ids(&session), ["gone"]);
  }

  fn reason_for_gone(session: &Session) -> UnavailableReason {
    let outdated = session.outdated().unwrap();
    assert_eq!(outdated.unavailable.len(), 1, "{outdated:?}");
    outdated.unavailable[0].reason
  }

  #[test]
  fn a_package_missing_while_a_source_cannot_be_read_is_not_said_to_be_gone() {
    // The source that could not be read may well carry it: "no source
    // carries it any more" would be a guess, and `update` the fix.
    let dir = tempfile::tempdir().unwrap();
    let readable = dir.path().join("readable");
    std::fs::create_dir_all(&readable).unwrap();
    let session = session_with(
      dir.path(),
      vec![
        RegistryConfig::new("first", RegistrySource::Path { path: readable }),
        RegistryConfig::new(
          "second",
          RegistrySource::Path {
            path: dir.path().join("never-fetched"),
          },
        ),
      ],
    );
    assert_eq!(
      reason_for_gone(&session),
      UnavailableReason::SourceUnreadable
    );
  }

  #[test]
  fn a_package_missing_from_every_source_that_was_read_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    let readable = dir.path().join("readable");
    std::fs::create_dir_all(&readable).unwrap();
    let session = session_with(
      dir.path(),
      vec![RegistryConfig::new(
        "first",
        RegistrySource::Path { path: readable },
      )],
    );
    assert_eq!(reason_for_gone(&session), UnavailableReason::NotCarried);
  }

  #[test]
  fn import_prune_removes_nothing_while_a_source_cannot_be_read() {
    // A package that source carries would look like one the file does not
    // need, and `import --prune` runs unattended. The install still goes
    // ahead; only the removal waits.
    let dir = tempfile::tempdir().unwrap();
    let readable = dir.path().join("readable");
    std::fs::create_dir_all(&readable).unwrap();
    let session = session_with(
      dir.path(),
      vec![
        RegistryConfig::new("first", RegistrySource::Path { path: readable }),
        RegistryConfig::new(
          "second",
          RegistrySource::Path {
            path: dir.path().join("never-fetched"),
          },
        ),
      ],
    );
    let plan = session.plan_import(&empty_env_file(), true).unwrap();
    assert!(plan.prune.is_empty(), "{:?}", plan.prune);
    assert!(plan.prune_withheld.is_some());
  }

  #[test]
  fn a_package_is_charged_to_the_disk_of_the_format_it_installs_in() {
    let dir = tempfile::tempdir().unwrap();
    let vst3 = dir.path().join("big-disk");
    let layout = Layout::rooted_at(dir.path()).with_locations(&crate::layout::Locations {
      vst3: Some(vst3.clone()),
      ..Default::default()
    });
    let only_vst3 = BTreeSet::from([Format::Vst3]);
    assert_eq!(ArtifactSizes::root_of(&only_vst3, &layout), vst3);
    let only_clap = BTreeSet::from([Format::Clap]);
    assert_eq!(
      ArtifactSizes::root_of(&only_clap, &layout),
      layout.plugin_root(&Format::Clap).unwrap()
    );
  }

  #[test]
  fn content_is_charged_to_the_library_disk() {
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::rooted_at(dir.path());
    let formats = BTreeSet::from([Format::Clap, Format::Library]);
    assert_eq!(
      ArtifactSizes::root_of(&formats, &layout),
      layout.library_root()
    );
  }

  fn manifest_with_image(image: &str) -> String {
    format!(
      "schema = 1\nid = \"pictured\"\nname = \"Pictured\"\nkind = \"plugin\"\n\
       category = \"instrument\"\ntags = [\"synthesizer\"]\n\
       description = \"Test package pictured.\"\n\
       image = \"{image}\"\n\
       license = {{ kind = \"open-source\", spdx = \"GPL-3.0-or-later\" }}\n\
       \n[[releases]]\nversion = \"1.0.0\"\n"
    )
  }

  const IMAGE_URL: &str = "https://example.invalid/pictured.jpg";

  fn image_name() -> String {
    use sha2::Digest;
    Sha256Hash::from_bytes(sha2::Sha256::digest(IMAGE_URL.as_bytes()).into()).to_string()
  }

  #[tokio::test]
  async fn a_kept_picture_is_found_under_the_extension_of_what_it_is() {
    let dir = tempfile::tempdir().unwrap();
    let session = session_reading(
      dir.path(),
      &[("pictured.toml", &manifest_with_image(IMAGE_URL))],
    )
    .offline(true);
    let images = session.layout.image_cache_dir();
    std::fs::create_dir_all(&images).unwrap();
    let kept = images.join(format!("{}.jpg", image_name()));
    std::fs::write(&kept, [0xff, 0xd8, 0xff, 0xe0]).unwrap();

    let found = session
      .image(&PackageId::new("pictured").unwrap())
      .await
      .unwrap();
    assert_eq!(found, Some(kept));
  }

  #[tokio::test]
  async fn offline_with_no_picture_kept_there_is_none() {
    let dir = tempfile::tempdir().unwrap();
    let session = session_reading(
      dir.path(),
      &[("pictured.toml", &manifest_with_image(IMAGE_URL))],
    )
    .offline(true);
    let found = session
      .image(&PackageId::new("pictured").unwrap())
      .await
      .unwrap();
    assert_eq!(found, None);
    assert!(!session.layout.image_cache_dir().exists());
  }

  #[tokio::test]
  async fn no_picture_is_fetched_into_a_cache_whose_disk_is_not_there() {
    let dir = tempfile::tempdir().unwrap();
    let readable = dir.path().join("readable");
    std::fs::create_dir_all(&readable).unwrap();
    std::fs::write(
      readable.join("pictured.toml"),
      manifest_with_image(IMAGE_URL),
    )
    .unwrap();
    let unmounted = dir.path().join("unmounted/cache");
    let layout = Layout::rooted_at(dir.path()).with_locations(&crate::layout::Locations {
      cache: Some(unmounted.clone()),
      ..Default::default()
    });
    let config = Config {
      registries: vec![RegistryConfig::new(
        "first",
        RegistrySource::Path { path: readable },
      )],
      ..Config::default()
    };
    let session = Session::new(layout, config).unwrap();

    let found = session
      .image(&PackageId::new("pictured").unwrap())
      .await
      .unwrap();
    assert_eq!(found, None);
    assert!(!unmounted.exists(), "the mount point was not created");
  }

  #[test]
  fn a_failure_does_not_name_its_package_twice() {
    let id = PackageId::new("kit").unwrap();
    let version = Version::new(1, 0, 0);
    let opens_with_it: Error = InstallError::NothingToInstall {
      id: id.clone(),
      version: version.clone(),
    }
    .into();
    assert_eq!(
      failure_text(&id, &version, &opens_with_it),
      "the archive contains no CLAP, VST3 or LV2 plugin to install"
    );
    // Exactly the archive's own message: the prefix is matched as text, so
    // rewording either error's format string fails here, not on screen.
    let corrupt = crate::error::ArchiveError::Corrupt("truncated".into());
    let archive = Error::PackageArchive {
      id: id.clone(),
      version: version.clone(),
      error: Box::new(crate::error::ArchiveError::Corrupt("truncated".into())),
    };
    assert_eq!(failure_text(&id, &version, &archive), corrupt.to_string());
    // A sentence about the package keeps its subject.
    let changed: Error = InstallError::LocalChanges {
      id: id.clone(),
      changes: vec!["a.clap modified".into()],
    }
    .into();
    assert!(failure_text(&id, &version, &changed).starts_with("kit has changed"));
  }

  #[test]
  fn what_the_preview_did_not_show_is_said_after_and_nothing_twice() {
    // A copy that appeared while the user read the plan is in the outcome
    // and not in the preview; the one the preview showed is in both.
    let copy = |plugin: &str| AlreadyOnSystem {
      id: "twice".into(),
      format: "clap".into(),
      plugin: plugin.into(),
      path: PathBuf::from("/usr/lib/clap").join(plugin),
    };
    let previewed = InstallPlan {
      on_system: vec![copy("Shown.clap")],
      ..InstallPlan::default()
    };
    let outcome = InstallOutcome {
      on_system: vec![copy("Shown.clap"), copy("Appeared.clap")],
      ..InstallOutcome::default()
    };
    let said: Vec<&str> = outcome
      .not_previewed(&previewed)
      .map(|found| found.plugin.as_str())
      .collect();
    assert_eq!(said, ["Appeared.clap"]);
  }
}
