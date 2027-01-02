//! Which plugin formats a package is installed in.
//!
//! A release often carries the same plugin as CLAP, VST3 and LV2, and a user
//! may want only some of them. The choice is made per command and kept per
//! package: an upgrade installs what the package already has, an import what
//! its file says, and only what nothing decides falls back to the configured
//! preference, and then to everything offered.
//!
//! Only plugin formats are a choice. A library's content installs whatever
//! was chosen, since it is not a plugin a host could load twice.

use crate::state::InstalledPackage;
use luthier_manifest::{Artifact, Format, PackageId};
use std::collections::{BTreeMap, BTreeSet};

/// Whether a user chooses this format, as opposed to it coming with the
/// package.
pub fn is_choosable(format: &Format) -> bool {
  *format != Format::Library
}

/// The formats `artifact` installs, as far as anything can tell before it is
/// opened: its rules where they are written, its `provides` where they are
/// read from the archive. The latter is the source's claim, checked once the
/// archive is open.
pub fn offered(artifact: &Artifact) -> BTreeSet<Format> {
  if artifact.derive_install {
    artifact.provides.iter().cloned().collect()
  } else {
    artifact
      .install
      .iter()
      .map(|rule| rule.format.clone())
      .collect()
  }
}

/// Every plugin format. Chosen as a whole it means all of them: the
/// package installs every plugin format it offers, in later releases too,
/// whatever the preference says. This is what "all" answers to the
/// question, and every box ticked, ask for.
pub fn every() -> BTreeSet<Format> {
  BTreeSet::from([Format::Clap, Format::Vst3, Format::Lv2])
}

/// What a command was told about formats.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FormatSelection {
  /// Asked for by the user for the packages the command names, as
  /// `--format` or the answer to a question. Holds for those packages only:
  /// a dependency is not what the user was asked about.
  pub chosen: Option<BTreeSet<Format>>,
  /// Asked for per package, as an export file records it. Wins over
  /// `chosen`, since it is the more specific. An empty set drops the
  /// choice recorded for the package: it installs in the preference, or in
  /// everything it offers, as if nobody had ever chosen.
  pub per_package: BTreeMap<PackageId, BTreeSet<Format>>,
  /// The configuration's `formats`: what to install when nothing else
  /// decides. A preference, not a requirement — a package that offers none
  /// of them installs what it offers rather than nothing.
  pub preference: Option<BTreeSet<Format>>,
  /// A choice that matches nothing a package offers fails that package
  /// when it is installed, rather than the whole resolution: what
  /// `--keep-going` asks for. [`Effective::matches_nothing`] says which.
  pub lenient: bool,
}

impl FormatSelection {
  /// Nothing chosen and no preference: every package installs what it
  /// offers, or keeps what it has.
  pub const DEFAULT: Self = Self {
    chosen: None,
    per_package: BTreeMap::new(),
    preference: None,
    lenient: false,
  };

