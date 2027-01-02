//! The error model.
//!
//! Every failure the manager can produce is described here, in one place, so
//! that the mapping to exit codes (§34) and to user-facing hints (§36) stays
//! coherent. Errors carry the specifics a user needs to act — the URL, the HTTP
//! status, the two digests that differed — rather than collapsing to
//! "installation failed".

use luthier_manifest::{Format, PackageId, Sha256Hash, Target};
use semver::{Version, VersionReq};
use std::path::PathBuf;

/// Process exit statuses. Documented in `docs/EXIT_CODES.md`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ExitCode {
  Success = 0,
  Generic = 1,
  InvalidArguments = 2,
  PackageNotFound = 3,
  VerificationFailed = 4,
  InstallationFailed = 5,
  DependencyResolutionFailed = 6,
}

impl From<ExitCode> for std::process::ExitCode {
  fn from(code: ExitCode) -> Self {
    std::process::ExitCode::from(code as u8)
  }
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Anything that can go wrong.
#[derive(Debug, thiserror::Error)]
pub enum Error {
  #[error("{operation} failed for {path}: {source}")]
  Io {
    operation: &'static str,
    path: PathBuf,
    #[source]
    source: std::io::Error,
  },

  #[error(transparent)]
  Layout(#[from] crate::layout::LayoutError),

  // Discovery lives in `luthier-manifest` so validation needs no runtime;
  // its failures are ordinary I/O and are reported as such.
  #[error("{0}")]
  Discovery(#[from] luthier_manifest::DiscoveryError),

  #[error(transparent)]
  Manifest(#[from] luthier_manifest::ParseError),

  #[error(transparent)]
  Registry(#[from] RegistryError),

  #[error(transparent)]
  Download(#[from] DownloadError),

  #[error(transparent)]
  Archive(#[from] ArchiveError),

  /// An archive failed while a package was being installed from it. Named,
  /// because an import of twenty packages that fails on one has to say which.
  #[error("{id} {version}: {error}")]
  PackageArchive {
    id: PackageId,
    version: Version,
    error: Box<ArchiveError>,
  },

  #[error(transparent)]
  Install(#[from] InstallError),

  #[error(transparent)]
  SelfUpdate(#[from] SelfUpdateError),

  #[error(transparent)]
  Resolve(#[from] ResolveError),

  #[error(transparent)]
  State(#[from] StateError),

  #[error(
    "{failed} of {total} installed package(s) no longer match what was recorded at install time"
  )]
  VerificationFailed { failed: usize, total: usize },

  #[error("{0}")]
  InvalidArgument(String),

  /// A directory the user chose for `kind` is not there, or is without the
  /// file that marks it (`unmarked`). Most likely a disk that is not
  /// mounted, which is why nothing creates it instead.
  #[error(
    "the {kind} location {} {}",
    path.display(),
    if *unmarked {
      format!("does not hold the file that marks it, {}", crate::layout::LOCATION_MARKER)
    } else {
      "does not exist or is not a directory".to_owned()
    }
  )]
  LocationUnavailable {
    kind: crate::layout::LocationKind,
    path: PathBuf,
    unmarked: bool,
  },

  /// Packages failed under `--keep-going`. The outcome says which and
  /// why; this is what the command then ends with, and `exit` is the
  /// status the failures call for.
  #[error(
    "{failed} package(s) failed to install{}",
    if *not_attempted > 0 { format!(", and {not_attempted} were not tried") } else { String::new() }
  )]
  Incomplete {
    failed: usize,
    not_attempted: usize,
    exit: ExitCode,
  },

  #[error("operation cancelled")]
  Cancelled,
}

impl Error {
  /// Convenience for attaching path context to an I/O failure.
  pub fn io(operation: &'static str, path: impl Into<PathBuf>, source: std::io::Error) -> Self {
    Error::Io {
      operation,
      path: path.into(),
      source,
    }
  }

  /// Whether every package after this one would fail the same way: the
  /// disk is full or cannot be written. `--keep-going` stops there
  /// rather than trying each one and reporting the same failure for all
  /// of them. A failed download is not one of these — one server being
  /// down says nothing of the others, and with the network gone each
  /// fails within seconds.
  ///
  /// Read from the I/O errors anywhere in the chain, not from a list of
  /// variants, so a variant that wraps one is not missed.
  pub fn affects_every_package(&self) -> bool {
    use std::io::ErrorKind::{QuotaExceeded, ReadOnlyFilesystem, StorageFull};
    if matches!(self, Error::Install(InstallError::NotEnoughSpace { .. })) {
      return true;
    }
    // The archive's error is part of the message there, not a source, so
    // that it is not printed twice; the chain starts from it.
    let start: &(dyn std::error::Error + 'static) = match self {
      Error::PackageArchive { error, .. } => error.as_ref(),
      other => other,
    };
    std::iter::successors(Some(start), |error| error.source())
      .filter_map(|error| error.downcast_ref::<std::io::Error>())
      .any(|io| matches!(io.kind(), StorageFull | ReadOnlyFilesystem | QuotaExceeded))
  }

  pub fn exit_code(&self) -> ExitCode {
    match self {
      Error::Resolve(e) => e.exit_code(),
      Error::SelfUpdate(e) => e.exit_code(),
      Error::Registry(RegistryError::PackageNotFound { .. }) => ExitCode::PackageNotFound,
      Error::Download(DownloadError::ChecksumMismatch { .. }) => ExitCode::VerificationFailed,
      Error::VerificationFailed { .. } => ExitCode::VerificationFailed,
      Error::Archive(_) | Error::PackageArchive { .. } | Error::Install(_) => {
        ExitCode::InstallationFailed
      }
      // Refusing to break another package's dependency is a dependency
      // failure, not a generic one, so scripts can tell them apart.
      Error::State(StateError::StillRequired { .. } | StateError::NoLongerUnneeded { .. }) => {
        ExitCode::DependencyResolutionFailed
      }
      Error::InvalidArgument(_) => ExitCode::InvalidArguments,
      Error::Incomplete { exit, .. } => *exit,
      _ => ExitCode::Generic,
    }
  }

  /// A follow-up line telling the user what to do about it.
  pub fn hint(&self) -> Option<String> {
    match self {
      Error::Manifest(e) => e.hint(),
      Error::Registry(e) => e.hint(),
      Error::Download(e) => e.hint(),
      Error::SelfUpdate(e) => e.hint(),
      Error::Archive(e) => e.hint(),
      Error::PackageArchive { error, .. } => error.hint(),
      Error::Install(e) => e.hint(),
      Error::Resolve(e) => e.hint(),
      Error::State(e) => e.hint(),
      Error::VerificationFailed { .. } => Some(
        "Files may have been changed or removed outside Luthier. Reinstall the \
                 affected packages with `luthier install --force <package>`."
          .into(),
      ),
      Error::LocationUnavailable {
        kind,
        path,
        unmarked,
      } => Some(format!(
        "If it is on an external disk, mount the disk and try again. {}To go back \
         to the default location, run `luthier location reset {kind}`.",
        if *unmarked {
          format!(
            "If this is the right directory, with its disk mounted, create an empty file \
             called {} in {}. ",
            crate::layout::LOCATION_MARKER,
            path.display()
          )
        } else {
          String::new()
        }
      )),
      _ => None,
    }
  }
}

/// "Did you mean: a, b?" for a mistyped package ID, or nothing when no ID
/// was close enough to suggest.
fn did_you_mean_hint(ids: &[PackageId]) -> Option<String> {
  (!ids.is_empty()).then(|| {
    let ids: Vec<&str> = ids.iter().map(PackageId::as_str).collect();
    format!("Did you mean: {}?", ids.join(", "))
  })
}

// ---------------------------------------------------------------- registry --

#[derive(Debug, thiserror::Error)]
pub enum RegistryError {
  #[error("package {id} is not in the {registry} registry")]
  PackageNotFound {
    id: String,
    registry: String,
    /// IDs close enough to `id` to be what was meant
    /// (`RegistryIndex::similar_ids`).
    did_you_mean: Vec<PackageId>,
  },

  #[error("no registry named {0:?} is configured")]
  NoSuchRegistry(String),

  #[error("registry {0:?} has not been fetched yet")]
  NotFetched(String),

  #[error("registry {registry} defines package {id} twice, in {first} and {second}")]
  DuplicatePackage {
    registry: String,
    id: PackageId,
    first: PathBuf,
    second: PathBuf,
  },

  #[error("manifest {path} declares id {declared} but is filed as {expected}")]
  IdFilenameMismatch {
    path: PathBuf,
    declared: PackageId,
    expected: String,
  },

  #[error("registry snapshot at {0} is not a directory")]
  NotADirectory(PathBuf),

  #[error("registry {registry} sent something this build cannot read: {reason}")]
  Malformed { registry: String, reason: String },
}

impl RegistryError {
  fn hint(&self) -> Option<String> {
    match self {
      RegistryError::PackageNotFound { did_you_mean, .. } => {
        did_you_mean_hint(did_you_mean).or(Some(
          "Run `luthier update` to fetch the latest package lists, or `luthier search <term>` to \
           find the right package ID."
            .into(),
        ))
      }
      RegistryError::NotFetched(_) => Some("Run `luthier update` first.".into()),
      RegistryError::IdFilenameMismatch { .. } => {
        Some("Each manifest must be filed as <id>.toml.".into())
      }
      _ => None,
    }
  }
}

// ------------------------------------------------------------- self-update --

#[derive(Debug, thiserror::Error)]
pub enum SelfUpdateError {
  #[error("GitHub's description of the latest release could not be read: {0}")]
  Malformed(String),

  #[error("release {version} has no {name}")]
  NoAsset { name: String, version: String },

  #[error("GitHub publishes no SHA-256 for {name}, so the download could not be checked")]
  NoDigest { name: String },

  #[error("this Luthier is in the Nix store, which only Nix changes; {latest} is out")]
  InstalledByNix { latest: String },

  #[error(
    "{} is in a directory a package manager owns, and neither dpkg nor rpm installed it",
    binary.display()
  )]
  InstalledByPackageManager { binary: PathBuf },

  #[error("{} is not a build a Luthier release publishes, so no release can replace it", binary.display())]
  Unpublished { binary: PathBuf },

  #[error("{} is outside --root {}", binary.display(), root.display())]
  OutsideRoot { binary: PathBuf, root: PathBuf },

  #[error("{} is not writable by this user", dir.display())]
  NotWritable { dir: PathBuf },

  #[error("{0} does not hold what a release tarball holds")]
  BadTarball(String),

  #[error("the new binary does not run here: {0}")]
  NotRunnable(String),

  #[error("`{program}` could not be started: {reason}")]
  CouldNotRun { program: String, reason: String },

  #[error(
    "{} changed after it was checked, before root could install it",
    path.display()
  )]
  ChangedBeforeInstall { path: PathBuf },

