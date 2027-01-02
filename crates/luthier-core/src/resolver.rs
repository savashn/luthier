//! Turning a request into an ordered plan.
//!
//! Determinism is a requirement, not a nicety (§57): the same registry, target
//! and request must always produce the same plan, or lock files and reproducible
//! environments are impossible later. Every point where the algorithm could
//! branch on iteration order instead branches on package ID.

use crate::error::{Error, ResolveError, Result};
use crate::registry::{IndexEntry, RegistryIndex};
use crate::state::{InstallReason, State};
use luthier_manifest::{Artifact, Format, Manifest, PackageId, PackageKind, Release, Target};
use semver::{Version, VersionReq};
use std::collections::{BTreeMap, BTreeSet};

/// Somewhere to look packages up. Lets the resolver be tested with in-memory
/// fixtures and no registry on disk.
pub trait PackageSource {
  fn manifest(&self, id: &PackageId) -> Option<&Manifest>;
  fn entry(&self, id: &PackageId) -> Option<&IndexEntry>;
  /// IDs close enough to `id` to be what was meant, for a "did you mean".
  fn similar(&self, _id: &PackageId) -> Vec<PackageId> {
    Vec::new()
  }
}

impl PackageSource for RegistryIndex {
  fn manifest(&self, id: &PackageId) -> Option<&Manifest> {
    self.packages.get(id).map(|e| &e.manifest)
  }
  fn entry(&self, id: &PackageId) -> Option<&IndexEntry> {
    self.packages.get(id)
  }
  fn similar(&self, id: &PackageId) -> Vec<PackageId> {
    self.similar_ids(id.as_str())
  }
}

fn not_found(source: &impl PackageSource, id: &PackageId) -> Error {
  Error::Resolve(ResolveError::NotFound {
    id: id.clone(),
    did_you_mean: source.similar(id),
  })
}

/// What resolution decided to do about one package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Disposition {
  /// Not installed; will be.
  Install,
  /// Installed at a different version; will be replaced.
  Upgrade { from: Version },
  /// Installed at the selected version and placed again anyway, as
  /// `install --force` asks: what changed in its files is put back.
  Reinstall,
  /// Already installed at the selected version; nothing to do.
  Satisfied,
  /// Installed at the selected version in other formats than the command
  /// chose; will be installed again in those.
  Reformat,
}

/// One package in the plan.
#[derive(Debug, Clone)]
pub struct ResolvedPackage<'a> {
  pub entry: &'a IndexEntry,
  pub version: Version,
  pub release: &'a Release,
  /// The artifact chosen for the requested target.
  ///
  /// `None` for a `pack`, which is metadata only: it carries no artifact and
  /// exists to resolve to its dependencies (§49).
  pub artifact: Option<&'a Artifact>,
  pub reason: InstallReason,
  pub dependencies: Vec<PackageId>,
  pub disposition: Disposition,
  /// The formats it installs in, and the choice to record (`formats`).
  pub formats: crate::formats::Effective,
}

impl ResolvedPackage<'_> {
  pub fn id(&self) -> &PackageId {
    &self.entry.manifest.id
  }
}

/// An `external` dependency: detected, never downloaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalRequirement {
  pub id: PackageId,
  pub name: String,
  pub satisfied: bool,
  /// Whether anything this resolution does is what needs it: a root, a
  /// package not installed yet or reinstalled, or a release that did not
  /// need it before.
  /// One missing under a package already installed with that requirement is
  /// no reason to refuse upgrading the rest: nothing done here breaks it,
  /// and nothing left undone mends it.
  pub needed_now: bool,
  pub provisioning_hint: Option<String>,
}

/// The complete plan.
#[derive(Debug, Clone)]
pub struct Resolution<'a> {
  /// Dependencies before dependents.
  pub order: Vec<ResolvedPackage<'a>>,
  pub externals: Vec<ExternalRequirement>,
  /// Installed packages resolved from the state, left as they are: see
  /// [`frozen`]. Nothing is done to them, and nothing records them anew.
  pub kept: Vec<KeptPackage>,
}

/// An installed package a resolution leaves exactly as it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptPackage {
  pub id: PackageId,
  pub version: Version,
}

impl<'a> Resolution<'a> {
  /// Packages that actually need work.
  pub fn to_install(&self) -> impl Iterator<Item = &ResolvedPackage<'a>> {
    self
      .order
      .iter()
      .filter(|p| p.disposition != Disposition::Satisfied)
  }

  /// External requirements that are not present, of what this resolution
  /// would install.
  pub fn missing_externals(&self) -> impl Iterator<Item = &ExternalRequirement> {
    self
      .externals
      .iter()
      .filter(|e| !e.satisfied && e.needed_now)
  }
}

/// Inputs to resolution.
pub struct ResolveRequest<'a> {
  /// Packages the user named. Recorded as explicitly installed (§24).
  pub roots: &'a [PackageId],
  pub target: &'a Target,
  pub state: &'a State,
  /// External package IDs the scanner found on this machine.
  pub detected_externals: &'a BTreeSet<PackageId>,
  /// Reinstall packages already at the selected version.
  pub force: bool,
  /// Versions this resolution must land on, from an imported environment
  /// file (§51). Behaves exactly like a pin — including refusing rather
  /// than silently overriding a conflicting dependency requirement — but
  /// applies only to this resolution and is not written to state.
  pub required_versions: &'a BTreeMap<PackageId, Version>,
  /// Installed packages this command is about to remove (`import --prune`):
  /// they hold nothing at the version installed, since they are going.
  pub leaving: &'a BTreeSet<PackageId>,
  /// Installed packages `upgrade` holds back because their own upgrade
  /// cannot be resolved: each stays at the version installed, and so does
  /// what it needs, as for a package no source supplies, so nothing else
  /// moves past what its installed release requires.
  pub held: &'a BTreeSet<PackageId>,
  /// Keep an installed package at the version installed wherever that
  /// still satisfies everything, rather than moving it to the newest
  /// release: `import`, which makes an installation hold a set of
  /// packages, and leaves upgrading them to `upgrade`. A version the
  /// request requires, or a pin, still decides.
  pub keep_installed: bool,
  /// Move nothing past what an installed package this resolution does not
  /// reach needs of it: what is done here leaves that package as it is, so
  /// it would be broken by an install of something else. Off where the
  /// question is whether one root resolves by itself, the others being
  /// about to move too.
  pub hold_others: bool,
  /// Which plugin formats to install each package in.
  pub formats: &'a crate::formats::FormatSelection,
}

/// Why an installed package is resolved from the state rather than a source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frozen {
  /// No source carries it any more.
  NotCarried,
  /// A source carries it, and no release of it is built for this target.
  NoReleaseForTarget,
  /// A source lists it only in summary, and its full description, which
  /// says what its releases are built for, could not be fetched
  /// ([`crate::registry::IndexEntry::summary`]). Not [`Frozen::NoReleaseForTarget`]:
  /// nothing says there is none.
  Unread,
  /// Pinned at the version installed, which its source no longer
  /// publishes: the pin says to stay, and there is no release to read
  /// what it needs from.
  Pinned,
  /// `upgrade` holds it back: its own upgrade cannot be resolved.
  HeldBack,
  /// A package nothing can upgrade any more needs it, so it stays at the
  /// version installed: what that package supports is not known.
  NeededBy(PackageId),
  /// A package `upgrade` holds back needs it, so it stays at the version
  /// installed: moving it could break the release that stays.
  HeldBy(PackageId),
}

/// The installed packages every resolution leaves where they are.
///
/// A package no source can supply any more still works where it is, and
/// whatever needs it must not fail to resolve over it; what it needs in
/// turn must not be moved past what it was built against, because with
/// its manifest gone nothing says what it supports. Both are fixed points:
/// resolved at the installed version, from the state, needing no release
/// in any registry. A requirement they do not meet is a conflict, said as
/// one ([`ResolveError::KeptConflict`]). A package `upgrade` holds back
/// (`held`) is fixed the same way, and so is what it needs.
pub fn frozen<S: PackageSource>(
  source: &S,
  state: &State,
  target: &Target,
  leaving: &BTreeSet<PackageId>,
  roots: &[PackageId],
  held: &BTreeSet<PackageId>,
  required: &BTreeMap<PackageId, Version>,
) -> BTreeMap<PackageId, Frozen> {
  let mut frozen = BTreeMap::new();
  for package in state.packages.values() {
    let unread = source
      .entry(&package.id)
      .and_then(|e| e.summary.as_ref())
      .is_some_and(|s| s.unavailable.is_none());
    let why = match source.manifest(&package.id) {
      None => Frozen::NotCarried,
      Some(_) if unread => Frozen::Unread,
      // A pack has no artifacts to be built for anything.
      Some(manifest) if manifest.kind == PackageKind::Pack => continue,
      Some(manifest) if newest_installable(manifest, target, None).is_none() => {
        Frozen::NoReleaseForTarget
      }
      // A version the command asks for outranks the pin.
      Some(manifest)
        if package.pin.as_ref() == Some(&package.version)
          && required
            .get(&package.id)
            .is_none_or(|wanted| wanted == &package.version)
          && !publishes(manifest, &package.version, target) =>
      {
        Frozen::Pinned
      }
      Some(_) => continue,
    };
    frozen.insert(package.id.clone(), why);
  }
  for id in held {
    if state.is_installed(id) && !frozen.contains_key(id) {
      frozen.insert(id.clone(), Frozen::HeldBack);
    }
  }
  // Only what stays needs what it was built against: a package nothing
  // explicit reaches is `autoremove`'s, and one about to be removed holds
  // nothing either. One named in this command stays, explicit or not: it
  // is about to be recorded as asked for.
  let explicit = state
    .packages
    .values()
    .filter(|package| {
      (package.reason == InstallReason::Explicit && !leaving.contains(&package.id))
        || roots.contains(&package.id)
    })
    .map(|package| &package.id);
  let staying = state.reachable_from(explicit);
  let mut holders: Vec<PackageId> = frozen
    .keys()
    .filter(|id| staying.contains(id) && !leaving.contains(*id))
    .cloned()
    .collect();
  // A package nothing can upgrade holds before one `upgrade` holds back,
  // whatever their IDs: what it needs stays even once the conflict that
  // held the other back is gone, and that is the reason to report.
  holders.sort_by_key(|id| frozen.get(id) == Some(&Frozen::HeldBack));
  for id in &holders {
    let why = if frozen.get(id) == Some(&Frozen::HeldBack) {
      Frozen::HeldBy(id.clone())
    } else {
      Frozen::NeededBy(id.clone())
    };
    for reached in state.reachable_from([id]) {
      if !frozen.contains_key(reached) {
        frozen.insert(reached.clone(), why.clone());
      }
    }
  }
  frozen
}

