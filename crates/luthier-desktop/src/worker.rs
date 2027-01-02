//! The threads that talk to luthier-core.
//!
//! The UI thread never touches a `Session`: reading an index or fetching a
//! document takes long enough to freeze a window. Each worker is a thread
//! with its own tokio runtime and takes the requests of its kind, one batch
//! after another (`Front::send` in `main.rs` says which goes where); answers
//! come back through [`slint::invoke_from_event_loop`].
//!
//! Every request builds a fresh `Session`. A session is one command in
//! luthier-core's design — it memoises the index and the detection scans, and
//! `prepare` refuses to run once the index is built — so a window that stays
//! open for hours must not keep one. Reading the index again costs
//! milliseconds; a stale answer costs trust.

use luthier_core::api::{
  InstallPlan, InstalledSummary, LocationSummary, Outdated, PackageInfo, Prepare, RemovalPlan,
  SearchFilter, SearchResult, Storage,
};
use luthier_core::download::Progress;
use luthier_core::layout::LocationKind;
use luthier_core::selfupdate::{NewerLuthier, Program, SelfUpdatePlan};
use luthier_core::{Layout, Result, Session};
use luthier_manifest::Format;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

/// Where the session reads and writes, as the CLI's flags of the same names.
#[derive(Debug, Clone, Default)]
pub struct Options {
  pub root: Option<PathBuf>,
  pub registry_path: Option<PathBuf>,
  pub offline: bool,
}

#[derive(Debug)]
pub enum Request {
  /// The automatic refresh a CLI command runs first, once at start-up.
  Startup {
    generation: u64,
  },
  /// `luthier update`.
  Refresh {
    generation: u64,
  },
  Search {
    generation: u64,
    query: String,
    filter: SearchFilter,
  },
  Installed {
    generation: u64,
  },
  /// What `luthier outdated` lists.
  Outdated {
    generation: u64,
  },
  /// How many packages `luthier upgrade` would move, for the Updates tab.
  CountUpdates,
  Info {
    generation: u64,
    id: String,
  },
  /// Where everything lives and which formats are preferred.
  Settings,
  /// `luthier location set` (`Some`) or `reset` (`None`).
  SetLocation {
    kind: LocationKind,
    path: Option<PathBuf>,
  },
  /// `luthier formats set` (`Some`) or `reset` (`None`).
  SetFormats {
    formats: Option<BTreeSet<Format>>,
  },
  /// The picture of `id`, fetched once and cached.
  Image {
    generation: u64,
    id: String,
  },
  /// What installing or removing `id` would do, for the user to confirm.
  Plan {
    generation: u64,
    action: Action,
    id: String,
    /// The formats ticked; `None` leaves it to core, as no `--format`.
    formats: Option<BTreeSet<Format>>,
  },
  /// Carries out what the user confirmed.
  Run {
    job: Job,
  },
  /// Whether a newer Luthier is out, as `luthier update` says after it.
  NewerLuthier,
  /// What upgrading Luthier itself would do, for the user to confirm.
  PlanLuthier {
    generation: u64,
  },
  /// Upgrades Luthier itself, as the plan the user confirmed.
  UpgradeLuthier {
    plan: Box<SelfUpdatePlan>,
  },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
  Install,
  /// Places an installed package again, with what it needs, as `luthier
  /// install --force`: what changed in their files is put back.
  Reinstall,
  Remove,
  /// The package named, or with none every explicit one, as `luthier upgrade`.
  Upgrade,
  /// What nothing needs any more, as `luthier autoremove`.
  Autoremove,
}

/// Upgrading Luthier itself: the plan, and how the confirmation shows it.
#[derive(Debug, Clone)]
pub struct LuthierPlan {
  pub summary: PlanSummary,
  pub plan: Box<SelfUpdatePlan>,
}

/// A plan, as the confirmation shows it.
#[derive(Debug, Clone, Default)]
pub struct PlanSummary {
  pub lines: Vec<String>,
  /// Why it cannot go ahead; the confirmation offers only to close.
  pub refusal: Option<String>,
  /// Nothing would change.
  pub nothing_to_do: bool,
}

/// What confirming a plan runs: an upgrade or an autoremove as the plan
/// shown, never one worked out again after the user answered, which could
/// reach a package nobody was shown. An install or a removal names its
/// packages, as `luthier` passes them.
#[derive(Debug, Clone)]
pub enum Job {
  /// Installs `id` and what it needs; with `force`, as `install --force`.
  Install {
    id: String,
    formats: Option<BTreeSet<Format>>,
    force: bool,
    /// The lines the user confirmed, which what it does must still come to.
    shown: Vec<String>,
  },
  /// Removes `id`, or with `formats` only those of it.
  Remove {
    id: String,
    formats: Option<BTreeSet<Format>>,
  },
  /// Carries out `plan`, made for `id`, or for every package with none.
  Upgrade { id: String, plan: Box<InstallPlan> },
  /// Removes what `plan` listed.
  Autoremove(Box<RemovalPlan>),
}

/// The answer to a plan asked for.
#[derive(Debug, Clone)]
pub enum Planned {
  /// For the user to confirm, and `job` to run once they do.
  Ask { summary: PlanSummary, job: Job },
  /// Done already, as said: marking a package as asked for by name places
  /// nothing, so nothing was asked, as `luthier install` asks nothing.
  Recorded(String),
}

/// What the package lists say of a package, which the records of what is
/// installed do not.
#[derive(Debug, Clone, Default)]
pub struct Listed {
  pub category: String,
  pub description: String,
}

/// Every package the lists carry, by ID.
pub type Listing = BTreeMap<String, Listed>;

#[derive(Debug)]
pub enum Answer {
  Status(String),
  Search {
    generation: u64,
    results: Result<Vec<SearchResult>>,
  },
  Installed {
    generation: u64,
    results: Result<Vec<InstalledSummary>>,
    listing: Listing,
  },
  Outdated {
    generation: u64,
    results: Result<Outdated>,
    listing: Listing,
    /// What could not be fetched to tell.
    warnings: Vec<String>,
  },
  /// How many updates there are; nothing is said when it cannot be told,
  /// which the Updates page does, with the reason.
  UpdateCount(usize),
  /// The settings as they now are, after a change if one was asked for.
  Settings {
    locations: Result<Vec<LocationSummary>>,
    formats: Result<Option<Vec<Format>>>,
    /// The formats were changed, rather than read or a location changed.
    formats_set: bool,
    /// The change asked for: made, or refused and why. `None` when the
    /// settings were only read.
    change: Option<std::result::Result<(), String>>,
  },
  Info {
    generation: u64,
    // Boxed: a package's details dwarf every other answer.
    info: Result<Box<PackageInfo>>,
    /// Installed, and as a dependency rather than by name.
    dependency: bool,
    warnings: Vec<String>,
  },
  /// The lists were looked at when the window opened, and are as they were.
  Ready {
    generation: u64,
  },
  /// A refresh finished; what the window shows may have changed.
  Refreshed {
    generation: u64,
    status: String,
  },
  Plan {
    generation: u64,
    action: Action,
    plan: Result<Planned>,
  },
  Image {
    generation: u64,
    path: Option<PathBuf>,
  },
  /// A download under way.
  Progress {
    label: String,
    done: u64,
    total: Option<u64>,
  },
  /// An install or removal finished: what it did, or why it failed.
  Done {
    result: Result<String>,
  },
  /// A newer Luthier, if one is out and the answer came quickly.
  NewerLuthier(Option<NewerLuthier>),
  LuthierPlan {
    generation: u64,
    plan: Result<LuthierPlan>,
  },
  /// Luthier itself was upgraded, to the version given, or why not.
  LuthierUpgraded(Result<String>),
}

/// Starts the worker on `receiver`; `deliver` is called on the worker thread with each
/// answer and must hand it to the UI thread itself.
pub fn spawn(
  options: Options,
  receiver: Receiver<Request>,
  deliver: impl Fn(Answer) + Send + Sync + 'static,
) {
  std::thread::Builder::new()
    .name("luthier-core".into())
    .spawn(move || run(options, receiver, deliver))
    .expect("spawn the worker thread");
}

