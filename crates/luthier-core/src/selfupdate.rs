//! Luthier updating itself: `luthier upgrade --self`, and the desktop app
//! replacing its own AppImage.
//!
//! A release publishes, for each architecture, the tarball the install script
//! and a hand install put in place, and a .deb and an .rpm of the same files;
//! and the desktop app as a .deb, an .rpm and an AppImage. An update goes the
//! way the running binary came: a standalone binary is replaced where it is,
//! with the man page and completions the install script put beside it, and
//! so is an AppImage; a packaged one is handed to its package manager, so the
//! package database stays right; one in the Nix store, in a directory some
//! other package manager owns, or built from source, is left to whatever put
//! it there.
//!
//! What is downloaded is checked against the SHA-256 GitHub publishes for each
//! release asset, through the same [`Downloader`] as every artifact, so nothing
//! unverified is unpacked or installed (§28), and the tarball is opened by the
//! one extraction policy like any other.

use crate::archive::{self, ExtractLimits};
use crate::download::{Downloader, Progress};
use crate::error::{Error, Result, SelfUpdateError};
use crate::fsutil;
use luthier_manifest::{ArchiveFormat, Sha256Hash};
use semver::Version;
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use url::Url;

/// Where the latest release is described: GitHub's API, whose answer carries
/// each asset's SHA-256.
pub const RELEASES_API: &str = "https://api.github.com/repos/savashn/luthier/releases/latest";

/// The most GitHub's description of a release may be. A few dozen kilobytes
/// in practice, release notes included.
pub const RELEASE_DESCRIPTION_LIMIT: u64 = 1024 * 1024;

/// How long the new binary gets to print its version before it is taken not
/// to run here.
const VERSION_CHECK_TIMEOUT: Duration = Duration::from_secs(10);

/// The version of this build. Every crate in the workspace carries the same.
pub fn this_version() -> Version {
  Version::parse(env!("CARGO_PKG_VERSION")).expect("the workspace version is semver")
}

/// Which of Luthier's two programs is running. What a release offers to
/// update it with, and what its package is called, depend on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Program {
  /// `luthier`, published as a tarball, a .deb and an .rpm.
  #[default]
  CommandLine,
  /// `luthier-desktop`, published as a .deb, an .rpm and an AppImage.
  DesktopApp,
}

impl Program {
  /// Its name: the binary's, its .deb's and .rpm's, and the first word of
  /// what `--version` prints.
  pub fn name(self) -> &'static str {
    match self {
      Program::CommandLine => "luthier",
      Program::DesktopApp => "luthier-desktop",
    }
  }
}

/// The running executable as the kernel names it, links resolved, so an
/// update replaces the file itself rather than a link to it.
pub fn running_binary() -> Result<PathBuf> {
  std::env::current_exe().map_err(|e| Error::io("find the running binary", "/proc/self/exe", e))
}

/// The latest published release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Release {
  pub version: Version,
  pub assets: Vec<Asset>,
}

/// One file a release publishes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Asset {
  pub name: String,
  pub url: Url,
  pub size: u64,
  /// `None` when GitHub publishes no digest for it, which makes it unusable
  /// here: there would be nothing to check the download against.
  pub sha256: Option<Sha256Hash>,
}

#[derive(Deserialize)]
struct ApiRelease {
  tag_name: String,
  assets: Vec<ApiAsset>,
}

#[derive(Deserialize)]
struct ApiAsset {
  name: String,
  browser_download_url: String,
  size: u64,
  #[serde(default)]
  digest: Option<String>,
}

/// Reads GitHub's description of a release.
pub fn parse_release(json: &[u8]) -> Result<Release> {
  let malformed = |reason: String| Error::SelfUpdate(SelfUpdateError::Malformed(reason));
  let api: ApiRelease = serde_json::from_slice(json).map_err(|e| malformed(e.to_string()))?;
  let raw = api.tag_name.strip_prefix('v').unwrap_or(&api.tag_name);
  let version = Version::parse(raw).map_err(|e| malformed(format!("tag {}: {e}", api.tag_name)))?;
  let assets = api
    .assets
    .into_iter()
    .map(|asset| {
      let url = Url::parse(&asset.browser_download_url)
        .map_err(|e| malformed(format!("{}: {e}", asset.browser_download_url)))?;
      let sha256 = match asset
        .digest
        .as_deref()
        .and_then(|d| d.strip_prefix("sha256:"))
      {
        Some(hex) => {
          Some(Sha256Hash::parse(hex).map_err(|e| malformed(format!("{}: {e}", asset.name)))?)
        }
        None => None,
      };
      Ok(Asset {
        name: asset.name,
        url,
        size: asset.size,
        sha256,
      })
    })
    .collect::<Result<Vec<_>>>()?;
  Ok(Release { version, assets })
}

/// A release newer than the running build, for the line after `update` and
/// `outdated`, and the desktop app's notice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NewerLuthier {
  pub current: Version,
  pub latest: Version,
  /// What installs it here.
  pub updated_by: UpdatedBy,
}

/// What updates an installation to a newer release.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum UpdatedBy {
  /// `luthier upgrade --self`, at a terminal, where sudo can ask for the
  /// password a .deb or .rpm needs. A packaged desktop app moves with the
  /// command line it depends on.
  UpgradeSelf,
  /// The desktop app, from its window: it replaces its own AppImage.
  DesktopApp,
  /// Whatever installed it: Nix, another package manager, or a build from
  /// source.
  WhatInstalledIt,
}

/// How the running binary was installed, which decides how it is updated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum Installation {
  /// The command line, by the install script or by hand: replaced where it
  /// is.
  Standalone { binary: PathBuf },
  /// From the .deb: updated through apt.
  Deb,
  /// From the .rpm: updated through dnf, or zypper on openSUSE.
  Rpm,
  /// The desktop app's AppImage, which the user downloaded and keeps where
  /// they like, as a standalone binary: replaced where it is.
  AppImage { image: PathBuf },
  /// In the Nix store, which is read-only: updated through Nix.
  Nix,
  /// In a directory a package manager owns, by one other than dpkg and rpm:
  /// pacman from the AUR, Homebrew, another distribution's. Replacing its
  /// file would leave that package manager's records wrong.
  ForeignPackage { binary: PathBuf },
  /// A build no release publishes: the desktop app outside any package or
  /// AppImage, built from source or copied by hand, or either program in an
  /// AppImage someone else made. Nothing a release holds can replace it.
  Unpublished { binary: PathBuf },
}

impl Installation {
  /// Works out how `binary`, the running executable of `program`, was
  /// installed: from where it is, whether dpkg or rpm lists it as one of
  /// their files, and whether an AppImage's runtime started it.
  pub fn of(binary: &Path, program: Program) -> Self {
    let name = program.name();
    let deb_listed = std::fs::read_to_string(format!("/var/lib/dpkg/info/{name}.list"))
      .is_ok_and(|list| list.lines().any(|line| Path::new(line) == binary));
    // Only a binary under /usr can be the .rpm's; asking rpm costs a process.
    // By name: a distribution's own package of it is not ours to replace.
    let rpm_owned = binary.starts_with("/usr")
      && std::process::Command::new("rpm")
        .args(["-qf", "--queryformat", "%{NAME}\n"])
        .arg(binary)
        .stderr(std::process::Stdio::null())
        .output()
        .is_ok_and(|output| {
          output.status.success() && String::from_utf8_lossy(&output.stdout).trim() == name
        });
    let appimage = appimage_holding(
      binary,
      std::env::var_os("APPDIR").as_deref(),
      std::env::var_os("APPIMAGE").as_deref(),
    );
    classify(binary, program, appimage, deb_listed, rpm_owned)
  }

  /// What updates an installation like this one.
  pub fn updated_by(&self) -> UpdatedBy {
    match self {
      Installation::Standalone { .. } | Installation::Deb | Installation::Rpm => {
        UpdatedBy::UpgradeSelf
      }
      Installation::AppImage { .. } => UpdatedBy::DesktopApp,
      Installation::Nix
      | Installation::ForeignPackage { .. }
      | Installation::Unpublished { .. } => UpdatedBy::WhatInstalledIt,
    }
  }

  /// The file an update replaces where it is, for an installation whose
  /// file is the user's own rather than a package manager's.
  pub fn replaced_in_place(&self) -> Option<&Path> {
    match self {
      Installation::Standalone { binary } => Some(binary),
      Installation::AppImage { image } => Some(image),
      _ => None,
    }
  }
}

/// The AppImage `binary` runs from, if an AppImage's runtime started it: the
/// runtime mounts the image, or unpacks it without FUSE, at `APPDIR`, and
/// names the file in `APPIMAGE`. Whatever the app starts inherits both, so
/// the binary must be inside `APPDIR` too, or every program run from a
/// terminal that an AppImage opened would take itself for that AppImage.
fn appimage_holding(
  binary: &Path,
  appdir: Option<&OsStr>,
  appimage: Option<&OsStr>,
) -> Option<PathBuf> {
  let appdir = Path::new(appdir?);
  let image = Path::new(appimage?);
  // Not absolute is not the runtime's; an empty APPDIR would hold anything.
  (appdir.is_absolute() && image.is_absolute() && binary.starts_with(appdir))
    .then(|| image.to_path_buf())
}