  /// The formats to install `id` in, from `artifact`.
  ///
  /// `Err` carries what the package offers, when a choice the user made for
  /// it explicitly matches none of it: installing everything instead would
  /// install what they said they did not want, and nothing would record a
  /// package with no files. Under [`FormatSelection::lenient`] that is
  /// `Ok`, and [`Effective::matches_nothing`].
  pub fn effective(
    &self,
    id: &PackageId,
    root: bool,
    artifact: Option<&Artifact>,
    installed: Option<&InstalledPackage>,
  ) -> Result<Effective, BTreeSet<Format>> {
    let offered = artifact.map(offered).unwrap_or_default();
    let (plugins, fixed): (BTreeSet<Format>, BTreeSet<Format>) =
      offered.iter().cloned().partition(is_choosable);
    // A choice a release cannot meet waits for one that can.
    let waiting = |mut effective: Effective| {
      effective.chosen = installed
        .and_then(|package| package.chosen_formats.as_ref())
        .map(|chosen| chosen.iter().cloned().collect());
      effective
    };
    if plugins.is_empty() {
      return Ok(waiting(Effective::everything(offered, false)));
    }
    // Narrowed to `wanted`: what it offers of them, and the rules for
    // exactly those. A release whose rules are read from its archive may
    // hold a format its source did not claim, and one that was asked for
    // is installed all the same.
    let narrowed =
      |wanted: &BTreeSet<Format>, chosen: Option<BTreeSet<Format>>, explicit| Effective {
        install: plugins
          .intersection(wanted)
          .chain(fixed.iter())
          .cloned()
          .collect(),
        chosen,
        explicit,
        keep: Some(wanted.clone()),
      };

    let explicit = self
      .per_package
      .get(id)
      .or(if root { self.chosen.as_ref() } else { None });
    match explicit {
      // The recorded choice is dropped, so it is not kept below.
      Some(explicit) if explicit.is_empty() => {
        return Ok(self.unchosen(&plugins, offered, narrowed, true));
      }
      Some(explicit) => {
        if plugins.is_disjoint(explicit) && !self.lenient {
          return Err(plugins);
        }
        return Ok(narrowed(explicit, Some(explicit.clone()), true));
      }
      None => {}
    }

    // A choice made once holds until another is made: an upgrade installs
    // what the user picked, not what the new release happens to offer. A
    // package nobody chose formats for gets what it offers each time, new
    // formats included. The choice is kept whole, so a format the user
    // asked for and this release lacks comes back with one that has it.
    let kept = installed
      .and_then(|package| package.chosen_formats.as_ref())
      .map(|chosen| chosen.iter().cloned().collect::<BTreeSet<_>>())
      .filter(|kept| !plugins.is_disjoint(kept));
    if let Some(kept) = kept {
      return Ok(narrowed(&kept, Some(kept.clone()), false));
    }
    Ok(waiting(self.unchosen(&plugins, offered, narrowed, false)))
  }

  /// Whether this command chooses other formats for `installed` than it
  /// has, both as recorded and as installed.
  pub fn asks_to_change(&self, id: &PackageId, installed: &InstalledPackage) -> bool {
    let Some(wanted) = self
      .per_package
      .get(id)
      .or(self.chosen.as_ref())
      .filter(|wanted| !wanted.is_empty())
    else {
      return false;
    };
    let has: BTreeSet<&Format> = installed
      .formats
      .iter()
      .filter(|f| is_choosable(f))
      .collect();
    let recorded: Option<BTreeSet<&Format>> = installed
      .chosen_formats
      .as_ref()
      .map(|f| f.iter().collect());
    let wanted: BTreeSet<&Format> = wanted.iter().collect();
    wanted != has && Some(wanted) != recorded
  }

  /// The formats that decide which of a release's archives to take: chosen
  /// now, else chosen before, else preferred.
  pub fn wanted<'a>(
    &'a self,
    id: &PackageId,
    root: bool,
    installed: Option<&InstalledPackage>,
  ) -> Option<std::borrow::Cow<'a, BTreeSet<Format>>> {
    use std::borrow::Cow;
    let preference = self.preference.as_ref().map(Cow::Borrowed);
    match self
      .per_package
      .get(id)
      .or(if root { self.chosen.as_ref() } else { None })
    {
      Some(explicit) if explicit.is_empty() => preference,
      Some(explicit) => Some(Cow::Borrowed(explicit)),
      None => installed
        .and_then(|package| package.chosen_formats.as_ref())
        .map(|chosen| Cow::Owned(chosen.iter().cloned().collect()))
        .or(preference),
    }
  }

  /// What a package nobody chose for installs: the preference, where it
  /// offers any of it, else everything.
  fn unchosen(
    &self,
    plugins: &BTreeSet<Format>,
    offered: BTreeSet<Format>,
    narrowed: impl Fn(&BTreeSet<Format>, Option<BTreeSet<Format>>, bool) -> Effective,
    explicit: bool,
  ) -> Effective {
    match &self.preference {
      Some(preference) if !plugins.is_disjoint(preference) => narrowed(preference, None, explicit),
      _ => Effective::everything(offered, explicit),
    }
  }
}