fn run(options: Options, receiver: Receiver<Request>, deliver: impl Fn(Answer) + Sync) {
  let runtime = match tokio::runtime::Builder::new_multi_thread()
    .worker_threads(2)
    .enable_all()
    .build()
  {
    Ok(runtime) => runtime,
    Err(e) => {
      deliver(Answer::Status(format!("cannot start: {e}")));
      return;
    }
  };

  while let Ok(first) = receiver.recv() {
    // Keys repeat faster than a session answers. Of what queued meanwhile,
    // only the newest of each kind still matters; the rest would be thrown
    // away by the window as stale anyway. Runs are never collapsed: each
    // is something the user confirmed.
    let mut batch = Batch::default();
    batch.add(first);
    while let Ok(next) = receiver.try_recv() {
      batch.add(next);
    }
    runtime.block_on(batch.run(&options, &deliver));
  }
}

#[derive(Default)]
struct Batch {
  /// The generation asked for, as in `refresh`.
  startup: Option<u64>,
  refresh: Option<u64>,
  newer_luthier: bool,
  count_updates: bool,
  list: Option<Request>,
  info: Option<Request>,
  image: Option<Request>,
  plan: Option<Request>,
  runs: Vec<Request>,
  settings: Vec<Request>,
}

impl Batch {
  fn add(&mut self, request: Request) {
    match request {
      Request::Startup { generation } => self.startup = Some(generation),
      Request::Refresh { generation } => self.refresh = Some(generation),
      Request::Search { .. } | Request::Installed { .. } | Request::Outdated { .. } => {
        self.list = Some(request)
      }
      Request::Settings | Request::SetLocation { .. } | Request::SetFormats { .. } => {
        self.settings.push(request)
      }
      Request::Info { .. } => self.info = Some(request),
      Request::Image { .. } => self.image = Some(request),
      Request::Plan { .. } | Request::PlanLuthier { .. } => self.plan = Some(request),
      Request::Run { .. } | Request::UpgradeLuthier { .. } => self.runs.push(request),
      Request::NewerLuthier => self.newer_luthier = true,
      Request::CountUpdates => self.count_updates = true,
    }
  }

  async fn run(self, options: &Options, deliver: &(impl Fn(Answer) + Sync)) {
    if let Some(generation) = self.startup {
      deliver(match startup(options).await {
        Some(status) => Answer::Refreshed { generation, status },
        None => Answer::Ready { generation },
      });
    }
    if let Some(generation) = self.refresh {
      deliver(Answer::Status("Updating the package lists…".into()));
      let status = refresh(options).await;
      deliver(Answer::Refreshed { generation, status });
    }
    match self.list {
      Some(Request::Search {
        generation,
        query,
        filter,
      }) => deliver(Answer::Search {
        generation,
        results: session(options).and_then(|s| s.search_filtered(&query, &filter)),
      }),
      Some(Request::Installed { generation }) => {
        let (results, listing) = match session(options) {
          Ok(session) => (session.list(), listing(&session)),
          Err(e) => (Err(e), Listing::new()),
        };
        deliver(Answer::Installed {
          generation,
          results,
          listing,
        });
      }
      Some(Request::Outdated { generation }) => {
        let (results, listing, warnings) = match outdated(options).await {
          Ok((outdated, listing, warnings)) => (Ok(outdated), listing, warnings),
          Err(e) => (Err(e), Listing::new(), Vec::new()),
        };
        deliver(Answer::Outdated {
          generation,
          results,
          listing,
          warnings,
        });
      }
      _ => {}
    }
    if let Some(Request::Info { generation, id }) = self.info {
      let (info, dependency, warnings) = info(options, &id).await;
      deliver(Answer::Info {
        generation,
        info,
        dependency,
        warnings,
      });
    }
    if let Some(Request::Image { generation, id }) = self.image {
      deliver(Answer::Image {
        generation,
        path: image(options, &id).await,
      });
    }
    match self.plan {
      Some(Request::Plan {
        generation,
        action,
        id,
        formats,
      }) => deliver(Answer::Plan {
        generation,
        action,
        plan: plan(options, action, &id, formats).await,
      }),
      Some(Request::PlanLuthier { generation }) => deliver(Answer::LuthierPlan {
        generation,
        plan: plan_luthier(options).await,
      }),
      _ => {}
    }
    for request in self.settings {
      deliver(settings(options, request));
    }
    for request in self.runs {
      match request {
        Request::Run { job } => {
          let result = execute(options, job, deliver).await;
          deliver(Answer::Done { result });
        }
        Request::UpgradeLuthier { plan } => {
          deliver(Answer::LuthierUpgraded(
            upgrade_luthier(options, &plan, deliver).await,
          ));
        }
        _ => {}
      }
    }
    if self.count_updates
      && let Ok((outdated, _, _)) = outdated(options).await
    {
      deliver(Answer::UpdateCount(outdated.movable()));
    }
    // Last: it waits on GitHub for a few seconds at most, and nothing
    // queued behind it should.
    if self.newer_luthier {
      deliver(Answer::NewerLuthier(newer_luthier(options).await));
    }
  }
}

/// A session told which formats to install or remove `id` in, and holding
/// its description: a package the listing carries in summary has its own
/// document fetched first, as `luthier install` does. With it, what could
/// not be read or fetched, which the answer may be wrong for.
async fn session_for(
  options: &Options,
  action: Action,
  id: &str,
  formats: Option<BTreeSet<Format>>,
) -> Result<(Session, Vec<String>)> {
  let session = session(options)?.formats(formats, BTreeMap::new());
  let named: Vec<String> = (!id.is_empty())
    .then(|| id.to_owned())
    .into_iter()
    .collect();
  let prepare = match action {
    Action::Install | Action::Reinstall => Prepare::Install(&named),
    Action::Upgrade => Prepare::Upgrade(&named),
    Action::Remove => Prepare::Remove,
    Action::Autoremove => Prepare::Autoremove,
  };
  let mut warnings = session.prepare(prepare).await?;
  warnings.extend(unread(&session));
  Ok((session, warnings))
}

/// The sources that could not be read, as the CLI warns of them.
fn unread(session: &Session) -> impl Iterator<Item = String> {
  session
    .registry_problems()
    .into_iter()
    .map(|problem| format!("registry unavailable: {problem}"))
}

/// `error` with what to do about it, where core knows.
pub fn told(error: &luthier_core::Error) -> String {
  match error.hint() {
    Some(hint) => format!("{error}   ·   {hint}"),
    None => error.to_string(),
  }
}

/// The packages `raw` names: one, or none for "every one".
fn named(session: &Session, raw: &str) -> Result<Vec<luthier_manifest::PackageId>> {
  if raw.is_empty() {
    Ok(Vec::new())
  } else {
    Ok(vec![session.parse_id(raw)?])
  }
}

/// An install or upgrade plan as lines for the confirmation.
fn install_summary(plan: &InstallPlan) -> PlanSummary {
  let mut lines: Vec<String> = plan
    .marked_requested
    .iter()
    .map(|id| {
      format!(
        "{id} is installed as a dependency; asking for it by name records it as asked \
         for, so removing what nothing needs keeps it"
      )
    })
    .collect();
  lines.extend(plan.actionable().map(|step| {
    let formats = if step.formats.is_empty() {
      String::new()
    } else {
      format!(" as {}", step.formats.join(", "))
    };
    let size = step
      .download_bytes
      .map(|b| format!(", {}", human_bytes(b)))
      .unwrap_or_default();
    format!(
      "{} {}: {}{formats}{size}",
      step.name, step.version, step.action
    )
  }));
  let total = plan.total_download_bytes();
  if total > 0 {
    lines.push(format!("Download: {}", human_bytes(total)));
  }
  for held in &plan.held_back.updates {
    lines.push(format!(
      "Held back: {} stays at {} (pinned), {} is out",
      held.name, held.installed, held.available
    ));
  }
  for held in &plan.held_back.unavailable {
    lines.push(format!(
      "Held back: {} stays at {}",
      held.name, held.installed
    ));
  }
  for external in &plan.missing_externals {
    let hint = external.provisioning_hint.as_deref().unwrap_or_default();
    lines.push(
      format!(
        "{} ({}) is required but is not installed. {hint}",
        external.name, external.id
      )
      .trim_end()
      .to_owned(),
    );
  }
  for unplayable in &plan.unplayable {
    lines.push(format!(
      "Nothing installed plays {}'s {} content; {}",
      unplayable.name, unplayable.content, unplayable.played_by
    ));
  }
  for copy in &plan.on_system {
    lines.push(copy.to_string());
  }
  PlanSummary {
    nothing_to_do: plan.actionable().next().is_none() && plan.refusal().is_none(),
    refusal: plan.refusal().map(|e| told(&e)),
    lines,
  }
}

