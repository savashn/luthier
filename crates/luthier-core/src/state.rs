//! What is installed, and which files belong to it.
//!
//! The manager never infers ownership by scanning plugin directories (§19).
//! Every file it creates is recorded here, and uninstallation consults only
//! this record — so a plugin that happens to share a name with a package is
//! never touched, and a file the user modified is reported rather than deleted.

use crate::error::{Error, Result, StateError};
use crate::fsutil;
use crate::layout::Layout;
use jiff::Timestamp;
use luthier_manifest::{Content, Format, PackageId, Sha256Hash};
use semver::Version;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// On-disk revision of the state document.
pub const STATE_VERSION: u32 = 1;

/// Why a package is present.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum InstallReason {
  /// The user asked for it by name. Never an orphan.
  Explicit,
  /// Pulled in to satisfy another package's dependency.
  Dependency,
}

/// One file inside an installed bundle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleFile {
  /// Path relative to the bundle root.
  pub path: String,
  pub sha256: Sha256Hash,
  pub mode: u32,
}

/// Something the manager created and is therefore responsible for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum InstalledEntry {
  /// A single file, such as a `.clap`.
  File {
    path: PathBuf,
    sha256: Sha256Hash,
    mode: u32,
  },
  /// A directory treated as one unit, such as a `.vst3`.
  ///
  /// The contents are recorded individually, not just the root, which is
  /// what lets `luthier verify` detect a tampered-with bundle and what lets
  /// removal notice a file the user edited.
  Bundle {
    path: PathBuf,
    contents: Vec<BundleFile>,
  },
  /// A directory the manager created and may remove if it ends up empty.
  Dir { path: PathBuf },
}

impl InstalledEntry {
  pub fn path(&self) -> &Path {
    match self {
      InstalledEntry::File { path, .. }
      | InstalledEntry::Bundle { path, .. }
      | InstalledEntry::Dir { path } => path,
    }
  }
}

/// Where an artifact came from, kept so `verify` and the cache can find it again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactRecord {
  pub url: String,
  pub sha256: Sha256Hash,
}

/// One installed package.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InstalledPackage {
  pub id: PackageId,
  pub name: String,
  pub version: Version,
  /// Which registry the manifest came from.
  pub registry: String,
  /// Digest of the manifest used, so registry drift is detectable.
  pub manifest_digest: Sha256Hash,
  pub reason: InstallReason,
  /// Held at this version by `luthier pin`; normal updates skip it (§27).
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub pin: Option<Version>,
  pub installed_at: Timestamp,
  pub formats: Vec<Format>,
  /// The plugin formats the user chose for it, which an upgrade keeps.
  /// `None` when nobody chose: it installs whatever each release offers,
  /// or the configured preference (`formats::FormatSelection`).
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub chosen_formats: Option<Vec<Format>>,
  /// The content its manifest declared, if it is a library: what an engine
  /// has to play. Recorded so that `autoremove` and `remove` know what still
  /// needs an engine when the manifest is no longer in any source, or the
  /// source cannot be read.
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub content: Vec<Content>,
  pub artifacts: Vec<ArtifactRecord>,
  pub dependencies: Vec<PackageId>,
  pub files: Vec<InstalledEntry>,
}

impl InstalledPackage {
  pub fn is_pinned(&self) -> bool {
    self.pin.is_some()
  }
}

/// The whole installation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct State {
  pub version: u32,
  #[serde(default)]
  pub packages: BTreeMap<PackageId, InstalledPackage>,
}

impl Default for State {
  fn default() -> Self {
    Self {
      version: STATE_VERSION,
      packages: BTreeMap::new(),
    }
  }
}

impl State {
  pub fn get(&self, id: &PackageId) -> Option<&InstalledPackage> {
    self.packages.get(id)
  }

  pub fn is_installed(&self, id: &PackageId) -> bool {
    self.packages.contains_key(id)
  }

  /// Installed packages that depend on `id`.
  ///
  /// The basis for §23: a dependency is never removed while something still
  /// needs it, and the CLI can say exactly what.
  pub fn dependents_of(&self, id: &PackageId) -> Vec<PackageId> {
    let mut dependents: Vec<PackageId> = self
      .packages
      .values()
      .filter(|p| &p.id != id && p.dependencies.contains(id))
      .map(|p| p.id.clone())
      .collect();
    dependents.sort();
    dependents
  }