/// The formats one package installs in, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Effective {
  /// What it installs in, as far as its release says: what a plan shows.
  pub install: BTreeSet<Format>,
  /// The user's choice to record in state, which later commands keep:
  /// `None` when nobody chose, so the package keeps installing everything
  /// it offers (or the preference).
  pub chosen: Option<BTreeSet<Format>>,
  /// Whether this command made the choice, rather than keeping one.
  pub explicit: bool,
  /// The plugin formats whose install rules are used; `None` uses every
  /// rule, which is what a package nobody narrowed installs — everything
  /// its archive turns out to hold, whatever its source claimed.
  pub keep: Option<BTreeSet<Format>>,
}

impl Effective {
  fn everything(offered: BTreeSet<Format>, explicit: bool) -> Self {
    Self {
      install: offered,
      chosen: None,
      explicit,
      keep: None,
    }
  }

  /// Whether an install rule for `format` is used.
  pub fn installs(&self, format: &Format) -> bool {
    !is_choosable(format) || self.keep.as_ref().is_none_or(|keep| keep.contains(format))
  }

  /// Whether a choice was made that none of the plugin formats `artifact`
  /// offers meets, which only [`FormatSelection::lenient`] lets through:
  /// the package is then refused when it is installed.
  pub fn matches_nothing(&self, artifact: &Artifact) -> bool {
    let plugins: BTreeSet<Format> = offered(artifact).into_iter().filter(is_choosable).collect();
    !artifact.derive_install && !plugins.is_empty() && plugins.iter().all(|f| !self.installs(f))
  }

  /// Whether `installed` already matches, so the package need not be
  /// installed again at the same version.
  ///
  /// Compared on the recorded choice, not on the files: a release whose
  /// rules are read from its archive may claim a format the archive does
  /// not hold, and comparing files would reinstall it on every command.
  pub fn satisfied_by(&self, installed: &InstalledPackage) -> bool {
    if !self.explicit {
      return true;
    }
    let recorded: Option<BTreeSet<Format>> = installed
      .chosen_formats
      .as_ref()
      .map(|chosen| chosen.iter().cloned().collect());
    recorded == self.chosen
  }
}

/// What a front end shows as chosen for a package before anyone touches
/// it, of the plugin formats it `offered`: what it is `installed` in, else
/// what the `preference` takes of it, else all of it — what an install
/// with nothing chosen would do.
pub fn shown(
  offered: &BTreeSet<Format>,
  installed: &BTreeSet<Format>,
  preference: Option<&BTreeSet<Format>>,
) -> BTreeSet<Format> {
  if !installed.is_empty() {
    return installed.clone();
  }
  match preference {
    Some(preference) if !offered.is_disjoint(preference) => {
      offered.intersection(preference).cloned().collect()
    }
    _ => offered.clone(),
  }
}

/// What ticking formats for a package asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ticked {
  /// Nothing ticked of a package that offers more than one: nothing to do.
  Nothing,
  /// An install, in these formats, or with `None` in what nobody chose —
  /// what was shown, kept as it is.
  Install(Option<BTreeSet<Format>>),
  /// A removal of these formats, the package staying in the rest.
  Remove(BTreeSet<Format>),
}

/// What `ticked` asks for of a package that offers the plugin formats
/// `offered`, is `installed` in those, and was shown with `shown` ticked
/// ([`shown`]).
///
/// Taking some of what it has away is a removal of those. Leaving what was
/// shown is no choice, so a package nobody chose for stays that way.
/// Ticking everything it offers is every format ([`every`]), which wins
/// over a choice kept and over the preference, as the boxes say.
pub fn from_ticks(
  offered: &BTreeSet<Format>,
  installed: &BTreeSet<Format>,
  shown: &BTreeSet<Format>,
  ticked: &BTreeSet<Format>,
) -> Ticked {
  // Nothing can be ticked of a format the newest release no longer has, so
  // what is installed in one is neither kept nor taken away by a tick.
  let among = |formats: &BTreeSet<Format>| -> BTreeSet<Format> {
    formats.intersection(offered).cloned().collect()
  };
  let (ticked, installed, shown) = (among(ticked), among(installed), among(shown));
  if offered.len() > 1 && ticked.is_empty() {
    return Ticked::Nothing;
  }
  if !installed.is_empty() && ticked.is_subset(&installed) && ticked != installed {
    return Ticked::Remove(installed.difference(&ticked).cloned().collect());
  }
  if offered.len() <= 1 || ticked == shown {
    return Ticked::Install(None);
  }
  if &ticked == offered {
    return Ticked::Install(Some(every()));
  }
  Ticked::Install(Some(ticked))
}