/// The lines a reinstall adds: which files of the installed packages it
/// places again differ from what was installed, since putting them back
/// loses what was changed. Core refuses to replace changed files unless
/// forced, and forced it says nothing; a window shows them before asking.
fn overwritten(session: &Session, plan: &InstallPlan) -> Result<Vec<String>> {
  let placed: BTreeSet<&str> = plan.actionable().map(|step| step.id.as_str()).collect();
  let installed = session
    .list()?
    .into_iter()
    .filter(|package| placed.contains(package.id.as_str()))
    .map(|package| session.parse_id(&package.id))
    .collect::<Result<Vec<_>>>()?;
  if installed.is_empty() {
    return Ok(Vec::new());
  }
  let mut lines: Vec<String> = session
    .verify(&installed)?
    .into_iter()
    .flat_map(|result| result.problems)
    .map(|problem| format!("{}: {}", problem.path, problem.problem))
    .collect();
  if !lines.is_empty() {
    lines.insert(
      0,
      "These changed since they were installed. Reinstalling replaces them, and what was \
       changed or added in them is lost:"
        .into(),
    );
  }
  Ok(lines)
}

/// What marking packages as asked for by name did.
fn marked_said(marked: &[InstalledSummary]) -> String {
  if marked.is_empty() {
    return "Nothing to do".into();
  }
  marked
    .iter()
    .map(|p| {
      format!(
        "{} {} is now kept as asked for by name; removing what nothing needs leaves it",
        p.name, p.version
      )
    })
    .collect::<Vec<_>>()
    .join("   ·   ")
}

/// A removal plan as lines for the confirmation.
fn removal_summary(plan: &RemovalPlan) -> PlanSummary {
  let mut lines = Vec::new();
  let mut refusal = None;
  for target in &plan.packages {
    if target.removing.is_empty() {
      lines.push(format!(
        "{} {}: remove, {} files",
        target.name,
        target.version,
        target.files.len()
      ));
    } else {
      lines.push(format!(
        "{} {}: remove {} only, {} files; it stays installed as the rest",
        target.name,
        target.version,
        target.removing.join(", "),
        target.files.len()
      ));
    }
    if !target.blocked_by.is_empty() {
      refusal = Some(format!(
        "{} is still needed by {}",
        target.name,
        target.blocked_by.join(", ")
      ));
    }
  }
  for kept in &plan.kept {
    lines.push(format!(
      "Kept {}: it is what plays {}'s {}",
      kept.id, kept.for_package, kept.plays
    ));
  }
  for stranded in &plan.stranded {
    lines.push(format!(
      "{}'s {} content would be left with nothing to play it",
      stranded.id, stranded.content
    ));
  }
  PlanSummary {
    nothing_to_do: plan.packages.is_empty(),
    lines,
    refusal,
  }
}

/// What `action` on `raw` would do, and what confirming it runs.
async fn plan(
  options: &Options,
  action: Action,
  raw: &str,
  formats: Option<BTreeSet<Format>>,
) -> Result<Planned> {
  let (session, warnings) = session_for(options, action, raw, formats.clone()).await?;
  let ids = named(&session, raw)?;
  let id = raw.to_owned();
  let mut planned = match action {
    Action::Install | Action::Reinstall => {
      let force = action == Action::Reinstall;
      let plan = session.plan_install(&ids, force)?;
      // Asked for by name, so no longer a dependency `autoremove` may
      // take. When that is all the plan does, core says so, and it is
      // recorded now, as `luthier install` does; nothing is asked, since
      // nothing is placed.
      if plan.only_marks() {
        return Ok(Planned::Recorded(marked_said(
          &session.record_marks(&plan)?,
        )));
      }
      let summary = summary_to_install(&session, &plan, force)?;
      let shown = summary.lines.clone();
      Planned::Ask {
        summary,
        job: Job::Install {
          id,
          formats,
          force,
          shown,
        },
      }
    }
    Action::Upgrade => {
      let plan = session.plan_upgrade(&ids)?;
      Planned::Ask {
        summary: install_summary(&plan),
        job: Job::Upgrade {
          id,
          plan: Box::new(plan),
        },
      }
    }
    Action::Remove => Planned::Ask {
      summary: removal_summary(&session.plan_remove(&ids)?),
      job: Job::Remove { id, formats },
    },
    Action::Autoremove => {
      let plan = session.plan_autoremove()?;
      Planned::Ask {
        summary: removal_summary(&plan),
        job: Job::Autoremove(Box::new(plan)),
      }
    }
  };
  if let Planned::Ask { summary, .. } = &mut planned {
    summary.lines.extend(warnings);
  }
  Ok(planned)
}

/// The confirmation of an install, with what a reinstall overwrites.
fn summary_to_install(session: &Session, plan: &InstallPlan, force: bool) -> Result<PlanSummary> {
  let mut summary = install_summary(plan);
  if force && summary.refusal.is_none() {
    summary.lines.extend(overwritten(session, plan)?);
  }
  Ok(summary)
}

fn installed_said(outcome: &luthier_core::api::InstallOutcome) -> String {
  let mut said: Vec<String> = outcome
    .installed
    .iter()
    .map(|p| {
      format!(
        "Installed {} {} as {}",
        p.name,
        p.version,
        p.formats.join(", ")
      )
    })
    .collect();
  said.extend(
    outcome
      .no_longer_installed
      .iter()
      .map(|id| format!("{id} was removed after the plan was made, so it was not upgraded")),
  );
  said.extend(outcome.warnings.iter().cloned());
  if said.is_empty() {
    said.push("Nothing to do".into());
  }
  said.join("   ·   ")
}

fn removed_said(outcome: &luthier_core::api::RemoveOutcome) -> String {
  let mut said: Vec<String> = outcome
    .removed
    .iter()
    .map(|p| format!("Removed {} {}", p.name, p.version))
    .chain(
      outcome
        .reduced
        .iter()
        .map(|p| format!("{} is now installed as {}", p.name, p.formats.join(", "))),
    )
    .collect();
  said.extend(
    outcome
      .kept_files
      .iter()
      .map(|k| format!("kept {}: {}", k.path, k.reason)),
  );
  said.extend(
    outcome
      .no_longer_installed
      .iter()
      .map(|id| format!("{id} was removed meanwhile by another command")),
  );
  if said.is_empty() {
    said.push("Nothing to do".into());
  }
  said.join("   ·   ")
}

/// Carries out what the user confirmed. An install plans again, as
/// `luthier` does after its question, and refuses with that plan's own
/// verdict rather than letting the installer decide afresh, and where it no
/// longer comes to what was shown installs nothing; an upgrade and
/// an autoremove carry out the plan shown, which core checks against what
/// changed since.
async fn execute(
  options: &Options,
  job: Job,
  deliver: &(impl Fn(Answer) + Sync),
) -> Result<String> {
  let mut progress = Reporter::new(deliver);
  match job {
    Job::Install {
      id,
      formats,
      force,
      shown,
    } => {
      let (session, _) = session_for(options, Action::Install, &id, formats).await?;
      let ids = named(&session, &id)?;
      let plan = session.plan_install(&ids, force)?;
      if let Some(error) = plan.refusal() {
        return Err(error);
      }
      if summary_to_install(&session, &plan, force)?.lines != shown {
        return Ok(
          "Nothing was installed: what it would do changed since it was shown. Ask for it \
           again to see it as it is now."
            .into(),
        );
      }
      let outcome = session.install(&ids, force, &mut progress).await?;
      if let Some(error) = outcome.incomplete() {
        return Err(error);
      }
      Ok(installed_said(&outcome))
    }
    Job::Upgrade { id, plan } => {
      if let Some(error) = plan.refusal() {
        return Err(error);
      }
      let (session, _) = session_for(options, Action::Upgrade, &id, None).await?;
      let outcome = session.upgrade(&plan, &mut progress).await?;
      if let Some(error) = outcome.incomplete() {
        return Err(error);
      }
      Ok(installed_said(&outcome))
    }
    Job::Remove { id, formats } => {
      let (session, _) = session_for(options, Action::Remove, &id, formats).await?;
      let ids = named(&session, &id)?;
      Ok(removed_said(&session.remove(&ids, false)?))
    }
    Job::Autoremove(plan) => {
      let (session, _) = session_for(options, Action::Autoremove, "", None).await?;
      Ok(removed_said(&session.autoremove(&plan)?))
    }
  }
}

/// A newer Luthier than this one, as `luthier update` tells of it: never an
/// error, never more than a few seconds' wait, and nothing offline.
async fn newer_luthier(options: &Options) -> Option<NewerLuthier> {
  session(options).ok()?.newer_luthier().await
}