  #[error("`{command}` failed{}", code.map_or(String::new(), |c| format!(" with exit status {c}")))]
  CommandFailed { command: String, code: Option<i32> },
}

impl SelfUpdateError {
  fn exit_code(&self) -> ExitCode {
    match self {
      // Nothing could be checked, or what was checked did not hold, so
      // nothing was trusted.
      SelfUpdateError::NoDigest { .. } | SelfUpdateError::ChangedBeforeInstall { .. } => {
        ExitCode::VerificationFailed
      }
      SelfUpdateError::OutsideRoot { .. } => ExitCode::InvalidArguments,
      // A verified release that could not be put in place.
      SelfUpdateError::BadTarball(_)
      | SelfUpdateError::NotRunnable(_)
      | SelfUpdateError::CouldNotRun { .. }
      | SelfUpdateError::CommandFailed { .. } => ExitCode::InstallationFailed,
      _ => ExitCode::Generic,
    }
  }

  fn hint(&self) -> Option<String> {
    match self {
      SelfUpdateError::InstalledByNix { .. } => Some(
        "Update it the way it was installed: `nix profile upgrade luthier`, or update \
         the flake input of the configuration that installs it."
          .into(),
      ),
      SelfUpdateError::InstalledByPackageManager { .. } => Some(
        "Update it with the package manager that installed it. Replacing its file \
         would leave that package manager's records wrong."
          .into(),
      ),
      SelfUpdateError::Unpublished { .. } => Some(
        "Update it the way it was installed: build it again from source, or install \
         a release from https://github.com/savashn/luthier/releases/latest."
          .into(),
      ),
      SelfUpdateError::OutsideRoot { .. } => Some(
        "--root confines everything Luthier writes, and the running binary is not \
         under it. Run `luthier upgrade --self` without --root."
          .into(),
      ),
      SelfUpdateError::NotWritable { .. } => Some(
        "Run it as the user that installed Luthier there; for /usr/local, that is \
         root: `sudo -H luthier upgrade --self`."
          .into(),
      ),
      SelfUpdateError::NoAsset { .. } | SelfUpdateError::NoDigest { .. } => Some(
        "Download it from https://github.com/savashn/luthier/releases/latest instead, \
         and check it with `gh attestation verify <file> -R savashn/luthier`."
          .into(),
      ),
      SelfUpdateError::CouldNotRun { program, .. } if program == "sudo" => Some(
        "Installing a package needs root, and sudo is not here. Run \
         `luthier upgrade --self` as root."
          .into(),
      ),
      SelfUpdateError::ChangedBeforeInstall { .. } => Some(
        "Nothing was installed. Run `luthier upgrade --self` again; if this happens \
         again, something on this machine is changing files in Luthier's cache."
          .into(),
      ),
      SelfUpdateError::CommandFailed { .. } => Some(
        "The output above, from sudo or the package manager, says why. Nothing \
         was installed unless the package manager says it was."
          .into(),
      ),
      _ => None,
    }
  }
}

// ---------------------------------------------------------------- download --

#[derive(Debug, thiserror::Error)]
pub enum DownloadError {
  #[error("failed to download {url}\n\nReason:\nHTTP {status}")]
  HttpStatus { url: String, status: u16 },