/// Parses a list such as `clap,vst3` or `["clap", "lv2"]`'s items, refusing
/// anything that is not a plugin format.
pub fn parse_list<'a>(
  items: impl IntoIterator<Item = &'a str>,
) -> Result<BTreeSet<Format>, String> {
  let mut formats = BTreeSet::new();
  for item in items {
    for name in item.split(',').map(str::trim).filter(|s| !s.is_empty()) {
      let format: Format = name
        .parse()
        .map_err(|_| format!("{name:?} is not a format"))?;
      if !is_choosable(&format) || matches!(format, Format::Other(_)) {
        return Err(format!(
          "{name:?} is not a plugin format; choose from clap, vst3 and lv2"
        ));
      }
      formats.insert(format);
    }
  }
  if formats.is_empty() {
    return Err("no format named".into());
  }
  Ok(formats)
}

#[cfg(test)]
mod tests {
  use super::*;
  use luthier_manifest::{
    ArchiveFormat, Checksum, EntryKind, InstallRule, Sha256Hash, Source, SourceType, Target,
  };

  fn id() -> PackageId {
    PackageId::new("surge-xt").unwrap()
  }

  fn artifact(formats: &[Format]) -> Artifact {
    Artifact {
      target: Target::host().unwrap(),
      source: Source {
        kind: SourceType::Http,
        url: "https://example.invalid/a.tar.gz".parse().unwrap(),
        extra: Default::default(),
      },
      archive: ArchiveFormat::TarGz,
      size: None,
      checksum: Checksum {
        sha256: Sha256Hash::parse(&"0".repeat(64)).unwrap(),
      },
      provides: formats.to_vec(),
      install: formats
        .iter()
        .map(|format| InstallRule {
          format: format.clone(),
          source: format!("Surge.{format}").parse().unwrap(),
          kind: EntryKind::File,
          rename: None,
          allow: Vec::new(),
          extra: Default::default(),
        })
        .collect(),
      derive_install: false,
      extra: Default::default(),
    }
  }

  fn set(formats: &[Format]) -> BTreeSet<Format> {
    formats.iter().cloned().collect()
  }

  const ALL: [Format; 3] = [Format::Clap, Format::Vst3, Format::Lv2];

  #[test]
  fn with_nothing_said_everything_offered_is_installed() {
    let a = artifact(&ALL);
    assert_eq!(
      FormatSelection::DEFAULT
        .effective(&id(), true, Some(&a), None)
        .map(|e| e.install),
      Ok(set(&ALL))
    );
  }

  #[test]
  fn a_choice_for_the_named_packages_does_not_reach_their_dependencies() {
    let a = artifact(&ALL);
    let selection = FormatSelection {
      chosen: Some(set(&[Format::Clap])),
      ..FormatSelection::DEFAULT
    };
    assert_eq!(
      selection
        .effective(&id(), true, Some(&a), None)
        .map(|e| e.install),
      Ok(set(&[Format::Clap]))
    );
    assert_eq!(
      selection
        .effective(&id(), false, Some(&a), None)
        .map(|e| e.install),
      Ok(set(&ALL))
    );
  }

  #[test]
  fn a_choice_that_matches_nothing_offered_is_refused_with_what_is() {
    let a = artifact(&[Format::Vst3, Format::Lv2]);
    let selection = FormatSelection {
      chosen: Some(set(&[Format::Clap])),
      ..FormatSelection::DEFAULT
    };
    assert_eq!(
      selection
        .effective(&id(), true, Some(&a), None)
        .map(|e| e.install),
      Err(set(&[Format::Vst3, Format::Lv2]))
    );
  }

  #[test]
  fn a_preference_that_matches_nothing_installs_what_is_offered() {
    let a = artifact(&[Format::Vst3]);
    let selection = FormatSelection {
      preference: Some(set(&[Format::Clap])),
      ..FormatSelection::DEFAULT
    };
    assert_eq!(
      selection
        .effective(&id(), false, Some(&a), None)
        .map(|e| e.install),
      Ok(set(&[Format::Vst3]))
    );
  }