  /// Packages installed only as dependencies that nothing needs any more (§24).
  ///
  /// Needed means reachable from an explicitly installed package, not merely
  /// depended on: a dependency whose only dependent is itself an orphan is
  /// one too, and so is a cycle nothing explicit reaches. Counting
  /// dependents alone left the rest of a chain behind for a second
  /// `autoremove`, and a cycle behind for good.
  pub fn orphans(&self) -> Vec<PackageId> {
    let needed = self.reachable_from(
      self
        .packages
        .values()
        .filter(|p| p.reason == InstallReason::Explicit)
        .map(|p| &p.id),
    );
    // `packages` is a `BTreeMap`, so this comes out sorted.
    self
      .packages
      .keys()
      .filter(|id| !needed.contains(id))
      .cloned()
      .collect()
  }

  /// `roots` and every installed package they depend on, at any depth.
  pub fn reachable_from<'a>(
    &'a self,
    roots: impl IntoIterator<Item = &'a PackageId>,
  ) -> BTreeSet<&'a PackageId> {
    let mut reached: BTreeSet<&PackageId> = BTreeSet::new();
    let mut pending: Vec<&PackageId> = roots.into_iter().collect();
    while let Some(id) = pending.pop() {
      if !reached.insert(id) {
        continue;
      }
      if let Some(package) = self.packages.get(id) {
        pending.extend(package.dependencies.iter());
      }
    }
    reached
  }

  /// Every path the manager owns, for duplicate and conflict detection.
  pub fn owned_paths(&self) -> BTreeMap<PathBuf, PackageId> {
    let mut owned = BTreeMap::new();
    for package in self.packages.values() {
      for entry in &package.files {
        owned.insert(entry.path().to_path_buf(), package.id.clone());
      }
    }
    owned
  }

  /// Which package owns `path`, if any.
  pub fn owner_of(&self, path: &Path) -> Option<&InstalledPackage> {
    self
      .packages
      .values()
      .find(|p| p.files.iter().any(|entry| entry.path() == path))
  }

  fn parse(bytes: &[u8], path: &Path) -> Result<Self> {
    /// Read on its own first: whatever a newer version changed would
    /// otherwise be reported as damage, with advice to restore a backup over
    /// a file nothing is wrong with.
    #[derive(Deserialize)]
    struct Versioned {
      version: u32,
    }
    if let Ok(Versioned { version }) = serde_json::from_slice(bytes)
      && version > STATE_VERSION
    {
      return Err(Error::State(StateError::Newer {
        path: path.to_path_buf(),
        found: version,
        supported: STATE_VERSION,
      }));
    }
    serde_json::from_slice(bytes).map_err(|e| {
      Error::State(StateError::Corrupt {
        path: path.to_path_buf(),
        reason: e.to_string(),
      })
    })
  }
}

/// Reads the state document, returning an empty state if there is none yet.
///
/// Takes no lock: safe for read-only commands, and a partially written file is
/// impossible because writes go through an atomic rename.
pub fn load(layout: &Layout) -> Result<State> {
  let path = layout.state_file();
  match std::fs::read(&path) {
    Ok(bytes) => State::parse(&bytes, &path),
    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(State::default()),
    Err(e) => Err(Error::io("read", &path, e)),
  }
}

/// Exclusive access to the state for the duration of a mutating operation.
///
/// The lock is advisory and process-wide; it stops two `luthier install` runs
/// from interleaving writes to the same plugin directories.
pub struct StateGuard {
  _lock: fsutil::Lock,
  path: PathBuf,
  backup: PathBuf,
  state: State,
}

/// The state lock alone, for an operation that changes nothing the state
/// records: `luthier upgrade --self`. It must work with a state file this build
/// cannot read — one a newer Luthier wrote is the reason to update.
pub struct StateLock {
  _lock: fsutil::Lock,
}

/// How long [`StateLock::acquire`] waits for a lock that looks taken before
/// reporting [`StateError::Locked`].
///
/// A lock is released when the last copy of its file descriptor closes. A
/// thread that forks to start a process holds a copy in the child until the
/// child execs, so a lock this process just dropped can look taken for a few
/// milliseconds. A holder that is really there keeps it for much longer.
const LOCK_GRACE: Duration = Duration::from_millis(500);
const LOCK_POLL: Duration = Duration::from_millis(10);

impl StateLock {
  pub fn acquire(layout: &Layout) -> Result<Self> {
    let path = layout.lock_file();
    let deadline = Instant::now() + LOCK_GRACE;
    loop {
      if let Some(lock) = fsutil::Lock::try_acquire(&path)? {
        return Ok(Self { _lock: lock });
      }
      if Instant::now() >= deadline {
        return Err(Error::State(StateError::Locked));
      }
      std::thread::sleep(LOCK_POLL);
    }
  }
}