  #[error("failed to download {url}\n\nReason:\n{reason}")]
  Transport { url: String, reason: String },

  #[error("checksum verification failed for {url}\n\nExpected:\n{expected}\n\nReceived:\n{actual}")]
  ChecksumMismatch {
    url: String,
    expected: Sha256Hash,
    actual: Sha256Hash,
  },

  #[error("{url} returned {actual} bytes but the manifest declares {expected}")]
  SizeMismatch {
    url: String,
    expected: u64,
    actual: u64,
  },

  #[error("{url} is larger than the {limit} byte download limit")]
  TooLarge { url: String, limit: u64 },

  #[error("cannot fetch {url} while running in offline mode")]
  Offline { url: String },

  #[error("unsupported URL scheme {scheme:?} in {url}")]
  UnsupportedScheme { url: String, scheme: String },

  #[error("{url} does not name a readable local file")]
  BadFileUrl { url: String },

  #[error("cannot download {url}: HTTPS is not available\n\nReason:\n{reason}")]
  NoHttpClient { url: String, reason: String },
}

impl DownloadError {
  fn hint(&self) -> Option<String> {
    match self {
      DownloadError::HttpStatus { status: 404, .. } => Some(
        "The package manifest may reference a release that has been moved or withdrawn. \
                 Run `luthier update`, and report the package if the problem persists."
          .into(),
      ),
      DownloadError::HttpStatus { status, .. } if *status >= 500 => {
        Some("The server is having trouble. Try again shortly.".into())
      }
      DownloadError::ChecksumMismatch { .. } => Some(
        "Installation aborted; nothing was written. This means the download did not \
                 match what the registry expects, either because the file was corrupted in \
                 transit or because upstream replaced the release."
          .into(),
      ),
      DownloadError::Offline { .. } => {
        Some("Drop --offline, or install from a cached artifact.".into())
      }
      DownloadError::NoHttpClient { .. } => Some(
        "Luthier checks servers against the system's CA certificates and found none. \
                 Install your distribution's `ca-certificates` package, or point \
                 SSL_CERT_FILE at a CA bundle."
          .into(),
      ),
      _ => None,
    }
  }
}

// ----------------------------------------------------------------- archive --

/// Why an archive entry was refused.
///
/// Split out from the message so the security tests can assert on the precise
/// reason rather than on wording.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnsafeEntry {
  /// `../` or an absolute path: would write outside the extraction root.
  PathEscape,
  /// A `.` component, `//`, a NUL, a backslash or a drive prefix.
  MalformedPath,
  /// Symlinks are refused outright; a link is the classic way to redirect a
  /// later write outside the root.
  Symlink,
  /// A hard link naming something this archive has not already written.
  /// Such a link could alias a file outside the root; one that names an
  /// earlier entry is copied instead.
  HardLink,
  /// Device nodes, FIFOs and sockets have no business in a plugin archive.
  SpecialFile,
  /// The same name twice: the second write would clobber the first, and
  /// which one wins depends on extraction order.
  Duplicate,
  /// A parent component already exists as a symlink.
  SymlinkedParent,
  /// Its local header says something else than the archive's central
  /// directory: a reader going by one would install another archive than a
  /// reader going by the other.
  HeadersDisagree,
}