  #[test]
  fn per_package_wins_over_the_commands_choice() {
    let a = artifact(&ALL);
    let selection = FormatSelection {
      chosen: Some(set(&[Format::Clap])),
      per_package: BTreeMap::from([(id(), set(&[Format::Lv2]))]),
      ..FormatSelection::DEFAULT
    };
    assert_eq!(
      selection
        .effective(&id(), true, Some(&a), None)
        .map(|e| e.install),
      Ok(set(&[Format::Lv2]))
    );
  }

  #[test]
  fn library_content_is_never_a_choice() {
    let a = artifact(&[Format::Library]);
    let selection = FormatSelection {
      chosen: Some(set(&[Format::Clap])),
      ..FormatSelection::DEFAULT
    };
    assert_eq!(
      selection
        .effective(&id(), true, Some(&a), None)
        .map(|e| e.install),
      Ok(set(&[Format::Library]))
    );
  }

  fn derived(claims: &[Format]) -> Artifact {
    Artifact {
      install: Vec::new(),
      derive_install: true,
      ..artifact(claims)
    }
  }

  fn installed_choosing(chosen: Option<&[Format]>) -> InstalledPackage {
    InstalledPackage {
      chosen_formats: chosen.map(<[Format]>::to_vec),
      id: id(),
      name: "Surge XT".into(),
      version: semver::Version::new(1, 0, 0),
      registry: "extras".into(),
      manifest_digest: Sha256Hash::from_bytes([1; 32]),
      reason: crate::state::InstallReason::Explicit,
      pin: None,
      installed_at: jiff::Timestamp::now(),
      formats: Vec::new(),
      content: Vec::new(),
      artifacts: Vec::new(),
      dependencies: Vec::new(),
      files: Vec::new(),
    }
  }

  fn chosen(formats: &[Format]) -> FormatSelection {
    FormatSelection {
      chosen: Some(set(formats)),
      ..FormatSelection::DEFAULT
    }
  }

  #[test]
  fn every_format_chosen_installs_all_offered_whatever_the_preference() {
    let a = artifact(&ALL);
    let selection = FormatSelection {
      preference: Some(set(&[Format::Clap])),
      ..chosen(&ALL)
    };
    let effective = selection.effective(&id(), true, Some(&a), None).unwrap();
    assert_eq!(effective.install, set(&ALL));
    assert_eq!(effective.chosen, Some(every()));
  }

  #[test]
  fn every_format_chosen_replaces_a_narrower_choice_kept() {
    let a = artifact(&ALL);
    let kept = installed_choosing(Some(&[Format::Clap]));
    let effective = chosen(&ALL)
      .effective(&id(), true, Some(&a), Some(&kept))
      .unwrap();
    assert!(!effective.satisfied_by(&kept), "a change of formats");
    assert_eq!(effective.install, set(&ALL));
  }

  #[test]
  fn a_choice_kept_is_kept_whole_through_a_release_lacking_part_of_it() {
    let a = artifact(&[Format::Clap, Format::Vst3]);
    let kept = installed_choosing(Some(&[Format::Clap, Format::Lv2]));
    let effective = FormatSelection::DEFAULT
      .effective(&id(), false, Some(&a), Some(&kept))
      .unwrap();
    assert_eq!(effective.install, set(&[Format::Clap]));
    assert_eq!(effective.chosen, Some(set(&[Format::Clap, Format::Lv2])));
    assert!(effective.satisfied_by(&kept));
  }

  #[test]
  fn an_empty_choice_from_a_file_drops_the_one_recorded() {
    let a = artifact(&ALL);
    let kept = installed_choosing(Some(&[Format::Clap]));
    let selection = FormatSelection {
      per_package: BTreeMap::from([(id(), BTreeSet::new())]),
      ..FormatSelection::DEFAULT
    };
    let effective = selection
      .effective(&id(), true, Some(&a), Some(&kept))
      .unwrap();
    assert_eq!(effective.install, set(&ALL));
    assert_eq!(effective.chosen, None);
    assert!(!effective.satisfied_by(&kept), "the recorded choice goes");
    assert!(effective.satisfied_by(&installed_choosing(None)));
  }