impl StateGuard {
  /// Acquires the lock and reads current state.
  pub fn acquire(layout: &Layout) -> Result<Self> {
    let StateLock { _lock: lock } = StateLock::acquire(layout)?;
    Ok(Self {
      _lock: lock,
      path: layout.state_file(),
      backup: layout.state_backup_file(),
      state: load(layout)?,
    })
  }

  pub fn state(&self) -> &State {
    &self.state
  }

  pub fn state_mut(&mut self) -> &mut State {
    &mut self.state
  }

  /// Writes the state out, keeping the previous copy as `.bak`.
  pub fn commit(&mut self) -> Result<()> {
    if let Ok(previous) = std::fs::read(&self.path) {
      fsutil::write_atomic(&self.backup, &previous)?;
    }
    self.state.version = STATE_VERSION;
    let mut bytes = serde_json::to_vec_pretty(&self.state)
      .map_err(|e| Error::io("serialise state", &self.path, std::io::Error::other(e)))?;
    bytes.push(b'\n');
    fsutil::write_atomic(&self.path, &bytes)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn package(id: &str, reason: InstallReason, deps: &[&str]) -> InstalledPackage {
    InstalledPackage {
      chosen_formats: None,
      id: PackageId::new(id).unwrap(),
      name: id.to_owned(),
      version: Version::new(1, 0, 0),
      registry: "default".into(),
      manifest_digest: Sha256Hash::from_bytes([0; 32]),
      reason,
      pin: None,
      installed_at: Timestamp::UNIX_EPOCH,
      formats: vec![Format::Clap],
      content: vec![],
      artifacts: vec![],
      dependencies: deps.iter().map(|d| PackageId::new(*d).unwrap()).collect(),
      files: vec![InstalledEntry::File {
        path: PathBuf::from(format!("/home/u/.clap/{id}.clap")),
        sha256: Sha256Hash::from_bytes([1; 32]),
        mode: 0o755,
      }],
    }
  }

  fn state_with(packages: Vec<InstalledPackage>) -> State {
    let mut state = State::default();
    for p in packages {
      state.packages.insert(p.id.clone(), p);
    }
    state
  }

  #[test]
  fn a_shared_dependency_reports_every_dependent() {
    // §23's example: removing VSCO 2 must not take sfizz with it, because
    // another-piano still needs it.
    let state = state_with(vec![
      package("vsco2", InstallReason::Explicit, &["sfizz"]),
      package("another-piano", InstallReason::Explicit, &["sfizz"]),
      package("sfizz", InstallReason::Dependency, &[]),
    ]);
    let sfizz = PackageId::new("sfizz").unwrap();
    assert_eq!(
      state.dependents_of(&sfizz),
      vec![
        PackageId::new("another-piano").unwrap(),
        PackageId::new("vsco2").unwrap()
      ]
    );
    assert!(state.orphans().is_empty());
  }

  #[test]
  fn orphans_are_dependencies_nothing_needs_any_more() {
    let state = state_with(vec![
      package("sfizz", InstallReason::Dependency, &[]),
      package("old-preset-pack", InstallReason::Dependency, &[]),
      package("surge-xt", InstallReason::Explicit, &[]),
    ]);
    // An explicitly requested package is never an orphan, even with no dependents.
    assert_eq!(
      state.orphans(),
      vec![
        PackageId::new("old-preset-pack").unwrap(),
        PackageId::new("sfizz").unwrap()
      ]
    );
  }

  #[test]
  fn a_chain_and_a_cycle_nothing_explicit_reaches_are_orphans_at_once() {
    // A kit's engine needed only by an orphaned wrapper goes with it in the
    // same pass, and two dependencies needing each other do not keep each
    // other alive. What an explicit package still reaches, at any depth,
    // stays.
    let state = state_with(vec![
      package("wrapper", InstallReason::Dependency, &["engine"]),
      package("engine", InstallReason::Dependency, &[]),
      package("left", InstallReason::Dependency, &["right"]),
      package("right", InstallReason::Dependency, &["left"]),
      package("kit", InstallReason::Explicit, &["player"]),
      package("player", InstallReason::Dependency, &["runtime"]),
      package("runtime", InstallReason::Dependency, &[]),
    ]);
    let ids: Vec<String> = state.orphans().iter().map(ToString::to_string).collect();
    assert_eq!(ids, ["engine", "left", "right", "wrapper"]);
  }

  #[test]
  fn ownership_lookup_finds_the_right_package() {
    let state = state_with(vec![package("surge-xt", InstallReason::Explicit, &[])]);
    let owned = state
      .owner_of(Path::new("/home/u/.clap/surge-xt.clap"))
      .unwrap();
    assert_eq!(owned.id.as_str(), "surge-xt");
    // A plugin with a similar name is not ours.
    assert!(
      state
        .owner_of(Path::new("/home/u/.clap/surge-xt-effects.clap"))
        .is_none()
    );
  }

  #[test]
  fn state_round_trips_through_disk() {
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::rooted_at(dir.path());
    assert!(load(&layout).unwrap().packages.is_empty());

    let mut guard = StateGuard::acquire(&layout).unwrap();
    guard.state_mut().packages.insert(
      PackageId::new("surge-xt").unwrap(),
      package("surge-xt", InstallReason::Explicit, &[]),
    );
    guard.commit().unwrap();
    drop(guard);

    let reloaded = load(&layout).unwrap();
    assert_eq!(reloaded.packages.len(), 1);
    assert!(reloaded.is_installed(&PackageId::new("surge-xt").unwrap()));
  }

  #[test]
  fn a_second_process_cannot_take_the_lock() {
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::rooted_at(dir.path());
    let _first = StateGuard::acquire(&layout).unwrap();
    match StateGuard::acquire(&layout) {
      Err(Error::State(StateError::Locked)) => {}
      Err(other) => panic!("expected a lock conflict, got {other}"),
      Ok(_) => panic!("a second guard must not be able to take the lock"),
    }
  }

  #[test]
  fn a_lock_held_only_for_a_moment_is_waited_for() {
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::rooted_at(dir.path());
    // Another holder, as a forked child is until it execs
    let holder = fsutil::Lock::acquire(&layout.lock_file()).unwrap();
    let release = std::thread::spawn(move || {
      std::thread::sleep(Duration::from_millis(100));
      drop(holder);
    });
    let acquired = StateGuard::acquire(&layout);
    release.join().unwrap();
    assert!(acquired.is_ok(), "the lock was free after 100 ms");
  }

  #[test]
  fn a_lock_held_for_good_is_reported_after_the_grace_period() {
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::rooted_at(dir.path());
    let _holder = fsutil::Lock::acquire(&layout.lock_file()).unwrap();
    let started = Instant::now();
    let result = StateLock::acquire(&layout);
    assert!(matches!(result, Err(Error::State(StateError::Locked))));
    assert!(started.elapsed() >= LOCK_GRACE);
  }

  #[test]
  fn committing_keeps_the_previous_copy() {
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::rooted_at(dir.path());
    {
      let mut guard = StateGuard::acquire(&layout).unwrap();
      guard.state_mut().packages.insert(
        PackageId::new("dexed").unwrap(),
        package("dexed", InstallReason::Explicit, &[]),
      );
      guard.commit().unwrap();
    }
    {
      let mut guard = StateGuard::acquire(&layout).unwrap();
      guard.state_mut().packages.clear();
      guard.commit().unwrap();
    }
    assert!(layout.state_backup_file().exists());
    let backup: State =
      serde_json::from_slice(&std::fs::read(layout.state_backup_file()).unwrap()).unwrap();
    assert_eq!(backup.packages.len(), 1);
  }

  #[test]
  fn a_state_from_a_newer_luthier_is_not_called_damaged() {
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::rooted_at(dir.path());
    fsutil::ensure_dir(&layout.state_dir()).unwrap();
    // Nothing else in it has to make sense to this version.
    std::fs::write(layout.state_file(), br#"{"version": 99, "packages": [1]}"#).unwrap();
    let err = load(&layout).unwrap_err();
    assert!(
      matches!(err, Error::State(StateError::Newer { found: 99, .. })),
      "{err}"
    );
    assert!(!err.hint().unwrap().contains(".bak"));
  }

  #[test]
  fn a_corrupt_state_file_is_reported_not_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::rooted_at(dir.path());
    fsutil::ensure_dir(&layout.state_dir()).unwrap();
    std::fs::write(layout.state_file(), b"{ not json").unwrap();
    let err = load(&layout).unwrap_err();
    assert!(
      matches!(err, Error::State(StateError::Corrupt { .. })),
      "{err}"
    );
    assert!(err.hint().unwrap().contains(".bak"));
  }
}