impl std::fmt::Display for UnsafeEntry {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.write_str(match self {
      UnsafeEntry::PathEscape => "it points outside the extraction directory",
      UnsafeEntry::MalformedPath => "its path is malformed",
      UnsafeEntry::Symlink => "it is a symbolic link",
      UnsafeEntry::HardLink => "it is a hard link to something this archive has not written",
      UnsafeEntry::SpecialFile => "it is not a regular file or directory",
      UnsafeEntry::Duplicate => "the archive contains that name more than once",
      UnsafeEntry::SymlinkedParent => "one of its parent directories is a symbolic link",
      UnsafeEntry::HeadersDisagree => {
        "its local header disagrees with the archive's central directory"
      }
    })
  }
}

#[derive(Debug, thiserror::Error)]
pub enum ArchiveError {
  #[error("refusing to extract {name:?} because {reason}")]
  Unsafe { name: String, reason: UnsafeEntry },

  #[error("archive format {0} is not supported by this build")]
  UnsupportedFormat(String),

  #[error("archive declares format {declared} but its contents look like {detected}")]
  FormatMismatch { declared: String, detected: String },

  #[error("archive contains more than {limit} entries")]
  TooManyEntries { limit: usize },

  #[error("archive expands to more than {limit} bytes")]
  TooLarge { limit: u64 },

  #[error("entry {name:?} expands to more than {limit} bytes")]
  EntryTooLarge { name: String, limit: u64 },

  #[error("archive is corrupt: {0}")]
  Corrupt(String),

  /// Well-formed, and compressed with a method this build has no decoder
  /// for. Not `Corrupt`: the download passed its checksum and the container
  /// parsed, and calling it damaged sends the user after a bad download.
  #[error("the archive is compressed with {method}, which this build cannot decode")]
  UnsupportedMethod { method: String },

