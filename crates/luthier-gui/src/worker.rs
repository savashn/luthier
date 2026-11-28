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

use luthier_core::api::{InstalledSummary, PackageInfo, Prepare, SearchFilter, SearchResult};
use luthier_core::download::Progress;
use luthier_core::{Config, Layout, Result, Session};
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
  Info {
    generation: u64,
    id: String,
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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
  Install,
  Remove,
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
  list: Option<Request>,
  info: Option<Request>,
  image: Option<Request>,
  plan: Option<Request>,
  runs: Vec<Request>,
}

impl Batch {
  fn add(&mut self, request: Request) {
    match request {
      Request::Startup => self.startup = true,
      Request::Refresh => self.refresh = true,
      Request::Search { .. } | Request::Installed { .. } => self.list = Some(request),
      Request::Info { .. } => self.info = Some(request),
      Request::Image { .. } => self.image = Some(request),
      Request::Plan { .. } => self.plan = Some(request),
      Request::Run { .. } => self.runs.push(request),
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
    if let Some(Request::Plan {
      generation,
      action,
      id,
      formats,
    }) = self.plan
    {
      deliver(Answer::Plan {
        generation,
        action,
        plan: plan(options, action, &id, formats).await,
      });
    }
    for request in self.runs {
      if let Request::Run {
        action,
        id,
        formats,
      } = request
      {
        let result = execute(options, action, &id, formats, deliver).await;
        deliver(Answer::Done { result });
      }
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
  let named = [id.to_owned()];
  let prepare = match action {
    Action::Install => Prepare::Install(&named),
    Action::Remove => Prepare::Remove,
  };
  session.prepare(prepare).await?;
  Ok(session)
}

async fn plan(
  options: &Options,
  action: Action,
  raw: &str,
  formats: Option<BTreeSet<Format>>,
) -> Result<PlanSummary> {
  let session = session_for(options, action, raw, formats).await?;
  let id = session.parse_id(raw)?;
  match action {
    Action::Install => {
      let plan = session.plan_install(std::slice::from_ref(&id), false)?;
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
      for unplayable in &plan.unplayable {
        lines.push(format!(
          "Nothing installed plays {}'s {} content; {}",
          unplayable.name, unplayable.content, unplayable.played_by
        ));
      }
      for copy in &plan.on_system {
        lines.push(copy.to_string());
      }
      Ok(PlanSummary {
        nothing_to_do: plan.actionable().next().is_none() && plan.refusal().is_none(),
        refusal: plan.refusal().map(|e| e.to_string()),
        lines,
      })
    }
    Action::Remove => {
      let plan = session.plan_remove(std::slice::from_ref(&id))?;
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
      for stranded in &plan.stranded {
        lines.push(format!(
          "{}'s {} content would be left with nothing to play it",
          stranded.id, stranded.content
        ));
      }
      Ok(PlanSummary {
        lines,
        refusal,
        nothing_to_do: false,
      })
    }
  }
}

async fn execute(
  options: &Options,
  action: Action,
  raw: &str,
  formats: Option<BTreeSet<Format>>,
  deliver: &(impl Fn(Answer) + Sync),
) -> Result<String> {
  let session = session_for(options, action, raw, formats).await?;
  let id = session.parse_id(raw)?;
  match action {
    Action::Install => {
      let mut progress = Reporter::new(deliver);
      let outcome = session
        .install(std::slice::from_ref(&id), false, &mut progress)
        .await?;
      if let Some(error) = outcome.incomplete() {
        return Err(error);
      }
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
      Ok(said.join("   ·   "))
    }
    Action::Remove => {
      let outcome = session.remove(std::slice::from_ref(&id), false)?;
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
      Ok(said.join("   ·   "))
    }
  }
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

/// A session as `luthier` builds one for the same flags.
///
/// This repeats `build_session` in luthier-cli, which a second front end
/// shows belongs in `luthier_core::api`; moving it is outside a prototype.
fn session(options: &Options) -> Result<Session> {
  let layout = match &options.root {
    Some(root) => Layout::rooted_seeing_the_machine(root),
    None => Layout::from_env()?,
  };
  let layout = Config::located(layout)?;
  let config = match &options.registry_path {
    Some(path) => Config {
      formats: Config::load(&layout)?.formats,
      ..luthier_core::config::from_path(path)
    },
    None => Config::load(&layout)?,
  };
  Ok(Session::new(layout, config)?.offline(options.offline))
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
}