/// The packages `from` and what they need require, each at the newest
/// release built for `target`, that the index lists only in summary and
/// that could still be read.
pub fn listed_dependencies(
  index: &RegistryIndex,
  from: &BTreeSet<PackageId>,
  target: &Target,
) -> BTreeSet<PackageId> {
  let mut listed = BTreeSet::new();
  let mut seen: BTreeSet<&PackageId> = from.iter().collect();
  let mut pending: Vec<&PackageId> = from.iter().collect();
  while let Some(id) = pending.pop() {
    let Some(entry) = index.packages.get(id) else {
      continue;
    };
    if let Some(summary) = &entry.summary {
      if summary.unavailable.is_none() {
        listed.insert(id.clone());
      }
      continue;
    }
    let release = if entry.manifest.kind == PackageKind::Pack {
      entry.manifest.latest_release()
    } else {
      newest_installable(&entry.manifest, target, None)
    };
    for dependency in release.iter().flat_map(|release| &release.dependencies) {
      if seen.insert(&dependency.id) {
        pending.push(&dependency.id);
      }
    }
  }
  listed
}

/// Whether `manifest` still has `version`, yanked or not, with something to
/// install for `target`.
fn publishes(manifest: &Manifest, version: &Version, target: &Target) -> bool {
  manifest.release(version).is_some_and(|release| {
    manifest.kind == PackageKind::Pack || select_artifact(release, target).is_some()
  })
}

/// The newest release of `manifest` with something this build installs
/// for `target`: what an unconstrained resolution picks. Yanked releases
/// are never picked, so they do not count.
///
/// A pre-release only where there is no stable one, or one is `installed`.
pub fn newest_installable<'a>(
  manifest: &'a Manifest,
  target: &Target,
  installed: Option<&Version>,
) -> Option<&'a Release> {
  manifest
    .releases_by_preference(installed)
    .into_iter()
    .find(|release| select_artifact(release, target).is_some())
}

/// The conflict a requirement makes with a package held where it is.
fn kept_conflict(id: &PackageId, version: &Version, requirement: String, why: &Frozen) -> Error {
  Error::Resolve(ResolveError::KeptConflict {
    id: id.clone(),
    detail: format!(
      "{requirement}, but {id} stays at {version}: {}",
      held_because(why)
    ),
  })
}

/// Why a package stays where it is, as a clause. "No source that could be
/// read": the resolver cannot tell a package gone from every source from
/// one whose source failed to load.
fn held_because(why: &Frozen) -> String {
  match why {
    Frozen::NotCarried => "no source that could be read carries it".to_string(),
    Frozen::Unread => "what its source says of it could not be fetched".to_string(),
    Frozen::NoReleaseForTarget => "no release of it is built for this machine any more".to_string(),
    Frozen::Pinned => "it is pinned there, and that version is no longer published".to_string(),
    Frozen::NeededBy(by) => format!("{by} needs it, and can no longer be upgraded"),
    Frozen::HeldBack => "its own upgrade is held back".to_string(),
    Frozen::HeldBy(by) => format!("{by} needs it, and is held back"),
  }
}

/// Resolves `request` against `source`.
///
/// The walk decides each package once, so an installed version kept under
/// [`ResolveRequest::keep_installed`] can turn out too old for a requirer
/// reached later, or a requirer kept old can need it older than another
/// allows. The package — or, when it was not kept, the requirers kept
/// where they are that stand in the way — is then let go of, resolved like
/// any other, newest first, and the walk run again until nothing clashes:
/// whatever can stay where it is, stays.
///
/// A version chosen before every requirement on it was known is chosen
/// again with the ones found since (`learned`), so that which of two
/// requirers sorts first does not decide whether they can be installed
/// together. The same is how what an installed package outside the
/// resolution needs is honoured ([`ResolveRequest::hold_others`]). Each pass
/// keeps fewer or has learned more, and there is only so much of either, so
/// this ends.
pub fn resolve<'a, S: PackageSource>(
  source: &'a S,
  request: &ResolveRequest<'_>,
) -> Result<Resolution<'a>> {
  // Worked out before the walk, not as it goes: whether a dependency is
  // held must not depend on whether the package holding it was reached
  // first. It stays installed either way. Nor does it depend on what is
  // kept, so once for every pass.
  let frozen = frozen(
    source,
    request.state,
    request.target,
    request.leaving,
    request.roots,
    request.held,
    request.required_versions,
  );
  let mut learned: Learned = BTreeMap::new();
  let mut keeping: BTreeSet<PackageId> = if request.keep_installed {
    request.state.packages.keys().cloned().collect()
  } else {
    BTreeSet::new()
  };
  loop {
    let (id, requirers) = match walk(source, request, &frozen, &keeping, &learned) {
      Ok(resolution) => match breaks_installed(source, request, &frozen, &resolution) {
        Some(broken) => broken,
        None => return Ok(resolution),
      },
      Err(Error::Resolve(ResolveError::Conflict { id, requirers })) => (id, requirers),
      Err(other) => return Err(other),
    };
    if keeping.remove(&id) {
      continue;
    }
    let known = learned.entry(id.clone()).or_default();
    let before = known.len();
    for requirement in &requirers {
      if !known.contains(requirement) {
        known.push(requirement.clone());
      }
    }
    if known.len() > before {
      continue;
    }
    if let_go_of_requirers(source, request, &id, &requirers, &mut keeping) {
      // What was learned from a requirer about to change says nothing of
      // what it will need.
      learned.clear();
      continue;
    }
    return Err(Error::Resolve(ResolveError::Conflict { id, requirers }));
  }
}

/// Requirements found after the version they are on was chosen, for the
/// next walk to choose it by.
type Learned = BTreeMap<PackageId, Vec<(PackageId, VersionReq)>>;

/// A package `resolution` moves past what an installed package outside it
/// needs, with everything known to need it
/// ([`ResolveRequest::hold_others`]).
///
/// Only a requirement the installed version met: one broken already is not
/// broken by this. An orphan's counts for nothing, as in [`frozen`], and
/// neither does one about to be removed.
fn breaks_installed<S: PackageSource>(
  source: &S,
  request: &ResolveRequest<'_>,
  frozen: &BTreeMap<PackageId, Frozen>,
  resolution: &Resolution<'_>,
) -> Option<(PackageId, Vec<(PackageId, VersionReq)>)> {
  if !request.hold_others {
    return None;
  }
  let moved: BTreeMap<&PackageId, (&Version, &Version)> = resolution
    .order
    .iter()
    .filter_map(|package| {
      let installed = &request.state.get(package.id())?.version;
      (installed != &package.version).then_some((package.id(), (installed, &package.version)))
    })
    .collect();
  if moved.is_empty() {
    return None;
  }
  let resolved: BTreeSet<&PackageId> = resolution.order.iter().map(|p| p.id()).collect();
  let explicit = request
    .state
    .packages
    .values()
    .filter(|p| p.reason == InstallReason::Explicit && !request.leaving.contains(&p.id))
    .map(|p| &p.id);
  let mut broken: BTreeMap<&PackageId, Vec<(PackageId, VersionReq)>> = BTreeMap::new();
  for id in request.state.reachable_from(explicit) {
    // What a frozen package needs is frozen with it.
    if resolved.contains(id) || request.leaving.contains(id) || frozen.contains_key(id) {
      continue;
    }
    let Some(release) = request.state.get(id).and_then(|installed| {
      source
        .manifest(id)
        .and_then(|m| m.release(&installed.version))
    }) else {
      continue;
    };
    for dependency in &release.dependencies {
      if let (Some(req), Some((from, to))) = (&dependency.version, moved.get(&dependency.id))
        && meets(req, from)
        && !meets(req, to)
      {
        broken
          .entry(&dependency.id)
          .or_default()
          .push((id.clone(), req.clone()));
      }
    }
  }
  let (id, outside) = broken.pop_first()?;
  let mut requirers: Vec<(PackageId, VersionReq)> = resolution
    .order
    .iter()
    .flat_map(|package| {
      package
        .release
        .dependencies
        .iter()
        .filter(|dependency| &dependency.id == id)
        .filter_map(|dependency| Some((package.id().clone(), dependency.version.clone()?)))
    })
    .collect();
  requirers.extend(outside);
  Some((id.clone(), requirers))
}

/// Stops keeping the requirers of `id` that stand in the way: those kept
/// where they are whose requirement the version the others settle on does
/// not meet, or every kept one when they settle on none. A kept requirer
/// that asks nothing of the version stays where it is. Whether any was
/// let go of.
fn let_go_of_requirers<S: PackageSource>(
  source: &S,
  request: &ResolveRequest<'_>,
  id: &PackageId,
  requirers: &[(PackageId, VersionReq)],
  keeping: &mut BTreeSet<PackageId>,
) -> bool {
  let (kept, others): (Vec<_>, Vec<_>) = requirers
    .iter()
    .cloned()
    .partition(|(requirer, _)| keeping.contains(requirer));
  if kept.is_empty() {
    return false;
  }
  let settled = source.manifest(id).and_then(|manifest| {
    let pin = request.state.get(id).and_then(|p| p.pin.clone());
    select_version(
      manifest,
      &others,
      &[],
      request.target,
      request.required_versions.get(id),
      pin.as_ref(),
      None,
      request.state.get(id).map(|p| &p.version),
    )
    .ok()
  });
  let in_the_way: Vec<&PackageId> = kept
    .iter()
    .filter(|(_, req)| settled.as_ref().is_none_or(|version| !meets(req, version)))
    .map(|(requirer, _)| requirer)
    .collect();
  if in_the_way.is_empty() {
    for (requirer, _) in &kept {
      keeping.remove(requirer);
    }
  } else {
    for requirer in in_the_way {
      keeping.remove(requirer);
    }
  }
  true
}