  #[error("the archive does not contain {path:?}")]
  MissingEntry { path: String },

  #[error("{operation} failed for {path}: {source}")]
  Io {
    operation: &'static str,
    path: PathBuf,
    #[source]
    source: std::io::Error,
  },
}

impl ArchiveError {
  fn hint(&self) -> Option<String> {
    match self {
      ArchiveError::Unsafe { .. } => Some(
        "Downloaded archives are treated as untrusted. Nothing was written outside the \
                 temporary directory. Please report this package to the registry."
          .into(),
      ),
      ArchiveError::UnsupportedFormat(f) if f == "7z" => Some(
        "7z archives cannot be extracted yet, so packages that publish only 7z Linux \
                 binaries are not listed in the registry."
          .into(),
      ),
      ArchiveError::MissingEntry { .. } => Some(
        "The manifest's install rules do not match the archive's layout; the package \
                 needs updating in the registry."
          .into(),
      ),
      ArchiveError::UnsupportedMethod { .. } => Some(
        "The download matched its checksum, so nothing is wrong with it: Luthier has \
         no decoder for that method yet. Please report the package so it can be added."
          .into(),
      ),
      _ => None,
    }
  }
}

// ----------------------------------------------------------------- install --

#[derive(Debug, thiserror::Error)]
pub enum InstallError {
  #[error("no installer for format {0}")]
  NoInstaller(Format),

  #[error("{path} is not a valid {format} plugin: {reason}")]
  FailedValidation {
    format: Format,
    path: PathBuf,
    reason: String,
  },

  #[error("{path} already exists and was not installed by Luthier")]
  UnmanagedConflict { path: PathBuf, package: PackageId },

  #[error("{id} {version} is already installed")]
  AlreadyInstalled { id: PackageId, version: Version },

  /// The archive verified and extracted, and held nothing this build can
  /// install. Recording the package as installed with no files would hide
  /// that, so it is an error — the archive's `contains` and its contents
  /// disagree, which is upstream data to fix rather than something to
  /// work around here.
  #[error("{id} {version}: the archive contains no CLAP, VST3 or LV2 plugin to install")]
  NothingToInstall { id: PackageId, version: Version },

  /// Two entries of one archive would be installed under one name.
  #[error("the archive holds {name:?} twice, as {first} and as {second}")]
  SameDestination {
    name: String,
    first: String,
    second: String,
  },

  #[error("refusing to write to {path}, which is outside every managed directory")]
  OutsideManagedRoot { path: PathBuf },

  #[error("{operation} failed for {path}: {source}")]
  Io {
    operation: &'static str,
    path: PathBuf,
    #[source]
    source: std::io::Error,
  },

  #[error(
    "not enough room on the filesystem holding {path}: {required} bytes needed, {available} free"
  )]
  NotEnoughSpace {
    path: PathBuf,
    required: u64,
    available: u64,
  },

  /// Replacing the package would delete what someone changed or added in
  /// its files since it was installed.
  #[error("{id} has changed since it was installed: {}", changes.join("; "))]
  LocalChanges { id: PackageId, changes: Vec<String> },

  #[error("rolled back after a failure: {0}")]
  RolledBack(String),
}

impl InstallError {
  fn hint(&self) -> Option<String> {
    match self {
      InstallError::UnmanagedConflict { path, package } => Some(format!(
        "Luthier will not overwrite an installation it did not create.\n\
                 Remove or rename {} yourself and run `luthier install {package}` again.",
        path.display()
      )),
      InstallError::AlreadyInstalled { id, .. } => Some(format!(
        "Use `luthier remove {id}` first, or `luthier upgrade {id}`."
      )),
      InstallError::FailedValidation { .. } => Some(
        "The downloaded artifact does not contain what the manifest promised; the \
                 package needs updating in the registry."
          .into(),
      ),
      InstallError::LocalChanges { id, .. } => Some(format!(
        "Replacing it would delete those changes. Copy anything you want to keep \
                 somewhere else, then run `luthier install --force {id}`."
      )),
      InstallError::SameDestination { .. } => Some(
        "Nothing in the archive says which of the two is for this machine, so nothing was \
         installed. The package needs a manifest that names one."
          .into(),
      ),
      InstallError::NotEnoughSpace { .. } => Some(
        "The estimate allows for the archive, the extracted copy and the installed \
                 files existing at once. Free some space, or run `luthier cache clean`."
          .into(),
      ),
      _ => None,
    }
  }
}

// ---------------------------------------------------------------- resolver --

#[derive(Debug, thiserror::Error)]
pub enum ResolveError {
  #[error("package {id} not found in any configured registry")]
  NotFound {
    id: PackageId,
    /// IDs close enough to `id` to be what was meant
    /// (`PackageSource::similar`).
    did_you_mean: Vec<PackageId>,
  },

