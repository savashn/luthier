//! The thread that talks to luthier-core.
//!
//! The UI thread never touches a `Session`: reading an index or fetching a
//! document takes long enough to freeze a window. Requests go to one worker
//! thread with its own tokio runtime, and answers come back through
//! [`slint::invoke_from_event_loop`].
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
  Startup,
  /// `luthier update`.
  Refresh,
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
  /// Installs or removes `id`, as the plan the user confirmed.
  Run {
    action: Action,
    id: String,
    formats: Option<BTreeSet<Format>>,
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
  },
  Outdated {
    generation: u64,
    results: Result<Outdated>,
  },
  /// The settings as they now are, after a change if one was asked for.
  Settings {
    locations: Result<Vec<LocationSummary>>,
    formats: Result<Option<Vec<Format>>>,
    /// Why the change asked for was refused, if it was.
    refused: Option<String>,
  },
  Info {
    generation: u64,
    // Boxed: a package's details dwarf every other answer.
    info: Result<Box<PackageInfo>>,
    warnings: Vec<String>,
  },
  /// A refresh finished; what the window shows may have changed.
  Refreshed(String),
  Plan {
    generation: u64,
    action: Action,
    plan: Result<PlanSummary>,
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
  startup: bool,
  refresh: bool,
  newer_luthier: bool,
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
      Request::Startup => self.startup = true,
      Request::Refresh => self.refresh = true,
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
    }
  }

  async fn run(self, options: &Options, deliver: &(impl Fn(Answer) + Sync)) {
    if self.startup {
      deliver(startup(options).await);
    }
    if self.refresh {
      deliver(Answer::Status("Updating the package lists…".into()));
      deliver(refresh(options).await);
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
      Some(Request::Installed { generation }) => deliver(Answer::Installed {
        generation,
        results: session(options).and_then(|s| s.list()),
      }),
      Some(Request::Outdated { generation }) => deliver(Answer::Outdated {
        generation,
        results: outdated(options).await,
      }),
      _ => {}
    }
    if let Some(Request::Info { generation, id }) = self.info {
      let (info, warnings) = info(options, &id).await;
      deliver(Answer::Info {
        generation,
        info,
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
        Request::Run {
          action,
          id,
          formats,
        } => {
          let result = execute(options, action, &id, formats, deliver).await;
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
    // Last: it waits on GitHub for a few seconds at most, and nothing
    // queued behind it should.
    if self.newer_luthier {
      deliver(Answer::NewerLuthier(newer_luthier(options).await));
    }
  }
}

/// A session told which formats to install or remove `id` in, and holding
/// its description: a package the listing carries in summary has its own
/// document fetched first, as `luthier install` does.
async fn session_for(
  options: &Options,
  action: Action,
  id: &str,
  formats: Option<BTreeSet<Format>>,
) -> Result<Session> {
  let session = session(options)?.formats(formats, BTreeMap::new());
  let named: Vec<String> = (!id.is_empty())
    .then(|| id.to_owned())
    .into_iter()
    .collect();
  let prepare = match action {
    Action::Install => Prepare::Install(&named),
    Action::Upgrade => Prepare::Upgrade(&named),
    Action::Remove => Prepare::Remove,
    Action::Autoremove => Prepare::Autoremove,
  };
  session.prepare(prepare).await?;
  Ok(session)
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
    .actionable()
    .map(|step| {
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
    })
    .collect();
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
    refusal: plan.refusal().map(|e| e.to_string()),
    lines,
  }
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

async fn plan(
  options: &Options,
  action: Action,
  raw: &str,
  formats: Option<BTreeSet<Format>>,
) -> Result<PlanSummary> {
  let session = session_for(options, action, raw, formats).await?;
  let ids = named(&session, raw)?;
  Ok(match action {
    Action::Install => install_summary(&session.plan_install(&ids, false)?),
    Action::Upgrade => install_summary(&session.plan_upgrade(&ids)?),
    Action::Remove => removal_summary(&session.plan_remove(&ids)?),
    Action::Autoremove => removal_summary(&session.plan_autoremove()?),
  })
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
  if said.is_empty() {
    said.push("Nothing to do".into());
  }
  said.join("   ·   ")
}

/// Carries out what the user confirmed. Each plans again, as `luthier`
/// does after its question, and refuses with that plan's own verdict rather
/// than letting the installer decide afresh.
async fn execute(
  options: &Options,
  action: Action,
  raw: &str,
  formats: Option<BTreeSet<Format>>,
  deliver: &(impl Fn(Answer) + Sync),
) -> Result<String> {
  let session = session_for(options, action, raw, formats).await?;
  let ids = named(&session, raw)?;
  let mut progress = Reporter::new(deliver);
  match action {
    Action::Install => {
      if let Some(error) = session.plan_install(&ids, false)?.refusal() {
        return Err(error);
      }
      let outcome = session.install(&ids, false, &mut progress).await?;
      if let Some(error) = outcome.incomplete() {
        return Err(error);
      }
      Ok(installed_said(&outcome))
    }
    Action::Upgrade => {
      let plan = session.plan_upgrade(&ids)?;
      if let Some(error) = plan.refusal() {
        return Err(error);
      }
      let outcome = session.upgrade(&plan, &mut progress).await?;
      if let Some(error) = outcome.incomplete() {
        return Err(error);
      }
      Ok(installed_said(&outcome))
    }
    Action::Remove => Ok(removed_said(&session.remove(&ids, false)?)),
    Action::Autoremove => {
      let plan = session.plan_autoremove()?;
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
async fn outdated(options: &Options) -> Result<Outdated> {
  let session = session(options)?;
  session.prepare(Prepare::Outdated).await?;
  session.outdated()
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
  let storage = match storage(options) {
    Ok(storage) => storage,
    Err(e) => {
      let message = e.to_string();
      return Answer::Settings {
        locations: Err(e),
        formats: Ok(None),
        refused: Some(message),
      };
    }
  };
  let refused = match request {
    Request::SetLocation {
      kind,
      path: Some(path),
    } => storage.set(kind, &path).err(),
    Request::SetLocation { kind, path: None } => storage.reset(kind).err(),
    Request::SetFormats { formats } => storage.set_formats(formats).err(),
    _ => None,
  };
  Answer::Settings {
    locations: storage.show(),
    formats: storage.formats(),
    refused: refused.map(|e| e.to_string()),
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

async fn startup(options: &Options) -> Answer {
  let session = match session(options) {
    Ok(session) => session,
    Err(e) => return Answer::Status(format!("cannot open Luthier's data: {e}")),
  };
  let outcomes = session.refresh_due().await;
  let failed: Vec<String> = outcomes
    .iter()
    .filter_map(|o| o.failure.as_ref().map(|f| format!("{}: {f}", o.registry)))
    .collect();
  if !failed.is_empty() {
    return Answer::Refreshed(format!(
      "Could not update the package lists ({}); showing what is on disk",
      failed.join("; ")
    ));
  }
  if outcomes.iter().any(|o| o.updated) {
    return Answer::Refreshed("Package lists updated".into());
  }
  Answer::Status("Ready".into())
}

async fn refresh(options: &Options) -> Answer {
  let session = match session(options) {
    Ok(session) => session,
    Err(e) => return Answer::Status(format!("cannot open Luthier's data: {e}")),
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
      Answer::Refreshed(parts.join("   "))
    }
    Err(e) => Answer::Refreshed(format!("Update failed: {e}")),
  }
}

/// Where the picture of `raw` is cached, if it has one that could be had:
/// a picture is never worth an error.
async fn image(options: &Options, raw: &str) -> Option<PathBuf> {
  let session = session(options).ok()?;
  let id = session.parse_id(raw).ok()?;
  session.image(&id).await.ok().flatten()
}

async fn info(options: &Options, raw: &str) -> (Result<Box<PackageInfo>>, Vec<String>) {
  let session = match session(options) {
    Ok(session) => session,
    Err(e) => return (Err(e), Vec::new()),
  };
  // A package the listing carries in summary has its own document fetched
  // here, exactly as `luthier info` does; core decides whether it must.
  let warnings = match session.prepare(Prepare::Info(raw)).await {
    Ok(warnings) => warnings,
    Err(e) => return (Err(e), Vec::new()),
  };
  let info = session
    .parse_id(raw)
    .and_then(|id| session.info(&id))
    .map(Box::new);
  (info, warnings)
}

#[cfg(test)]
mod tests {
  //! The worker against the real luthier-core, reading extras from this
  //! repository under a scratch root, offline: what the window would show.

  use super::*;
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
      answers
        .iter()
        .any(|a| matches!(a, Answer::Installed { generation: 2, results: Ok(r) } if r.is_empty())),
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
      refused,
    }) = answers
      .into_iter()
      .find(|a| matches!(a, Answer::Settings { .. }))
    else {
      panic!("no settings answer");
    };
    assert_eq!(locations.unwrap().len(), LocationKind::ALL.len());
    assert_eq!(formats.unwrap(), None);
    assert!(refused.unwrap().contains("not a directory"));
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
        |a| matches!(a, Answer::Outdated { generation: 3, results: Ok(o) } if o.updates.is_empty())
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
}