/// One walk of [`resolve`], keeping each package in `keeping` at the
/// version installed where every constraint known by then allows it, and
/// choosing by what earlier walks `learned` where that leaves a choice.
fn walk<'a, S: PackageSource>(
  source: &'a S,
  request: &ResolveRequest<'_>,
  frozen: &BTreeMap<PackageId, Frozen>,
  keeping: &BTreeSet<PackageId>,
  learned: &Learned,
) -> Result<Resolution<'a>> {
  let mut requirements: BTreeMap<PackageId, Vec<(PackageId, VersionReq)>> = BTreeMap::new();
  let mut chosen: BTreeMap<PackageId, Version> = BTreeMap::new();
  let mut edges: BTreeMap<PackageId, Vec<PackageId>> = BTreeMap::new();
  let mut externals: BTreeMap<PackageId, ExternalRequirement> = BTreeMap::new();
  let mut reasons: BTreeMap<PackageId, InstallReason> = BTreeMap::new();
  let mut kept: BTreeMap<PackageId, Version> = BTreeMap::new();

  let mut pending: BTreeSet<PackageId> = request.roots.iter().cloned().collect();
  for root in request.roots {
    reasons.insert(root.clone(), InstallReason::Explicit);
    requirements.entry(root.clone()).or_default();
  }

  // A worklist rather than recursion, always taking the lexicographically
  // smallest pending package, so the traversal order is fixed.
  while let Some(id) = pending.iter().next().cloned() {
    pending.remove(&id);
    let constraints = requirements.get(&id).cloned().unwrap_or_default();

    // A fixed point: the version installed, whatever is released.
    let mut held_at = None;
    if let (Some(installed), Some(why)) = (request.state.get(&id), frozen.get(&id)) {
      for (requirer, req) in &constraints {
        if !meets(req, &installed.version) {
          return Err(kept_conflict(
            &id,
            &installed.version,
            format!("{requirer} needs {id} {req}"),
            why,
          ));
        }
      }
      if let Some(wanted) = request.required_versions.get(&id)
        && wanted != &installed.version
      {
        return Err(kept_conflict(
          &id,
          &installed.version,
          format!("the file needs {id} {wanted}"),
          why,
        ));
      }
      // Resolved through its source when that still publishes what is
      // installed — a yanked release included, since it is what is there —
      // so a reinstall still has something to fetch; from the state
      // otherwise.
      let published = source
        .manifest(&id)
        .is_some_and(|manifest| publishes(manifest, &installed.version, request.target));
      if !published {
        // Asked to reinstall it, which is what `verify` says repairs a
        // package: there is nothing to fetch, and saying "already
        // installed" would leave it broken without a word.
        if request.force && request.roots.contains(&id) {
          return Err(Error::Resolve(ResolveError::NotReinstallable {
            id: id.clone(),
            detail: format!(
              "{id} {} cannot be reinstalled: {}",
              installed.version,
              match why {
                Frozen::NotCarried | Frozen::Unread => held_because(why),
                _ => "that version is no longer published for this machine".to_string(),
              }
            ),
          }));
        }
        // Nor can it be put in other formats: said, rather than answered
        // with "already installed". An unattended import that carries on
        // past what fails (`lenient`) leaves it as it is.
        if request.roots.contains(&id)
          && !request.formats.lenient
          && request.formats.asks_to_change(&id, installed)
        {
          return Err(Error::Resolve(ResolveError::NotReinstallable {
            id: id.clone(),
            detail: format!(
              "the formats of {id} {} cannot be changed: {}",
              installed.version,
              held_because(why)
            ),
          }));
        }
        kept.insert(id.clone(), installed.version.clone());
        continue;
      }
      held_at = Some(installed.version.clone());
    }

    let manifest = source.manifest(&id).ok_or_else(|| not_found(source, &id))?;
    // Listed only in summary: there is nothing to fetch, and saying "no
    // release for this machine" would blame the package for what this
    // build has not read yet.
    if let Some(summary) = source.entry(&id).and_then(|e| e.summary.as_ref()) {
      return Err(Error::Resolve(ResolveError::OnlyListed {
        id: id.clone(),
        reason: summary
          .unavailable
          .clone()
          .unwrap_or_else(|| "it has not been fetched".to_owned()),
        unread: summary.unavailable.is_none(),
      }));
    }

    if manifest.kind == PackageKind::External {
      externals.insert(
        id.clone(),
        ExternalRequirement {
          id: id.clone(),
          name: manifest.name.clone(),
          satisfied: request.detected_externals.contains(&id),
          needed_now: request.roots.contains(&id),
          provisioning_hint: manifest.provisioning_hint.clone(),
        },
      );
      continue;
    }

    let version = match held_at {
      Some(version) => version,
      None => {
        // A version demanded by an imported environment file outranks a
        // stored pin: the user asked for this exact set just now. The two
        // are kept apart because they fail differently — a stored pin
        // naming a version the registry has dropped falls back, a
        // required one cannot.
        let required = request.required_versions.get(&id);
        let pin = request.state.get(&id).and_then(|p| p.pin.clone());
        let installed = keeping
          .contains(&id)
          .then(|| request.state.get(&id).map(|p| &p.version))
          .flatten();
        match select_version(
          manifest,
          &constraints,
          learned.get(&id).map_or(&[], Vec::as_slice),
          request.target,
          required,
          pin.as_ref(),
          installed,
          request.state.get(&id).map(|p| &p.version),
        ) {
          Ok(version) => version,
          // A requirer kept where it is may be what leaves nothing to
          // choose, when its requirement and a later one's both arrived
          // before this was decided: a clash, so `resolve` lets go of it.
          // Once none is kept, the error is the one that stands.
          Err(Error::Resolve(_))
            if constraints
              .iter()
              .any(|(requirer, req)| keeping.contains(requirer) && *req != VersionReq::STAR) =>
          {
            return Err(Error::Resolve(ResolveError::Conflict {
              id: id.clone(),
              requirers: constraints,
            }));
          }
          Err(error) => return Err(error),
        }
      }
    };

    if let Some(previous) = chosen.get(&id) {
      if previous != &version {
        return Err(Error::Resolve(ResolveError::Conflict {
          id: id.clone(),
          requirers: constraints,
        }));
      }
      continue;
    }
    chosen.insert(id.clone(), version.clone());

    let release = manifest
      .release(&version)
      .expect("select_version returned a version from this manifest");

    let mut dependencies: Vec<PackageId> =
      release.dependencies.iter().map(|d| d.id.clone()).collect();
    dependencies.sort();
    dependencies.dedup();
    edges.insert(id.clone(), dependencies.clone());

    for dependency in &release.dependencies {
      let req = dependency.version.clone().unwrap_or(VersionReq::STAR);
      requirements
        .entry(dependency.id.clone())
        .or_default()
        .push((id.clone(), req.clone()));
      reasons
        .entry(dependency.id.clone())
        .or_insert(InstallReason::Dependency);
      // Already decided: check the new constraint still holds rather than
      // silently keeping an incompatible version.
      let decided = kept
        .get(&dependency.id)
        .or_else(|| chosen.get(&dependency.id));
      match decided {
        Some(selected) if !meets(&req, selected) => {
          return Err(match frozen.get(&dependency.id) {
            Some(why) => kept_conflict(
              &dependency.id,
              selected,
              format!("{id} needs {} {req}", dependency.id),
              why,
            ),
            None => Error::Resolve(ResolveError::Conflict {
              id: dependency.id.clone(),
              requirers: requirements
                .get(&dependency.id)
                .cloned()
                .unwrap_or_default(),
            }),
          });
        }
        Some(_) => {}
        None if !externals.contains_key(&dependency.id) => {
          pending.insert(dependency.id.clone());
        }
        None => {}
      }
    }
  }

  let ordered_ids = topological_order(&edges)?;

  let mut order = Vec::new();
  for id in ordered_ids {
    let Some(version) = chosen.get(&id) else {
      continue;
    };
    let entry = source.entry(&id).ok_or_else(|| not_found(source, &id))?;
    let release = entry
      .manifest
      .release(version)
      .expect("chosen version exists");
    let installed = request.state.get(&id);
    // Where a release has an archive per format, the one that holds what was
    // asked for; the first otherwise, as the manifest prefers.
    let wanted = request
      .formats
      .wanted(&id, request.roots.contains(&id), installed);
    let artifact = match select_artifact_for(release, request.target, wanted.as_deref()) {
      Some(artifact) => Some(artifact),
      // A pack legitimately has nothing to download.
      None if entry.manifest.kind == PackageKind::Pack => None,
      None => {
        return Err(Error::Resolve(ResolveError::NoArtifactForTarget {
          id: id.clone(),
          version: version.clone(),
          target: request.target.clone(),
        }));
      }
    };

    let formats = request
      .formats
      .effective(&id, request.roots.contains(&id), artifact, installed)
      .map_err(|offered| {
        Error::Resolve(ResolveError::NoChosenFormat {
          id: id.clone(),
          offered: offered.into_iter().collect(),
        })
      })?;
    let disposition = match installed {
      Some(p) if &p.version == version => {
        if request.force {
          Disposition::Reinstall
        } else if formats.satisfied_by(p) {
          Disposition::Satisfied
        } else {
          Disposition::Reformat
        }
      }
      Some(p) => Disposition::Upgrade {
        from: p.version.clone(),
      },
      None => Disposition::Install,
    };

    for dependency in edges.get(&id).into_iter().flatten() {
      if let Some(external) = externals.get_mut(dependency)
        && disposition != Disposition::Satisfied
        && (disposition == Disposition::Reinstall
          || installed.is_none_or(|p| !p.dependencies.contains(dependency)))
      {
        external.needed_now = true;
      }
    }

    order.push(ResolvedPackage {
      entry,
      version: version.clone(),
      release,
      artifact,
      reason: reasons
        .get(&id)
        .copied()
        .unwrap_or(InstallReason::Dependency),
      dependencies: edges.get(&id).cloned().unwrap_or_default(),
      disposition,
      formats,
    });
  }

  Ok(Resolution {
    order,
    externals: externals.into_values().collect(),
    kept: kept
      .into_iter()
      .map(|(id, version)| KeptPackage { id, version })
      .collect(),
  })
}

/// Whether `version` meets `req`. Asking for no version in particular is met
/// by any, a pre-release included, which `*` itself never matches.
fn meets(req: &VersionReq, version: &Version) -> bool {
  *req == VersionReq::STAR || req.matches(version)
}