  #[error("no release of {id} satisfies {req}")]
  NoMatchingVersion { id: PackageId, req: VersionReq },

  #[error("{id} has no release for {target}")]
  NoReleaseForTarget { id: PackageId, target: Target },

  /// The formats chosen for a package are none of those it offers.
  #[error(
    "{id} is not offered in the formats chosen; it offers {}",
    offered.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ")
  )]
  NoChosenFormat {
    id: PackageId,
    offered: Vec<luthier_manifest::Format>,
  },

  #[error("{id} {version} has no artifact for {target}")]
  NoArtifactForTarget {
    id: PackageId,
    version: Version,
    target: Target,
  },

  /// The release publishes something for this target, and none of it is
  /// anything this build installs. Raised before the download, which is the
  /// point: the alternative is fetching a standalone program or a VST2 build
  /// in full and refusing it afterwards.
  #[error("{id} publishes nothing for {target} that this build can install")]
  NothingInstallable {
    id: PackageId,
    target: Target,
    /// What the artifact says it holds. Empty means it says nothing.
    declared: Vec<Format>,
  },

  #[error("dependency cycle: {}", .0.iter().map(|p| p.as_str()).collect::<Vec<_>>().join(" -> "))]
  Cycle(Vec<PackageId>),

  #[error(
        "cannot satisfy {id}: {} require incompatible versions",
        .requirers.iter().map(|(who, req)| format!("{who} needs {req}")).collect::<Vec<_>>().join(", ")
    )]
  Conflict {
    id: PackageId,
    requirers: Vec<(PackageId, VersionReq)>,
  },

  #[error("{id} is required but is not installed")]
  ExternalMissing {
    id: PackageId,
    provisioning_hint: Option<String>,
  },

  /// An imported environment file named a version the registry cannot
  /// supply. Falling back to another version would defeat the point of a
  /// pinned export, so this is fatal (§51).
  #[error("{id} {version} is not in the registry, so the exported set cannot be reproduced")]
  RequiredVersionMissing { id: PackageId, version: Version },

  #[error("{id} is pinned to {pinned} but {requirer} needs {req}")]
  PinConflict {
    id: PackageId,
    pinned: Version,
    requirer: PackageId,
    req: VersionReq,
  },

  /// A requirement an installed package held where it is cannot meet: one
  /// no source can supply any more, or one such a package needs (see
  /// `resolver::frozen`).
  #[error("{detail}")]
  KeptConflict {
    id: PackageId,
    /// Who needs what, and why it stays.
    detail: String,
  },

  /// A reinstall was asked of a package no published release can replace.
  #[error("{detail}")]
  NotReinstallable { id: PackageId, detail: String },

  /// The source lists the package only in summary, and its full
  /// description, which says what to download, could not be read.
  #[error("{id} is listed, but what installing it needs is not here: {reason}")]
  OnlyListed {
    id: PackageId,
    reason: String,
    /// Whether it was never read, so a run with the network may read it;
    /// false when it was, and holds nothing installable.
    unread: bool,
  },
}

impl ResolveError {
  fn exit_code(&self) -> ExitCode {
    match self {
      ResolveError::NotFound { .. } => ExitCode::PackageNotFound,
      _ => ExitCode::DependencyResolutionFailed,
    }
  }

  fn hint(&self) -> Option<String> {
    match self {
      ResolveError::NotFound { id, did_you_mean } => did_you_mean_hint(did_you_mean).or(Some(
        format!("Try `luthier search {id}` to find the right package ID."),
      )),
      ResolveError::ExternalMissing {
        provisioning_hint, ..
      } => provisioning_hint.clone().or(Some(
        "This package has no redistributable Linux binary, so Luthier can detect \
                     it but cannot install it."
          .into(),
      )),
      ResolveError::OnlyListed { unread: false, .. } => None,
      ResolveError::OnlyListed { unread: true, .. } => Some(
        "The Open Audio Stack registry lists packages in summary, and Luthier fetches a \
         package's own description when a command needs it. Run the command again with the \
         network available."
          .into(),
      ),
      ResolveError::NothingInstallable { declared, .. } => Some(match declared.as_slice() {
        [] => "Its metadata does not say what the archive holds, so the install rules \
               would have to be read out of it — and a release that says nothing is \
               usually a standalone program or a VST2 build. Neither is something this \
               manager installs; your distribution's package manager is the answer for \
               the first, and there is no second answer for VST2."
          .into(),
        other => format!(
          "It declares {}, and rules read out of an archive can only cover {}.",
          other
            .iter()
            .map(Format::to_string)
            .collect::<Vec<_>>()
            .join(", "),
          crate::install::derive::DERIVABLE_FORMATS
            .iter()
            .map(Format::to_string)
            .collect::<Vec<_>>()
            .join(", ")
        ),
      }),
      ResolveError::Cycle(_) => {
        Some("This is a registry bug; please report the packages involved.".into())
      }
      ResolveError::PinConflict { id, .. } => {
        Some(format!("Use `luthier unpin {id}` to lift the pin."))
      }
      ResolveError::KeptConflict { .. } => Some(
        "`luthier outdated` says what holds it, and removing that lets it move. If a \
         source could not be read, `luthier update` may be all it needs."
          .into(),
      ),
      ResolveError::NotReinstallable { id, .. } => Some(format!(
        "Its files stay as they are; `luthier verify {id}` says which differ. If a \
         source could not be read, `luthier update` may bring it back."
      )),
      ResolveError::RequiredVersionMissing { .. } => Some(
        "Run `luthier update`; if the version is genuinely gone, re-export from a \
                 machine that still has it, or import with a `--loose` file."
          .into(),
      ),
      _ => None,
    }
  }
}