/// What upgrading Luthier would do here, with the latest release read now.
async fn plan_luthier(options: &Options) -> Result<LuthierPlan> {
  let session = session(options)?;
  let release = session.latest_release().await?;
  let plan = session.plan_self_update(&release)?;
  Ok(LuthierPlan {
    summary: luthier_summary(&plan),
    plan: Box::new(plan),
  })
}

/// A plan to upgrade Luthier as lines for the confirmation. A window can
/// carry out only an AppImage's: a package goes through sudo, which asks for
/// a password at a terminal.
pub fn luthier_summary(plan: &SelfUpdatePlan) -> PlanSummary {
  if plan.is_current() {
    return PlanSummary {
      lines: vec![format!("Luthier {} is the latest release.", plan.current)],
      refusal: None,
      nothing_to_do: true,
    };
  }
  let mut lines = vec![format!("Luthier {} → {}", plan.current, plan.latest)];
  if let Some(asset) = &plan.asset {
    lines.push(format!(
      "Downloads {} ({}), checked against the SHA-256 GitHub publishes for it.",
      asset.name,
      human_bytes(asset.size)
    ));
  }
  let refusal = if plan.package.is_some() {
    Some(
      "Run `luthier upgrade --self` in a terminal: installing a package asks for your \
       password there."
        .to_owned(),
    )
  } else {
    for replacement in &plan.replaces {
      lines.push(format!(
        "Tries the new app, then replaces {}.",
        replacement.path.display()
      ));
    }
    lines.push("The new version runs from the next start.".into());
    None
  };
  PlanSummary {
    lines,
    refusal,
    nothing_to_do: false,
  }
}

/// Carries out the plan the user confirmed, not one worked out afresh.
async fn upgrade_luthier(
  options: &Options,
  plan: &SelfUpdatePlan,
  deliver: &(impl Fn(Answer) + Sync),
) -> Result<String> {
  let session = session(options)?;
  let mut progress = Reporter::new(deliver);
  session.self_update(plan, &mut progress).await?;
  Ok(plan.latest.to_string())
}

/// Download progress, passed to the window at most ten times a second.
struct Reporter<'a, D: Fn(Answer) + Sync> {
  deliver: &'a D,
  label: String,
  total: Option<u64>,
  done: u64,
  last: Instant,
}

impl<'a, D: Fn(Answer) + Sync> Reporter<'a, D> {
  fn new(deliver: &'a D) -> Self {
    Self {
      deliver,
      label: String::new(),
      total: None,
      done: 0,
      last: Instant::now(),
    }
  }

  fn send(&mut self) {
    (self.deliver)(Answer::Progress {
      label: self.label.clone(),
      done: self.done,
      total: self.total,
    });
    self.last = Instant::now();
  }
}

impl<D: Fn(Answer) + Sync> Progress for Reporter<'_, D> {
  fn start(&mut self, label: &str, total: Option<u64>) {
    self.label = label.to_owned();
    self.total = total;
    self.done = 0;
    self.send();
  }

  fn advance(&mut self, bytes: u64) {
    self.done += bytes;
    if self.last.elapsed() >= Duration::from_millis(100) {
      self.send();
    }
  }

  fn finish(&mut self) {
    self.send();
  }
}

fn human_bytes(bytes: u64) -> String {
  const UNITS: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
  let mut value = bytes as f64;
  let mut unit = 0;
  while value >= 1024.0 && unit < UNITS.len() - 1 {
    value /= 1024.0;
    unit += 1;
  }
  if unit == 0 {
    format!("{bytes} B")
  } else {
    format!("{value:.1} {}", UNITS[unit])
  }
}

/// `luthier outdated`, with the lists fetched first as the CLI does.
async fn outdated(options: &Options) -> Result<(Outdated, Listing, Vec<String>)> {
  let session = session(options)?;
  let mut warnings = session.prepare(Prepare::Outdated).await?;
  warnings.extend(unread(&session));
  Ok((session.outdated()?, listing(&session), warnings))
}

/// What the lists say of every package. Only shown beside what is installed,
/// so lists that cannot be read leave it empty rather than fail the page.
fn listing(session: &Session) -> Listing {
  session
    .search_filtered("", &SearchFilter::default())
    .unwrap_or_default()
    .into_iter()
    .map(|package| {
      let listed = Listed {
        category: package.category,
        description: package.description.unwrap_or_default(),
      };
      (package.id, listed)
    })
    .collect()
}

/// Where the locations are read from: the layout before any is applied,
/// as `luthier location` takes it.
fn storage(options: &Options) -> Result<Storage> {
  let home = match &options.root {
    Some(root) => Layout::rooted_seeing_the_machine(root),
    None => Layout::from_env()?,
  };
  Ok(Storage::new(home))
}

fn settings(options: &Options, request: Request) -> Answer {
  let changing = !matches!(request, Request::Settings);
  let storage = match storage(options) {
    Ok(storage) => storage,
    Err(e) => {
      let message = e.to_string();
      return Answer::Settings {
        locations: Err(e),
        formats: Ok(None),
        formats_set: false,
        change: changing.then_some(Err(message)),
      };
    }
  };
  let of_formats = matches!(request, Request::SetFormats { .. });
  let change = match request {
    Request::SetLocation {
      kind,
      path: Some(path),
    } => Some(storage.set(kind, &path).map(drop)),
    Request::SetLocation { kind, path: None } => Some(storage.reset(kind).map(drop)),
    Request::SetFormats { formats } => Some(storage.set_formats(formats).map(drop)),
    _ => None,
  };
  Answer::Settings {
    locations: storage.show(),
    formats: storage.formats(),
    formats_set: of_formats && matches!(change, Some(Ok(()))),
    change: change.map(|made| made.map_err(|e| e.to_string())),
  }
}

/// A session as `luthier` opens one for the same flags, serving the desktop
/// app: what updating Luthier replaces is this app.
fn session(options: &Options) -> Result<Session> {
  let layout = match &options.root {
    Some(root) => Layout::rooted_seeing_the_machine(root),
    None => Layout::from_env()?,
  };
  Ok(
    Session::open(layout, options.registry_path.as_deref())?
      .offline(options.offline)
      .program(Program::DesktopApp),
  )
}

/// What came of the refresh that is due, or `None` where the lists are as
/// they were.
async fn startup(options: &Options) -> Option<String> {
  let session = match session(options) {
    Ok(session) => session,
    Err(e) => return Some(format!("cannot open Luthier's data: {e}")),
  };
  let outcomes = session.refresh_due().await;
  let failed: Vec<String> = outcomes
    .iter()
    .filter_map(|o| o.failure.as_ref().map(|f| format!("{}: {f}", o.registry)))
    .collect();
  if !failed.is_empty() {
    return Some(format!(
      "Could not update the package lists ({}); showing what is on disk",
      failed.join("; ")
    ));
  }
  if outcomes.iter().any(|o| o.updated) {
    return Some("Package lists updated".into());
  }
  // Nothing was fetched, and something may never have been.
  let unread: Vec<String> = unread(&session).collect();
  (!unread.is_empty()).then(|| unread.join("; "))
}

/// Fetches the lists, and says what came of it.
async fn refresh(options: &Options) -> String {
  let session = match session(options) {
    Ok(session) => session,
    Err(e) => return format!("cannot open Luthier's data: {e}"),
  };
  match session.refresh().await {
    Ok(outcomes) => {
      let parts: Vec<String> = outcomes
        .iter()
        .map(|o| match &o.failure {
          Some(failure) => format!("{}: failed ({failure})", o.registry),
          None if o.updated => format!("{}: {} packages", o.registry, o.packages),
          None => format!("{}: up to date", o.registry),
        })
        .collect();
      parts.join("   ")
    }
    Err(e) => format!("Update failed: {e}"),
  }
}

/// Where the picture of `raw` is cached, if it has one that could be had:
/// a picture is never worth an error.
async fn image(options: &Options, raw: &str) -> Option<PathBuf> {
  let session = session(options).ok()?;
  let id = session.parse_id(raw).ok()?;
  session.image(&id).await.ok().flatten()
}