/// Picks the highest release satisfying every constraint and this target,
/// and where there is one, everything in `learned` too. `installed` is the
/// version installed where it is to be kept if it can be, `current` whatever
/// is done with it.
#[allow(clippy::too_many_arguments)]
fn select_version(
  manifest: &Manifest,
  constraints: &[(PackageId, VersionReq)],
  learned: &[(PackageId, VersionReq)],
  target: &Target,
  required: Option<&Version>,
  pin: Option<&Version>,
  installed: Option<&Version>,
  current: Option<&Version>,
) -> Result<Version> {
  // A required version comes from an imported environment file. Unlike a
  // pin it cannot degrade into "something close": an import that silently
  // installed a different version would not have reproduced anything.
  if let Some(wanted) = required {
    for (requirer, req) in constraints {
      if !meets(req, wanted) {
        return Err(Error::Resolve(ResolveError::PinConflict {
          id: manifest.id.clone(),
          pinned: wanted.clone(),
          requirer: requirer.clone(),
          req: req.clone(),
        }));
      }
    }
    return if manifest.release(wanted).is_some() {
      Ok(wanted.clone())
    } else {
      Err(Error::Resolve(ResolveError::RequiredVersionMissing {
        id: manifest.id.clone(),
        version: wanted.clone(),
      }))
    };
  }

  // Pinned packages are held where they are, and a conflicting requirement is
  // reported rather than quietly overriding the user's choice (§27).
  if let Some(pinned) = pin {
    for (requirer, req) in constraints {
      if !meets(req, pinned) {
        return Err(Error::Resolve(ResolveError::PinConflict {
          id: manifest.id.clone(),
          pinned: pinned.clone(),
          requirer: requirer.clone(),
          req: req.clone(),
        }));
      }
    }
    if manifest.release(pinned).is_some() {
      return Ok(pinned.clone());
    }
  }

  // Where it is, when the request keeps installed packages and the
  // release installed still fits: an import does not upgrade. Not a
  // yanked one: its source withdrew it, broken or unsafe, and keeping it
  // would leave every import on it until someone ran `upgrade`.
  if let Some(installed) = installed
    && constraints.iter().all(|(_, req)| meets(req, installed))
    && let Some(release) = manifest.release(installed)
    && !release.is_yanked()
    && (manifest.kind == PackageKind::Pack || select_artifact(release, target).is_some())
  {
    return Ok(installed.clone());
  }

  let candidates = manifest.releases_by_preference(current);
  if candidates.is_empty() {
    return Err(Error::Resolve(ResolveError::NoReleaseForTarget {
      id: manifest.id.clone(),
      target: target.clone(),
    }));
  }

  // A pack has no artifacts to be compatible with, so any release will do.
  let needs_artifact = manifest.kind != PackageKind::Pack;

  // What is only expected to be asked narrows the choice and never refuses
  // one: whoever asked it may no longer be part of this.
  if !learned.is_empty()
    && let Some(release) = candidates.iter().find(|release| {
      constraints
        .iter()
        .chain(learned)
        .all(|(_, req)| meets(req, &release.version))
        && (!needs_artifact || select_artifact(release, target).is_some())
    })
  {
    return Ok(release.version.clone());
  }

  let mut satisfies_constraints = false;
  for release in &candidates {
    if !constraints
      .iter()
      .all(|(_, req)| meets(req, &release.version))
    {
      continue;
    }
    satisfies_constraints = true;
    if !needs_artifact || select_artifact(release, target).is_some() {
      return Ok(release.version.clone());
    }
  }

  if !satisfies_constraints {
    let req = constraints
      .first()
      .map(|(_, r)| r.clone())
      .unwrap_or(VersionReq::STAR);
    return Err(Error::Resolve(ResolveError::NoMatchingVersion {
      id: manifest.id.clone(),
      req,
    }));
  }

  // "Nothing for this target" and "something for this target that this build
  // does not install" are different answers, and only the second one tells a
  // user why. The newest release that publishes anything at all is the one
  // worth naming: it is what they would have got.
  if let Some(artifact) = candidates
    .iter()
    .filter(|release| {
      constraints
        .iter()
        .all(|(_, req)| meets(req, &release.version))
    })
    .find_map(|release| release.artifacts_for(target).next())
  {
    return Err(Error::Resolve(ResolveError::NothingInstallable {
      id: manifest.id.clone(),
      target: target.clone(),
      declared: artifact.provides.clone(),
    }));
  }

  Err(Error::Resolve(ResolveError::NoReleaseForTarget {
    id: manifest.id.clone(),
    target: target.clone(),
  }))
}

/// Chooses the artifact to use for `target`.
///
/// Declaration order is the registry's preference. Surge XT, for instance,
/// publishes both a 92 MB plugins-only tarball and a 333 MB one with the full
/// content set; listing the smaller first is how the manifest says which to
/// prefer. The client does not guess.
fn select_artifact<'a>(release: &'a Release, target: &Target) -> Option<&'a Artifact> {
  release
    .artifacts_for(target)
    .find(|artifact| crate::install::installable(artifact))
}

/// [`select_artifact`], preferring the one that offers the most of `wanted`.
fn select_artifact_for<'a>(
  release: &'a Release,
  target: &Target,
  wanted: Option<&BTreeSet<Format>>,
) -> Option<&'a Artifact> {
  let Some(wanted) = wanted else {
    return select_artifact(release, target);
  };
  let met = |artifact: &Artifact| {
    crate::formats::offered(artifact)
      .intersection(wanted)
      .count()
  };
  release
    .artifacts_for(target)
    .filter(|artifact| crate::install::installable(artifact))
    // The first of those that tie.
    .min_by_key(|artifact| std::cmp::Reverse(met(artifact)))
}

/// Orders packages so dependencies come first, reporting any cycle.
fn topological_order(edges: &BTreeMap<PackageId, Vec<PackageId>>) -> Result<Vec<PackageId>> {
  #[derive(Clone, Copy, PartialEq)]
  enum Mark {
    Visiting,
    Done,
  }

  fn visit(
    id: &PackageId,
    edges: &BTreeMap<PackageId, Vec<PackageId>>,
    marks: &mut BTreeMap<PackageId, Mark>,
    stack: &mut Vec<PackageId>,
    out: &mut Vec<PackageId>,
  ) -> Result<()> {
    match marks.get(id) {
      Some(Mark::Done) => return Ok(()),
      Some(Mark::Visiting) => {
        // Report the cycle itself, not just that one exists.
        let start = stack.iter().position(|p| p == id).unwrap_or(0);
        let mut path: Vec<PackageId> = stack[start..].to_vec();
        path.push(id.clone());
        return Err(Error::Resolve(ResolveError::Cycle(path)));
      }
      None => {}
    }

    marks.insert(id.clone(), Mark::Visiting);
    stack.push(id.clone());
    for dependency in edges.get(id).into_iter().flatten() {
      if edges.contains_key(dependency) {
        visit(dependency, edges, marks, stack, out)?;
      }
    }
    stack.pop();
    marks.insert(id.clone(), Mark::Done);
    out.push(id.clone());
    Ok(())
  }

  let mut marks = BTreeMap::new();
  let mut out = Vec::new();
  // BTreeMap iteration is sorted, so the output order is fixed.
  for id in edges.keys() {
    visit(id, edges, &mut marks, &mut Vec::new(), &mut out)?;
  }
  Ok(out)
}

#[cfg(test)]
mod tests {
  use super::*;
  use luthier_manifest::{ParseMode, Sha256Hash};
  use std::path::PathBuf;

  struct Fixture {
    packages: BTreeMap<PackageId, IndexEntry>,
  }

  impl PackageSource for Fixture {
    fn manifest(&self, id: &PackageId) -> Option<&Manifest> {
      self.packages.get(id).map(|e| &e.manifest)
    }
    fn entry(&self, id: &PackageId) -> Option<&IndexEntry> {
      self.packages.get(id)
    }
  }

  impl Fixture {
    fn new() -> Self {
      Self {
        packages: BTreeMap::new(),
      }
    }

    /// Adds a plugin with the given releases and per-release dependencies.
    fn add(self, id: &str, releases: &[(&str, &[&str])]) -> Self {
      let mut lines = vec![
        "schema = 1".to_string(),
        format!("id = \"{id}\""),
        format!("name = \"{id}\""),
        "kind = \"plugin\"".to_string(),
        "category = \"instrument\"".to_string(),
        "license = { kind = \"open-source\", spdx = \"MIT\" }".to_string(),
      ];
      for (version, deps) in releases {
        lines.push("\n[[releases]]".to_string());
        lines.push(format!("version = \"{version}\""));
        if !deps.is_empty() {
          let quoted: Vec<String> = deps.iter().map(|d| format!("\"{d}\"")).collect();
          lines.push(format!("dependencies = [{}]", quoted.join(", ")));
        }
        lines.extend(artifact_lines(id));
      }
      self.insert(&lines.join("\n"), id)
    }

    fn add_external(self, id: &str) -> Self {
      let lines = [
        "schema = 1".to_string(),
        format!("id = \"{id}\""),
        format!("name = \"{id}\""),
        "kind = \"external\"".to_string(),
        "category = \"instrument\"".to_string(),
        format!("provisioning_hint = \"Install {id} from your distribution.\""),
        "license = { kind = \"open-source\", spdx = \"BSD-2-Clause\" }".to_string(),
        "\n[[detect]]".to_string(),
        "format = \"vst3\"".to_string(),
        format!("name = \"{id}.vst3\""),
      ];
      self.insert(&lines.join("\n"), id)
    }

    fn insert(mut self, text: &str, id: &str) -> Self {
      let manifest = luthier_manifest::from_toml(text, id, ParseMode::Strict)
        .unwrap_or_else(|e| panic!("fixture {id} should parse: {e}"))
        .manifest;
      self.packages.insert(
        manifest.id.clone(),
        IndexEntry {
          manifest,
          path: PathBuf::from(format!("{id}.toml")),
          digest: Sha256Hash::from_bytes([0; 32]),
          unknown_fields: vec![],
          registry: "test".into(),
          notes: Vec::new(),
          summary: None,
        },
      );
      self
    }

    /// Adds a package whose rules must be derived from its archive, as
    /// everything from a source that carries none arrives.
    fn add_derived(mut self, id: &str, provides: &[&str]) -> Self {
      let quoted: Vec<String> = provides.iter().map(|p| format!("\"{p}\"")).collect();
      let text = [
        "schema = 1".to_string(),
        format!("id = \"{id}\""),
        format!("name = \"{id}\""),
        "kind = \"plugin\"".to_string(),
        "category = \"instrument\"".to_string(),
        "license = { kind = \"open-source\", spdx = \"MIT\" }".to_string(),
        "\n[[releases]]".to_string(),
        "version = \"1.0.0\"".to_string(),
        "\n[[releases.artifacts]]".to_string(),
        "target = { os = \"linux\", arch = \"x86_64\" }".to_string(),
        format!("source = {{ type = \"http\", url = \"https://e.invalid/{id}.zip\" }}"),
        "archive = \"zip\"".to_string(),
        "checksum = { sha256 = \"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855\" }".to_string(),
        format!("provides = [{}]", quoted.join(", ")),
        "derive_install = true".to_string(),
      ]
      .join("\n");
      let manifest = luthier_manifest::from_toml(&text, id, ParseMode::Strict)
        .unwrap_or_else(|e| panic!("fixture {id} should parse: {e}"))
        .manifest;
      self.packages.insert(
        manifest.id.clone(),
        IndexEntry {
          manifest,
          path: PathBuf::from(format!("{id}.toml")),
          digest: Sha256Hash::from_bytes([0; 32]),
          unknown_fields: vec![],
          registry: "test".into(),
          notes: Vec::new(),
          summary: None,
        },
      );
      self
    }
  }

  /// The artifact stanza every fixture release shares.
  fn artifact_lines(id: &str) -> Vec<String> {
    vec![
            "\n[[releases.artifacts]]".to_string(),
            "target = { os = \"linux\", arch = \"x86_64\" }".to_string(),
            format!("source = {{ type = \"http\", url = \"https://e.invalid/{id}.tar.gz\" }}"),
            "archive = \"tar.gz\"".to_string(),
            "checksum = { sha256 = \"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855\" }".to_string(),
            "provides = [\"clap\"]".to_string(),
            format!("install = [{{ format = \"clap\", source = \"{id}.clap\", kind = \"file\" }}]"),
        ]
  }