// ------------------------------------------------------------------- state --

#[derive(Debug, thiserror::Error)]
pub enum StateError {
  #[error("installation state at {path} is unreadable: {reason}")]
  Corrupt { path: PathBuf, reason: String },

  #[error(
    "the installation state at {path} was written by a newer Luthier (state v{found}; this one \
     reads up to v{supported})"
  )]
  Newer {
    path: PathBuf,
    found: u32,
    supported: u32,
  },

  #[error("another Luthier process is already running")]
  Locked,

  /// An exported environment file could not be read or used.
  #[error("{source_name}: {reason}")]
  EnvFile { source_name: String, reason: String },

  #[error("{id} is not installed")]
  NotInstalled { id: PackageId },

  #[error(
        "{id} is required by {}",
        .dependents.iter().map(|d| d.as_str()).collect::<Vec<_>>().join(", ")
    )]
  StillRequired {
    id: PackageId,
    dependents: Vec<PackageId>,
  },

  /// `autoremove` listed it, and by the time the user answered it was
  /// needed again, or had been asked for by name.
  #[error("{id} is no longer unneeded: it changed after `autoremove` listed it")]
  NoLongerUnneeded { id: PackageId },

  #[error("{operation} failed for {path}: {source}")]
  Io {
    operation: &'static str,
    path: PathBuf,
    #[source]
    source: std::io::Error,
  },
}