  #[test]
  fn an_empty_choice_from_a_file_installs_the_preference() {
    let a = artifact(&ALL);
    let kept = installed_choosing(Some(&[Format::Clap]));
    let selection = FormatSelection {
      per_package: BTreeMap::from([(id(), BTreeSet::new())]),
      preference: Some(set(&[Format::Lv2])),
      ..FormatSelection::DEFAULT
    };
    let effective = selection
      .effective(&id(), true, Some(&a), Some(&kept))
      .unwrap();
    assert_eq!(effective.install, set(&[Format::Lv2]));
    assert_eq!(effective.chosen, None);
  }

  #[test]
  fn when_lenient_a_choice_matching_nothing_is_left_for_the_install_to_refuse() {
    let a = artifact(&[Format::Vst3, Format::Lv2]);
    let selection = FormatSelection {
      lenient: true,
      ..chosen(&[Format::Clap])
    };
    let effective = selection.effective(&id(), true, Some(&a), None).unwrap();
    assert!(effective.matches_nothing(&a));
  }

  #[test]
  fn a_choice_that_matches_something_does_not_match_nothing() {
    let a = artifact(&ALL);
    let effective = chosen(&[Format::Clap])
      .effective(&id(), true, Some(&a), None)
      .unwrap();
    assert!(!effective.matches_nothing(&a));
  }

  #[test]
  fn a_release_read_from_its_archive_is_never_refused_before_it_is_open() {
    let a = derived(&[Format::Vst3]);
    let selection = FormatSelection {
      lenient: true,
      ..chosen(&[Format::Clap])
    };
    let effective = selection.effective(&id(), true, Some(&a), None).unwrap();
    assert!(!effective.matches_nothing(&a));
    assert!(effective.installs(&Format::Clap));
  }

  #[test]
  fn with_nothing_narrowing_it_every_rule_the_archive_holds_is_used() {
    let a = derived(&[Format::Clap]);
    let effective = FormatSelection::DEFAULT
      .effective(&id(), true, Some(&a), None)
      .unwrap();
    assert_eq!(effective.keep, None);
    assert!(
      effective.installs(&Format::Lv2),
      "unclaimed, still installed"
    );
  }

  #[test]
  fn a_format_asked_for_is_installed_even_where_its_source_did_not_claim_it() {
    let a = derived(&[Format::Clap]);
    let effective = chosen(&[Format::Clap, Format::Lv2])
      .effective(&id(), true, Some(&a), None)
      .unwrap();
    assert!(effective.installs(&Format::Lv2));
    assert!(!effective.installs(&Format::Vst3));
  }

  #[test]
  fn a_preference_narrows_the_rules_used() {
    let a = artifact(&ALL);
    let selection = FormatSelection {
      preference: Some(set(&[Format::Clap])),
      ..FormatSelection::DEFAULT
    };
    let effective = selection.effective(&id(), false, Some(&a), None).unwrap();
    assert!(effective.installs(&Format::Clap));
    assert!(!effective.installs(&Format::Vst3));
    assert_eq!(effective.chosen, None, "a preference is not recorded");
  }

  #[test]
  fn library_rules_are_used_whatever_was_chosen() {
    let a = artifact(&[Format::Clap, Format::Library]);
    let effective = chosen(&[Format::Clap])
      .effective(&id(), true, Some(&a), None)
      .unwrap();
    assert!(effective.installs(&Format::Library));
  }

  #[test]
  fn shown_is_what_is_installed_when_anything_is() {
    assert_eq!(
      shown(
        &set(&ALL),
        &set(&[Format::Lv2]),
        Some(&set(&[Format::Clap]))
      ),
      set(&[Format::Lv2])
    );
  }

  #[test]
  fn shown_is_the_preference_of_what_is_offered() {
    assert_eq!(
      shown(
        &set(&[Format::Clap, Format::Vst3]),
        &BTreeSet::new(),
        Some(&set(&[Format::Clap, Format::Lv2]))
      ),
      set(&[Format::Clap])
    );
  }