  /// Resolving one package on its own, for the error rather than the order.
  fn resolve_one(fixture: &Fixture, id_: &str) -> Result<Vec<String>> {
    resolve_ids(fixture, &[id_])
  }

  #[test]
  fn a_release_with_nothing_derivable_is_refused_before_it_is_fetched() {
    // The case this exists for: the Open Audio Stack registry says a
    // release's Linux archive holds an `elf` or a `so`, which is a VST2
    // build or a standalone program. Neither yields a rule, so the install
    // used to download the whole thing and then refuse it.
    let fixture = Fixture::new().add_derived("standalone", &[]);
    let err = resolve_one(&fixture, "standalone").unwrap_err();

    assert!(err.to_string().contains("nothing"), "{err}");
    assert!(err.to_string().contains("standalone"), "{err}");
    // And it says why, rather than leaving the user to guess at a flag.
    let hint = err.hint().unwrap_or_default();
    assert!(hint.contains("VST2"), "{hint}");
  }

  #[test]
  fn sample_content_resolves_because_its_rule_is_read_from_the_archive_shape() {
    // A library declares `library` and nothing else. The archive's shape
    // says where the content is, so there is something to plan.
    let fixture = Fixture::new().add_derived("kit", &["library"]);
    assert_eq!(resolve_one(&fixture, "kit").unwrap(), vec!["kit"]);
  }

  #[test]
  fn a_release_that_declares_a_derivable_format_resolves() {
    // The claim is upstream's and unverified, which is the point: it is
    // enough to plan on, and the derivation checks it against the real
    // archive once the bytes are there.
    let fixture = Fixture::new().add_derived("plug", &["clap"]);
    assert_eq!(resolve_one(&fixture, "plug").unwrap(), vec!["plug"]);
  }

  fn id(s: &str) -> PackageId {
    PackageId::new(s).unwrap()
  }

  fn linux() -> Target {
    Target::new(luthier_manifest::Os::Linux, luthier_manifest::Arch::X86_64)
  }

  fn resolve_ids(fixture: &Fixture, roots: &[&str]) -> Result<Vec<String>> {
    let roots: Vec<PackageId> = roots.iter().map(|r| id(r)).collect();
    let state = State::default();
    let detected = BTreeSet::new();
    let resolution = resolve(
      fixture,
      &ResolveRequest {
        roots: &roots,
        target: &linux(),
        state: &state,
        detected_externals: &detected,
        hold_others: false,
        force: false,
        required_versions: &BTreeMap::new(),
        leaving: &BTreeSet::new(),
        held: &BTreeSet::new(),
        keep_installed: false,
        formats: &crate::formats::FormatSelection::DEFAULT,
      },
    )?;
    Ok(
      resolution
        .order
        .iter()
        .map(|p| p.id().to_string())
        .collect(),
    )
  }

  #[test]
  fn dependencies_are_installed_before_dependents() {
    let fixture = Fixture::new()
      .add("vsco2", &[("1.0.0", &["engine"])])
      .add("engine", &[("1.0.0", &[])]);
    assert_eq!(
      resolve_ids(&fixture, &["vsco2"]).unwrap(),
      vec!["engine", "vsco2"]
    );
  }

  #[test]
  fn a_diamond_installs_each_package_once() {
    let fixture = Fixture::new()
      .add("top", &[("1.0.0", &["left", "right"])])
      .add("left", &[("1.0.0", &["base"])])
      .add("right", &[("1.0.0", &["base"])])
      .add("base", &[("1.0.0", &[])]);
    let order = resolve_ids(&fixture, &["top"]).unwrap();
    assert_eq!(order.len(), 4);
    assert_eq!(order[0], "base");
    assert_eq!(order[3], "top");
    assert!(order.iter().position(|p| p == "base") < order.iter().position(|p| p == "left"));
  }

  #[test]
  fn resolution_is_deterministic() {
    // §57: the same inputs must always give the same plan, or a future lock
    // file means nothing.
    let fixture = Fixture::new()
      .add("top", &[("1.0.0", &["a", "b", "c"])])
      .add("a", &[("1.0.0", &["shared"])])
      .add("b", &[("1.0.0", &["shared"])])
      .add("c", &[("1.0.0", &["shared"])])
      .add("shared", &[("1.0.0", &[])]);
    let first = resolve_ids(&fixture, &["top"]).unwrap();
    for _ in 0..10 {
      assert_eq!(resolve_ids(&fixture, &["top"]).unwrap(), first);
    }
  }

  #[test]
  fn a_cycle_is_reported_with_the_path() {
    let fixture = Fixture::new()
      .add("a", &[("1.0.0", &["b"])])
      .add("b", &[("1.0.0", &["c"])])
      .add("c", &[("1.0.0", &["a"])]);
    let err = resolve_ids(&fixture, &["a"]).unwrap_err();
    let text = err.to_string();
    assert!(text.contains("dependency cycle"), "{text}");
    assert!(
      text.contains("->"),
      "the cycle path should be shown: {text}"
    );
  }

  #[test]
  fn the_highest_matching_release_is_selected() {
    let fixture = Fixture::new().add(
      "surge-xt",
      &[("1.3.2", &[]), ("1.3.4", &[]), ("1.3.3", &[])],
    );
    let roots = vec![id("surge-xt")];
    let state = State::default();
    let detected = BTreeSet::new();
    let resolution = resolve(
      &fixture,
      &ResolveRequest {
        roots: &roots,
        target: &linux(),
        state: &state,
        detected_externals: &detected,
        hold_others: false,
        force: false,
        required_versions: &BTreeMap::new(),
        leaving: &BTreeSet::new(),
        held: &BTreeSet::new(),
        keep_installed: false,
        formats: &crate::formats::FormatSelection::DEFAULT,
      },
    )
    .unwrap();
    // Declaration order in the file must not matter.
    assert_eq!(resolution.order[0].version, Version::new(1, 3, 4));
  }

  #[test]
  fn a_pre_release_is_picked_only_where_nothing_stable_is() {
    let fixture = Fixture::new()
      .add("foo", &[("1.0.0", &[]), ("2.0.0-beta.1", &[])])
      .add("early", &[("0.1.0-alpha", &[])])
      .add("needy", &[("1.0.0", &["early"])]);
    let fresh = resolve_in(&fixture, &State::default(), &["foo", "needy"]).unwrap();
    assert_eq!(version_of(&fresh, "foo"), "1.0.0");
    // Needed at no version in particular, which a pre-release meets.
    assert_eq!(version_of(&fresh, "early"), "0.1.0-alpha");

    // Someone on the pre-release is not taken back to the older release.
    let state = installed(&[("foo", "2.0.0-beta.1", &[])]);
    let upgrade = resolve_in(&fixture, &state, &["foo"]).unwrap();
    assert_eq!(version_of(&upgrade, "foo"), "2.0.0-beta.1");
  }

  #[test]
  fn a_package_listed_only_in_summary_is_refused_by_name() {
    let mut fixture = Fixture::new().add("wstd-eq", &[("1.1.0", &[])]);
    let id = PackageId::new("wstd-eq").unwrap();
    fixture.packages.get_mut(&id).unwrap().summary = Some(crate::registry::Summary {
      formats: Vec::new(),
      unavailable: Some("the network is down".into()),
    });

    let err = resolve_ids(&fixture, &["wstd-eq"]).unwrap_err();
    assert!(
      matches!(&err, Error::Resolve(ResolveError::OnlyListed { id: named, .. }) if *named == id),
      "{err}"
    );
    assert!(err.to_string().contains("the network is down"), "{err}");
  }

  #[test]
  fn an_unknown_package_suggests_searching() {
    let fixture = Fixture::new();
    let err = resolve_ids(&fixture, &["nope"]).unwrap_err();
    assert!(
      matches!(err, Error::Resolve(ResolveError::NotFound { .. })),
      "{err}"
    );
    assert!(err.hint().unwrap().contains("luthier search"));
  }

  #[test]
  fn an_external_dependency_is_reported_not_downloaded() {
    // The sfizz case: no redistributable Linux binary exists, so the
    // resolver records the requirement and leaves it to the user.
    let fixture = Fixture::new()
      .add("vsco2", &[("1.0.0", &["sfizz"])])
      .add_external("sfizz");
    let roots = vec![id("vsco2")];
    let state = State::default();
    let detected = BTreeSet::new();
    let resolution = resolve(
      &fixture,
      &ResolveRequest {
        roots: &roots,
        target: &linux(),
        state: &state,
        detected_externals: &detected,
        hold_others: false,
        force: false,
        required_versions: &BTreeMap::new(),
        leaving: &BTreeSet::new(),
        held: &BTreeSet::new(),
        keep_installed: false,
        formats: &crate::formats::FormatSelection::DEFAULT,
      },
    )
    .unwrap();

    assert_eq!(resolution.order.len(), 1, "only vsco2 is downloadable");
    assert_eq!(resolution.order[0].id().as_str(), "vsco2");
    let missing: Vec<&ExternalRequirement> = resolution.missing_externals().collect();
    assert_eq!(missing.len(), 1);
    assert_eq!(missing[0].id.as_str(), "sfizz");
    assert!(
      missing[0]
        .provisioning_hint
        .as_ref()
        .unwrap()
        .contains("distribution")
    );
  }

  #[test]
  fn a_detected_external_counts_as_satisfied() {
    let fixture = Fixture::new()
      .add("vsco2", &[("1.0.0", &["sfizz"])])
      .add_external("sfizz");
    let roots = vec![id("vsco2")];
    let state = State::default();
    let detected = BTreeSet::from([id("sfizz")]);
    let resolution = resolve(
      &fixture,
      &ResolveRequest {
        roots: &roots,
        target: &linux(),
        state: &state,
        detected_externals: &detected,
        hold_others: false,
        force: false,
        required_versions: &BTreeMap::new(),
        leaving: &BTreeSet::new(),
        held: &BTreeSet::new(),
        keep_installed: false,
        formats: &crate::formats::FormatSelection::DEFAULT,
      },
    )
    .unwrap();
    assert_eq!(resolution.missing_externals().count(), 0);
  }

  #[test]
  fn roots_are_explicit_and_dependencies_are_not() {
    let fixture = Fixture::new()
      .add("vsco2", &[("1.0.0", &["engine"])])
      .add("engine", &[("1.0.0", &[])]);
    let roots = vec![id("vsco2")];
    let state = State::default();
    let detected = BTreeSet::new();
    let resolution = resolve(
      &fixture,
      &ResolveRequest {
        roots: &roots,
        target: &linux(),
        state: &state,
        detected_externals: &detected,
        hold_others: false,
        force: false,
        required_versions: &BTreeMap::new(),
        leaving: &BTreeSet::new(),
        held: &BTreeSet::new(),
        keep_installed: false,
        formats: &crate::formats::FormatSelection::DEFAULT,
      },
    )
    .unwrap();
    let reasons: BTreeMap<&str, InstallReason> = resolution
      .order
      .iter()
      .map(|p| (p.id().as_str(), p.reason))
      .collect();
    assert_eq!(reasons["vsco2"], InstallReason::Explicit);
    // This is what later lets `luthier autoremove` call engine an orphan (§24).
    assert_eq!(reasons["engine"], InstallReason::Dependency);
  }