impl StateError {
  fn hint(&self) -> Option<String> {
    match self {
      StateError::Corrupt { path, .. } => Some(format!(
        "A previous copy may be available at {}.bak.",
        path.display()
      )),
      StateError::Newer { .. } => {
        Some("The file is fine. Update Luthier (`luthier upgrade --self`) to use it.".into())
      }
      StateError::Locked => {
        // Not "remove the lock file": the lock is the file's, released when
        // its holder exits, so a lock file left behind holds nothing, and
        // removing a held one lets a second process write beside the first.
        Some(
          "Wait for it to finish. If the Home Manager module is applying your declaration, \
           `journalctl --user -u luthier -f` follows it."
            .into(),
        )
      }
      StateError::StillRequired { dependents, .. } => Some(format!(
        "Remove {} first, or keep this package.",
        dependents
          .iter()
          .map(|d| d.as_str())
          .collect::<Vec<_>>()
          .join(" and ")
      )),
      StateError::NotInstalled { .. } => {
        Some("Run `luthier list` to see what is installed.".into())
      }
      StateError::NoLongerUnneeded { .. } => Some(
        "Nothing was removed. Run `luthier autoremove` again to see what it removes now.".into(),
      ),
      StateError::EnvFile { .. } => Some(
        "Environment files are written by `luthier env export`; see docs/ENVIRONMENTS.md \
                 for the format."
          .into(),
      ),
      StateError::Io { .. } => None,
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn exit_codes_match_the_documented_table() {
    let id = PackageId::new("surge-xt").unwrap();
    let cases: Vec<(Error, ExitCode)> = vec![
      (
        RegistryError::PackageNotFound {
          id: "x".into(),
          registry: "r".into(),
          did_you_mean: Vec::new(),
        }
        .into(),
        ExitCode::PackageNotFound,
      ),
      (
        ResolveError::NotFound {
          id: id.clone(),
          did_you_mean: Vec::new(),
        }
        .into(),
        ExitCode::PackageNotFound,
      ),
      (
        DownloadError::ChecksumMismatch {
          url: "u".into(),
          expected: Sha256Hash::from_bytes([0; 32]),
          actual: Sha256Hash::from_bytes([1; 32]),
        }
        .into(),
        ExitCode::VerificationFailed,
      ),
      (
        ArchiveError::Unsafe {
          name: "../x".into(),
          reason: UnsafeEntry::PathEscape,
        }
        .into(),
        ExitCode::InstallationFailed,
      ),
      (
        InstallError::NoInstaller(Format::Lv2).into(),
        ExitCode::InstallationFailed,
      ),
      (
        ResolveError::Cycle(vec![id]).into(),
        ExitCode::DependencyResolutionFailed,
      ),
      (
        Error::InvalidArgument("bad".into()),
        ExitCode::InvalidArguments,
      ),
      (
        Error::VerificationFailed {
          failed: 1,
          total: 2,
        },
        ExitCode::VerificationFailed,
      ),
      (
        StateError::StillRequired {
          id: PackageId::new("sfizz").unwrap(),
          dependents: vec![PackageId::new("vsco2").unwrap()],
        }
        .into(),
        ExitCode::DependencyResolutionFailed,
      ),
      (
        SelfUpdateError::NoDigest { name: "x".into() }.into(),
        ExitCode::VerificationFailed,
      ),
      (
        SelfUpdateError::ChangedBeforeInstall { path: "x".into() }.into(),
        ExitCode::VerificationFailed,
      ),
      (
        SelfUpdateError::NotRunnable("x".into()).into(),
        ExitCode::InstallationFailed,
      ),
      (
        SelfUpdateError::CommandFailed {
          command: "apt-get".into(),
          code: Some(100),
        }
        .into(),
        ExitCode::InstallationFailed,
      ),
      (
        SelfUpdateError::OutsideRoot {
          binary: "/usr/local/bin/luthier".into(),
          root: "/tmp/r".into(),
        }
        .into(),
        ExitCode::InvalidArguments,
      ),
    ];
    for (error, expected) in cases {
      assert_eq!(error.exit_code(), expected, "wrong code for {error}");
    }
  }

  #[test]
  fn a_404_explains_what_it_probably_means() {
    let error: Error = DownloadError::HttpStatus {
      url: "https://x.invalid/a.tar.gz".into(),
      status: 404,
    }
    .into();
    let text = error.to_string();
    assert!(text.contains("https://x.invalid/a.tar.gz"), "{text}");
    assert!(text.contains("HTTP 404"), "{text}");
    assert!(error.hint().unwrap().contains("moved or withdrawn"));
  }

  #[test]
  fn a_checksum_mismatch_shows_both_digests() {
    let expected = Sha256Hash::from_bytes([0xab; 32]);
    let actual = Sha256Hash::from_bytes([0xcd; 32]);
    let error: Error = DownloadError::ChecksumMismatch {
      url: "u".into(),
      expected,
      actual,
    }
    .into();
    let text = error.to_string();
    assert!(text.contains(&expected.to_string()), "{text}");
    assert!(text.contains(&actual.to_string()), "{text}");
    assert!(error.hint().unwrap().contains("nothing was written"));
  }

  #[test]
  fn refusing_to_clobber_an_unmanaged_plugin_says_what_to_do() {
    let error: Error = InstallError::UnmanagedConflict {
      path: "/home/u/.clap/Surge XT.clap".into(),
      package: PackageId::new("surge-xt").unwrap(),
    }
    .into();
    let hint = error.hint().unwrap();
    assert!(hint.contains("will not overwrite"), "{hint}");
    assert!(hint.contains("luthier install surge-xt"), "{hint}");
  }

  #[test]
  fn only_a_full_or_read_only_disk_stops_keep_going() {
    use std::io::{Error as IoError, ErrorKind};
    let full = || IoError::from(ErrorKind::StorageFull);
    let id = PackageId::new("kit").unwrap();
    let version = Version::new(1, 0, 0);
    let every_package: Vec<Error> = vec![
      Error::io("write", "/x", full()),
      Error::io("write", "/x", IoError::from(ErrorKind::ReadOnlyFilesystem)),
      // Not one of the variants it once listed by hand.
      StateError::Io {
        operation: "write",
        path: "/x".into(),
        source: IoError::from(ErrorKind::QuotaExceeded),
      }
      .into(),
      InstallError::NotEnoughSpace {
        path: "/x".into(),
        required: 2,
        available: 1,
      }
      .into(),
      Error::PackageArchive {
        id: id.clone(),
        version: version.clone(),
        error: Box::new(ArchiveError::Io {
          operation: "write",
          path: "/x".into(),
          source: full(),
        }),
      },
    ];
    for error in &every_package {
      assert!(error.affects_every_package(), "{error}");
    }
    let this_package: Vec<Error> = vec![
      Error::io("read", "/x", IoError::from(ErrorKind::NotFound)),
      DownloadError::Transport {
        url: "u".into(),
        reason: "r".into(),
      }
      .into(),
      Error::PackageArchive {
        id,
        version,
        error: Box::new(ArchiveError::Corrupt("x".into())),
      },
    ];
    for error in &this_package {
      assert!(!error.affects_every_package(), "{error}");
    }
  }
}