fn classify(
  binary: &Path,
  program: Program,
  appimage: Option<PathBuf>,
  deb_listed: bool,
  rpm_owned: bool,
) -> Installation {
  if let Some(image) = appimage {
    // The AppImage a release publishes holds the desktop app alone: one
    // around the command line was made by someone else.
    return match program {
      Program::DesktopApp => Installation::AppImage { image },
      Program::CommandLine => Installation::Unpublished { binary: image },
    };
  }
  if binary.starts_with("/nix/store") {
    Installation::Nix
  } else if deb_listed {
    Installation::Deb
  } else if rpm_owned {
    Installation::Rpm
  } else if owned_by_a_package_manager(binary) {
    Installation::ForeignPackage {
      binary: binary.to_path_buf(),
    }
  } else {
    let binary = binary.to_path_buf();
    match program {
      Program::CommandLine => Installation::Standalone { binary },
      // No release publishes the desktop app on its own: the tarball holds
      // the command line alone.
      Program::DesktopApp => Installation::Unpublished { binary },
    }
  }
}

/// `/usr` and the `/bin` and `/sbin` merged into it belong to the system's
/// package manager; `/usr/local` is the administrator's, and where the install
/// script puts a system-wide Luthier. Guix keeps its packages in a read-only
/// store as Nix does, and Homebrew in a `Cellar`, which the running binary's
/// resolved path goes through.
fn owned_by_a_package_manager(binary: &Path) -> bool {
  let system = ["/usr", "/bin", "/sbin", "/gnu/store"]
    .iter()
    .any(|dir| binary.starts_with(dir))
    && !binary.starts_with("/usr/local");
  system || binary.components().any(|part| part.as_os_str() == "Cellar")
}

/// A file a standalone update replaces: `from` inside the release tarball's
/// top directory, or for an AppImage the download itself, under its
/// published name, written over `path`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Replacement {
  pub from: String,
  pub path: PathBuf,
}

/// The machine the plan is made for, beyond the binary's place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Host {
  /// As `std::env::consts::ARCH` and the release assets spell it.
  pub arch: String,
  /// Whether the process runs as root, which the package managers need.
  pub is_root: bool,
  /// Whether `dnf` is on PATH; an .rpm goes to zypper otherwise.
  pub has_dnf: bool,
  /// Whether `sudo` is on PATH, which a package install needs unless root.
  pub has_sudo: bool,
  /// Whether the desktop app's package, `luthier-desktop`, is installed beside the
  /// command line's. It depends on exactly the same version, so it moves
  /// with it: updating one alone would have apt or dnf remove the other.
  pub desktop_app: bool,
}

impl Host {
  pub fn this_machine() -> Self {
    Self {
      arch: std::env::consts::ARCH.to_string(),
      is_root: rustix::process::geteuid().is_root(),
      has_dnf: on_path("dnf"),
      has_sudo: on_path("sudo"),
      desktop_app: std::path::Path::new("/var/lib/dpkg/info/luthier-desktop.list").is_file()
        || (on_path("rpm")
          && std::process::Command::new("rpm")
            .args(["-q", "luthier-desktop"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())),
    }
  }
}

fn on_path(program: &str) -> bool {
  std::env::var_os("PATH")
    .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(program).is_file()))
}

/// How a downloaded package is installed: by the package manager, as root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PackageInstall {
  /// Through sudo, because the process is not root.
  pub sudo: bool,
  /// The package manager's command; the package's file goes after it.
  pub manager: Vec<String>,
}

impl PackageInstall {
  /// As someone would type it, for showing.
  pub fn command_line(&self, file: &str) -> String {
    match self.sudo {
      true => format!("sudo {}", self.manager_line(file)),
      false => self.manager_line(file),
    }
  }

  /// The package manager's part of [`PackageInstall::command_line`], which
  /// root runs on its own copy of `file`.
  pub fn manager_line(&self, file: &str) -> String {
    self
      .manager
      .iter()
      .map(String::as_str)
      .chain([file])
      .collect::<Vec<_>>()
      .join(" ")
  }
}

/// What `luthier upgrade --self` will do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SelfUpdatePlan {
  pub current: Version,
  pub latest: Version,
  pub installation: Installation,
  /// The file it downloads; `None` when this is already the latest release.
  pub asset: Option<Asset>,
  /// For a standalone binary, every file it replaces, the binary first: the
  /// man page and completions the install script put beside it, where they
  /// are. For an AppImage, the image alone.
  pub replaces: Vec<Replacement>,
  /// For a packaged binary, how the download is installed.
  pub package: Option<PackageInstall>,
  /// The desktop app's package, installed in the same command, when it is
  /// installed beside a packaged command line.
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub also: Vec<Asset>,
}

impl SelfUpdatePlan {
  pub fn is_current(&self) -> bool {
    self.latest <= self.current
  }
}

/// Plans an update from `current` to `release` for a binary installed the way
/// `installation` says, on `host`. Refuses up front what could not be carried
/// out, before anything is downloaded.
pub fn plan(
  release: &Release,
  current: &Version,
  installation: Installation,
  host: &Host,
) -> Result<SelfUpdatePlan> {
  let mut plan = SelfUpdatePlan {
    current: current.clone(),
    latest: release.version.clone(),
    installation,
    asset: None,
    replaces: Vec::new(),
    package: None,
    also: Vec::new(),
  };
  if plan.is_current() {
    return Ok(plan);
  }

  let name = match &plan.installation {
    Installation::Nix => {
      return Err(Error::SelfUpdate(SelfUpdateError::InstalledByNix {
        latest: release.version.to_string(),
      }));
    }
    Installation::ForeignPackage { binary } => {
      return Err(Error::SelfUpdate(
        SelfUpdateError::InstalledByPackageManager {
          binary: binary.clone(),
        },
      ));
    }
    Installation::Unpublished { binary } => {
      return Err(Error::SelfUpdate(SelfUpdateError::Unpublished {
        binary: binary.clone(),
      }));
    }
    Installation::Standalone { .. } => format!("luthier-{}-linux.tar.gz", host.arch),
    Installation::AppImage { .. } => format!("luthier-desktop-{}-linux.AppImage", host.arch),
    Installation::Deb => format!("luthier-{}-linux.deb", host.arch),
    Installation::Rpm => format!("luthier-{}-linux.rpm", host.arch),
  };
  let asset = release
    .assets
    .iter()
    .find(|asset| asset.name == name)
    .ok_or_else(|| {
      Error::SelfUpdate(SelfUpdateError::NoAsset {
        name: name.clone(),
        version: release.version.to_string(),
      })
    })?;
  if asset.sha256.is_none() {
    return Err(Error::SelfUpdate(SelfUpdateError::NoDigest { name }));
  }

  match &plan.installation {
    Installation::Standalone { binary } => plan.replaces = replacements(binary),
    Installation::AppImage { image } => {
      plan.replaces = vec![Replacement {
        from: name.clone(),
        path: image.clone(),
      }];
    }
    Installation::Deb => {
      plan.package = Some(PackageInstall {
        sudo: !host.is_root,
        manager: vec!["apt-get".into(), "install".into(), "-y".into()],
      });
    }
    Installation::Rpm => {
      plan.package = Some(PackageInstall {
        sudo: !host.is_root,
        manager: if host.has_dnf {
          vec!["dnf".into(), "install".into(), "-y".into()]
        } else {
          // The .rpm carries no signature; what vouches for it is the
          // SHA-256 it is checked against before this runs.
          vec![
            "zypper".into(),
            "--non-interactive".into(),
            "install".into(),
            "--allow-unsigned-rpm".into(),
          ]
        },
      });
    }
    Installation::Nix | Installation::ForeignPackage { .. } | Installation::Unpublished { .. } => {
      unreachable!("refused above")
    }
  }
  // Each file is renamed into place, which takes its directory.
  for replacement in &plan.replaces {
    let dir = replacement.path.parent().unwrap_or(Path::new("/"));
    if rustix::fs::access(dir, rustix::fs::Access::WRITE_OK).is_err() {
      return Err(Error::SelfUpdate(SelfUpdateError::NotWritable {
        dir: dir.to_path_buf(),
      }));
    }
  }
  if plan.package.as_ref().is_some_and(|p| p.sudo) && !host.has_sudo {
    return Err(Error::SelfUpdate(SelfUpdateError::CouldNotRun {
      program: "sudo".into(),
      reason: "it is not on PATH".into(),
    }));
  }
  if host.desktop_app {
    let extension = match &plan.installation {
      Installation::Deb => Some("deb"),
      Installation::Rpm => Some("rpm"),
      _ => None,
    };
    if let Some(extension) = extension {
      let name = format!("luthier-desktop-{}-linux.{extension}", host.arch);
      let app = release
        .assets
        .iter()
        .find(|asset| asset.name == name)
        .ok_or_else(|| {
          Error::SelfUpdate(SelfUpdateError::NoAsset {
            name: name.clone(),
            version: release.version.to_string(),
          })
        })?;
      if app.sha256.is_none() {
        return Err(Error::SelfUpdate(SelfUpdateError::NoDigest { name }));
      }
      plan.also.push(app.clone());
    }
  }
  plan.asset = Some(asset.clone());
  Ok(plan)
}