  #[test]
  fn a_version_requirement_narrows_the_selection() {
    let fixture = Fixture::new()
      .add("app", &[("1.0.0", &[])])
      .add("lib", &[("1.0.0", &[]), ("2.0.0", &[])]);
    // Rebuild `app` with a constrained dependency on lib.
    let mut lines = vec![
      "schema = 1".to_string(),
      "id = \"app\"".to_string(),
      "name = \"app\"".to_string(),
      "kind = \"plugin\"".to_string(),
      "category = \"instrument\"".to_string(),
      "license = { kind = \"open-source\", spdx = \"MIT\" }".to_string(),
      "\n[[releases]]".to_string(),
      "version = \"1.0.0\"".to_string(),
      "dependencies = [{ id = \"lib\", version = \"<2.0.0\" }]".to_string(),
    ];
    lines.extend(artifact_lines("app"));
    let fixture = fixture.insert(&lines.join("\n"), "app");

    let roots = vec![id("app")];
    let state = State::default();
    let detected = BTreeSet::new();
    let resolution = resolve(
      &fixture,
      &ResolveRequest {
        roots: &roots,
        target: &linux(),
        state: &state,
        detected_externals: &detected,
        hold_others: false,
        force: false,
        required_versions: &BTreeMap::new(),
        leaving: &BTreeSet::new(),
        held: &BTreeSet::new(),
        keep_installed: false,
        formats: &crate::formats::FormatSelection::DEFAULT,
      },
    )
    .unwrap();
    let lib = resolution
      .order
      .iter()
      .find(|p| p.id().as_str() == "lib")
      .unwrap();
    assert_eq!(
      lib.version,
      Version::new(1, 0, 0),
      "2.0.0 is excluded by the requirement"
    );
  }

  #[test]
  fn a_package_with_no_artifact_for_this_target_is_reported() {
    let fixture = Fixture::new().add("mac-only", &[("1.0.0", &[])]);
    let roots = vec![id("mac-only")];
    let state = State::default();
    let detected = BTreeSet::new();
    let other_target = Target::new(luthier_manifest::Os::Macos, luthier_manifest::Arch::Aarch64);
    let err = resolve(
      &fixture,
      &ResolveRequest {
        roots: &roots,
        target: &other_target,
        state: &state,
        detected_externals: &detected,
        hold_others: false,
        force: false,
        required_versions: &BTreeMap::new(),
        leaving: &BTreeSet::new(),
        held: &BTreeSet::new(),
        keep_installed: false,
        formats: &crate::formats::FormatSelection::DEFAULT,
      },
    )
    .unwrap_err();
    assert!(err.to_string().contains("no release for"), "{err}");
  }

  /// A state with `packages` installed, as `(id, version, dependencies)`,
  /// every one explicit.
  fn installed(packages: &[(&str, &str, &[&str])]) -> State {
    let mut state = State::default();
    for (name, version, deps) in packages {
      state.packages.insert(
        id(name),
        crate::state::InstalledPackage {
          chosen_formats: None,
          id: id(name),
          name: (*name).into(),
          version: version.parse().unwrap(),
          registry: "test".into(),
          manifest_digest: Sha256Hash::from_bytes([0; 32]),
          reason: InstallReason::Explicit,
          pin: None,
          installed_at: jiff::Timestamp::UNIX_EPOCH,
          formats: vec![],
          content: vec![],
          artifacts: vec![],
          dependencies: deps.iter().map(|d| id(d)).collect(),
          files: vec![],
        },
      );
    }
    state
  }