/// The details of `raw`, whether it is installed as a dependency rather than
/// by name, and what fetching its document warned of.
async fn info(options: &Options, raw: &str) -> (Result<Box<PackageInfo>>, bool, Vec<String>) {
  let session = match session(options) {
    Ok(session) => session,
    Err(e) => return (Err(e), false, Vec::new()),
  };
  // A package the listing carries in summary has its own document fetched
  // here, exactly as `luthier info` does; core decides whether it must.
  let warnings = match session.prepare(Prepare::Info(raw)).await {
    Ok(warnings) => warnings,
    Err(e) => return (Err(e), false, Vec::new()),
  };
  let id = match session.parse_id(raw) {
    Ok(id) => id,
    Err(e) => return (Err(e), false, warnings),
  };
  let info = session.info(&id).map(Box::new);
  // What `luthier list` says of it: what installing it again would do
  // depends on it, and the details do not carry it.
  let dependency = info
    .as_ref()
    .is_ok_and(|info| info.installed_version.is_some())
    && session
      .installed(std::slice::from_ref(&id))
      .is_ok_and(|installed| installed.iter().any(|p| p.reason == "dependency"));
  (info, dependency, warnings)
}

#[cfg(test)]
mod tests {
  //! The worker against the real luthier-core, reading extras from this
  //! repository under a scratch root, offline: what the window would show.

  use super::*;
  use std::sync::Mutex;
  use std::sync::mpsc::channel;
  use std::time::Duration;