/// The binary, then the man page and completions where the install script
/// puts them under the binary's prefix — each only if it is there, so a
/// binary put somewhere by hand is replaced alone.
fn replacements(binary: &Path) -> Vec<Replacement> {
  let mut replaces = vec![Replacement {
    from: "luthier".into(),
    path: binary.to_path_buf(),
  }];
  let prefix = binary
    .parent()
    .filter(|dir| dir.file_name().is_some_and(|name| name == "bin"))
    .and_then(Path::parent);
  if let Some(prefix) = prefix {
    for (from, path) in [
      ("luthier.1", "share/man/man1/luthier.1"),
      (
        "completions/luthier.bash",
        "share/bash-completion/completions/luthier",
      ),
      (
        "completions/luthier.zsh",
        "share/zsh/site-functions/_luthier",
      ),
      (
        "completions/luthier.fish",
        "share/fish/vendor_completions.d/luthier.fish",
      ),
    ] {
      let path = prefix.join(path);
      if path.is_file() {
        replaces.push(Replacement {
          from: from.into(),
          path,
        });
      }
    }
  }
  replaces
}

/// Carries `plan` out: downloads and verifies its asset into `downloader`'s
/// directory, then either puts the files it names in place or has the
/// package manager install it. `work_dir` is scratch space for unpacking.
pub async fn apply(
  plan: &SelfUpdatePlan,
  downloader: &Downloader,
  work_dir: &Path,
  progress: &mut dyn Progress,
) -> Result<()> {
  let Some(asset) = &plan.asset else {
    return Ok(());
  };
  let sha256 = asset
    .sha256
    .as_ref()
    .expect("a plan only holds an asset with a digest");
  let fetched = downloader
    .fetch(&asset.url, sha256, Some(asset.size), progress)
    .await?;

  if let Some(package) = &plan.package {
    // The desktop app's package too, verified the same way, so one
    // command moves both and neither is left depending on the other's
    // old version.
    let mut files = vec![(fetched.path.clone(), *sha256, asset.name.clone())];
    for app in &plan.also {
      let digest = app
        .sha256
        .as_ref()
        .expect("a plan only holds an asset with a digest");
      let got = downloader
        .fetch(&app.url, digest, Some(app.size), progress)
        .await?;
      files.push((got.path, *digest, app.name.clone()));
    }
    return install_package(package, &files);
  }
  if let Installation::AppImage { .. } = plan.installation {
    // The download is the image itself.
    return put_in_place(plan, std::slice::from_ref(&fetched.path));
  }

  let unpacked = work_dir.join("unpacked");
  fsutil::remove_any(&unpacked)?;
  fsutil::ensure_dir(&unpacked)?;
  archive::unpack(
    &fetched.path,
    &ArchiveFormat::TarGz,
    &asset.name,
    &unpacked,
    ExtractLimits::for_download(asset.size),
  )?;
  let top = single_directory(&unpacked)
    .ok_or_else(|| Error::SelfUpdate(SelfUpdateError::BadTarball(asset.name.clone())))?;
  let sources: Vec<PathBuf> = plan
    .replaces
    .iter()
    .map(|replacement| top.join(&replacement.from))
    .collect();
  if !sources.iter().all(|source| source.is_file()) {
    return Err(Error::SelfUpdate(SelfUpdateError::BadTarball(
      asset.name.clone(),
    )));
  }
  put_in_place(plan, &sources)?;
  fsutil::remove_any(&unpacked)
}

/// The one directory a release tarball unpacks to.
fn single_directory(dir: &Path) -> Option<PathBuf> {
  let mut entries = std::fs::read_dir(dir).ok()?.filter_map(|e| e.ok());
  let first = entries.next()?.path();
  (entries.next().is_none() && first.is_dir()).then_some(first)
}

/// Copies each of `sources` beside the file of `plan.replaces` it stands
/// for, tries the new program there, then renames them all over the old
/// ones.
///
/// Beside, so each rename stays within one filesystem and is atomic: a reader
/// sees the old file or the new one, and a running binary replaced this way
/// keeps running. And the new binary is tried where it will run, not in the
/// cache, which may be on a disk mounted `noexec`.
fn put_in_place(plan: &SelfUpdatePlan, sources: &[PathBuf]) -> Result<()> {
  let mut staged = Staged(Vec::new());
  for (index, (replacement, source)) in plan.replaces.iter().zip(sources).enumerate() {
    // The program comes first, and is the one file that runs.
    let mode = if index == 0 { 0o755 } else { 0o644 };
    let path = stage(source, &replacement.path, mode)?;
    staged.0.push((path, replacement.path.clone()));
  }
  let (binary, _) = staged.0.first().expect("a plan replaces the binary first");
  check_runs(
    binary,
    &VersionCheck::of(&plan.installation),
    &plan.latest,
    VERSION_CHECK_TIMEOUT,
  )?;

  // The binary last: if a rename fails part-way, what is left is the old
  // Luthier with some new documentation, rather than a new one that says it
  // failed to update.
  for (from, to) in staged.0.iter().rev() {
    std::fs::rename(from, to).map_err(|e| Error::io("replace", to, e))?;
    if let Some(dir) = to.parent()
      && let Ok(dir) = std::fs::File::open(dir)
    {
      // Best effort: not every filesystem supports syncing a directory.
      let _ = dir.sync_all();
    }
  }
  staged.0.clear();
  Ok(())
}

/// Staged copies not renamed into place yet, removed if the update stops
/// before they are.
struct Staged(Vec<(PathBuf, PathBuf)>);

impl Drop for Staged {
  fn drop(&mut self) {
    for (staged, _) in &self.0 {
      let _ = std::fs::remove_file(staged);
    }
  }
}

/// Copies `source` to a hidden name beside `destination`, with `mode`,
/// flushed to disk.
fn stage(source: &Path, destination: &Path, mode: u32) -> Result<PathBuf> {
  use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
  let name = destination
    .file_name()
    .map(|n| n.to_string_lossy().into_owned())
    .unwrap_or_default();
  let staged = destination.with_file_name(format!(".{name}.luthier-update"));
  // Left by an update that was interrupted.
  let _ = std::fs::remove_file(&staged);

  let mut from = std::fs::File::open(source).map_err(|e| Error::io("open", source, e))?;
  let mut to = std::fs::OpenOptions::new()
    .write(true)
    .create_new(true)
    .mode(mode)
    .open(&staged)
    .map_err(|e| Error::io("create", &staged, e))?;
  let copied = std::io::copy(&mut from, &mut to)
    .and_then(|_| to.set_permissions(std::fs::Permissions::from_mode(mode)))
    .and_then(|()| to.sync_all());
  if let Err(e) = copied {
    let _ = std::fs::remove_file(&staged);
    return Err(Error::io("write", &staged, e));
  }
  Ok(staged)
}

/// How a new program is asked its version before it replaces the old one.
struct VersionCheck {
  /// The name its answer starts with.
  program: &'static str,
  args: &'static [&'static str],
  /// Whether it unpacks itself under `$TMPDIR` to answer.
  unpacks: bool,
}

impl VersionCheck {
  /// An AppImage is unpacked by its own runtime rather than mounted, so the
  /// check needs no FUSE, as the release workflow runs it.
  fn of(installation: &Installation) -> Self {
    match installation {
      Installation::AppImage { .. } => Self {
        program: Program::DesktopApp.name(),
        args: &["--appimage-extract-and-run", "--version"],
        unpacks: true,
      },
      _ => Self {
        program: Program::CommandLine.name(),
        args: &["--version"],
        unpacks: false,
      },
    }
  }
}

/// A directory only this user can enter, made afresh, and removed with
/// everything in it when dropped.
struct PrivateDir(PathBuf);

impl PrivateDir {
  /// Beside `file`, named after it. One left at that name by a check that
  /// was cut short is removed first; one that appears in between makes this
  /// fail rather than be used.
  fn beside(file: &Path) -> Result<Self> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let name = file
      .file_name()
      .map(|n| n.to_string_lossy().into_owned())
      .unwrap_or_default();
    let path = file.with_file_name(format!("{name}.tmp"));
    fsutil::remove_any(&path)?;
    std::fs::DirBuilder::new()
      .mode(0o700)
      .create(&path)
      .map_err(|e| Error::io("create", &path, e))?;
    // The umask only takes bits away, and could take this user's own.
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
      .map_err(|e| Error::io("set permissions on", &path, e))?;
    Ok(Self(path))
  }
}