  fn resolve_in<'a>(fixture: &'a Fixture, state: &State, roots: &[&str]) -> Result<Resolution<'a>> {
    let roots: Vec<PackageId> = roots.iter().map(|r| id(r)).collect();
    resolve(
      fixture,
      &ResolveRequest {
        roots: &roots,
        target: &linux(),
        state,
        detected_externals: &BTreeSet::new(),
        hold_others: false,
        force: false,
        required_versions: &BTreeMap::new(),
        leaving: &BTreeSet::new(),
        held: &BTreeSet::new(),
        keep_installed: false,
        formats: &crate::formats::FormatSelection::DEFAULT,
      },
    )
  }

  /// As [`resolve_in`], forced, as `install --force` resolves.
  fn forced_in<'a>(fixture: &'a Fixture, state: &State, roots: &[&str]) -> Result<Resolution<'a>> {
    let roots: Vec<PackageId> = roots.iter().map(|r| id(r)).collect();
    resolve(
      fixture,
      &ResolveRequest {
        roots: &roots,
        target: &linux(),
        state,
        detected_externals: &BTreeSet::new(),
        hold_others: false,
        force: true,
        required_versions: &BTreeMap::new(),
        leaving: &BTreeSet::new(),
        held: &BTreeSet::new(),
        keep_installed: false,
        formats: &crate::formats::FormatSelection::DEFAULT,
      },
    )
  }

  fn disposition_of(resolution: &Resolution<'_>, name: &str) -> Disposition {
    resolution
      .order
      .iter()
      .find(|p| p.id().as_str() == name)
      .map(|p| p.disposition.clone())
      .unwrap_or_else(|| panic!("{name} is not in the resolution"))
  }

  #[test]
  fn forcing_a_package_at_the_installed_version_reinstalls_it() {
    let fixture = Fixture::new().add("foo", &[("1.0.0", &[])]);
    let state = installed(&[("foo", "1.0.0", &[])]);

    let resolution = forced_in(&fixture, &state, &["foo"]).unwrap();
    assert_eq!(disposition_of(&resolution, "foo"), Disposition::Reinstall);
  }

  #[test]
  fn forcing_reinstalls_what_the_package_needs_too() {
    let fixture = Fixture::new()
      .add("app", &[("1.0.0", &["lib"])])
      .add("lib", &[("1.0.0", &[])]);
    let state = installed(&[("app", "1.0.0", &["lib"]), ("lib", "1.0.0", &[])]);

    let resolution = forced_in(&fixture, &state, &["app"]).unwrap();
    assert_eq!(disposition_of(&resolution, "lib"), Disposition::Reinstall);
  }

  #[test]
  fn forcing_a_package_with_a_newer_release_upgrades_it() {
    let fixture = Fixture::new().add("foo", &[("1.0.0", &[]), ("2.0.0", &[])]);
    let state = installed(&[("foo", "1.0.0", &[])]);

    let resolution = forced_in(&fixture, &state, &["foo"]).unwrap();
    assert_eq!(
      disposition_of(&resolution, "foo"),
      Disposition::Upgrade {
        from: "1.0.0".parse().unwrap()
      }
    );
  }

  #[test]
  fn forcing_installs_what_is_not_installed() {
    let fixture = Fixture::new().add("foo", &[("1.0.0", &[])]);

    let resolution = forced_in(&fixture, &State::default(), &["foo"]).unwrap();
    assert_eq!(disposition_of(&resolution, "foo"), Disposition::Install);
  }

  /// As [`resolve_in`], for an import: installed packages stay where they
  /// are wherever that still fits.
  fn import_in<'a>(fixture: &'a Fixture, state: &State, roots: &[&str]) -> Result<Resolution<'a>> {
    let roots: Vec<PackageId> = roots.iter().map(|r| id(r)).collect();
    resolve(
      fixture,
      &ResolveRequest {
        roots: &roots,
        target: &linux(),
        state,
        detected_externals: &BTreeSet::new(),
        hold_others: false,
        force: false,
        required_versions: &BTreeMap::new(),
        leaving: &BTreeSet::new(),
        held: &BTreeSet::new(),
        keep_installed: true,
        formats: &crate::formats::FormatSelection::DEFAULT,
      },
    )
  }

  /// A plugin whose releases each carry a `dependencies` line as written,
  /// so a requirement can name a version.
  fn requiring(fixture: Fixture, id: &str, releases: &[(&str, &str)]) -> Fixture {
    let mut lines = vec![
      "schema = 1".to_string(),
      format!("id = \"{id}\""),
      format!("name = \"{id}\""),
      "kind = \"plugin\"".to_string(),
      "category = \"instrument\"".to_string(),
      "license = { kind = \"open-source\", spdx = \"MIT\" }".to_string(),
    ];
    for (version, dependencies) in releases {
      lines.push("\n[[releases]]".to_string());
      lines.push(format!("version = \"{version}\""));
      lines.push(format!("dependencies = {dependencies}"));
      lines.extend(artifact_lines(id));
    }
    fixture.insert(&lines.join("\n"), id)
  }

  /// As [`resolve_in`], moving nothing past what the rest needs.
  fn beside_the_rest<'a>(
    fixture: &'a Fixture,
    state: &State,
    roots: &[&str],
  ) -> Result<Resolution<'a>> {
    let roots: Vec<PackageId> = roots.iter().map(|r| id(r)).collect();
    resolve(
      fixture,
      &ResolveRequest {
        roots: &roots,
        target: &linux(),
        state,
        detected_externals: &BTreeSet::new(),
        hold_others: true,
        force: false,
        required_versions: &BTreeMap::new(),
        leaving: &BTreeSet::new(),
        held: &BTreeSet::new(),
        keep_installed: false,
        formats: &crate::formats::FormatSelection::DEFAULT,
      },
    )
  }

  #[test]
  fn whether_two_requirers_fit_does_not_depend_on_their_names() {
    // `mid` is decided after `alpha` and before `zeta` has said it needs
    // less than 2.
    for older in ["alpha", "zeta"] {
      let newer = if older == "alpha" { "zeta" } else { "alpha" };
      let fixture = Fixture::new().add("mid", &[("1.0.0", &[]), ("2.0.0", &[])]);
      let fixture = requiring(
        fixture,
        older,
        &[("1.0.0", "[{ id = \"mid\", version = \"<2\" }]")],
      );
      let fixture = requiring(fixture, newer, &[("1.0.0", "[\"mid\"]")]);
      let resolution = resolve_in(&fixture, &State::default(), &["alpha", "zeta"]).unwrap();
      assert_eq!(version_of(&resolution, "mid"), "1.0.0", "{older} needs <2");
    }
  }

  #[test]
  fn requirers_that_cannot_be_met_together_are_still_a_conflict() {
    let fixture = Fixture::new().add("mid", &[("1.0.0", &[]), ("2.0.0", &[])]);
    let fixture = requiring(
      fixture,
      "alpha",
      &[("1.0.0", "[{ id = \"mid\", version = \">=2\" }]")],
    );
    let fixture = requiring(
      fixture,
      "zeta",
      &[("1.0.0", "[{ id = \"mid\", version = \"<2\" }]")],
    );
    let err = resolve_in(&fixture, &State::default(), &["alpha", "zeta"]).unwrap_err();
    assert!(
      matches!(err, Error::Resolve(ResolveError::Conflict { .. })),
      "{err}"
    );
  }

  #[test]
  fn an_install_moves_nothing_past_what_another_installed_package_needs() {
    let fixture = Fixture::new()
      .add("lib", &[("1.0.0", &[]), ("1.5.0", &[]), ("2.0.0", &[])])
      .add("new", &[("1.0.0", &["lib"])]);
    let fixture = requiring(
      fixture,
      "old",
      &[("1.0.0", "[{ id = \"lib\", version = \"<2\" }]")],
    );
    let state = installed(&[("old", "1.0.0", &["lib"]), ("lib", "1.0.0", &[])]);
    let resolution = beside_the_rest(&fixture, &state, &["new"]).unwrap();
    assert_eq!(version_of(&resolution, "lib"), "1.5.0");

    // Where the two cannot both be met, it is refused, naming who stands
    // in the way.
    let fixture = requiring(
      fixture,
      "new",
      &[("1.0.0", "[{ id = \"lib\", version = \">=2\" }]")],
    );
    let err = beside_the_rest(&fixture, &state, &["new"]).unwrap_err();
    assert!(err.to_string().contains("old needs <2"), "{err}");
  }

  #[test]
  fn a_package_pinned_at_a_version_no_longer_published_stays() {
    let fixture = Fixture::new()
      .add("foo", &[("2.0.0", &["lib"])])
      .add("lib", &[("1.0.0", &[]), ("2.0.0", &[])]);
    let mut state = installed(&[("foo", "1.0.0", &["lib"]), ("lib", "1.0.0", &[])]);
    state.packages.get_mut(&id("foo")).unwrap().pin = Some(Version::new(1, 0, 0));
    let resolution = resolve_in(&fixture, &state, &["foo", "lib"]).unwrap();
    assert!(
      resolution
        .kept
        .iter()
        .any(|k| k.id == id("foo") && k.version == Version::new(1, 0, 0)),
      "{:?}",
      resolution.kept
    );
    assert_eq!(version_of(&resolution, "lib"), "1.0.0");
  }

  #[test]
  fn a_missing_external_stops_only_what_is_new_to_it() {
    let fixture = Fixture::new()
      .add("app", &[("1.0.0", &["engine"]), ("2.0.0", &["engine"])])
      .add("other", &[("1.0.0", &[]), ("2.0.0", &[])])
      .add_external("engine");
    let state = installed(&[("app", "1.0.0", &["engine"]), ("other", "1.0.0", &[])]);
    let upgrade = resolve_in(&fixture, &state, &["app", "other"]).unwrap();
    assert_eq!(upgrade.missing_externals().count(), 0);

    let install = resolve_in(&fixture, &State::default(), &["app"]).unwrap();
    assert_eq!(install.missing_externals().count(), 1);
    let forced = forced_in(
      &fixture,
      &installed(&[("app", "2.0.0", &["engine"])]),
      &["app"],
    );
    assert_eq!(forced.unwrap().missing_externals().count(), 1);
  }

  #[test]
  fn an_import_leaves_installed_packages_where_they_are() {
    let fixture = Fixture::new()
      .add("app", &[("1.0.0", &["lib"]), ("2.0.0", &["lib"])])
      .add("lib", &[("1.0.0", &[]), ("1.1.0", &[])]);
    let state = installed(&[("app", "1.0.0", &["lib"]), ("lib", "1.0.0", &[])]);

    let imported = import_in(&fixture, &state, &["app"]).unwrap();
    assert_eq!(version_of(&imported, "app"), "1.0.0");
    assert_eq!(version_of(&imported, "lib"), "1.0.0");
    assert!(
      imported
        .order
        .iter()
        .all(|p| p.disposition == Disposition::Satisfied)
    );

    // An install is what moves them, as it always has.
    let installed = resolve_in(&fixture, &state, &["app"]).unwrap();
    assert_eq!(version_of(&installed, "app"), "2.0.0");
    assert_eq!(version_of(&installed, "lib"), "1.1.0");
  }

  #[test]
  fn an_import_moves_off_a_yanked_release() {
    let mut fixture = Fixture::new()
      .add("app", &[("1.0.0", &["lib"])])
      .add("lib", &[("1.0.0", &[]), ("1.0.1", &[])]);
    let entry = fixture.packages.get_mut(&id("lib")).unwrap();
    entry
      .manifest
      .releases
      .iter_mut()
      .find(|r| r.version == Version::new(1, 0, 0))
      .unwrap()
      .yanked = Some("broken".into());
    let state = installed(&[("app", "1.0.0", &["lib"]), ("lib", "1.0.0", &[])]);

    let imported = import_in(&fixture, &state, &["app"]).unwrap();
    assert_eq!(version_of(&imported, "app"), "1.0.0");
    assert_eq!(version_of(&imported, "lib"), "1.0.1");
  }

  #[test]
  fn an_import_moves_an_installed_package_a_requirer_reached_later_needs_newer() {
    // `lib` is decided before `zeta` says it needs 2: kept at 1.0.0 first,
    // then let go of, rather than refused as a conflict.
    let fixture = Fixture::new()
      .add("lib", &[("1.0.0", &[]), ("2.0.0", &[])])
      .add("alpha", &[("1.0.0", &["lib"])]);
    let fixture = requiring(
      fixture,
      "zeta",
      &[("1.0.0", "[{ id = \"lib\", version = \">=2\" }]")],
    );
    let state = installed(&[("alpha", "1.0.0", &["lib"]), ("lib", "1.0.0", &[])]);
    let resolution = import_in(&fixture, &state, &["alpha", "zeta"]).unwrap();
    assert_eq!(version_of(&resolution, "lib"), "2.0.0");
    assert_eq!(version_of(&resolution, "alpha"), "1.0.0");
  }

  #[test]
  fn an_import_moves_an_installed_requirer_that_holds_a_dependency_back() {
    // `app` 1.0.0, installed, needs `lib` below 2, and `zeta` needs 2: the
    // clash is on `lib`, which was never kept, so it is `app` that moves —
    // as far as a plain install would have taken it.
    let fixture = Fixture::new().add("lib", &[("1.0.0", &[]), ("2.0.0", &[])]);
    let fixture = requiring(
      fixture,
      "app",
      &[
        ("1.0.0", "[{ id = \"lib\", version = \"<2\" }]"),
        ("2.0.0", "[\"lib\"]"),
      ],
    );
    let fixture = requiring(
      fixture,
      "zeta",
      &[("1.0.0", "[{ id = \"lib\", version = \">=2\" }]")],
    );
    let state = installed(&[("app", "1.0.0", &["lib"]), ("lib", "1.0.0", &[])]);
    let resolution = import_in(&fixture, &state, &["app", "zeta"]).unwrap();
    assert_eq!(version_of(&resolution, "app"), "2.0.0");
    assert_eq!(version_of(&resolution, "lib"), "2.0.0");
  }

  #[test]
  fn an_import_moves_a_kept_requirer_when_both_requirements_arrive_first() {
    // As above, but `zlib` sorts after `beta`: both requirements are known
    // before it is decided, so no version fits rather than one clashing.
    let fixture = Fixture::new().add("zlib", &[("1.0.0", &[]), ("2.0.0", &[])]);
    let fixture = requiring(
      fixture,
      "app",
      &[
        ("1.0.0", "[{ id = \"zlib\", version = \"<2\" }]"),
        ("2.0.0", "[\"zlib\"]"),
      ],
    );
    let fixture = requiring(
      fixture,
      "beta",
      &[("1.0.0", "[{ id = \"zlib\", version = \">=2\" }]")],
    );
    let state = installed(&[("app", "1.0.0", &["zlib"]), ("zlib", "1.0.0", &[])]);
    let resolution = import_in(&fixture, &state, &["app", "beta"]).unwrap();
    assert_eq!(version_of(&resolution, "app"), "2.0.0");
    assert_eq!(version_of(&resolution, "zlib"), "2.0.0");
  }

  #[test]
  fn an_import_moves_only_the_requirer_in_the_way() {
    // `alpha` needs any `lib`, so the clash between `app` and `zeta` is
    // none of its doing: it stays at the version installed.
    let fixture = Fixture::new()
      .add("lib", &[("1.0.0", &[]), ("2.0.0", &[])])
      .add("alpha", &[("1.0.0", &["lib"]), ("2.0.0", &["lib"])]);
    let fixture = requiring(
      fixture,
      "app",
      &[
        ("1.0.0", "[{ id = \"lib\", version = \"<2\" }]"),
        ("2.0.0", "[\"lib\"]"),
      ],
    );
    let fixture = requiring(
      fixture,
      "zeta",
      &[("1.0.0", "[{ id = \"lib\", version = \">=2\" }]")],
    );
    let state = installed(&[
      ("alpha", "1.0.0", &["lib"]),
      ("app", "1.0.0", &["lib"]),
      ("lib", "1.0.0", &[]),
    ]);
    let resolution = import_in(&fixture, &state, &["alpha", "app", "zeta"]).unwrap();
    assert_eq!(version_of(&resolution, "alpha"), "1.0.0");
    assert_eq!(version_of(&resolution, "app"), "2.0.0");
    assert_eq!(version_of(&resolution, "lib"), "2.0.0");
  }

  #[test]
  fn an_import_that_cannot_be_resolved_says_why_once_nothing_is_kept() {
    // `app` needs `zlib` below 2 in every release: letting go of it changes
    // nothing, and the error is the one a plain install gives.
    let fixture = Fixture::new().add("zlib", &[("1.0.0", &[]), ("2.0.0", &[])]);
    let fixture = requiring(
      fixture,
      "app",
      &[("1.0.0", "[{ id = \"zlib\", version = \"<2\" }]")],
    );
    let fixture = requiring(
      fixture,
      "beta",
      &[("1.0.0", "[{ id = \"zlib\", version = \">=2\" }]")],
    );
    let state = installed(&[("app", "1.0.0", &["zlib"]), ("zlib", "1.0.0", &[])]);
    let imported = import_in(&fixture, &state, &["app", "beta"]).unwrap_err();
    let installed = resolve_in(&fixture, &state, &["app", "beta"]).unwrap_err();
    assert_eq!(imported.to_string(), installed.to_string());
    assert!(
      matches!(
        imported,
        Error::Resolve(ResolveError::NoMatchingVersion { .. })
      ),
      "{imported}"
    );
  }

  fn version_of(resolution: &Resolution<'_>, name: &str) -> String {
    resolution
      .order
      .iter()
      .find(|p| p.id().as_str() == name)
      .map(|p| p.version.to_string())
      .or_else(|| {
        resolution
          .kept
          .iter()
          .find(|k| k.id.as_str() == name)
          .map(|k| k.version.to_string())
      })
      .unwrap_or_else(|| panic!("{name} is not in the resolution"))
  }

  #[test]
  fn an_installed_dependency_no_source_carries_is_kept_as_it_is() {
    // `gone` left every source. `app` still needs it and still resolves,
    // against the copy installed.
    let fixture = Fixture::new().add("app", &[("2.0.0", &["gone"])]);
    let state = installed(&[("app", "1.0.0", &["gone"]), ("gone", "1.0.0", &[])]);
    let resolution = resolve_in(&fixture, &state, &["app"]).unwrap();
    assert_eq!(version_of(&resolution, "app"), "2.0.0");
    assert_eq!(
      resolution.kept,
      vec![KeptPackage {
        id: id("gone"),
        version: Version::new(1, 0, 0),
      }]
    );
  }

  #[test]
  fn what_a_gone_package_needs_stays_whichever_is_reached_first() {
    // `old` left every source and needs `lib`. `alpha` and `zeta` need
    // `lib` too, and sort on either side of it: held either way, and from
    // the copy installed, though the registry dropped 1.0.0.
    let fixture = Fixture::new()
      .add("lib", &[("2.0.0", &[])])
      .add("alpha", &[("1.0.0", &["lib"])])
      .add("zeta", &[("1.0.0", &["lib"])]);
    let state = installed(&[("old", "1.0.0", &["lib"]), ("lib", "1.0.0", &[])]);
    for roots in [&["alpha"][..], &["zeta"][..], &["alpha", "zeta"][..]] {
      let resolution = resolve_in(&fixture, &state, roots).unwrap();
      assert_eq!(version_of(&resolution, "lib"), "1.0.0", "{roots:?}");
    }
  }

  #[test]
  fn a_requirement_a_held_package_cannot_meet_names_what_holds_it() {
    // `lib` is decided before `zeta` asks for more: the conflict is still
    // said as the hold it is, not as a plain conflict.
    let fixture = Fixture::new()
      .add("lib", &[("1.0.0", &[]), ("2.0.0", &[])])
      .add("alpha", &[("1.0.0", &["lib"])])
      .insert(
        &[
          "schema = 1",
          "id = \"zeta\"",
          "name = \"zeta\"",
          "kind = \"plugin\"",
          "category = \"instrument\"",
          "license = { kind = \"open-source\", spdx = \"MIT\" }",
          "\n[[releases]]",
          "version = \"1.0.0\"",
          "dependencies = [{ id = \"lib\", version = \">=2\" }]",
        ]
        .iter()
        .map(ToString::to_string)
        .chain(artifact_lines("zeta"))
        .collect::<Vec<_>>()
        .join("\n"),
        "zeta",
      );
    let state = installed(&[("old", "1.0.0", &["lib"]), ("lib", "1.0.0", &[])]);
    let err = resolve_in(&fixture, &state, &["alpha", "zeta"]).unwrap_err();
    let message = err.to_string();
    assert!(
      message.contains("zeta needs lib >=2, but lib stays at 1.0.0: old needs it"),
      "{message}"
    );
  }

  #[test]
  fn what_a_gone_package_needs_is_held_by_it_whatever_holds_it_too() {
    // `alpha`, held back, and `zeta`, which no source carries, both need
    // `d`. It stays even once `alpha` can move, because `zeta` needs it:
    // that is its reason, though `alpha` sorts first.
    let fixture = Fixture::new()
      .add("alpha", &[("1.0.0", &["d"])])
      .add("d", &[("1.0.0", &[])]);
    let state = installed(&[
      ("alpha", "1.0.0", &["d"]),
      ("zeta", "1.0.0", &["d"]),
      ("d", "1.0.0", &[]),
    ]);
    let held = BTreeSet::from([id("alpha")]);
    let frozen = frozen(
      &fixture,
      &state,
      &linux(),
      &BTreeSet::new(),
      &[],
      &held,
      &BTreeMap::new(),
    );
    assert_eq!(frozen.get(&id("alpha")), Some(&Frozen::HeldBack));
    assert_eq!(frozen.get(&id("zeta")), Some(&Frozen::NotCarried));
    assert_eq!(frozen.get(&id("d")), Some(&Frozen::NeededBy(id("zeta"))));
  }

  #[test]
  fn an_installed_package_listed_only_in_summary_is_held_as_unread() {
    // Its document could not be fetched: nothing says it has no build here,
    // so it is not reported as if it had none.
    let mut fixture = Fixture::new().add("foo", &[("1.0.0", &[])]);
    let entry = fixture.packages.get_mut(&id("foo")).unwrap();
    entry.manifest.releases[0].artifacts.clear();
    entry.summary = Some(crate::registry::Summary::default());
    let state = installed(&[("foo", "1.0.0", &[])]);
    let none = BTreeSet::new();
    let held = frozen(
      &fixture,
      &state,
      &linux(),
      &none,
      &[],
      &none,
      &BTreeMap::new(),
    );
    assert_eq!(held.get(&id("foo")), Some(&Frozen::Unread));

    // Read, and found to hold nothing installable: that one has no build.
    let entry = fixture.packages.get_mut(&id("foo")).unwrap();
    entry.summary.as_mut().unwrap().unavailable = Some("no file".into());
    let held = frozen(
      &fixture,
      &state,
      &linux(),
      &none,
      &[],
      &none,
      &BTreeMap::new(),
    );
    assert_eq!(held.get(&id("foo")), Some(&Frozen::NoReleaseForTarget));
  }

  #[test]
  fn a_package_whose_only_build_here_is_yanked_is_frozen() {
    // Resolution never picks a yanked release, so it is no build at all.
    let fixture = Fixture::new().add("foo", &[("1.0.0", &[])]);
    let mut fixture = fixture;
    let entry = fixture.packages.get_mut(&id("foo")).unwrap();
    entry.manifest.releases[0].yanked = Some("broken".into());
    let state = installed(&[("foo", "1.0.0", &[])]);
    let frozen = frozen(
      &fixture,
      &state,
      &linux(),
      &BTreeSet::new(),
      &[],
      &BTreeSet::new(),
      &BTreeMap::new(),
    );
    assert_eq!(frozen.get(&id("foo")), Some(&Frozen::NoReleaseForTarget));
    assert!(newest_installable(&fixture.packages[&id("foo")].manifest, &linux(), None).is_none());
  }

  #[test]
  fn reinstalling_a_package_no_source_carries_is_refused_and_says_why() {
    // `install --force` is what `verify` says repairs a package; with
    // nothing to fetch, "already installed" would hide that it cannot.
    let fixture = Fixture::new();
    let state = installed(&[("gone", "1.0.0", &[])]);
    let roots = [id("gone")];
    let err = resolve(
      &fixture,
      &ResolveRequest {
        roots: &roots,
        target: &linux(),
        state: &state,
        detected_externals: &BTreeSet::new(),
        hold_others: false,
        force: true,
        required_versions: &BTreeMap::new(),
        leaving: &BTreeSet::new(),
        held: &BTreeSet::new(),
        keep_installed: false,
        formats: &crate::formats::FormatSelection::DEFAULT,
      },
    )
    .unwrap_err();
    assert!(
      err.to_string().contains("gone 1.0.0 cannot be reinstalled"),
      "{err}"
    );
  }

  #[test]
  fn an_orphan_no_source_carries_holds_nothing() {
    // Nothing explicit needs `gone`: it is `autoremove`'s, and must not keep
    // `lib` from moving for what stays.
    let fixture = Fixture::new()
      .add("lib", &[("2.0.0", &[])])
      .add("plugin", &[("1.0.0", &["lib"])]);
    let mut state = installed(&[("gone", "1.0.0", &["lib"]), ("lib", "1.0.0", &[])]);
    for name in ["gone", "lib"] {
      state.packages.get_mut(&id(name)).unwrap().reason = InstallReason::Dependency;
    }
    let resolution = resolve_in(&fixture, &state, &["plugin"]).unwrap();
    assert_eq!(version_of(&resolution, "lib"), "2.0.0");
  }

  #[test]
  fn a_package_about_to_be_removed_holds_nothing() {
    let fixture = Fixture::new()
      .add("lib", &[("2.0.0", &[])])
      .add("plugin", &[("1.0.0", &["lib"])]);
    let state = installed(&[("old", "1.0.0", &["lib"]), ("lib", "1.0.0", &[])]);
    let roots = [id("plugin")];
    let leaving = BTreeSet::from([id("old"), id("lib")]);
    let resolution = resolve(
      &fixture,
      &ResolveRequest {
        roots: &roots,
        target: &linux(),
        state: &state,
        detected_externals: &BTreeSet::new(),
        hold_others: false,
        force: false,
        required_versions: &BTreeMap::new(),
        leaving: &leaving,
        held: &BTreeSet::new(),
        keep_installed: false,
        formats: &crate::formats::FormatSelection::DEFAULT,
      },
    )
    .unwrap();
    assert_eq!(version_of(&resolution, "lib"), "2.0.0");
  }

  #[test]
  fn a_gone_package_named_in_this_command_holds_what_it_needs() {
    // `gone` is an orphan, so on its own it holds nothing; named here, it is
    // about to be recorded as asked for, and `lib` stays for it.
    let fixture = Fixture::new()
      .add("lib", &[("2.0.0", &[])])
      .add("plugin", &[("1.0.0", &["lib"])]);
    let mut state = installed(&[("gone", "1.0.0", &["lib"]), ("lib", "1.0.0", &[])]);
    for name in ["gone", "lib"] {
      state.packages.get_mut(&id(name)).unwrap().reason = InstallReason::Dependency;
    }
    let resolution = resolve_in(&fixture, &state, &["gone", "plugin"]).unwrap();
    assert_eq!(version_of(&resolution, "lib"), "1.0.0");
  }

  #[test]
  fn reinstalling_a_held_version_no_longer_published_says_so() {
    let fixture = Fixture::new().add("lib", &[("2.0.0", &[])]);
    let state = installed(&[("old", "1.0.0", &["lib"]), ("lib", "1.0.0", &[])]);
    let roots = [id("lib")];
    let err = resolve(
      &fixture,
      &ResolveRequest {
        roots: &roots,
        target: &linux(),
        state: &state,
        detected_externals: &BTreeSet::new(),
        hold_others: false,
        force: true,
        required_versions: &BTreeMap::new(),
        leaving: &BTreeSet::new(),
        held: &BTreeSet::new(),
        keep_installed: false,
        formats: &crate::formats::FormatSelection::DEFAULT,
      },
    )
    .unwrap_err();
    assert!(
      err
        .to_string()
        .contains("that version is no longer published"),
      "{err}"
    );
  }
}
