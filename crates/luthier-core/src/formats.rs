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

/// What a command was told about formats.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FormatSelection {
  /// Asked for by the user for the packages the command names, as
  /// `--format` or the answer to a question. Holds for those packages only:
  /// a dependency is not what the user was asked about.
  pub chosen: Option<BTreeSet<Format>>,
  /// Asked for per package, as an export file records it. Wins over
  /// `chosen`, since it is the more specific.
  pub per_package: BTreeMap<PackageId, BTreeSet<Format>>,
  /// The configuration's `formats`: what to install when nothing else
  /// decides. A preference, not a requirement — a package that offers none
  /// of them installs what it offers rather than nothing.
  pub preference: Option<BTreeSet<Format>>,
}

impl FormatSelection {
  /// Nothing chosen and no preference: every package installs what it
  /// offers, or keeps what it has.
  pub const DEFAULT: Self = Self {
    chosen: None,
    per_package: BTreeMap::new(),
    preference: None,
  };

  /// The formats to install `id` in, from `artifact`.
  ///
  /// `Err` carries what the package offers, when a choice the user made for
  /// it explicitly matches none of it: installing everything instead would
  /// install what they said they did not want, and nothing would record a
  /// package with no files.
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
    let everything = || Effective {
      install: offered.clone(),
      chosen: None,
      explicit: false,
    };
    if plugins.is_empty() {
      return Ok(everything());
    }
    let with_fixed = |chosen: &BTreeSet<Format>| chosen.union(&fixed).cloned().collect();

    let explicit = self
      .per_package
      .get(id)
      .or(if root { self.chosen.as_ref() } else { None });
    if let Some(explicit) = explicit {
      let chosen: BTreeSet<Format> = plugins.intersection(explicit).cloned().collect();
      if chosen.is_empty() {
        return Err(plugins);
      }
      return Ok(Effective {
        install: with_fixed(&chosen),
        chosen: Some(chosen),
        explicit: true,
      });
    }

    // A choice made once holds until another is made: an upgrade installs
    // what the user picked, not what the new release happens to offer. A
    // package nobody chose formats for gets what it offers each time, new
    // formats included.
    let kept = installed
      .and_then(|package| package.chosen_formats.as_ref())
      .map(|chosen| {
        chosen
          .iter()
          .filter(|f| plugins.contains(f))
          .cloned()
          .collect::<BTreeSet<_>>()
      })
      .filter(|kept| !kept.is_empty());
    if let Some(kept) = kept {
      return Ok(Effective {
        install: with_fixed(&kept),
        chosen: Some(kept),
        explicit: false,
      });
    }

    let preferred: Option<BTreeSet<Format>> = self
      .preference
      .as_ref()
      .map(|preference| plugins.intersection(preference).cloned().collect())
      .filter(|preferred: &BTreeSet<Format>| !preferred.is_empty());
    match preferred {
      Some(preferred) => Ok(Effective {
        install: with_fixed(&preferred),
        chosen: None,
        explicit: false,
      }),
      None => Ok(everything()),
    }
  }
}

/// The formats one package installs in, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Effective {
  /// What its install rules are filtered to.
  pub install: BTreeSet<Format>,
  /// The user's choice to record in state, which later commands keep:
  /// `None` when nobody chose, so the package keeps installing everything
  /// it offers (or the preference).
  pub chosen: Option<BTreeSet<Format>>,
  /// Whether this command made the choice, rather than keeping one.
  pub explicit: bool,
}

impl Effective {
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

  #[test]
  fn plugin_formats_are_parsed_and_anything_else_refused() {
    assert_eq!(parse_list(["clap,vst3", "lv2"]), Ok(set(&ALL)));
    assert!(parse_list(["library"]).is_err());
    assert!(parse_list(["vst2"]).is_err());
    assert!(parse_list([""]).is_err());
  }
}