impl Drop for PrivateDir {
  fn drop(&mut self) {
    let _ = std::fs::remove_dir_all(&self.0);
  }
}

/// Runs the new binary once before it replaces this one: a build for another
/// architecture, one that reports another version, or one that does not
/// answer in `timeout` goes no further.
fn check_runs(
  binary: &Path,
  check: &VersionCheck,
  expected: &Version,
  timeout: Duration,
) -> Result<()> {
  use std::io::Read;
  let not_runnable = |reason: String| Error::SelfUpdate(SelfUpdateError::NotRunnable(reason));
  let asked = format!("{} {}", check.program, check.args.join(" "));
  let expected = format!("{} {expected}", check.program);
  // An AppImage's runtime unpacks it into `$TMPDIR/appimage_extracted_<MD5
  // of the image>`, using that directory whoever made it and skipping any
  // file in it whose size matches, then runs the AppRun there. The image is
  // the published release, so its MD5 is anyone's to work out: in a /tmp
  // other users share, one of them could have left an AppRun of their own
  // there for this release, and it would run as this user. So it unpacks
  // into a directory of its own, made now, beside the image, where it is
  // about to run anyway, which a /tmp mounted noexec would not allow.
  let unpack_in = if check.unpacks {
    Some(PrivateDir::beside(binary)?)
  } else {
    None
  };
  let spawn = || {
    let mut command = std::process::Command::new(binary);
    command
      .args(check.args)
      .stdin(std::process::Stdio::null())
      .stdout(std::process::Stdio::piped())
      .stderr(std::process::Stdio::null());
    if let Some(dir) = &unpack_in {
      command.env("TMPDIR", &dir.0);
    }
    command.spawn()
  };
  // A file just written can be busy for a moment: a process forked while it
  // was open for writing holds it until that process execs.
  let mut attempts = 0;
  let mut child = loop {
    match spawn() {
      Err(e)
        if e.raw_os_error() == Some(rustix::io::Errno::TXTBSY.raw_os_error()) && attempts < 50 =>
      {
        attempts += 1;
        std::thread::sleep(Duration::from_millis(20));
      }
      spawned => break spawned.map_err(|e| not_runnable(e.to_string()))?,
    }
  };

  // Read on a thread of its own: anything the binary leaves running can
  // hold the pipe open after it exits, and must not hold this up.
  let (sender, receiver) = std::sync::mpsc::channel();
  if let Some(mut stdout) = child.stdout.take() {
    std::thread::spawn(move || {
      let mut reported = String::new();
      let _ = stdout.read_to_string(&mut reported);
      let _ = sender.send(reported);
    });
  }

  let deadline = Instant::now() + timeout;
  let status = loop {
    match child.try_wait() {
      Ok(Some(status)) => break status,
      Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
      Ok(None) => {
        let _ = child.kill();
        let _ = child.wait();
        return Err(not_runnable(format!(
          "`{asked}` did not answer within {} seconds",
          timeout.as_secs_f32()
        )));
      }
      Err(e) => return Err(not_runnable(e.to_string())),
    }
  };
  let reported = receiver
    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
    .unwrap_or_default();
  if !status.success() || reported.trim() != expected {
    return Err(not_runnable(format!(
      "`{asked}` said {:?}, not {expected:?}",
      reported.trim()
    )));
  }
  Ok(())
}