  fn options(root: &std::path::Path) -> Options {
    Options {
      root: Some(root.to_path_buf()),
      registry_path: Some(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../extras")),
      offline: true,
    }
  }

  /// Sends `requests` and collects answers until one that is not a status.
  fn ask(options: Options, requests: Vec<Request>) -> Vec<Answer> {
    let (sender, receiver) = channel();
    let (answers, collected) = channel();
    spawn(options, receiver, move |answer| {
      let _ = answers.send(answer);
    });
    for request in requests {
      sender.send(request).unwrap();
    }
    drop(sender);
    let mut all = Vec::new();
    while let Ok(answer) = collected.recv_timeout(Duration::from_secs(30)) {
      all.push(answer);
    }
    all
  }

  #[test]
  fn search_installed_and_info_answer_from_the_core() {
    let root = tempfile::tempdir().unwrap();
    let answers = ask(
      options(root.path()),
      vec![
        Request::Search {
          generation: 1,
          query: "lsp".into(),
          filter: SearchFilter::default(),
        },
        Request::Info {
          generation: 1,
          id: "lsp-plugins".into(),
        },
      ],
    );
    let found = answers.iter().any(|a| {
      matches!(a, Answer::Search { generation: 1, results: Ok(r) }
        if r.iter().any(|r| r.id == "lsp-plugins"))
    });
    assert!(found, "{answers:?}");
    let described = answers.iter().any(|a| {
      matches!(a, Answer::Info { generation: 1, info: Ok(info), .. } if info.id == "lsp-plugins")
    });
    assert!(described, "{answers:?}");

    let answers = ask(
      options(root.path()),
      vec![Request::Installed { generation: 2 }],
    );
    assert!(
      answers.iter().any(
        |a| matches!(a, Answer::Installed { generation: 2, results: Ok(r), .. } if r.is_empty())
      ),
      "{answers:?}"
    );
  }

  #[test]
  fn an_unknown_package_is_an_answer_not_a_hang() {
    let root = tempfile::tempdir().unwrap();
    let answers = ask(
      options(root.path()),
      vec![Request::Info {
        generation: 7,
        id: "no-such-package".into(),
      }],
    );
    assert!(
      answers.iter().any(|a| matches!(
        a,
        Answer::Info {
          generation: 7,
          info: Err(_),
          ..
        }
      )),
      "{answers:?}"
    );
  }

  #[test]
  fn settings_list_every_location_and_refuse_a_missing_directory() {
    let root = tempfile::tempdir().unwrap();
    let answers = ask(
      options(root.path()),
      vec![Request::SetLocation {
        kind: LocationKind::Vst3,
        path: Some(root.path().join("not-there")),
      }],
    );
    let Some(Answer::Settings {
      locations,
      formats,
      change,
      ..
    }) = answers
      .into_iter()
      .find(|a| matches!(a, Answer::Settings { .. }))
    else {
      panic!("no settings answer");
    };
    assert_eq!(locations.unwrap().len(), LocationKind::ALL.len());
    assert_eq!(formats.unwrap(), None);
    assert!(change.unwrap().unwrap_err().contains("not a directory"));
  }

  #[test]
  fn updates_are_counted_when_asked_for() {
    let root = tempfile::tempdir().unwrap();
    let answers = ask(options(root.path()), vec![Request::CountUpdates]);
    assert!(
      matches!(answers.as_slice(), [Answer::UpdateCount(0)]),
      "{answers:?}"
    );
  }

  #[test]
  fn updates_that_cannot_be_counted_are_not_reported_as_none() {
    let root = tempfile::tempdir().unwrap();
    let state = Layout::rooted_seeing_the_machine(root.path()).state_file();
    std::fs::create_dir_all(state.parent().unwrap()).unwrap();
    std::fs::write(&state, "not a state file").unwrap();
    let answers = ask(options(root.path()), vec![Request::CountUpdates]);
    assert!(answers.is_empty(), "{answers:?}");
  }

  #[test]
  fn several_requests_to_count_updates_are_one() {
    let mut batch = Batch::default();
    batch.add(Request::CountUpdates);
    batch.add(Request::CountUpdates);
    let root = tempfile::tempdir().unwrap();
    let counts = std::sync::atomic::AtomicUsize::new(0);
    tokio::runtime::Runtime::new()
      .unwrap()
      .block_on(batch.run(&options(root.path()), &|answer| {
        if matches!(answer, Answer::UpdateCount(_)) {
          counts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
      }));
    assert_eq!(counts.into_inner(), 1);
  }

  #[test]
  fn the_installed_page_comes_with_what_the_lists_say() {
    let root = tempfile::tempdir().unwrap();
    let answers = ask(
      options(root.path()),
      vec![Request::Installed { generation: 1 }],
    );
    let Some(Answer::Installed { listing, .. }) = answers
      .iter()
      .find(|a| matches!(a, Answer::Installed { .. }))
    else {
      panic!("no answer: {answers:?}");
    };
    let listed = listing.get("lsp-plugins").expect("a package of extras");
    assert_eq!(listed.category, "effect");
    assert!(!listed.description.is_empty());
  }

  #[test]
  fn nothing_installed_is_nothing_outdated() {
    let root = tempfile::tempdir().unwrap();
    let answers = ask(
      options(root.path()),
      vec![Request::Outdated { generation: 3 }],
    );
    assert!(
      answers.iter().any(
        |a| matches!(a, Answer::Outdated { generation: 3, results: Ok(o), .. } if o.updates.is_empty())
      ),
      "{answers:?}"
    );
  }
  #[test]
  fn queued_requests_of_one_kind_are_answered_once_with_the_newest() {
    let mut batch = Batch::default();
    for generation in 1..=5 {
      batch.add(Request::Search {
        generation,
        query: "x".into(),
        filter: SearchFilter::default(),
      });
    }
    batch.add(Request::Installed { generation: 6 });
    assert!(matches!(
      batch.list,
      Some(Request::Installed { generation: 6 })
    ));
  }

  /// A plan to upgrade from 0.9.0 to 0.9.1, the way `installation` came.
  fn luthier_plan(installation: luthier_core::selfupdate::Installation) -> SelfUpdatePlan {
    use luthier_core::selfupdate::{Asset, PackageInstall, Replacement};
    let image = std::path::Path::new("/home/u/Apps/luthier.AppImage");
    let packaged = matches!(
      installation,
      luthier_core::selfupdate::Installation::Deb | luthier_core::selfupdate::Installation::Rpm
    );
    SelfUpdatePlan {
      current: "0.9.0".parse().unwrap(),
      latest: "0.9.1".parse().unwrap(),
      installation,
      asset: Some(Asset {
        name: "luthier-desktop-x86_64-linux.AppImage".into(),
        url: "https://example.invalid/a".parse().unwrap(),
        size: 3 * 1024 * 1024,
        sha256: None,
      }),
      replaces: if packaged {
        Vec::new()
      } else {
        vec![Replacement {
          from: "luthier-desktop-x86_64-linux.AppImage".into(),
          path: image.to_path_buf(),
        }]
      },
      package: packaged.then(|| PackageInstall {
        sudo: true,
        manager: vec!["apt-get".into(), "install".into(), "-y".into()],
      }),
      also: Vec::new(),
    }
  }

  #[test]
  fn an_appimage_upgrade_is_shown_with_what_it_downloads_and_replaces() {
    let plan = luthier_plan(luthier_core::selfupdate::Installation::AppImage {
      image: "/home/u/Apps/luthier.AppImage".into(),
    });
    let summary = luthier_summary(&plan);
    assert_eq!(summary.refusal, None);
    assert!(!summary.nothing_to_do);
    assert_eq!(summary.lines[0], "Luthier 0.9.0 → 0.9.1");
    assert!(
      summary.lines[1].contains("luthier-desktop-x86_64-linux.AppImage (3.0 MiB)"),
      "{:?}",
      summary.lines
    );
    assert!(
      summary
        .lines
        .iter()
        .any(|line| line.contains("replaces /home/u/Apps/luthier.AppImage")),
      "{:?}",
      summary.lines
    );
  }

  #[test]
  fn a_packaged_upgrade_is_refused_in_the_window_and_sent_to_a_terminal() {
    let summary = luthier_summary(&luthier_plan(luthier_core::selfupdate::Installation::Deb));
    let refusal = summary.refusal.expect("a window cannot ask for a password");
    assert!(refusal.contains("luthier upgrade --self"), "{refusal}");
  }

  #[test]
  fn the_latest_release_is_nothing_to_do() {
    let mut plan = luthier_plan(luthier_core::selfupdate::Installation::AppImage {
      image: "/home/u/Apps/luthier.AppImage".into(),
    });
    plan.latest = plan.current.clone();
    let summary = luthier_summary(&plan);
    assert!(summary.nothing_to_do);
    assert_eq!(summary.refusal, None);
    assert_eq!(summary.lines, ["Luthier 0.9.0 is the latest release."]);
  }

  #[test]
  fn offline_no_newer_luthier_is_told_of() {
    let root = tempfile::tempdir().unwrap();
    let answers = ask(options(root.path()), vec![Request::NewerLuthier]);
    assert!(
      answers
        .iter()
        .any(|a| matches!(a, Answer::NewerLuthier(None))),
      "{answers:?}"
    );
  }

  #[test]
  fn an_upgrade_of_luthier_that_cannot_be_planned_is_an_answer_not_a_hang() {
    let root = tempfile::tempdir().unwrap();
    let answers = ask(
      options(root.path()),
      vec![Request::PlanLuthier { generation: 4 }],
    );
    assert!(
      answers.iter().any(|a| matches!(
        a,
        Answer::LuthierPlan {
          generation: 4,
          plan: Err(_)
        }
      )),
      "{answers:?}"
    );
  }

  #[test]
  fn a_luthier_plan_replaces_a_queued_package_plan_and_an_upgrade_is_never_dropped() {
    let mut batch = Batch::default();
    batch.add(Request::Plan {
      generation: 1,
      action: Action::Install,
      id: "x".into(),
      formats: None,
    });
    batch.add(Request::PlanLuthier { generation: 2 });
    assert!(matches!(
      batch.plan,
      Some(Request::PlanLuthier { generation: 2 })
    ));
    let plan = Box::new(luthier_plan(luthier_core::selfupdate::Installation::Deb));
    batch.add(Request::UpgradeLuthier { plan: plan.clone() });
    batch.add(Request::UpgradeLuthier { plan });
    assert_eq!(batch.runs.len(), 2);
    batch.add(Request::NewerLuthier);
    assert!(batch.newer_luthier);
  }

  // ------------------------------------------------- installing for real --
  //
  // Extras downloads real files, so the tests above cannot install. These
  // read a source of their own instead: bare CLAPs, published over
  // `file://`, under a scratch root.

  /// A shared object as the CLAP installer checks for one, for this
  /// machine, with `mark` after the header so releases differ on disk.
  fn clap_bytes(mark: &str) -> Vec<u8> {
    let mut bytes = vec![0u8; 128];
    bytes[..4].copy_from_slice(b"\x7fELF");
    bytes[4] = 2;
    bytes[5] = 1;
    bytes[6] = 1;
    bytes[16..18].copy_from_slice(&3u16.to_le_bytes());
    let machine: u16 = if std::env::consts::ARCH == "aarch64" {
      0xb7
    } else {
      0x3e
    };
    bytes[18..20].copy_from_slice(&machine.to_le_bytes());
    bytes.extend_from_slice(mark.as_bytes());
    bytes
  }

  /// A scratch installation reading only the packages it publishes.
  struct Source {
    dir: tempfile::TempDir,
  }

  impl Source {
    fn new() -> Self {
      let dir = tempfile::tempdir().unwrap();
      std::fs::create_dir_all(dir.path().join("registry/plugins")).unwrap();
      Self { dir }
    }

    fn options(&self) -> Options {
      Options {
        root: Some(self.dir.path().join("root")),
        registry_path: Some(self.dir.path().join("registry")),
        offline: true,
      }
    }

    /// Publishes `id` at each of `versions`, each needing `dependencies`
    /// and holding one CLAP, `<id>.clap`, whose bytes name the release.
    fn publish(&self, id: &str, versions: &[&str], dependencies: &[&str]) {
      let mut manifest = format!(
        "schema = 1\nid = \"{id}\"\nname = \"{}\"\nkind = \"plugin\"\n\
         category = \"instrument\"\ntags = [\"test\"]\n\
         description = \"Test package {id}.\"\n\
         license = {{ kind = \"open-source\", spdx = \"MIT\" }}\n",
        id.to_uppercase()
      );
      for version in versions {
        let bytes = clap_bytes(&format!("{id} {version}"));
        let dir = self.dir.path().join(format!("artifacts/{id}-{version}"));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{id}.clap"));
        std::fs::write(&path, &bytes).unwrap();
        let quoted: Vec<String> = dependencies.iter().map(|d| format!("\"{d}\"")).collect();
        manifest.push_str(&format!(
          "\n[[releases]]\nversion = \"{version}\"\ndependencies = [{}]\n\
           \n[[releases.artifacts]]\n\
           target = {{ os = \"linux\", arch = \"{}\" }}\n\
           source = {{ type = \"file\", url = \"file://{}\" }}\n\
           archive = \"none\"\n\
           size = {}\n\
           checksum = {{ sha256 = \"{}\" }}\n\
           provides = [\"clap\"]\n\
           install = [{{ format = \"clap\", source = \"{id}.clap\", kind = \"file\" }}]\n",
          quoted.join(", "),
          std::env::consts::ARCH,
          path.display(),
          bytes.len(),
          luthier_core::fsutil::hash_file(&path).unwrap(),
        ));
      }
      std::fs::write(
        self.dir.path().join(format!("registry/plugins/{id}.toml")),
        manifest,
      )
      .unwrap();
    }

    /// Where `id`'s CLAP is installed.
    fn clap(&self, id: &str) -> PathBuf {
      self.dir.path().join(format!("root/.clap/{id}.clap"))
    }

    /// Installs `id` and what it needs, as `luthier install` would.
    fn install(&self, id: &str) {
      let session = session(&self.options()).unwrap();
      let ids = [session.parse_id(id).unwrap()];
      block_on(session.install(&ids, false, &mut luthier_core::download::NoProgress)).unwrap();
    }

    /// Removes `id`, as `luthier remove` would.
    fn remove(&self, id: &str) {
      let session = session(&self.options()).unwrap();
      let ids = [session.parse_id(id).unwrap()];
      session.remove(&ids, false).unwrap();
    }

    /// Takes away every copy of what was published, the cache's too, so
    /// that anything wanting to download fails.
    fn withdraw_downloads(&self) {
      let cache = session(&self.options())
        .unwrap()
        .layout()
        .artifact_cache_dir();
      std::fs::remove_dir_all(cache).unwrap();
      std::fs::remove_dir_all(self.dir.path().join("artifacts")).unwrap();
    }

    /// Each installed package's version and why it is installed.
    fn installed(&self) -> BTreeMap<String, (String, String)> {
      session(&self.options())
        .unwrap()
        .list()
        .unwrap()
        .into_iter()
        .map(|p| (p.id, (p.version, p.reason)))
        .collect()
    }
  }

  fn block_on<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
      .enable_all()
      .build()
      .unwrap()
      .block_on(future)
  }

  /// Every answer to asking for the plan of `action` on `id` in `formats`.
  fn plan_answers_in(
    options: &Options,
    action: Action,
    id: &str,
    formats: Option<BTreeSet<Format>>,
  ) -> Vec<Answer> {
    ask(
      options.clone(),
      vec![Request::Plan {
        generation: 1,
        action,
        id: id.into(),
        formats,
      }],
    )
  }

  /// The answer to asking for the plan of `action` on `id`.
  fn planned(options: &Options, action: Action, id: &str) -> Planned {
    plan_answers_in(options, action, id, None)
      .into_iter()
      .find_map(|answer| match answer {
        Answer::Plan { plan, .. } => Some(plan.expect("a plan")),
        _ => None,
      })
      .expect("an answer to the plan")
  }

  /// What the confirmation of `action` on `id` would show, and what
  /// confirming it runs.
  fn plan_of(options: &Options, action: Action, id: &str) -> (PlanSummary, Job) {
    match planned(options, action, id) {
      Planned::Ask { summary, job } => (summary, job),
      other => panic!("nothing to confirm: {other:?}"),
    }
  }

  /// Runs `job` as the user confirmed it; what the window says.
  fn run(options: &Options, job: Job) -> Result<String> {
    ask(options.clone(), vec![Request::Run { job }])
      .into_iter()
      .find_map(|answer| match answer {
        Answer::Done { result } => Some(result),
        _ => None,
      })
      .expect("an answer to the run")
  }

  #[test]
  fn autoremove_removes_what_it_listed_and_nothing_orphaned_since() {
    let source = Source::new();
    source.publish("lib-a", &["1.0.0"], &[]);
    source.publish("lib-b", &["1.0.0"], &[]);
    source.publish("app-a", &["1.0.0"], &["lib-a"]);
    source.publish("app-b", &["1.0.0"], &["lib-b"]);
    source.install("app-a");
    source.install("app-b");
    source.remove("app-a");

    let (shown, job) = plan_of(&source.options(), Action::Autoremove, "");
    assert!(
      shown.lines.iter().any(|l| l.starts_with("LIB-A")),
      "{shown:?}"
    );
    // Orphaned while the user reads the plan, which never named it.
    source.remove("app-b");
    run(&source.options(), job).unwrap();

    let installed = source.installed();
    assert!(!installed.contains_key("lib-a"), "{installed:?}");
    assert!(installed.contains_key("lib-b"), "{installed:?}");
  }

  #[test]
  fn upgrade_upgrades_what_it_listed_and_nothing_installed_since() {
    let source = Source::new();
    source.publish("one", &["1.0.0"], &[]);
    source.publish("two", &["1.0.0"], &[]);
    source.install("one");
    source.publish("one", &["1.0.0", "2.0.0"], &[]);

    let (shown, job) = plan_of(&source.options(), Action::Upgrade, "");
    assert!(
      shown.lines.iter().any(|l| l.starts_with("ONE 2.0.0")),
      "{shown:?}"
    );
    // Installed while the user reads the plan, which never named it.
    source.install("two");
    source.publish("two", &["1.0.0", "2.0.0"], &[]);
    run(&source.options(), job).unwrap();

    let installed = source.installed();
    assert_eq!(installed["one"].0, "2.0.0");
    assert_eq!(installed["two"].0, "1.0.0");
  }

  #[test]
  fn a_package_removed_before_its_upgrade_ran_is_said_to_be_gone() {
    let source = Source::new();
    source.publish("one", &["1.0.0"], &[]);
    source.install("one");
    source.publish("one", &["1.0.0", "2.0.0"], &[]);
    let (_, job) = plan_of(&source.options(), Action::Upgrade, "one");
    source.remove("one");

    let said = run(&source.options(), job).unwrap();
    assert!(said.contains("one was removed"), "{said}");
    assert!(!source.installed().contains_key("one"));
  }

  #[test]
  fn an_orphan_removed_before_autoremove_ran_is_said_to_be_gone() {
    let source = Source::new();
    source.publish("lib", &["1.0.0"], &[]);
    source.publish("app", &["1.0.0"], &["lib"]);
    source.install("app");
    source.remove("app");
    let (_, job) = plan_of(&source.options(), Action::Autoremove, "");
    source.remove("lib");

    let said = run(&source.options(), job).unwrap();
    assert!(said.contains("lib was removed"), "{said}");
  }

  #[test]
  fn a_reinstall_restores_an_edited_file() {
    let source = Source::new();
    source.publish("kick", &["1.0.0"], &[]);
    source.install("kick");
    std::fs::write(source.clap("kick"), clap_bytes("edited")).unwrap();

    let (_, job) = plan_of(&source.options(), Action::Reinstall, "kick");
    run(&source.options(), job).unwrap();
    assert_eq!(
      std::fs::read(source.clap("kick")).unwrap(),
      clap_bytes("kick 1.0.0")
    );
  }

  #[test]
  fn a_reinstall_restores_a_deleted_file() {
    let source = Source::new();
    source.publish("kick", &["1.0.0"], &[]);
    source.install("kick");
    std::fs::remove_file(source.clap("kick")).unwrap();

    let (_, job) = plan_of(&source.options(), Action::Reinstall, "kick");
    run(&source.options(), job).unwrap();
    assert_eq!(
      std::fs::read(source.clap("kick")).unwrap(),
      clap_bytes("kick 1.0.0")
    );
  }

  #[test]
  fn a_reinstall_names_the_edited_files_it_overwrites() {
    let source = Source::new();
    source.publish("kick", &["1.0.0"], &[]);
    source.install("kick");
    std::fs::write(source.clap("kick"), clap_bytes("edited")).unwrap();

    let (shown, _) = plan_of(&source.options(), Action::Reinstall, "kick");
    let path = source.clap("kick").display().to_string();
    assert!(
      shown
        .lines
        .iter()
        .any(|l| l.starts_with(&format!("{path}: "))),
      "{shown:?}"
    );
    assert!(
      shown.lines.iter().any(|l| l.contains("is lost")),
      "{shown:?}"
    );
  }

  #[test]
  fn a_reinstall_names_edited_files_of_what_it_needs_too() {
    let source = Source::new();
    source.publish("lib", &["1.0.0"], &[]);
    source.publish("app", &["1.0.0"], &["lib"]);
    source.install("app");
    std::fs::write(source.clap("lib"), clap_bytes("edited")).unwrap();

    let (shown, _) = plan_of(&source.options(), Action::Reinstall, "app");
    let path = source.clap("lib").display().to_string();
    assert!(
      shown
        .lines
        .iter()
        .any(|l| l.starts_with(&format!("{path}: "))),
      "{shown:?}"
    );
  }

  #[test]
  fn a_reinstall_of_untouched_files_warns_of_nothing() {
    let source = Source::new();
    source.publish("kick", &["1.0.0"], &[]);
    source.install("kick");

    let (shown, _) = plan_of(&source.options(), Action::Reinstall, "kick");
    assert!(!shown.nothing_to_do, "{shown:?}");
    assert!(
      !shown.lines.iter().any(|l| l.contains("is lost")),
      "{shown:?}"
    );
  }

  #[test]
  fn a_reinstall_at_the_installed_version_is_shown_as_one() {
    let source = Source::new();
    source.publish("kick", &["1.0.0"], &[]);
    source.install("kick");

    let (shown, _) = plan_of(&source.options(), Action::Reinstall, "kick");
    assert!(
      shown
        .lines
        .iter()
        .any(|l| l.starts_with("KICK 1.0.0: reinstall")),
      "{shown:?}"
    );
  }

  #[test]
  fn a_reinstall_installs_the_newest_release_and_shows_the_change() {
    let source = Source::new();
    source.publish("kick", &["1.0.0"], &[]);
    source.install("kick");
    source.publish("kick", &["1.0.0", "2.0.0"], &[]);

    let (shown, job) = plan_of(&source.options(), Action::Reinstall, "kick");
    assert!(
      shown
        .lines
        .iter()
        .any(|l| l.starts_with("KICK 2.0.0: upgrade from 1.0.0")),
      "{shown:?}"
    );
    run(&source.options(), job).unwrap();
    assert_eq!(source.installed()["kick"].0, "2.0.0");
  }

  #[test]
  fn an_install_that_changed_since_it_was_shown_places_nothing() {
    let source = Source::new();
    source.publish("kick", &["1.0.0"], &[]);
    let (_, job) = plan_of(&source.options(), Action::Install, "kick");

    source.publish("snare", &["1.0.0"], &[]);
    source.publish("kick", &["1.0.0", "2.0.0"], &["snare"]);
    let said = run(&source.options(), job).unwrap();
    assert!(said.contains("changed since it was shown"), "{said}");
    assert!(source.installed().is_empty());

    let (_, job) = plan_of(&source.options(), Action::Install, "kick");
    run(&source.options(), job).unwrap();
    assert_eq!(source.installed()["kick"].0, "2.0.0");
  }

  #[test]
  fn a_missing_requirement_is_shown_with_how_to_get_it() {
    let source = Source::new();
    std::fs::write(
      source.dir.path().join("registry/plugins/engine.toml"),
      "schema = 1\nid = \"engine\"\nname = \"Engine\"\nkind = \"external\"\n\
       category = \"instrument\"\ndescription = \"Plays.\"\n\
       provisioning_hint = \"Install it from your distribution.\"\n\
       license = { kind = \"open-source\", spdx = \"MIT\" }\n\n\
       [[detect]]\nformat = \"vst3\"\nname = \"no-such-engine.vst3\"\n",
    )
    .unwrap();
    source.publish("kit", &["1.0.0"], &["engine"]);
    let (shown, _) = plan_of(&source.options(), Action::Install, "kit");
    assert!(shown.refusal.is_some());
    assert!(
      shown
        .lines
        .iter()
        .any(|line| line.contains("Install it from your distribution.")),
      "{shown:?}"
    );
  }

  #[test]
  fn a_reinstall_is_forced() {
    let source = Source::new();
    source.publish("kick", &["1.0.0"], &[]);
    source.install("kick");

    let (_, job) = plan_of(&source.options(), Action::Reinstall, "kick");
    assert!(matches!(job, Job::Install { force: true, .. }), "{job:?}");
  }

  #[test]
  fn a_fresh_install_is_not_forced() {
    let source = Source::new();
    source.publish("kick", &["1.0.0"], &[]);

    let (_, job) = plan_of(&source.options(), Action::Install, "kick");
    assert!(matches!(job, Job::Install { force: false, .. }), "{job:?}");
  }

  #[test]
  fn a_change_of_formats_is_not_forced() {
    let source = Source::new();
    source.publish("kick", &["1.0.0"], &[]);
    source.install("kick");

    let answers = plan_answers_in(
      &source.options(),
      Action::Install,
      "kick",
      Some(BTreeSet::from([Format::Clap])),
    );
    let job = answers
      .into_iter()
      .find_map(|answer| match answer {
        Answer::Plan {
          plan: Ok(Planned::Ask { job, .. }),
          ..
        } => Some(job),
        _ => None,
      })
      .expect("a plan to confirm");
    assert!(
      matches!(
        job,
        Job::Install {
          force: false,
          formats: Some(_),
          ..
        }
      ),
      "{job:?}"
    );
  }

  #[test]
  fn keeping_a_dependency_is_recorded_without_a_question_or_a_download() {
    let source = Source::new();
    source.publish("lib", &["1.0.0"], &[]);
    source.publish("app", &["1.0.0"], &["lib"]);
    source.install("app");
    source.withdraw_downloads();

    let said = match planned(&source.options(), Action::Install, "lib") {
      Planned::Recorded(said) => said,
      other => panic!("asked rather than recorded: {other:?}"),
    };
    assert!(said.contains("LIB 1.0.0 is now kept"), "{said}");
    assert_eq!(source.installed()["lib"].1, "explicit");
  }

  #[test]
  fn keeping_a_dependency_places_nothing() {
    let source = Source::new();
    source.publish("lib", &["1.0.0"], &[]);
    source.publish("app", &["1.0.0"], &["lib"]);
    source.install("app");
    std::fs::write(source.clap("lib"), clap_bytes("edited")).unwrap();

    planned(&source.options(), Action::Install, "lib");
    assert_eq!(
      std::fs::read(source.clap("lib")).unwrap(),
      clap_bytes("edited"),
      "a mark puts no file back"
    );
  }

  #[test]
  fn a_kept_dependency_outlives_the_package_that_brought_it() {
    let source = Source::new();
    source.publish("lib", &["1.0.0"], &[]);
    source.publish("app", &["1.0.0"], &["lib"]);
    source.install("app");

    planned(&source.options(), Action::Install, "lib");
    source.remove("app");

    let (shown, _) = plan_of(&source.options(), Action::Autoremove, "");
    assert!(shown.nothing_to_do, "{shown:?}");
  }

  #[test]
  fn a_plan_that_installs_and_marks_says_both() {
    let plan = InstallPlan {
      steps: vec![luthier_core::api::InstallStep {
        id: "core".into(),
        name: "Core".into(),
        version: "1.0.0".into(),
        action: "install".into(),
        reason: "dependency".into(),
        download_bytes: None,
        formats: vec!["clap".into()],
        offered: vec!["clap".into()],
      }],
      marked_requested: vec![luthier_manifest::PackageId::new("lib").unwrap()],
      ..InstallPlan::default()
    };
    let summary = install_summary(&plan);
    assert!(
      summary
        .lines
        .iter()
        .any(|l| l.starts_with("lib is installed as a dependency")),
      "{summary:?}"
    );
    assert!(
      summary
        .lines
        .iter()
        .any(|l| l.starts_with("Core 1.0.0: install")),
      "{summary:?}"
    );
  }

  #[test]
  fn the_details_say_whether_a_package_is_installed_as_a_dependency() {
    let source = Source::new();
    source.publish("lib", &["1.0.0"], &[]);
    source.publish("app", &["1.0.0"], &["lib"]);
    source.publish("other", &["1.0.0"], &[]);
    source.install("app");

    let dependency = |id: &str| {
      ask(
        source.options(),
        vec![Request::Info {
          generation: 1,
          id: id.into(),
        }],
      )
      .into_iter()
      .find_map(|answer| match answer {
        Answer::Info {
          info: Ok(_),
          dependency,
          ..
        } => Some(dependency),
        _ => None,
      })
      .expect("details")
    };
    assert!(dependency("lib"));
    assert!(!dependency("app"), "installed by name");
    assert!(!dependency("other"), "not installed");
  }

  /// What a settings request is answered with, from a scratch root.
  fn settings_answer(request: Request) -> Option<std::result::Result<(), String>> {
    let root = tempfile::tempdir().unwrap();
    ask(options(root.path()), vec![request])
      .into_iter()
      .find_map(|answer| match answer {
        Answer::Settings { change, .. } => Some(change),
        _ => None,
      })
      .expect("a settings answer")
  }

  #[test]
  fn reading_the_settings_reports_no_change() {
    assert_eq!(settings_answer(Request::Settings), None);
  }

  #[test]
  fn a_change_of_settings_made_is_reported_as_made() {
    let change = settings_answer(Request::SetFormats {
      formats: Some(BTreeSet::from([Format::Clap])),
    });
    assert_eq!(change, Some(Ok(())));
  }

  /// Whether the answer to `request` says that the formats were changed.
  fn formats_set(request: Request) -> bool {
    let root = tempfile::tempdir().unwrap();
    ask(options(root.path()), vec![request])
      .iter()
      .any(|answer| {
        matches!(
          answer,
          Answer::Settings {
            formats_set: true,
            ..
          }
        )
      })
  }

  #[test]
  fn a_change_of_the_formats_is_told_from_any_other() {
    assert!(formats_set(Request::SetFormats { formats: None }));
    assert!(!formats_set(Request::Settings));
    assert!(!formats_set(Request::SetLocation {
      kind: LocationKind::Cache,
      path: None,
    }));
  }

  #[test]
  fn refreshes_that_queued_up_are_one_answered_as_the_last() {
    let root = tempfile::tempdir().unwrap();
    let mut batch = Batch::default();
    batch.add(Request::Refresh { generation: 1 });
    batch.add(Request::Refresh { generation: 2 });
    let answers = Mutex::new(Vec::new());
    let deliver = |answer| answers.lock().unwrap().push(answer);
    tokio::runtime::Runtime::new()
      .unwrap()
      .block_on(batch.run(&options(root.path()), &deliver));
    let refreshed: Vec<u64> = answers
      .into_inner()
      .unwrap()
      .iter()
      .filter_map(|answer| match answer {
        Answer::Refreshed { generation, .. } => Some(*generation),
        _ => None,
      })
      .collect();
    assert_eq!(refreshed, [2]);
  }

  #[test]
  fn looking_at_the_lists_at_the_start_is_answered_as_it_was_asked() {
    let root = tempfile::tempdir().unwrap();
    let answers = ask(
      options(root.path()),
      vec![Request::Startup { generation: 7 }],
    );
    assert!(answers.iter().any(|answer| matches!(
      answer,
      Answer::Ready { generation: 7 } | Answer::Refreshed { generation: 7, .. }
    )));
  }
}