  #[test]
  fn shown_is_everything_offered_with_no_preference_or_none_offered() {
    let offered = set(&[Format::Clap, Format::Vst3]);
    assert_eq!(shown(&offered, &BTreeSet::new(), None), offered);
    assert_eq!(
      shown(&offered, &BTreeSet::new(), Some(&set(&[Format::Lv2]))),
      offered
    );
  }

  #[test]
  fn nothing_ticked_of_several_asks_for_nothing() {
    let offered = set(&ALL);
    assert_eq!(
      from_ticks(&offered, &BTreeSet::new(), &offered, &BTreeSet::new()),
      Ticked::Nothing
    );
  }

  #[test]
  fn ticks_left_as_shown_are_no_choice() {
    let offered = set(&ALL);
    let shown = set(&[Format::Clap]);
    assert_eq!(
      from_ticks(&offered, &BTreeSet::new(), &shown, &shown),
      Ticked::Install(None)
    );
  }

  #[test]
  fn one_format_offered_is_never_a_choice() {
    let offered = set(&[Format::Clap]);
    assert_eq!(
      from_ticks(&offered, &BTreeSet::new(), &offered, &BTreeSet::new()),
      Ticked::Install(None)
    );
  }

  #[test]
  fn ticking_everything_offered_is_every_format() {
    let offered = set(&[Format::Clap, Format::Vst3]);
    let installed = set(&[Format::Clap]);
    assert_eq!(
      from_ticks(&offered, &installed, &installed, &offered),
      Ticked::Install(Some(every()))
    );
  }

  #[test]
  fn unticking_some_of_what_is_installed_removes_those() {
    let offered = set(&ALL);
    assert_eq!(
      from_ticks(&offered, &offered, &offered, &set(&[Format::Clap])),
      Ticked::Remove(set(&[Format::Vst3, Format::Lv2]))
    );
  }

  #[test]
  fn ticking_some_not_installed_installs_exactly_those() {
    let offered = set(&ALL);
    let installed = set(&[Format::Clap]);
    assert_eq!(
      from_ticks(&offered, &installed, &installed, &set(&[Format::Vst3])),
      Ticked::Install(Some(set(&[Format::Vst3])))
    );
  }

  #[test]
  fn a_format_installed_and_no_longer_offered_is_not_taken_by_a_tick() {
    let offered = set(&[Format::Clap, Format::Vst3]);
    let installed = set(&[Format::Clap, Format::Lv2]);
    assert_eq!(
      from_ticks(&offered, &installed, &installed, &set(&[Format::Clap])),
      Ticked::Install(None)
    );
  }

  #[test]
  fn a_tick_for_a_format_not_offered_counts_for_nothing() {
    let offered = set(&[Format::Clap, Format::Vst3]);
    assert_eq!(
      from_ticks(&offered, &BTreeSet::new(), &offered, &set(&[Format::Lv2])),
      Ticked::Nothing
    );
  }

  #[test]
  fn plugin_formats_are_parsed_and_anything_else_refused() {
    assert_eq!(parse_list(["clap,vst3", "lv2"]), Ok(set(&ALL)));
    assert!(parse_list(["library"]).is_err());
    assert!(parse_list(["vst2"]).is_err());
    assert!(parse_list([""]).is_err());
  }

  #[test]
  fn a_choice_a_release_cannot_meet_waits_for_one_that_can() {
    let package = installed_choosing(Some(&[Format::Lv2]));
    let found = FormatSelection::DEFAULT
      .effective(
        &id(),
        true,
        Some(&artifact(&[Format::Clap, Format::Vst3])),
        Some(&package),
      )
      .unwrap();
    assert_eq!(found.install, set(&[Format::Clap, Format::Vst3]));
    assert_eq!(found.chosen, Some(set(&[Format::Lv2])));
    assert!(found.satisfied_by(&package));
  }

  #[test]
  fn asking_for_what_a_package_has_is_no_change() {
    let mut package = installed_choosing(None);
    package.formats = vec![Format::Clap];
    assert!(!chosen(&[Format::Clap]).asks_to_change(&id(), &package));
    assert!(chosen(&[Format::Vst3]).asks_to_change(&id(), &package));
    assert!(!FormatSelection::DEFAULT.asks_to_change(&id(), &package));
  }
}
