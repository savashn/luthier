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

use luthier_core::api::{InstalledSummary, PackageInfo, Prepare, SearchResult};
use luthier_core::{Config, Layout, Result, Session};
use std::path::PathBuf;
use std::sync::mpsc::Receiver;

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
  },
  Installed {
    generation: u64,
  },
  Info {
    generation: u64,
    id: String,
  },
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
}

/// Starts the worker on `receiver`; `deliver` is called on the worker thread with each
/// answer and must hand it to the UI thread itself.
pub fn spawn(
  options: Options,
  receiver: Receiver<Request>,
  deliver: impl Fn(Answer) + Send + 'static,
) {
  std::thread::Builder::new()
    .name("luthier-core".into())
    .spawn(move || run(options, receiver, deliver))
    .expect("spawn the worker thread");
}

fn run(options: Options, receiver: Receiver<Request>, deliver: impl Fn(Answer)) {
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
    // away by the window as stale anyway.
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
}

impl Batch {
  fn add(&mut self, request: Request) {
    match request {
      Request::Startup => self.startup = true,
      Request::Refresh => self.refresh = true,
      Request::Search { .. } | Request::Installed { .. } => self.list = Some(request),
      Request::Info { .. } => self.info = Some(request),
    }
  }

  async fn run(self, options: &Options, deliver: &impl Fn(Answer)) {
    if self.startup {
      deliver(startup(options).await);
    }
    if self.refresh {
      deliver(Answer::Status("Updating the package lists…".into()));
      deliver(refresh(options).await);
    }
    match self.list {
      Some(Request::Search { generation, query }) => deliver(Answer::Search {
        generation,
        results: session(options).and_then(|s| s.search(&query)),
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
    Some(path) => luthier_core::config::from_path(path),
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
      });
    }
    batch.add(Request::Installed { generation: 6 });
    assert!(matches!(
      batch.list,
      Some(Request::Installed { generation: 6 })
    ));
  }
}