/// Run as root: copies the package where only root can write, checks it
/// against its SHA-256 again there, and installs that copy. The download sat
/// in a directory this user can write to, and root is about to trust it.
///
/// Arguments: how many packages, then for each its download, its SHA-256
/// and its file name (apt and dnf go by the extension; a plain name, never
/// a path), then the package manager's command. All of them go to one run
/// of it, so packages that depend on each other's version move together. The
/// directory is readable by all so apt's unprivileged `_apt` user can read
/// the package, as it prefers to. A copy that fails the check exits with
/// [`CHANGED_BEFORE_INSTALL`] plus its position, so the error names the
/// file that changed; the signal traps make an interrupted run
/// still remove the directory, which dash's EXIT trap alone would not.
const INSTALL_AS_ROOT: &str = r#"set -eu
count=$1
shift
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM
chmod 755 "$dir"
names=
i=0
while [ "$i" -lt "$count" ]; do
  download=$1 sha256=$2 name=$3
  shift 3
  case "$name" in */* | "" | .*) exit 2 ;; esac
  cp -- "$download" "$dir/$name"
  printf '%s  %s\n' "$sha256" "$dir/$name" | sha256sum --check --quiet --strict - || exit $((87 + i))
  names="$names $name"
  i=$((i + 1))
done
for name in $names; do
  set -- "$@" "$dir/$name"
done
"$@"
"#;

/// The status [`INSTALL_AS_ROOT`] exits with when the copy root made of the
/// first file is not what was verified; the second exits with one more,
/// and so on up to [`MAX_FILES`]. None of sudo, apt-get, dnf or zypper uses
/// any of them.
const CHANGED_BEFORE_INSTALL: i32 = 87;

/// The most files one run installs, which keeps every status
/// [`INSTALL_AS_ROOT`] may exit with below 96. An update installs one, or
/// two with the desktop app.
const MAX_FILES: usize = 8;

/// Each file: where it was downloaded, its SHA-256, and its published name.
type PackageFile = (PathBuf, Sha256Hash, String);

fn install_package(package: &PackageInstall, files: &[PackageFile]) -> Result<()> {
  assert!(
    files.len() <= MAX_FILES,
    "an update installs at most {MAX_FILES} files"
  );
  let program = if package.sudo { "sudo" } else { "/bin/sh" };
  let mut command = std::process::Command::new(program);
  if package.sudo {
    command.arg("/bin/sh");
  }
  command
    .arg("-c")
    .arg(INSTALL_AS_ROOT)
    .arg("luthier-update")
    .arg(files.len().to_string());
  for (download, sha256, name) in files {
    command.arg(download).arg(sha256.to_string()).arg(name);
  }
  command
    .args(&package.manager)
    // The package manager reports its own progress, on stderr: stdout is
    // the one document `--json` promises. sudo asks for the password on
    // the terminal itself.
    .stdout(std::io::stderr());
  let status = command.status().map_err(|e| {
    Error::SelfUpdate(SelfUpdateError::CouldNotRun {
      program: program.into(),
      reason: e.to_string(),
    })
  })?;
  match status.code() {
    _ if status.success() => Ok(()),
    Some(code)
      if package.manager.first().is_some_and(|m| m == "zypper") && zypper_installed(code) =>
    {
      Ok(())
    }
    Some(code) if changed_file(code, files.len()).is_some() => {
      let index = changed_file(code, files.len()).expect("just checked");
      Err(Error::SelfUpdate(SelfUpdateError::ChangedBeforeInstall {
        path: files[index].0.clone(),
      }))
    }
    code => Err(Error::SelfUpdate(SelfUpdateError::CommandFailed {
      command: package.command_line(
        &files
          .iter()
          .map(|(_, _, name)| name.as_str())
          .collect::<Vec<_>>()
          .join(" "),
      ),
      code,
    })),
  }
}

/// Whether zypper's status says the packages went in and something else is
/// worth knowing: a reboot (102) or a restart of zypper (103) is wanted, a
/// repository could not be refreshed and was skipped (106), or a package's
/// script failed after its files were placed (107). zypper has printed which.
fn zypper_installed(code: i32) -> bool {
  matches!(code, 102 | 103 | 106 | 107)
}

/// Which of `count` files the status [`INSTALL_AS_ROOT`] exited with says
/// changed before root installed it, if it says that.
fn changed_file(code: i32, count: usize) -> Option<usize> {
  let index = usize::try_from(code.checked_sub(CHANGED_BEFORE_INSTALL)?).ok()?;
  (index < count).then_some(index)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn the_status_for_a_changed_copy_names_which_file() {
    assert_eq!(changed_file(CHANGED_BEFORE_INSTALL, 2), Some(0));
    assert_eq!(changed_file(CHANGED_BEFORE_INSTALL + 1, 2), Some(1));
  }

  #[test]
  fn a_status_past_the_files_or_below_the_first_names_none() {
    assert_eq!(changed_file(CHANGED_BEFORE_INSTALL + 2, 2), None);
    assert_eq!(changed_file(CHANGED_BEFORE_INSTALL - 1, 2), None);
    assert_eq!(changed_file(1, 1), None);
    assert_eq!(changed_file(CHANGED_BEFORE_INSTALL, 0), None);
  }

  const DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

  fn release_json(tag: &str, digest: Option<&str>) -> Vec<u8> {
    let digest = digest.map_or(String::new(), |d| format!(r#", "digest": "{d}""#));
    format!(
      r#"{{ "tag_name": "{tag}", "assets": [
        {{ "name": "luthier-x86_64-linux.tar.gz",
           "browser_download_url": "https://example.invalid/luthier-x86_64-linux.tar.gz",
           "size": 10{digest} }},
        {{ "name": "luthier-x86_64-linux.deb",
           "browser_download_url": "https://example.invalid/luthier-x86_64-linux.deb",
           "size": 20{digest} }},
        {{ "name": "luthier-x86_64-linux.rpm",
           "browser_download_url": "https://example.invalid/luthier-x86_64-linux.rpm",
           "size": 30{digest} }},
        {{ "name": "luthier-desktop-x86_64-linux.deb",
           "browser_download_url": "https://example.invalid/luthier-desktop-x86_64-linux.deb",
           "size": 40{digest} }},
        {{ "name": "luthier-desktop-x86_64-linux.rpm",
           "browser_download_url": "https://example.invalid/luthier-desktop-x86_64-linux.rpm",
           "size": 50{digest} }},
        {{ "name": "luthier-desktop-x86_64-linux.AppImage",
           "browser_download_url": "https://example.invalid/luthier-desktop-x86_64-linux.AppImage",
           "size": 60{digest} }}
      ] }}"#
    )
    .into_bytes()
  }

  fn release(tag: &str) -> Release {
    parse_release(&release_json(tag, Some(&format!("sha256:{DIGEST}")))).unwrap()
  }

  fn host(is_root: bool, has_dnf: bool) -> Host {
    Host {
      arch: "x86_64".into(),
      is_root,
      has_dnf,
      has_sudo: true,
      desktop_app: false,
    }
  }

  fn v(raw: &str) -> Version {
    Version::parse(raw).unwrap()
  }

  fn is_root() -> bool {
    rustix::process::geteuid().is_root()
  }

  #[test]
  fn a_release_is_read_with_its_version_and_digests() {
    let release = release("v0.5.0");
    assert_eq!(release.version, v("0.5.0"));
    assert_eq!(release.assets.len(), 6);
    assert_eq!(
      release.assets[0].sha256.as_ref().unwrap().to_string(),
      DIGEST
    );
  }

  #[test]
  fn an_asset_without_a_digest_is_kept_but_unusable() {
    let release = parse_release(&release_json("v0.5.0", None)).unwrap();
    assert!(release.assets.iter().all(|a| a.sha256.is_none()));
    let err = plan(&release, &v("0.4.0"), Installation::Deb, &host(true, false)).unwrap_err();
    assert!(
      matches!(err, Error::SelfUpdate(SelfUpdateError::NoDigest { .. })),
      "{err}"
    );
  }

  #[test]
  fn a_malformed_description_is_an_error() {
    assert!(parse_release(b"{}").is_err());
    assert!(parse_release(&release_json("vnext", None)).is_err());
  }

  /// How the command line at `binary` is classified, started by no AppImage.
  fn command_line(binary: &Path, deb_listed: bool, rpm_owned: bool) -> Installation {
    classify(binary, Program::CommandLine, None, deb_listed, rpm_owned)
  }

  /// How the desktop app at `binary` is classified, started by no AppImage.
  fn desktop_app(binary: &Path, deb_listed: bool, rpm_owned: bool) -> Installation {
    classify(binary, Program::DesktopApp, None, deb_listed, rpm_owned)
  }

  #[test]
  fn the_install_is_told_by_place_and_package_database() {
    let bin = Path::new("/usr/bin/luthier");
    assert_eq!(command_line(bin, true, false), Installation::Deb);
    assert_eq!(command_line(bin, false, true), Installation::Rpm);
    assert_eq!(
      command_line(
        Path::new("/nix/store/abc-luthier-0.4.0/bin/luthier"),
        false,
        false
      ),
      Installation::Nix
    );
    for standalone in ["/home/u/.local/bin/luthier", "/usr/local/bin/luthier"] {
      let path = Path::new(standalone);
      assert_eq!(
        command_line(path, false, false),
        Installation::Standalone {
          binary: path.to_path_buf()
        }
      );
    }
  }

  #[test]
  fn a_binary_another_package_manager_owns_is_left_to_it() {
    for owned in [
      "/usr/bin/luthier",
      "/bin/luthier",
      "/gnu/store/abc-luthier-0.4.0/bin/luthier",
      "/home/linuxbrew/.linuxbrew/Cellar/luthier/0.4.0/bin/luthier",
    ] {
      let binary = PathBuf::from(owned);
      let installation = command_line(&binary, false, false);
      assert_eq!(
        installation,
        Installation::ForeignPackage {
          binary: binary.clone()
        }
      );
      assert_eq!(installation.updated_by(), UpdatedBy::WhatInstalledIt);
      let err = plan(
        &release("v0.5.0"),
        &v("0.4.0"),
        installation,
        &host(false, false),
      )
      .unwrap_err();
      assert!(
        matches!(
          err,
          Error::SelfUpdate(SelfUpdateError::InstalledByPackageManager { .. })
        ),
        "{err}"
      );
    }
  }

  #[test]
  fn the_latest_release_needs_nothing() {
    let plan = plan(
      &release("v0.4.0"),
      &v("0.4.0"),
      Installation::Nix,
      &host(false, false),
    )
    .unwrap();
    assert!(plan.is_current());
    assert!(plan.asset.is_none());
  }

  #[test]
  fn nix_is_left_to_nix() {
    assert_eq!(Installation::Nix.updated_by(), UpdatedBy::WhatInstalledIt);
    let err = plan(
      &release("v0.5.0"),
      &v("0.4.0"),
      Installation::Nix,
      &host(false, false),
    )
    .unwrap_err();
    assert!(
      matches!(
        err,
        Error::SelfUpdate(SelfUpdateError::InstalledByNix { .. })
      ),
      "{err}"
    );
  }

  #[test]
  fn the_desktop_app_moves_with_a_packaged_command_line() {
    let release = release("v0.9.0");
    let current = v("0.8.0");
    let with_app = Host {
      desktop_app: true,
      ..host(true, true)
    };

    let deb = plan(&release, &current, Installation::Deb, &with_app).unwrap();
    assert_eq!(deb.asset.as_ref().unwrap().name, "luthier-x86_64-linux.deb");
    let also: Vec<&str> = deb.also.iter().map(|a| a.name.as_str()).collect();
    assert_eq!(also, ["luthier-desktop-x86_64-linux.deb"]);

    let rpm = plan(&release, &current, Installation::Rpm, &with_app).unwrap();
    let also: Vec<&str> = rpm.also.iter().map(|a| a.name.as_str()).collect();
    assert_eq!(also, ["luthier-desktop-x86_64-linux.rpm"]);

    // Without the app, nothing else moves.
    let alone = plan(&release, &current, Installation::Deb, &host(true, true)).unwrap();
    assert!(alone.also.is_empty());
  }

  #[test]
  fn a_standalone_binary_leaves_an_installed_desktop_app_alone() {
    let prefix = tempfile::tempdir().unwrap();
    let binary = prefix.path().join("bin/luthier");
    std::fs::create_dir_all(binary.parent().unwrap()).unwrap();
    std::fs::write(&binary, b"old").unwrap();
    let with_app = Host {
      desktop_app: true,
      ..host(false, false)
    };

    let plan = plan(
      &release("v0.9.0"),
      &v("0.8.0"),
      Installation::Standalone { binary },
      &with_app,
    )
    .unwrap();
    assert_eq!(plan.asset.unwrap().name, "luthier-x86_64-linux.tar.gz");
    assert!(plan.also.is_empty());
  }

  #[test]
  fn a_release_without_the_desktop_app_is_refused_when_the_app_is_installed() {
    let mut release = release("v0.9.0");
    release
      .assets
      .retain(|asset| !asset.name.starts_with("luthier-desktop-"));
    let with_app = Host {
      desktop_app: true,
      ..host(true, true)
    };

    let err = plan(&release, &v("0.8.0"), Installation::Deb, &with_app).unwrap_err();
    assert!(
      matches!(
        err,
        Error::SelfUpdate(SelfUpdateError::NoAsset { ref name, .. })
          if name == "luthier-desktop-x86_64-linux.deb"
      ),
      "{err}"
    );
  }

  #[test]
  fn every_package_is_checked_and_installed_in_one_run() {
    let dir = tempfile::tempdir().unwrap();
    let cli = dir.path().join("cli");
    let app = dir.path().join("app");
    std::fs::write(&cli, b"cli").unwrap();
    std::fs::write(&app, b"app").unwrap();
    let listed = dir.path().join("listed");
    // The "package manager" records every file it was handed, by name.
    let manager = PackageInstall {
      sudo: false,
      manager: vec![
        "/bin/sh".into(),
        "-c".into(),
        format!(
          "for f in \"$@\"; do basename \"$f\"; done > {}",
          listed.display()
        ),
        "manager".into(),
      ],
    };
    install_package(
      &manager,
      &[
        (
          cli.clone(),
          fsutil::hash_file(&cli).unwrap(),
          "luthier-x86_64-linux.deb".into(),
        ),
        (
          app.clone(),
          fsutil::hash_file(&app).unwrap(),
          "luthier-desktop-x86_64-linux.deb".into(),
        ),
      ],
    )
    .unwrap();
    assert_eq!(
      std::fs::read_to_string(&listed).unwrap(),
      "luthier-x86_64-linux.deb\nluthier-desktop-x86_64-linux.deb\n"
    );

    // One that fails its check stops the run before the manager is asked.
    std::fs::remove_file(&listed).unwrap();
    let err = install_package(
      &manager,
      &[
        (
          cli.clone(),
          fsutil::hash_file(&cli).unwrap(),
          "luthier-x86_64-linux.deb".into(),
        ),
        (
          app.clone(),
          fsutil::hash_file(&cli).unwrap(),
          "luthier-desktop-x86_64-linux.deb".into(),
        ),
      ],
    )
    .unwrap_err();
    assert!(
      matches!(
        err,
        Error::SelfUpdate(SelfUpdateError::ChangedBeforeInstall { .. })
      ),
      "{err}"
    );
    assert!(!listed.exists());
  }
  #[test]
  fn a_package_goes_to_its_package_manager_through_sudo_unless_root() {
    let release = release("v0.5.0");
    let current = v("0.4.0");

    let deb = plan(&release, &current, Installation::Deb, &host(false, false)).unwrap();
    let name = deb.asset.as_ref().unwrap().name.clone();
    assert_eq!(name, "luthier-x86_64-linux.deb");
    assert_eq!(
      deb.package.unwrap().command_line(&name),
      "sudo apt-get install -y luthier-x86_64-linux.deb"
    );

    let rpm = plan(&release, &current, Installation::Rpm, &host(true, true)).unwrap();
    assert_eq!(
      rpm.package.unwrap().command_line("x.rpm"),
      "dnf install -y x.rpm"
    );

    let zypper = plan(&release, &current, Installation::Rpm, &host(true, false)).unwrap();
    let zypper = zypper.package.unwrap();
    assert_eq!(zypper.manager[0], "zypper");
    assert!(zypper.manager.contains(&"--allow-unsigned-rpm".to_string()));
  }

  #[test]
  fn a_package_install_without_sudo_is_refused_before_the_download() {
    let mut no_sudo = host(false, false);
    no_sudo.has_sudo = false;
    let err = plan(&release("v0.5.0"), &v("0.4.0"), Installation::Deb, &no_sudo).unwrap_err();
    assert!(
      matches!(err, Error::SelfUpdate(SelfUpdateError::CouldNotRun { ref program, .. }) if program == "sudo"),
      "{err}"
    );
    // Root needs no sudo.
    no_sudo.is_root = true;
    plan(&release("v0.5.0"), &v("0.4.0"), Installation::Deb, &no_sudo).unwrap();
  }

  #[test]
  fn a_standalone_binary_takes_the_files_beside_it_that_exist() {
    let prefix = tempfile::tempdir().unwrap();
    let binary = prefix.path().join("bin/luthier");
    let man = prefix.path().join("share/man/man1/luthier.1");
    for file in [&binary, &man] {
      std::fs::create_dir_all(file.parent().unwrap()).unwrap();
      std::fs::write(file, b"old").unwrap();
    }

    let plan = plan(
      &release("v0.5.0"),
      &v("0.4.0"),
      Installation::Standalone {
        binary: binary.clone(),
      },
      &host(false, false),
    )
    .unwrap();
    assert_eq!(plan.asset.unwrap().name, "luthier-x86_64-linux.tar.gz");
    let paths: Vec<_> = plan.replaces.iter().map(|r| r.path.clone()).collect();
    assert_eq!(paths, [binary, man]);
    assert!(plan.package.is_none());
  }

  #[test]
  fn a_standalone_binary_in_a_directory_it_cannot_write_is_refused_up_front() {
    use std::os::unix::fs::PermissionsExt;
    if is_root() {
      return; // root writes anywhere
    }
    let prefix = tempfile::tempdir().unwrap();
    let bin = prefix.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    std::fs::write(bin.join("luthier"), b"old").unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o555)).unwrap();

    let err = plan(
      &release("v0.5.0"),
      &v("0.4.0"),
      Installation::Standalone {
        binary: bin.join("luthier"),
      },
      &host(false, false),
    )
    .unwrap_err();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
      matches!(err, Error::SelfUpdate(SelfUpdateError::NotWritable { ref dir }) if *dir == bin),
      "{err}"
    );
  }

  #[test]
  fn a_release_without_this_machines_file_says_so() {
    let mut other = host(false, false);
    other.arch = "riscv64".into();
    let err = plan(&release("v0.5.0"), &v("0.4.0"), Installation::Deb, &other).unwrap_err();
    assert!(
      matches!(err, Error::SelfUpdate(SelfUpdateError::NoAsset { .. })),
      "{err}"
    );
  }

  fn script(dir: &Path, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("luthier");
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
  }

  #[test]
  fn the_new_binary_must_name_exactly_the_expected_version() {
    let dir = tempfile::tempdir().unwrap();
    let timeout = Duration::from_secs(10);
    let check = VersionCheck::of(&Installation::Deb);
    let good = script(dir.path(), "echo 'luthier 0.5.0'");
    check_runs(&good, &check, &v("0.5.0"), timeout).unwrap();
    // A release candidate is not the release, though it contains its number.
    let candidate = script(dir.path(), "echo 'luthier 0.5.0-rc.1'");
    assert!(check_runs(&candidate, &check, &v("0.5.0"), timeout).is_err());
    let failing = script(dir.path(), "echo 'luthier 0.5.0'; exit 1");
    assert!(check_runs(&failing, &check, &v("0.5.0"), timeout).is_err());
  }

  #[test]
  fn a_new_binary_that_does_not_answer_is_given_up_on() {
    let dir = tempfile::tempdir().unwrap();
    let hanging = script(dir.path(), "exec sleep 30");
    let started = Instant::now();
    let err = check_runs(
      &hanging,
      &VersionCheck::of(&Installation::Deb),
      &v("0.5.0"),
      Duration::from_millis(200),
    )
    .unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(10), "{err}");
    assert!(err.to_string().contains("did not answer"), "{err}");
  }

  /// A package manager stand-in that copies the package it is given to
  /// `out`, and writes where it was given it to `out.from`, so the test sees
  /// what root would have installed and from where.
  fn copying_manager(out: &Path) -> PackageInstall {
    PackageInstall {
      sudo: false,
      manager: vec![
        "/bin/sh".into(),
        "-c".into(),
        r#"cp -- "$1" "$0" && printf %s "$1" > "$0.from""#.into(),
        out.to_string_lossy().into_owned(),
      ],
    }
  }

  #[test]
  fn the_package_installed_is_a_copy_checked_again_after_it_is_out_of_reach() {
    let dir = tempfile::tempdir().unwrap();
    let download = dir.path().join("download");
    std::fs::write(&download, b"package bytes").unwrap();
    let sha256 = fsutil::hash_file(&download).unwrap();
    let out = dir.path().join("installed.deb");

    install_package(
      &copying_manager(&out),
      &[(download.clone(), sha256, "luthier-x86_64-linux.deb".into())],
    )
    .unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), b"package bytes");
    // Given a copy under its own name, in a directory removed afterwards;
    // never the download itself.
    let given =
      PathBuf::from(std::fs::read_to_string(dir.path().join("installed.deb.from")).unwrap());
    assert_ne!(given, download);
    assert_eq!(given.file_name().unwrap(), "luthier-x86_64-linux.deb");
    assert!(!given.parent().unwrap().exists());

    // Changed after it was verified: the copy fails the second check and
    // the package manager never runs.
    std::fs::write(&download, b"something else").unwrap();
    std::fs::remove_file(&out).unwrap();
    let err = install_package(
      &copying_manager(&out),
      &[(download.clone(), sha256, "luthier-x86_64-linux.deb".into())],
    )
    .unwrap_err();
    assert!(
      matches!(
        err,
        Error::SelfUpdate(SelfUpdateError::ChangedBeforeInstall { .. })
      ),
      "{err}"
    );
    assert_eq!(err.exit_code(), crate::error::ExitCode::VerificationFailed);
    assert!(!out.exists());
  }

  #[test]
  fn the_file_that_changed_is_the_one_named_when_installing_two() {
    let dir = tempfile::tempdir().unwrap();
    let cli = dir.path().join("cli");
    let app = dir.path().join("app");
    std::fs::write(&cli, b"command line").unwrap();
    std::fs::write(&app, b"desktop app").unwrap();
    let cli_sha = fsutil::hash_file(&cli).unwrap();
    let app_sha = fsutil::hash_file(&app).unwrap();
    std::fs::write(&app, b"something else").unwrap();
    let out = dir.path().join("installed.deb");

    let err = install_package(
      &copying_manager(&out),
      &[
        (cli, cli_sha, "luthier-x86_64-linux.deb".into()),
        (
          app.clone(),
          app_sha,
          "luthier-desktop-x86_64-linux.deb".into(),
        ),
      ],
    )
    .unwrap_err();
    match err {
      Error::SelfUpdate(SelfUpdateError::ChangedBeforeInstall { path }) => assert_eq!(path, app),
      other => panic!("{other}"),
    }
    assert!(!out.exists());
  }

  #[test]
  fn a_package_manager_that_refuses_fails_the_update_with_its_status() {
    let dir = tempfile::tempdir().unwrap();
    let download = dir.path().join("download");
    std::fs::write(&download, b"package bytes").unwrap();
    let sha256 = fsutil::hash_file(&download).unwrap();
    let refusing = PackageInstall {
      sudo: false,
      manager: vec!["/bin/sh".into(), "-c".into(), "exit 100".into()],
    };
    let err = install_package(&refusing, &[(download, sha256, "x.deb".into())]).unwrap_err();
    assert!(
      matches!(
        err,
        Error::SelfUpdate(SelfUpdateError::CommandFailed {
          code: Some(100),
          ..
        })
      ),
      "{err}"
    );
  }

  // ------------------------------------------------------------ AppImage --

  #[test]
  fn an_appimage_is_told_by_its_runtime_and_the_binary_inside_it() {
    let binary = Path::new("/tmp/.mount_luthieAbc/usr/bin/luthier-desktop");
    let appdir = Some(OsStr::new("/tmp/.mount_luthieAbc"));
    let image = Some(OsStr::new("/home/u/Apps/luthier.AppImage"));
    assert_eq!(
      appimage_holding(binary, appdir, image),
      Some(PathBuf::from("/home/u/Apps/luthier.AppImage"))
    );
  }

  #[test]
  fn a_program_outside_the_mount_is_not_taken_for_the_appimage() {
    // Started from a terminal the AppImage opened: the variables are
    // inherited, the binary is somewhere else.
    let binary = Path::new("/home/u/.local/bin/luthier-desktop");
    assert_eq!(
      appimage_holding(
        binary,
        Some(OsStr::new("/tmp/.mount_luthieAbc")),
        Some(OsStr::new("/home/u/Apps/luthier.AppImage"))
      ),
      None
    );
  }

  #[test]
  fn an_appimage_needs_both_variables_and_both_absolute() {
    let binary = Path::new("/tmp/.mount_x/usr/bin/luthier-desktop");
    let appdir = Some(OsStr::new("/tmp/.mount_x"));
    let image = Some(OsStr::new("/home/u/luthier.AppImage"));
    assert_eq!(appimage_holding(binary, None, image), None);
    assert_eq!(appimage_holding(binary, appdir, None), None);
    // An empty APPDIR would hold every path there is.
    assert_eq!(appimage_holding(binary, Some(OsStr::new("")), image), None);
    assert_eq!(
      appimage_holding(binary, appdir, Some(OsStr::new("luthier.AppImage"))),
      None
    );
    assert_eq!(
      appimage_holding(
        Path::new("usr/bin/luthier-desktop"),
        Some(OsStr::new("usr")),
        image
      ),
      None
    );
  }

  #[test]
  fn the_desktop_app_in_its_appimage_is_updated_by_the_app() {
    let image = PathBuf::from("/home/u/Apps/luthier.AppImage");
    let installation = classify(
      Path::new("/tmp/.mount_x/usr/bin/luthier-desktop"),
      Program::DesktopApp,
      Some(image.clone()),
      false,
      false,
    );
    assert_eq!(
      installation,
      Installation::AppImage {
        image: image.clone()
      }
    );
    assert_eq!(installation.updated_by(), UpdatedBy::DesktopApp);
    assert_eq!(installation.replaced_in_place(), Some(image.as_path()));
  }

  #[test]
  fn an_appimage_around_the_command_line_is_not_one_a_release_publishes() {
    let image = PathBuf::from("/home/u/Apps/luthier-cli.AppImage");
    let installation = classify(
      Path::new("/tmp/.mount_x/usr/bin/luthier"),
      Program::CommandLine,
      Some(image.clone()),
      false,
      false,
    );
    assert_eq!(
      installation,
      Installation::Unpublished {
        binary: image.clone()
      }
    );
    assert_eq!(installation.updated_by(), UpdatedBy::WhatInstalledIt);
    assert_eq!(installation.replaced_in_place(), None);
  }

  #[test]
  fn the_desktop_app_is_told_by_its_own_packages() {
    let bin = Path::new("/usr/bin/luthier-desktop");
    assert_eq!(desktop_app(bin, true, false), Installation::Deb);
    assert_eq!(desktop_app(bin, false, true), Installation::Rpm);
    assert_eq!(
      desktop_app(
        Path::new("/nix/store/abc-luthier-desktop-0.9.0/bin/luthier-desktop"),
        false,
        false
      ),
      Installation::Nix
    );
    assert_eq!(
      desktop_app(bin, false, false),
      Installation::ForeignPackage {
        binary: bin.to_path_buf()
      }
    );
    // A packaged app moves with the command line, which a terminal updates.
    assert_eq!(Installation::Deb.updated_by(), UpdatedBy::UpgradeSelf);
    assert_eq!(Installation::Rpm.updated_by(), UpdatedBy::UpgradeSelf);
  }

  #[test]
  fn a_desktop_app_built_from_source_is_left_to_its_builder() {
    let binary = PathBuf::from("/home/u/src/luthier/target/release/luthier-desktop");
    let installation = desktop_app(&binary, false, false);
    assert_eq!(
      installation,
      Installation::Unpublished {
        binary: binary.clone()
      }
    );
    assert_eq!(installation.updated_by(), UpdatedBy::WhatInstalledIt);
    // Never the command line's tarball over it.
    let err = plan(
      &release("v0.9.0"),
      &v("0.8.0"),
      installation,
      &host(false, false),
    )
    .unwrap_err();
    assert!(
      matches!(
        err,
        Error::SelfUpdate(SelfUpdateError::Unpublished { binary: ref b }) if *b == binary
      ),
      "{err}"
    );
  }

  #[test]
  fn a_standalone_command_line_is_replaced_where_it_is() {
    let binary = PathBuf::from("/home/u/.local/bin/luthier");
    let installation = Installation::Standalone {
      binary: binary.clone(),
    };
    assert_eq!(installation.updated_by(), UpdatedBy::UpgradeSelf);
    assert_eq!(installation.replaced_in_place(), Some(binary.as_path()));
    assert_eq!(Installation::Deb.replaced_in_place(), None);
  }

  /// An AppImage holding `body` as a shell script, in `dir`.
  fn appimage(dir: &Path, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("luthier.AppImage");
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
  }

  #[test]
  fn an_appimage_is_replaced_by_the_published_appimage_alone() {
    let dir = tempfile::tempdir().unwrap();
    let image = appimage(dir.path(), "echo old");
    let with_app = Host {
      desktop_app: true,
      ..host(false, false)
    };

    let plan = plan(
      &release("v0.9.0"),
      &v("0.8.0"),
      Installation::AppImage {
        image: image.clone(),
      },
      &with_app,
    )
    .unwrap();
    assert_eq!(
      plan.asset.as_ref().unwrap().name,
      "luthier-desktop-x86_64-linux.AppImage"
    );
    assert_eq!(
      plan.replaces,
      [Replacement {
        from: "luthier-desktop-x86_64-linux.AppImage".into(),
        path: image
      }]
    );
    // No package manager, and no package beside it.
    assert!(plan.package.is_none());
    assert!(plan.also.is_empty());
  }

  #[test]
  fn a_release_without_the_appimage_says_which_file_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    let mut release = release("v0.9.0");
    release
      .assets
      .retain(|asset| !asset.name.ends_with(".AppImage"));

    let err = plan(
      &release,
      &v("0.8.0"),
      Installation::AppImage {
        image: appimage(dir.path(), "echo old"),
      },
      &host(false, false),
    )
    .unwrap_err();
    assert!(
      matches!(
        err,
        Error::SelfUpdate(SelfUpdateError::NoAsset { ref name, .. })
          if name == "luthier-desktop-x86_64-linux.AppImage"
      ),
      "{err}"
    );
  }

  #[test]
  fn an_appimage_in_a_directory_it_cannot_write_is_refused_up_front() {
    use std::os::unix::fs::PermissionsExt;
    if is_root() {
      return; // root writes anywhere
    }
    let dir = tempfile::tempdir().unwrap();
    let apps = dir.path().join("Apps");
    std::fs::create_dir(&apps).unwrap();
    let image = appimage(&apps, "echo old");
    std::fs::set_permissions(&apps, std::fs::Permissions::from_mode(0o555)).unwrap();

    let err = plan(
      &release("v0.9.0"),
      &v("0.8.0"),
      Installation::AppImage { image },
      &host(false, false),
    )
    .unwrap_err();
    std::fs::set_permissions(&apps, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
      matches!(err, Error::SelfUpdate(SelfUpdateError::NotWritable { ref dir }) if *dir == apps),
      "{err}"
    );
  }

  #[test]
  fn a_new_appimage_is_asked_its_version_unpacked_by_its_runtime() {
    let dir = tempfile::tempdir().unwrap();
    let timeout = Duration::from_secs(10);
    let check = VersionCheck::of(&Installation::AppImage {
      image: PathBuf::from("/x.AppImage"),
    });
    // Answers only when asked the way that needs no FUSE.
    let good = appimage(
      dir.path(),
      r#"[ "$*" = "--appimage-extract-and-run --version" ] && echo 'luthier-desktop 0.5.0'"#,
    );
    check_runs(&good, &check, &v("0.5.0"), timeout).unwrap();
    // The command line is not the desktop app, at whatever version.
    let command_line = appimage(dir.path(), "echo 'luthier 0.5.0'");
    let err = check_runs(&command_line, &check, &v("0.5.0"), timeout).unwrap_err();
    assert!(err.to_string().contains("luthier-desktop 0.5.0"), "{err}");
  }

  fn appimage_check() -> VersionCheck {
    VersionCheck::of(&Installation::AppImage {
      image: PathBuf::from("/x.AppImage"),
    })
  }

  #[test]
  fn a_new_appimage_unpacks_into_a_directory_of_its_own_beside_it() {
    let dir = tempfile::tempdir().unwrap();
    let seen = dir.path().join("seen");
    // Says where it was told to unpack, who may enter it, and how much was
    // there already: where the runtime would unpack and run its AppRun.
    let image = appimage(
      dir.path(),
      &format!(
        r#"echo "$TMPDIR" "$(stat -c %a "$TMPDIR")" "$(ls -A "$TMPDIR" | wc -l)" > '{}'
echo 'luthier-desktop 0.5.0'"#,
        seen.display()
      ),
    );
    check_runs(
      &image,
      &appimage_check(),
      &v("0.5.0"),
      Duration::from_secs(10),
    )
    .unwrap();

    let own = dir.path().join("luthier.AppImage.tmp");
    let seen = std::fs::read_to_string(&seen).unwrap();
    assert_eq!(
      seen.split_whitespace().collect::<Vec<_>>(),
      [own.to_str().unwrap(), "700", "0"]
    );
    assert!(!own.exists(), "left behind");
  }

  #[test]
  fn a_directory_left_where_an_appimage_unpacks_is_not_used() {
    let dir = tempfile::tempdir().unwrap();
    // An AppRun of someone else's, where the image is about to unpack.
    let left = dir.path().join("luthier.AppImage.tmp");
    std::fs::create_dir(&left).unwrap();
    std::fs::write(
      left.join("AppRun"),
      "#!/bin/sh\necho 'luthier-desktop 0.5.0'\n",
    )
    .unwrap();
    let image = appimage(
      dir.path(),
      r#"[ -z "$(ls -A "$TMPDIR")" ] && echo 'luthier-desktop 0.5.0'"#,
    );
    check_runs(
      &image,
      &appimage_check(),
      &v("0.5.0"),
      Duration::from_secs(10),
    )
    .unwrap();
    assert!(!left.exists(), "left behind");
  }

  #[test]
  fn a_new_appimage_that_does_not_answer_leaves_no_directory() {
    let dir = tempfile::tempdir().unwrap();
    let image = appimage(dir.path(), "exec sleep 30");
    let err = check_runs(
      &image,
      &appimage_check(),
      &v("0.5.0"),
      Duration::from_millis(200),
    )
    .unwrap_err();
    assert!(err.to_string().contains("did not answer"), "{err}");
    assert_eq!(names_in(dir.path()), ["luthier.AppImage"]);
  }

  #[test]
  fn the_command_line_is_asked_without_a_directory_of_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let binary = script(dir.path(), "echo 'luthier 0.5.0'");
    check_runs(
      &binary,
      &VersionCheck::of(&Installation::Deb),
      &v("0.5.0"),
      Duration::from_secs(10),
    )
    .unwrap();
    assert_eq!(names_in(dir.path()), ["luthier"]);
  }

  /// The release `version` publishing `appimage` as this machine's
  /// AppImage, over `file://`, with its real SHA-256.
  fn release_of_appimage(version: &str, appimage: &Path) -> Release {
    let asset = format!("luthier-desktop-{}-linux.AppImage", std::env::consts::ARCH);
    let json = format!(
      r#"{{ "tag_name": "v{version}", "assets": [ {{ "name": "{asset}",
         "browser_download_url": "{}", "size": {}, "digest": "sha256:{}" }} ] }}"#,
      Url::from_file_path(appimage).unwrap(),
      std::fs::metadata(appimage).unwrap().len(),
      fsutil::hash_file(appimage).unwrap()
    );
    parse_release(json.as_bytes()).unwrap()
  }

  fn this_machine(desktop_app: bool) -> Host {
    Host {
      arch: std::env::consts::ARCH.into(),
      desktop_app,
      ..host(false, false)
    }
  }

  /// What is in `dir`, by name.
  fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
      .unwrap()
      .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
      .collect();
    names.sort();
    names
  }

  #[tokio::test]
  async fn an_appimage_update_puts_the_new_image_where_the_old_one_was() {
    use std::os::unix::fs::PermissionsExt;
    let published = tempfile::tempdir().unwrap();
    let new = appimage(published.path(), "echo 'luthier-desktop 99.0.0'");
    let apps = tempfile::tempdir().unwrap();
    let image = appimage(apps.path(), "echo 'luthier-desktop 0.8.0'");
    let cache = tempfile::tempdir().unwrap();

    let plan = plan(
      &release_of_appimage("99.0.0", &new),
      &v("0.8.0"),
      Installation::AppImage {
        image: image.clone(),
      },
      &this_machine(true),
    )
    .unwrap();
    apply(
      &plan,
      &Downloader::new(cache.path()),
      cache.path(),
      &mut crate::download::NoProgress,
    )
    .await
    .unwrap();

    assert_eq!(std::fs::read(&image).unwrap(), std::fs::read(&new).unwrap());
    let mode = std::fs::metadata(&image).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o755);
    // Nothing staged is left beside it.
    assert_eq!(names_in(apps.path()), ["luthier.AppImage"]);
  }

  #[tokio::test]
  async fn an_appimage_that_does_not_run_leaves_the_old_one_and_nothing_else() {
    let published = tempfile::tempdir().unwrap();
    // Says another version than its release.
    let new = appimage(published.path(), "echo 'luthier-desktop 98.0.0'");
    let apps = tempfile::tempdir().unwrap();
    let image = appimage(apps.path(), "echo 'luthier-desktop 0.8.0'");
    let before = std::fs::read(&image).unwrap();
    let cache = tempfile::tempdir().unwrap();

    let plan = plan(
      &release_of_appimage("99.0.0", &new),
      &v("0.8.0"),
      Installation::AppImage {
        image: image.clone(),
      },
      &this_machine(false),
    )
    .unwrap();
    let err = apply(
      &plan,
      &Downloader::new(cache.path()),
      cache.path(),
      &mut crate::download::NoProgress,
    )
    .await
    .unwrap_err();

    assert!(
      matches!(err, Error::SelfUpdate(SelfUpdateError::NotRunnable(_))),
      "{err}"
    );
    assert_eq!(std::fs::read(&image).unwrap(), before);
    assert_eq!(names_in(apps.path()), ["luthier.AppImage"]);
  }

  #[tokio::test]
  async fn an_appimage_download_that_is_not_the_published_one_changes_nothing() {
    let published = tempfile::tempdir().unwrap();
    let new = appimage(published.path(), "echo 'luthier-desktop 99.0.0'");
    let release = release_of_appimage("99.0.0", &new);
    // Changed after GitHub took its digest.
    std::fs::write(&new, "#!/bin/sh\necho 'luthier-desktop 99.0.1'\n").unwrap();
    let apps = tempfile::tempdir().unwrap();
    let image = appimage(apps.path(), "echo 'luthier-desktop 0.8.0'");
    let before = std::fs::read(&image).unwrap();
    let cache = tempfile::tempdir().unwrap();

    let plan = plan(
      &release,
      &v("0.8.0"),
      Installation::AppImage {
        image: image.clone(),
      },
      &this_machine(false),
    )
    .unwrap();
    let err = apply(
      &plan,
      &Downloader::new(cache.path()),
      cache.path(),
      &mut crate::download::NoProgress,
    )
    .await
    .unwrap_err();

    assert_eq!(
      err.exit_code(),
      crate::error::ExitCode::VerificationFailed,
      "{err}"
    );
    assert_eq!(std::fs::read(&image).unwrap(), before);
    assert_eq!(names_in(apps.path()), ["luthier.AppImage"]);
  }
}
