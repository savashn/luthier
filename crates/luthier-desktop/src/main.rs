//! `luthier-desktop`: the desktop front end.
//!
//! It searches the package lists, lists what is installed and what can be
//! upgraded, and shows a package's details; it installs, reinstalls,
//! removes and upgrades packages once the plan is shown and confirmed,
//! changes where things live and which formats install by default, and
//! upgrades its own AppImage. It calls `luthier_core::api` exactly as the
//! CLI does and decides nothing the CLI does not; what it adds is a window
//! and a keyboard map.

mod browser;
mod worker;

use clap::Parser;
use luthier_core::api::{
  AvailableUpdate, InstalledSummary, PackageInfo, SearchFilter, SearchResult,
};
use luthier_core::formats::Ticked;
use luthier_core::layout::LocationKind;
use luthier_core::selfupdate::{NewerLuthier, SelfUpdatePlan, UpdatedBy};
use luthier_manifest::Format;
use slint::{ComponentHandle, Model, ModelRc, SharedString, Timer, TimerMode, VecModel};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use worker::{Action, Answer, Job, Listing, Options, PlanSummary, Planned, Request, told};

slint::include_modules!();

#[derive(Parser)]
#[command(name = "luthier-desktop", version, about = "Luthier's desktop app")]
struct Args {
  /// Read and write under this directory instead of the real locations,
  /// as `luthier --root` does.
  #[arg(long)]
  root: Option<PathBuf>,
  /// Read packages from this directory instead of the fixed sources.
  #[arg(long, hide = true)]
  registry_path: Option<PathBuf>,
  /// Never use the network.
  #[arg(long)]
  offline: bool,
}
/// Which answer the window is waiting for. An answer carries the generation
/// of the request it answers, and one older than the newest is dropped: the
/// user has typed or moved on since.
#[derive(Default)]
struct Generations {
  list: AtomicU64,
  info: AtomicU64,
  plan: AtomicU64,
  /// Looking at the lists when the window opens, and refreshing them.
  refresh: AtomicU64,
}

impl Generations {
  fn next(counter: &AtomicU64) -> u64 {
    counter.fetch_add(1, Ordering::SeqCst) + 1
  }

  fn is_current(counter: &AtomicU64, generation: u64) -> bool {
    counter.load(Ordering::SeqCst) == generation
  }
}

/// What a page was asked to list. The same again, after a job or a refresh,
/// is the page read again rather than another one.
#[derive(Debug, Clone, PartialEq)]
struct Asked {
  page: Page,
  query: String,
  filter: SearchFilter,
}

/// What the rows were last asked for, and what those shown answer.
#[derive(Debug, Default)]
struct Rows {
  asked: Option<Asked>,
  shown: Option<Asked>,
}

/// The package whose details are shown, as far as acting on it needs.
#[derive(Debug, Clone, Default)]
struct Selected {
  id: String,
  name: String,
  /// Plugin formats its release offers here.
  offered: BTreeSet<Format>,
  /// Plugin formats it is installed in; empty when it is not installed.
  installed: BTreeSet<Format>,
  /// Plugin formats ticked when it was shown, before anyone touched them.
  shown: BTreeSet<Format>,
  is_installed: bool,
  /// Installed as a dependency rather than by name.
  dependency: bool,
}

impl Selected {
  /// Whether the formats to choose from are those of `other`, and so a
  /// choice made among them still stands.
  fn offers_the_same(&self, other: &Self) -> bool {
    self.offered == other.offered
      && self.installed == other.installed
      && self.shown == other.shown
      && self.is_installed == other.is_installed
  }
}

/// What a confirmation shows, run once confirmed.
#[derive(Debug, Clone)]
enum Pending {
  /// A plan asked for and not yet shown: what its confirmation is titled.
  Planning { name: String },
  /// A plan of packages shown, and what confirming it runs.
  Packages {
    action: Action,
    name: String,
    job: Job,
  },
  /// Upgrading Luthier itself, as the plan shown.
  Luthier(Box<SelfUpdatePlan>),
}

/// What the window needs to ask and to judge answers, shared with the
/// closures that deliver them.
///
/// Seven workers, not one: a package's details, and finding what can be
/// upgraded, may need documents fetched from the network, with retries, as a
/// refresh fetches the lists, and an install takes as long as its download;
/// none may hold back the list the user is typing into. The look at the lists
/// when the window opens does: it gives up after one try, and the first list
/// is read from what it fetched. Nor may what nobody asked for, counting updates and
/// looking for a newer Luthier, hold back what somebody did, nor the second,
/// which waits on GitHub, the first.
#[derive(Clone)]
struct Front {
  generations: Arc<Generations>,
  lists: Sender<Request>,
  refreshes: Sender<Request>,
  updates: Sender<Request>,
  details: Sender<Request>,
  jobs: Sender<Request>,
  background: Sender<Request>,
  luthier: Sender<Request>,
  selected: Arc<Mutex<Selected>>,
  pending: Arc<Mutex<Option<Pending>>>,
  rows: Arc<Mutex<Rows>>,
  /// The page was opened since the formats of the Settings page were ticked
  /// as they are saved.
  ticks_due: Arc<AtomicBool>,
  /// The newest generation of `refresh` answered. The worker makes one of
  /// those that queue up, so counting the answers would wait for ever.
  refreshed: Arc<AtomicU64>,
  /// The page is being read again after a job, whose outcome the status line
  /// shows: what the page has to add would take its place.
  after_job: Arc<AtomicBool>,
  /// Shown beside the status, so a window reading a scratch root says so.
  location: Arc<str>,
}

impl Front {
  fn send(&self, request: Request) {
    let worker = match request {
      Request::Refresh { .. } => &self.refreshes,
      Request::Outdated { .. } => &self.updates,
      Request::Info { .. } | Request::Image { .. } => &self.details,
      Request::CountUpdates => &self.background,
      Request::NewerLuthier => &self.luthier,
      Request::Plan { .. }
      | Request::Run { .. }
      | Request::PlanLuthier { .. }
      | Request::UpgradeLuthier { .. } => &self.jobs,
      _ => &self.lists,
    };
    let _ = worker.send(request);
  }

  /// Whether the lists are being looked at or fetched. Finding updates waits
  /// for the last refresh asked for: its worker would read the lists about to
  /// be replaced.
  fn refreshing(&self) -> bool {
    !Generations::is_current(
      &self.generations.refresh,
      self.refreshed.load(Ordering::SeqCst),
    )
  }

  /// Notes that `generation` of the refreshes ended, and counts the updates
  /// unless another is still to.
  fn refresh_ended(&self, generation: u64) {
    self.refreshed.fetch_max(generation, Ordering::SeqCst);
    if !self.refreshing() {
      self.send(Request::CountUpdates);
    }
  }

  fn selected(&self) -> Selected {
    self.selected.lock().map(|s| s.clone()).unwrap_or_default()
  }

  /// What a confirmation now waits on, if anything.
  fn set_pending(&self, next: Option<Pending>) {
    if let Ok(mut pending) = self.pending.lock() {
      *pending = next;
    }
  }

  /// Notes that the rows asked for last are now the ones shown, and says
  /// whether they were already: the page was read again.
  fn rows_arrived(&self) -> bool {
    self.rows.lock().is_ok_and(|mut rows| {
      let again = rows.asked.is_some() && rows.asked == rows.shown;
      rows.shown = rows.asked.clone();
      again
    })
  }
}

/// How long typing or moving the selection must pause before anything is
/// asked: a burst of keys is one request, not one per key.
const SETTLE: Duration = Duration::from_millis(150);

/// The window's application id on Wayland and X11, which a desktop shell
/// matches against the menu entry's file name to give the window its icon and
/// group it under the entry. Unset, the window belongs to no entry.
const APP_ID: &str = "io.github.savashn.Luthier";

fn main() -> Result<(), slint::PlatformError> {
  let args = Args::parse();
  let ui = AppWindow::new()?;
  slint::set_xdg_app_id(APP_ID)?;
  let (lists, list_receiver) = channel::<Request>();
  let (refreshes, refresh_receiver) = channel::<Request>();
  let (updates, update_receiver) = channel::<Request>();
  let (details, detail_receiver) = channel::<Request>();
  let (jobs, job_receiver) = channel::<Request>();
  let (background, background_receiver) = channel::<Request>();
  let (luthier, luthier_receiver) = channel::<Request>();
  let options = Options {
    root: args.root.clone(),
    registry_path: args.registry_path,
    offline: args.offline,
  };
  let front = Front {
    generations: Arc::new(Generations::default()),
    lists,
    refreshes,
    updates,
    details,
    jobs,
    background,
    luthier,
    selected: Arc::default(),
    pending: Arc::default(),
    rows: Arc::default(),
    ticks_due: Arc::default(),
    refreshed: Arc::default(),
    after_job: Arc::default(),
    location: match &args.root {
      Some(root) => format!("reading {}", root.display()).into(),
      None => "".into(),
    },
  };

  for receiver in [
    list_receiver,
    refresh_receiver,
    update_receiver,
    detail_receiver,
    job_receiver,
    background_receiver,
    luthier_receiver,
  ] {
    let weak = ui.as_weak();
    let front = front.clone();
    worker::spawn(options.clone(), receiver, move |answer| {
      let front = front.clone();
      let _ = weak.upgrade_in_event_loop(move |ui| apply(&ui, answer, &front));
    });
  }

  let choices = SearchFilter::choices();
  let with_all = |all: &str, values: &[String]| {
    let mut labels = vec![SharedString::from(all)];
    labels.extend(values.iter().map(|v| SharedString::from(v.as_str())));
    ModelRc::from(Rc::new(VecModel::from(labels)))
  };
  ui.set_categories(with_all("All categories", &choices.categories));
  ui.set_kinds(with_all("All kinds", &choices.kinds));

  let typing = Rc::new(Timer::default());
  ui.on_query_edited({
    let weak = ui.as_weak();
    let front = front.clone();
    let typing = typing.clone();
    move |_| {
      let weak = weak.clone();
      let front = front.clone();
      typing.start(TimerMode::SingleShot, SETTLE, move || {
        if let Some(ui) = weak.upgrade() {
          request_page(&ui, &front);
        }
      });
    }
  });
  ui.on_filters_changed({
    let weak = ui.as_weak();
    let front = front.clone();
    move || {
      if let Some(ui) = weak.upgrade() {
        request_page(&ui, &front);
      }
    }
  });
  ui.on_page_changed({
    let weak = ui.as_weak();
    let front = front.clone();
    move |_| {
      if let Some(ui) = weak.upgrade() {
        clear_page(&ui, &front);
        request_page(&ui, &front);
      }
    }
  });
  ui.on_open_link({
    let weak = ui.as_weak();
    let front = front.clone();
    move |url| {
      let failed = {
        let weak = weak.clone();
        let front = front.clone();
        let said = format!("Could not open a browser for {url}");
        move || {
          let _ = weak.upgrade_in_event_loop(move |ui| set_status(&ui, &front, &said));
        }
      };
      if let (Err(e), Some(ui)) = (browser::open(&url, failed), weak.upgrade()) {
        let said = format!("Could not open a browser for {url}: {e}");
        set_status(&ui, &front, &said);
      }
    }
  });
  let moving = Rc::new(Timer::default());
  ui.on_current_changed({
    let weak = ui.as_weak();
    let front = front.clone();
    let moving = moving.clone();
    move |index| {
      let Some(ui) = weak.upgrade() else { return };
      let Some(row) = usize::try_from(index)
        .ok()
        .and_then(|i| ui.get_rows().row_data(i))
      else {
        return;
      };
      // Claimed now, so an answer for the row just left is already stale.
      let generation = Generations::next(&front.generations.info);
      let front = front.clone();
      moving.start(TimerMode::SingleShot, SETTLE, move || {
        front.send(Request::Info {
          generation,
          id: row.id.to_string(),
        });
      });
    }
  });
  ui.on_ticks_changed({
    let weak = ui.as_weak();
    let front = front.clone();
    move || {
      if let Some(ui) = weak.upgrade() {
        let selected = front.selected();
        ui.set_ticks_differ(selected.is_installed && ticked(&ui, &selected) != selected.installed);
      }
    }
  });
  ui.on_install_requested({
    let weak = ui.as_weak();
    let front = front.clone();
    move || {
      if let Some(ui) = weak.upgrade() {
        request_install(&ui, &front);
      }
    }
  });
  ui.on_remove_requested({
    let weak = ui.as_weak();
    let front = front.clone();
    move || {
      if let Some(ui) = weak.upgrade() {
        let selected = front.selected();
        ask_plan(&ui, &front, Action::Remove, &selected, None);
      }
    }
  });
  ui.on_upgrade_requested({
    let weak = ui.as_weak();
    let front = front.clone();
    move |all| {
      let Some(ui) = weak.upgrade() else { return };
      let selected = if all {
        Selected {
          name: "every package installed by name".into(),
          ..Selected::default()
        }
      } else {
        front.selected()
      };
      ask_plan(&ui, &front, Action::Upgrade, &selected, None);
    }
  });
  ui.on_autoremove_requested({
    let weak = ui.as_weak();
    let front = front.clone();
    move || {
      if let Some(ui) = weak.upgrade() {
        ask_plan(&ui, &front, Action::Autoremove, &Selected::default(), None);
      }
    }
  });
  ui.on_set_location({
    let front = front.clone();
    move |kind, path| {
      let path = path.trim().to_owned();
      if let (Some(kind), false) = (LocationKind::parse(&kind), path.is_empty()) {
        front.send(Request::SetLocation {
          kind,
          path: Some(PathBuf::from(path)),
        });
      }
    }
  });
  ui.on_reset_location({
    let front = front.clone();
    move |kind| {
      if let Some(kind) = LocationKind::parse(&kind) {
        front.send(Request::SetLocation { kind, path: None });
      }
    }
  });
  ui.on_save_formats({
    let weak = ui.as_weak();
    let front = front.clone();
    move || {
      let Some(ui) = weak.upgrade() else { return };
      let formats: BTreeSet<Format> = [
        (Format::Clap, ui.get_pref_clap()),
        (Format::Vst3, ui.get_pref_vst3()),
        (Format::Lv2, ui.get_pref_lv2()),
      ]
      .into_iter()
      .filter(|(_, on)| *on)
      .map(|(format, _)| format)
      .collect();
      if formats.is_empty() {
        set_status(
          &ui,
          &front,
          "Tick at least one format, or choose every format",
        );
      } else {
        front.send(Request::SetFormats {
          formats: Some(formats),
        });
      }
    }
  });
  ui.on_reset_formats({
    let front = front.clone();
    move || front.send(Request::SetFormats { formats: None })
  });
  ui.on_dialog_accepted({
    let weak = ui.as_weak();
    let front = front.clone();
    move || {
      if let Some(ui) = weak.upgrade() {
        run_confirmed(&ui, &front);
      }
    }
  });
  ui.on_dialog_dismissed({
    let weak = ui.as_weak();
    let front = front.clone();
    move || {
      if let Some(ui) = weak.upgrade() {
        ui.set_dialog_open(false);
      }
      front.set_pending(None);
    }
  });
  ui.on_refresh({
    let weak = ui.as_weak();
    let front = front.clone();
    move || {
      if let Some(ui) = weak.upgrade() {
        ui.set_busy(true);
      }
      front.send(Request::Refresh {
        generation: Generations::next(&front.generations.refresh),
      });
    }
  });
  ui.on_luthier_upgrade_requested({
    let weak = ui.as_weak();
    let front = front.clone();
    move || {
      let Some(ui) = weak.upgrade() else { return };
      if ui.get_job_running() {
        return;
      }
      set_status(&ui, &front, "Reading the latest release…");
      front.send(Request::PlanLuthier {
        generation: Generations::next(&front.generations.plan),
      });
    }
  });
  handle_quitting(&ui, || {
    let _ = slint::quit_event_loop();
  });

  start(&ui, &front);
  ui.run()
}

/// Asks for what the window opens with. The updates are counted once the
/// lists were looked at, not from ones about to be refreshed.
fn start(ui: &AppWindow, front: &Front) {
  ui.set_busy(true);
  set_status(ui, front, "Checking the package lists…");
  front.send(Request::Startup {
    generation: Generations::next(&front.generations.refresh),
  });
  // Once a start, as `luthier update` asks once a run.
  front.send(Request::NewerLuthier);
  ui.set_loading(true);
  request_page(ui, front);
}

/// Runs what the confirmation showed: the job its plan came with.
fn run_confirmed(ui: &AppWindow, front: &Front) {
  ui.set_dialog_open(false);
  let Some(pending) = front.pending.lock().ok().and_then(|mut p| p.take()) else {
    return;
  };
  let (label, request) = match pending {
    Pending::Packages { action, name, job } => (
      match action {
        Action::Install => format!("Installing {name}…"),
        Action::Reinstall => format!("Reinstalling {name}…"),
        Action::Remove => format!("Removing {name}…"),
        Action::Upgrade => format!("Upgrading {name}…"),
        Action::Autoremove => "Removing what nothing needs…".to_owned(),
      },
      Request::Run { job },
    ),
    Pending::Luthier(plan) => (
      format!("Upgrading Luthier to {}…", plan.latest),
      Request::UpgradeLuthier { plan },
    ),
    // Nothing was shown yet, so nothing was confirmed.
    Pending::Planning { .. } => return,
  };
  ui.set_job_running(true);
  ui.set_job_progress(-1.0);
  ui.set_job_label(label.into());
  front.send(request);
}

/// The plugin formats ticked for `selected`, of those it offers.
fn ticked(ui: &AppWindow, selected: &Selected) -> BTreeSet<Format> {
  [
    (Format::Clap, ui.get_tick_clap()),
    (Format::Vst3, ui.get_tick_vst3()),
    (Format::Lv2, ui.get_tick_lv2()),
  ]
  .into_iter()
  .filter(|(format, ticked)| *ticked && selected.offered.contains(format))
  .map(|(format, _)| format)
  .collect()
}

/// Install, or with the package installed apply the formats ticked,
/// reinstall it, or keep it; this asks for the plan.
fn request_install(ui: &AppWindow, front: &Front) {
  let selected = front.selected();
  if selected.id.is_empty() {
    return;
  }
  match install_request(&selected, &ticked(ui, &selected)) {
    None => set_status(ui, front, "Tick at least one format"),
    Some((action, formats)) => ask_plan(ui, front, action, &selected, formats),
  }
}

/// What `i` asks of `selected` with `ticks` ticked, and in which formats;
/// `None` with nothing ticked. What the ticks ask for is core's to say
/// (`formats::from_ticks`). Asking for an installed package in the formats
/// it has is what the button says: installed by name, a reinstall, as
/// `install --force`; installed as a dependency, keeping it, which an
/// install that is not forced records without placing anything.
fn install_request(
  selected: &Selected,
  ticks: &BTreeSet<Format>,
) -> Option<(Action, Option<BTreeSet<Format>>)> {
  match luthier_core::formats::from_ticks(
    &selected.offered,
    &selected.installed,
    &selected.shown,
    ticks,
  ) {
    Ticked::Nothing => None,
    Ticked::Remove(taking) => Some((Action::Remove, Some(taking))),
    Ticked::Install(None) if selected.is_installed && !selected.dependency => {
      Some((Action::Reinstall, None))
    }
    Ticked::Install(formats) => Some((Action::Install, formats)),
  }
}

fn ask_plan(
  ui: &AppWindow,
  front: &Front,
  action: Action,
  selected: &Selected,
  formats: Option<BTreeSet<Format>>,
) {
  // Upgrading everything and autoremove name no package; the rest need one.
  let names_none = matches!(action, Action::Upgrade | Action::Autoremove);
  if (selected.id.is_empty() && !names_none) || ui.get_job_running() {
    return;
  }
  front.set_pending(Some(Pending::Planning {
    name: selected.name.clone(),
  }));
  set_status(ui, front, "Working out what that does…");
  front.send(Request::Plan {
    generation: Generations::next(&front.generations.plan),
    action,
    id: selected.id.clone(),
    formats,
  });
}

/// What the filter bar keeps.
fn filter(ui: &AppWindow) -> SearchFilter {
  let formats = [
    (Format::Clap, ui.get_filter_clap()),
    (Format::Vst3, ui.get_filter_vst3()),
    (Format::Lv2, ui.get_filter_lv2()),
    (Format::Library, ui.get_filter_library()),
  ]
  .into_iter()
  .filter(|(_, on)| *on)
  .map(|(format, _)| format)
  .collect();
  let chosen = |index: i32, labels: ModelRc<SharedString>| {
    usize::try_from(index)
      .ok()
      .filter(|i| *i > 0)
      .and_then(|i| labels.row_data(i))
  };
  SearchFilter {
    formats,
    categories: chosen(ui.get_category_index(), ui.get_categories())
      .and_then(|label| label.parse().ok())
      .into_iter()
      .collect(),
    kinds: chosen(ui.get_kind_index(), ui.get_kinds())
      .and_then(|label| label.parse().ok())
      .into_iter()
      .collect(),
    installed: match ui.get_installed_index() {
      1 => Some(true),
      2 => Some(false),
      _ => None,
    },
  }
}

fn set_status(ui: &AppWindow, front: &Front, status: &str) {
  let shown = if front.location.is_empty() {
    status.to_owned()
  } else {
    format!("{status}   ·   {}", front.location)
  };
  ui.set_status(shown.into());
}

/// Makes ready for the page just opened. The rows of the one just left go at
/// once, since its own may be a while: finding updates can need the network.
fn clear_page(ui: &AppWindow, front: &Front) {
  set_rows(ui, front, Vec::new(), "");
  ui.set_loading(true);
  // Whatever it lists next is new to it, the same as before included.
  if let Ok(mut rows) = front.rows.lock() {
    *rows = Rows::default();
  }
  front.ticks_due.store(true, Ordering::SeqCst);
}

/// Asks for what the current page lists. An empty search lists every
/// package, so the lists can be browsed without knowing a name.
fn request_page(ui: &AppWindow, front: &Front) {
  front.after_job.store(false, Ordering::SeqCst);
  if let Ok(mut rows) = front.rows.lock() {
    // Only Discover is narrowed; another page lists the same whatever they
    // are set to.
    let (query, filter) = if ui.get_page() == Page::Search {
      (ui.get_query().trim().to_owned(), filter(ui))
    } else {
      Default::default()
    };
    rows.asked = Some(Asked {
      page: ui.get_page(),
      query,
      filter,
    });
  }
  let generation = Generations::next(&front.generations.list);
  match ui.get_page() {
    Page::Search => front.send(Request::Search {
      generation,
      query: ui.get_query().trim().to_owned(),
      filter: filter(ui),
    }),
    Page::Installed => front.send(Request::Installed { generation }),
    // Asked for again when the refresh ends.
    Page::Updates if front.refreshing() => {}
    Page::Updates => front.send(Request::Outdated { generation }),
    Page::Settings => front.send(Request::Settings),
  }
}

/// Asks again for the details of the selected row, after it changed.
fn request_detail(ui: &AppWindow, front: &Front) {
  let row = usize::try_from(ui.get_current())
    .ok()
    .and_then(|i| ui.get_rows().row_data(i));
  if let Some(row) = row {
    front.send(Request::Info {
      generation: Generations::next(&front.generations.info),
      id: row.id.to_string(),
    });
  }
}

fn plugin_formats(names: &[String]) -> BTreeSet<Format> {
  names
    .iter()
    .filter_map(|name| name.parse::<Format>().ok())
    .filter(luthier_core::formats::is_choosable)
    .collect()
}

fn show_detail(ui: &AppWindow, front: &Front, info: &PackageInfo, dependency: bool) {
  let selected = Selected {
    id: info.id.clone(),
    name: info.name.clone(),
    offered: plugin_formats(&info.formats),
    installed: plugin_formats(&info.installed_formats),
    shown: plugin_formats(&info.shown_formats),
    is_installed: info.installed_version.is_some(),
    dependency,
  };
  ui.set_offers_clap(selected.offered.contains(&Format::Clap));
  ui.set_offers_vst3(selected.offered.contains(&Format::Vst3));
  ui.set_offers_lv2(selected.offered.contains(&Format::Lv2));
  let other = !ui.get_has_detail() || ui.get_detail().id != info.id.as_str();
  // Ticked: what installing it with nothing chosen would do. Read again as
  // it was, after a refresh or a job, it keeps what the user ticked since.
  if other || !selected.offers_the_same(&front.selected()) {
    let ticks = &selected.shown;
    ui.set_tick_clap(ticks.contains(&Format::Clap));
    ui.set_tick_vst3(ticks.contains(&Format::Vst3));
    ui.set_tick_lv2(ticks.contains(&Format::Lv2));
    ui.set_ticks_differ(false);
  }
  ui.set_detail_installed(selected.is_installed);
  ui.set_detail_dependency(selected.dependency);
  ui.set_detail(detail(info));
  ui.set_has_detail(true);
  ui.invoke_detail_replaced(other);
  // The picture comes after the details, and belongs to them: an answer
  // for a package the user has moved past is dropped with them. Read again,
  // they keep it until it comes anew, or they would jump up and down.
  if other || info.image.is_none() {
    ui.set_has_picture(false);
  }
  if info.image.is_some() {
    front.send(Request::Image {
      generation: front.generations.info.load(Ordering::SeqCst),
      id: info.id.clone(),
    });
  }
  if let Ok(mut current) = front.selected.lock() {
    *current = selected;
  }
}

/// Shows the locations in the rows already there, where they are the same
/// ones: new rows would take with them what is being typed in one, and the
/// keyboard, which would then reach nothing.
fn show_locations(ui: &AppWindow, rows: Vec<LocationRow>) {
  let shown = ui.get_locations();
  let same = shown.row_count() == rows.len()
    && shown
      .iter()
      .zip(&rows)
      .all(|(shown, row)| shown.kind == row.kind);
  if same {
    for (index, row) in rows.into_iter().enumerate() {
      shown.set_row_data(index, row);
    }
  } else {
    ui.set_locations(ModelRc::from(Rc::new(VecModel::from(rows))));
  }
}

/// Takes the details down: they are of a package no longer selected.
fn drop_detail(ui: &AppWindow) {
  ui.set_has_detail(false);
  ui.invoke_detail_replaced(true);
}

fn apply(ui: &AppWindow, answer: Answer, front: &Front) {
  match answer {
    Answer::Status(status) => {
      ui.set_busy(false);
      set_status(ui, front, &status);
    }
    Answer::Ready { generation } => {
      ui.set_busy(false);
      set_status(ui, front, "Ready");
      front.refresh_ended(generation);
      if ui.get_page() == Page::Updates {
        request_page(ui, front);
      }
    }
    Answer::Refreshed { generation, status } => {
      ui.set_busy(false);
      set_status(ui, front, &status);
      front.refresh_ended(generation);
      request_page(ui, front);
    }
    Answer::Search {
      generation,
      results,
    } => {
      if !Generations::is_current(&front.generations.list, generation) {
        return;
      }
      match results {
        Ok(results) => {
          let query = ui.get_query();
          let empty = if query.trim().is_empty() {
            "No package matches these filters.".to_owned()
          } else {
            format!("Nothing matches “{}”.", query.trim())
          };
          set_rows(ui, front, results.iter().map(search_row).collect(), &empty);
        }
        Err(e) => page_failed(ui, front, &format!("Search failed: {e}")),
      }
    }
    Answer::Installed {
      generation,
      results,
      listing,
    } => {
      if !Generations::is_current(&front.generations.list, generation) {
        return;
      }
      match results {
        Ok(results) => set_rows(
          ui,
          front,
          results.iter().map(|p| installed_row(p, &listing)).collect(),
          "Nothing is installed yet.",
        ),
        Err(e) => page_failed(ui, front, &format!("Cannot read what is installed: {e}")),
      }
    }
    Answer::Outdated {
      generation,
      results,
      listing,
      mut warnings,
    } => {
      if !Generations::is_current(&front.generations.list, generation) {
        return;
      }
      match results {
        Ok(outdated) => {
          show_update_count(ui, outdated.movable());
          if !outdated.unavailable.is_empty() {
            warnings.push(format!(
              "{} installed packages stay where they are (`luthier outdated` says why)",
              outdated.unavailable.len()
            ));
          }
          if !warnings.is_empty() && !front.after_job.load(Ordering::SeqCst) {
            set_status(ui, front, &warnings.join("; "));
          }
          set_rows(
            ui,
            front,
            outdated
              .updates
              .iter()
              .map(|u| update_row(u, &listing))
              .collect(),
            "Everything is up to date.",
          );
        }
        Err(e) => page_failed(ui, front, &format!("Cannot tell what is outdated: {e}")),
      }
    }
    Answer::Settings {
      locations,
      formats,
      formats_set,
      change,
    } => {
      match locations {
        Ok(locations) => {
          let rows: Vec<LocationRow> = locations
            .iter()
            .map(|location| LocationRow {
              kind: location.kind.label().into(),
              title: location_title(location.kind).into(),
              current: location
                .paths
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
                .into(),
              configured: location.configured.is_some(),
              available: location.available,
            })
            .collect();
          show_locations(ui, rows);
        }
        Err(e) => set_status(ui, front, &format!("Cannot read the locations: {e}")),
      }
      if let Ok(formats) = formats {
        let has = |format: Format| formats.as_ref().is_none_or(|f| f.contains(&format));
        // Ticks not saved yet are the user's: another change of the
        // settings, or a job that ended, does not take them back.
        if front.ticks_due.swap(false, Ordering::SeqCst) || formats_set {
          ui.set_pref_clap(has(Format::Clap));
          ui.set_pref_vst3(has(Format::Vst3));
          ui.set_pref_lv2(has(Format::Lv2));
        }
        ui.set_pref_text(
          match &formats {
            None => "Now: every format a package offers.".to_owned(),
            Some(formats) => format!(
              "Now: {}. A package offering none of them installs what it offers.",
              formats
                .iter()
                .map(|f| format_name(&f.to_string()))
                .collect::<Vec<_>>()
                .join(", ")
            ),
          }
          .into(),
        );
      }
      match change {
        Some(Ok(())) => set_status(ui, front, "Settings saved"),
        Some(Err(reason)) => set_status(ui, front, &reason),
        // Only read: nothing was saved, and the status says what it said.
        None => {}
      }
    }
    Answer::Info {
      generation,
      info,
      dependency,
      warnings,
    } => {
      if !Generations::is_current(&front.generations.info, generation) {
        return;
      }
      if !warnings.is_empty() {
        set_status(ui, front, &warnings.join("; "));
      }
      match info {
        Ok(info) => show_detail(ui, front, &info, dependency),
        Err(e) => {
          drop_detail(ui);
          set_status(ui, front, &format!("No details: {}", told(&e)));
        }
      }
    }
    Answer::Plan {
      generation,
      action,
      plan,
    } => {
      let current = Generations::is_current(&front.generations.plan, generation);
      match plan {
        // Done already, so said and shown even if the window asked for
        // another plan since: unlike a question, it cannot go stale.
        Ok(Planned::Recorded(said)) => {
          if current {
            front.set_pending(None);
          }
          set_status(ui, front, &said);
          request_page(ui, front);
          request_detail(ui, front);
          // What is asked for by name decides what an upgrade reaches.
          front.send(Request::CountUpdates);
        }
        _ if !current => {}
        Ok(Planned::Ask { mut summary, job }) => {
          let name = front
            .pending
            .lock()
            .ok()
            .and_then(|pending| match pending.as_ref() {
              Some(Pending::Planning { name }) => Some(name.clone()),
              _ => None,
            })
            .unwrap_or_default();
          set_status(ui, front, "");
          if summary.nothing_to_do {
            summary
              .lines
              .push("Nothing to do: it is already installed like this.".into());
          }
          let title = match action {
            Action::Install => format!("Install {name}?"),
            Action::Reinstall => format!("Reinstall {name}?"),
            Action::Remove => format!("Remove {name}?"),
            Action::Upgrade => format!("Upgrade {name}?"),
            Action::Autoremove => "Remove what nothing needs?".to_owned(),
          };
          let confirm = match action {
            Action::Install => "Install",
            Action::Reinstall => "Reinstall",
            Action::Remove | Action::Autoremove => "Remove",
            Action::Upgrade => "Upgrade",
          };
          front.set_pending(Some(Pending::Packages { action, name, job }));
          ui.set_dialog_destructive(matches!(action, Action::Remove | Action::Autoremove));
          open_dialog(ui, &title, summary, confirm);
        }
        Err(e) => {
          front.set_pending(None);
          set_status(ui, front, &told(&e));
        }
      }
    }
    Answer::LuthierPlan { generation, plan } => {
      if !Generations::is_current(&front.generations.plan, generation) {
        return;
      }
      match plan {
        Ok(luthier) => {
          set_status(ui, front, "");
          front.set_pending(Some(Pending::Luthier(luthier.plan)));
          ui.set_dialog_destructive(false);
          open_dialog(ui, "Upgrade Luthier?", luthier.summary, "Upgrade");
        }
        Err(e) => {
          front.set_pending(None);
          set_status(ui, front, &format!("Cannot upgrade Luthier: {}", told(&e)));
        }
      }
    }
    Answer::UpdateCount(count) => show_update_count(ui, count),
    Answer::NewerLuthier(newer) => {
      if let Some(newer) = newer {
        let (notice, upgradable) = luthier_notice(&newer);
        ui.set_luthier_notice(notice.into());
        ui.set_luthier_upgradable(upgradable);
      }
    }
    Answer::LuthierUpgraded(result) => {
      job_finished(ui);
      match result {
        Ok(version) => {
          let said = format!("Luthier {version} is installed. It runs from the next start.");
          ui.set_luthier_notice(said.as_str().into());
          ui.set_luthier_upgradable(false);
          set_status(ui, front, &said);
        }
        Err(e) => set_status(
          ui,
          front,
          &format!("Upgrading Luthier failed: {}", told(&e)),
        ),
      }
    }
    Answer::Image { generation, path } => {
      if !Generations::is_current(&front.generations.info, generation) {
        return;
      }
      let picture = path.and_then(|path| slint::Image::load_from_path(&path).ok());
      ui.set_has_picture(picture.is_some());
      if let Some(picture) = picture {
        ui.set_picture(picture);
      }
    }
    Answer::Progress { label, done, total } => match total {
      Some(total) if total > 0 => {
        ui.set_job_progress(done as f32 / total as f32);
        ui.set_job_label(format!("{label}: {} of {}", mib(done), mib(total)).into());
      }
      _ => {
        ui.set_job_progress(-1.0);
        ui.set_job_label(format!("{label}: {}", mib(done)).into());
      }
    },
    Answer::Done { result } => {
      job_finished(ui);
      match result {
        Ok(said) => set_status(ui, front, &said),
        Err(e) => set_status(ui, front, &format!("Failed: {}", told(&e))),
      }
      request_page(ui, front);
      front.after_job.store(true, Ordering::SeqCst);
      request_detail(ui, front);
      front.send(Request::CountUpdates);
    }
  }
}

fn show_update_count(ui: &AppWindow, count: usize) {
  ui.set_update_count(i32::try_from(count).unwrap_or(i32::MAX));
}

/// The job under way ended, one way or the other: a question about
/// quitting before it did is answered.
fn job_finished(ui: &AppWindow) {
  ui.set_job_running(false);
  ui.set_quit_open(false);
}

/// Quitting, by Ctrl+Q or by the window's close button: at once, or while a
/// job runs only once the user says so. `quit` ends the program.
///
/// Stopping an install half way corrupts nothing: what it finished stays,
/// and core rolls back the package it was placing on the next install or
/// upgrade (`install::recover_interrupted`). But that package's work is
/// lost, and nobody should lose it without a word.
fn handle_quitting(ui: &AppWindow, quit: impl Fn() + Clone + 'static) {
  ui.on_quit({
    let weak = ui.as_weak();
    let quit = quit.clone();
    move || {
      if weak.upgrade().is_some_and(|ui| may_quit(&ui)) {
        quit();
      }
    }
  });
  ui.on_quit_confirmed(quit);
  ui.window().on_close_requested({
    let weak = ui.as_weak();
    move || match weak.upgrade() {
      Some(ui) if !may_quit(&ui) => slint::CloseRequestResponse::KeepWindowShown,
      _ => slint::CloseRequestResponse::HideWindow,
    }
  });
}

/// Whether the window may go now; while a job runs it asks first.
fn may_quit(ui: &AppWindow) -> bool {
  if ui.get_job_running() {
    // The question takes every key, so nothing may cover it: the list of
    // keys and whatever popped up, which are drawn over it, make way.
    ui.set_help_open(false);
    ui.invoke_close_popups();
    ui.set_quit_open(true);
    false
  } else {
    true
  }
}

/// Shows `plan` for confirmation under `title`, offering `confirm` unless it
/// is refused or there is nothing to do.
fn open_dialog(ui: &AppWindow, title: &str, plan: PlanSummary, confirm: &str) {
  ui.set_dialog_title(title.into());
  ui.set_dialog_lines(ModelRc::from(Rc::new(VecModel::from(
    plan
      .lines
      .into_iter()
      .map(SharedString::from)
      .collect::<Vec<_>>(),
  ))));
  ui.set_dialog_refusal(plan.refusal.clone().unwrap_or_default().into());
  let offered = plan.refusal.is_none() && !plan.nothing_to_do;
  ui.set_dialog_confirm(if offered { confirm } else { "" }.into());
  // A long plan scrolls; a new one starts at its top.
  ui.set_dialog_scroll(0.0);
  // The confirmation takes every key, so nothing may cover it: the list of
  // keys and whatever popped up while the plan was worked out make way.
  ui.set_help_open(false);
  ui.invoke_close_popups();
  ui.set_dialog_open(true);
}

/// What the window says of a newer Luthier, and whether it offers to
/// install it: only an AppImage, which the app replaces itself. A package
/// needs sudo, which asks at a terminal.
fn luthier_notice(newer: &NewerLuthier) -> (String, bool) {
  let out = format!(
    "Luthier {} is out (this is {}).",
    newer.latest, newer.current
  );
  match newer.updated_by {
    UpdatedBy::DesktopApp => (out, true),
    UpdatedBy::UpgradeSelf => (
      format!("{out} Run `luthier upgrade --self` in a terminal to upgrade."),
      false,
    ),
    UpdatedBy::WhatInstalledIt => (format!("{out} Update it the way it was installed."), false),
  }
}

fn mib(bytes: u64) -> String {
  format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
}

fn set_rows(ui: &AppWindow, front: &Front, rows: Vec<PackageRow>, empty: &str) {
  // Whatever detail was on its way belongs to a row that is gone; the new
  // first row asks for its own.
  Generations::next(&front.generations.info);
  if rows.is_empty() {
    drop_detail(ui);
  }
  ui.set_loading(false);
  ui.set_failed(false);
  ui.set_empty_text(empty.into());
  let again = front.rows_arrived();
  let selected = usize::try_from(ui.get_current())
    .ok()
    .and_then(|at| Some((at, ui.get_rows().row_data(at)?.id)))
    .filter(|_| again && !rows.is_empty());
  // Read again, a page keeps its place: the package selected, or the one now
  // where it was.
  let place = selected.map(|(at, id)| {
    let listed = rows.iter().position(|row| row.id == id);
    (listed.unwrap_or(at.min(rows.len() - 1)), listed.is_some())
  });
  ui.set_rows(ModelRc::from(Rc::new(VecModel::from(rows))));
  match place {
    Some((at, same)) => ui.invoke_rows_read_again(i32::try_from(at).unwrap_or(0), same),
    None => ui.invoke_rows_replaced(),
  }
}

/// Shows why the page has no rows where they would be: an empty page would
/// read as nothing installed, or everything up to date.
fn page_failed(ui: &AppWindow, front: &Front, reason: &str) {
  set_rows(ui, front, Vec::new(), reason);
  ui.set_failed(true);
  set_status(ui, front, reason);
}

/// A format as it is written, from what core calls it.
fn format_name(format: &str) -> String {
  match format.parse::<Format>() {
    Ok(Format::Library) => "Library".into(),
    Ok(format) if luthier_core::formats::is_choosable(&format) => format.to_string().to_uppercase(),
    _ => format.to_owned(),
  }
}

fn format_names(formats: &[String], between: &str) -> String {
  formats
    .iter()
    .map(|format| format_name(format))
    .collect::<Vec<_>>()
    .join(between)
}

fn location_title(kind: LocationKind) -> &'static str {
  match kind {
    LocationKind::Cache => "Downloads",
    LocationKind::Libraries => "Libraries",
    LocationKind::Plugins => "Plugins",
    LocationKind::Clap => "CLAP",
    LocationKind::Vst3 => "VST3",
    LocationKind::Lv2 => "LV2",
  }
}

fn search_row(result: &SearchResult) -> PackageRow {
  let (badge, standing) = match (&result.installed, &result.version) {
    // The latest version stands beside it; one that differs is said, and so
    // is one with no release left to stand there.
    (Some(installed), Some(latest)) if installed == latest => {
      ("Installed".to_owned(), Standing::Installed)
    }
    (Some(installed), _) => (format!("Installed {installed}"), Standing::Installed),
    (None, _) => (format_names(&result.formats, " · "), Standing::None),
  };
  PackageRow {
    id: result.id.as_str().into(),
    name: result.name.as_str().into(),
    summary: first_line(result.description.as_deref().unwrap_or("")).into(),
    category: result.category.as_str().into(),
    version: result.version.as_deref().unwrap_or("").into(),
    badge: badge.into(),
    standing,
  }
}

fn listed_category(listing: &Listing, id: &str) -> SharedString {
  listing
    .get(id)
    .map(|listed| listed.category.as_str())
    .unwrap_or_default()
    .into()
}

fn update_row(update: &AvailableUpdate, listing: &Listing) -> PackageRow {
  let (badge, standing) = match &update.pinned {
    Some(pin) => (format!("Pinned at {pin}"), Standing::Pinned),
    None => (update.available.clone(), Standing::Update),
  };
  PackageRow {
    id: update.id.as_str().into(),
    name: update.name.as_str().into(),
    summary: format!("{} → {}", update.installed, update.available).into(),
    category: listed_category(listing, &update.id),
    version: update.available.as_str().into(),
    badge: badge.into(),
    standing,
  }
}

fn installed_row(package: &InstalledSummary, listing: &Listing) -> PackageRow {
  let formats = format_names(&package.formats, " · ");
  let (badge, standing) = match &package.pinned {
    Some(pin) => (format!("Pinned at {pin}"), Standing::Pinned),
    None if package.reason == "dependency" => ("Dependency".to_owned(), Standing::None),
    None => (formats.clone(), Standing::None),
  };
  // What it is, which its name alone may not say; a package no list carries
  // any more still says what it is installed as.
  let summary = listing
    .get(&package.id)
    .map(|listed| first_line(&listed.description))
    .filter(|line| !line.is_empty())
    .map_or(formats, str::to_owned);
  PackageRow {
    id: package.id.as_str().into(),
    name: package.name.as_str().into(),
    summary: summary.into(),
    category: listed_category(listing, &package.id),
    version: package.version.as_str().into(),
    badge: badge.into(),
    standing,
  }
}

fn first_line(text: &str) -> &str {
  text.lines().next().unwrap_or("").trim()
}

/// The addresses a package names, each once, the website first.
fn addresses(info: &PackageInfo) -> Vec<(&'static str, &str)> {
  let mut addresses: Vec<(&str, &str)> = Vec::new();
  for (label, url) in [
    ("Website", &info.homepage),
    ("Source code", &info.repository),
    ("Manual", &info.documentation),
  ] {
    if let Some(url) = url
      && !addresses.iter().any(|(_, named)| named == url)
    {
      addresses.push((label, url));
    }
  }
  addresses
}

/// The addresses to offer as links. Only what a browser opens as a page:
/// they come from the package lists, and handing the desktop any other
/// scheme could open a file or start a program.
fn links(info: &PackageInfo) -> Vec<Link> {
  addresses(info)
    .into_iter()
    .filter(|(_, url)| url.starts_with("https://") || url.starts_with("http://"))
    .map(|(label, url)| Link {
      label: label.into(),
      url: url.into(),
    })
    .collect()
}

fn detail(info: &PackageInfo) -> Detail {
  let mut fields: Vec<Fact> = Vec::new();
  let mut add = |label: &str, value: String| {
    if !value.is_empty() {
      fields.push(Fact {
        label: label.into(),
        value: value.into(),
      });
    }
  };
  let optional = |value: &Option<String>| value.clone().unwrap_or_default();

  add("Latest", optional(&info.latest_version));
  add(
    "Installed",
    match (&info.installed_version, &info.pinned) {
      (Some(version), Some(pin)) => format!("{version} (pinned to {pin})"),
      (Some(version), None) => version.clone(),
      (None, _) => String::new(),
    },
  );
  add("Formats", format_names(&info.formats, ", "));
  add("Category", info.category.clone());
  // What the search also matches, so the details show which words find a
  // package like this one.
  add("Tags", info.tags.join(", "));
  add("Kind", info.kind.clone());
  add(
    "Licence",
    format!("{} ({})", info.license, info.license_kind),
  );
  add("Source", info.registry.clone());
  // Spelled out besides the links, to copy where no browser opens them.
  for (label, url) in addresses(info) {
    add(label, url.to_owned());
  }
  add(
    "Install rules",
    match info.rules_reviewed {
      Some(true) => "written and reviewed".into(),
      Some(false) => "read from the archive at install time".into(),
      None => String::new(),
    },
  );
  add("Depends on", info.dependencies.join(", "));
  add("Content", info.content.join(", "));
  add("Played by", info.played_by.join(", "));
  add("Found at", optional(&info.detected_at));
  add("Versions", info.available_versions.join(", "));
  add("Files", info.files.join("\n"));
  add("Note", optional(&info.provisioning_hint));

  Detail {
    id: info.id.as_str().into(),
    name: info.name.as_str().into(),
    byline: info.authors.join(", ").into(),
    version: info
      .installed_version
      .clone()
      .or_else(|| info.latest_version.clone())
      .unwrap_or_default()
      .into(),
    licence: info.license.as_str().into(),
    category: info.category.as_str().into(),
    description: info.description.clone().unwrap_or_default().into(),
    links: ModelRc::from(Rc::new(VecModel::from(links(info)))),
    fields: ModelRc::from(Rc::new(VecModel::from(fields))),
  }
}

#[cfg(test)]
mod tests {
  //! The keyboard map, driven headless. Each test presses keys the way a
  //! user would and checks where the keyboard ended up; nothing here needs a
  //! display, the worker or luthier-core.

  use super::*;
  use slint::platform::{Key, WindowEvent};
  use slint::{PhysicalSize, SharedString};
  use std::cell::Cell;

  fn window(width: u32) -> AppWindow {
    i_slint_backend_testing::init_no_event_loop();
    let ui = AppWindow::new().unwrap();
    ui.window().set_size(PhysicalSize::new(width, 640));
    ui.show().unwrap();
    ui
  }

  fn rows(ui: &AppWindow, count: usize) {
    let rows: Vec<PackageRow> = (0..count)
      .map(|i| PackageRow {
        id: format!("package-{i}").into(),
        name: format!("Package {i}").into(),
        ..Default::default()
      })
      .collect();
    ui.set_rows(ModelRc::from(Rc::new(VecModel::from(rows))));
    ui.invoke_rows_replaced();
    // Those of the first, which is the one selected.
    ui.set_detail(Detail {
      id: "package-0".into(),
      ..Default::default()
    });
    ui.set_has_detail(true);
  }

  fn send(ui: &AppWindow, text: impl Into<SharedString>) {
    let text = text.into();
    ui.window()
      .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    ui.window()
      .dispatch_event(WindowEvent::KeyReleased { text });
  }

  fn ctrl(ui: &AppWindow, text: &str) {
    let control: SharedString = Key::Control.into();
    ui.window().dispatch_event(WindowEvent::KeyPressed {
      text: control.clone(),
    });
    send(ui, text);
    ui.window()
      .dispatch_event(WindowEvent::KeyReleased { text: control });
  }

  /// What the shell reads to tie the window to its menu entry.
  fn menu_entry() -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
      .join("../../packaging")
      .join(format!("{APP_ID}.desktop"));
    std::fs::read_to_string(&path)
      .unwrap_or_else(|error| panic!("no menu entry named after the window id, {path:?}: {error}"))
  }

  #[test]
  fn the_menu_entry_is_the_file_named_after_the_window_id() {
    assert!(menu_entry().starts_with("[Desktop Entry]"));
  }

  #[test]
  fn the_menu_entry_names_the_window_id_as_its_window_class() {
    assert!(
      menu_entry()
        .lines()
        .any(|line| line == format!("StartupWMClass={APP_ID}"))
    );
  }

  #[test]
  fn the_menu_entry_starts_this_binary() {
    let exec = format!("Exec={}", env!("CARGO_BIN_NAME"));
    assert!(menu_entry().lines().any(|line| line == exec));
  }

  #[test]
  fn the_menu_entry_has_an_icon_of_that_name_in_the_package() {
    assert!(
      menu_entry()
        .lines()
        .any(|line| line == format!("Icon={APP_ID}"))
    );
    let icon = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
      .join("../../packaging")
      .join(format!("{APP_ID}.svg"));
    assert!(icon.is_file(), "{icon:?} is not there");
  }

  #[test]
  fn the_window_opens_with_the_keyboard_in_the_search_field() {
    let ui = window(960);
    assert_eq!(ui.get_area(), Area::Search);
  }

  #[test]
  fn letters_typed_in_the_search_field_are_text_not_commands() {
    let ui = window(960);
    rows(&ui, 5);
    ui.invoke_focus_search();
    for key in ["j", "k", "g", "q", "/"] {
      send(&ui, key);
    }
    assert_eq!(ui.get_query(), "jkgq/");
    assert_eq!(ui.get_area(), Area::Search);
  }

  #[test]
  fn down_leaves_the_search_field_and_up_from_the_top_returns_to_it() {
    let ui = window(960);
    rows(&ui, 5);
    send(&ui, Key::DownArrow);
    assert_eq!(ui.get_area(), Area::List);
    assert_eq!(ui.get_current(), 0);

    send(&ui, "j");
    send(&ui, Key::DownArrow);
    assert_eq!(ui.get_current(), 2);
    send(&ui, "k");
    send(&ui, Key::UpArrow);
    assert_eq!(ui.get_current(), 0);
    send(&ui, "k");
    assert_eq!(ui.get_area(), Area::Search);
  }

  #[test]
  fn the_list_jumps_to_either_end_and_stops_there() {
    let ui = window(960);
    rows(&ui, 5);
    send(&ui, Key::Return);
    send(&ui, "G");
    assert_eq!(ui.get_current(), 4);
    send(&ui, "j");
    assert_eq!(ui.get_current(), 4);
    send(&ui, Key::Home);
    assert_eq!(ui.get_current(), 0);
    send(&ui, Key::End);
    assert_eq!(ui.get_current(), 4);
    send(&ui, "g");
    assert_eq!(ui.get_current(), 0);
    send(&ui, Key::PageDown);
    assert_eq!(ui.get_current(), 4, "a page is more than five rows here");
  }

  #[test]
  fn enter_opens_the_details_and_escape_goes_back() {
    let ui = window(960);
    rows(&ui, 3);
    send(&ui, Key::DownArrow);
    send(&ui, Key::Return);
    assert_eq!(ui.get_area(), Area::Detail);
    send(&ui, Key::Escape);
    assert_eq!(ui.get_area(), Area::List);
    send(&ui, "l");
    assert_eq!(ui.get_area(), Area::Detail);
    send(&ui, "h");
    assert_eq!(ui.get_area(), Area::List);
  }

  #[test]
  fn there_is_no_detail_to_open_before_one_arrives() {
    let ui = window(960);
    rows(&ui, 3);
    ui.set_has_detail(false);
    send(&ui, Key::DownArrow);
    send(&ui, Key::Return);
    assert_eq!(ui.get_area(), Area::List);
  }

  #[test]
  fn slash_and_escape_from_the_list_return_to_the_search() {
    let ui = window(960);
    rows(&ui, 3);
    send(&ui, Key::DownArrow);
    send(&ui, "/");
    assert_eq!(ui.get_area(), Area::Search);
    send(&ui, Key::DownArrow);
    send(&ui, Key::Escape);
    assert_eq!(ui.get_area(), Area::Search);
  }

  #[test]
  fn escape_in_the_search_field_clears_it_first() {
    let ui = window(960);
    let edits = Rc::new(Cell::new(0));
    ui.on_query_edited({
      let edits = edits.clone();
      move |_| edits.set(edits.get() + 1)
    });
    send(&ui, "s");
    send(&ui, Key::Escape);
    assert_eq!(ui.get_query(), "");
    assert_eq!(edits.get(), 2, "typing and clearing are both edits");
    assert_eq!(ui.get_area(), Area::Search);
  }

  #[test]
  fn control_shortcuts_reach_their_callbacks_from_anywhere() {
    let ui = window(960);
    rows(&ui, 3);
    let pages = Rc::new(Cell::new(0));
    let refreshes = Rc::new(Cell::new(0));
    let quits = Rc::new(Cell::new(0));
    ui.on_page_changed({
      let pages = pages.clone();
      move |_| pages.set(pages.get() + 1)
    });
    ui.on_refresh({
      let refreshes = refreshes.clone();
      move || refreshes.set(refreshes.get() + 1)
    });
    ui.on_quit({
      let quits = quits.clone();
      move || quits.set(quits.get() + 1)
    });

    ctrl(&ui, "2");
    assert_eq!(ui.get_page(), Page::Installed);
    assert_eq!(ui.get_area(), Area::List);
    ctrl(&ui, "1");
    assert_eq!(ui.get_page(), Page::Search);
    assert_eq!(ui.get_area(), Area::Search);
    // Typed in the search field, a shortcut is still a shortcut.
    ctrl(&ui, "r");
    send(&ui, Key::F5);
    ctrl(&ui, "q");
    assert_eq!(pages.get(), 2);
    assert_eq!(refreshes.get(), 2);
    assert_eq!(quits.get(), 1);
    assert_eq!(ui.get_query(), "", "no shortcut leaked into the field");
  }

  #[test]
  fn the_help_takes_every_key_until_it_is_closed() {
    let ui = window(960);
    rows(&ui, 3);
    send(&ui, Key::DownArrow);
    send(&ui, Key::F1);
    assert!(ui.get_help_open());
    send(&ui, "j");
    assert_eq!(ui.get_current(), 0);
    send(&ui, Key::Escape);
    assert!(!ui.get_help_open());
    assert_eq!(ui.get_area(), Area::List);
    send(&ui, "?");
    assert!(ui.get_help_open());
    send(&ui, "?");
    assert!(!ui.get_help_open());
  }

  #[test]
  fn a_narrow_window_stacks_the_panes_and_keeps_the_same_keys() {
    let ui = window(400);
    assert!(ui.get_narrow());
    rows(&ui, 3);
    send(&ui, Key::DownArrow);
    send(&ui, Key::Return);
    assert_eq!(ui.get_area(), Area::Detail);
    send(&ui, Key::Escape);
    assert_eq!(ui.get_area(), Area::List);
  }

  #[test]
  fn a_wide_window_shows_both_panes() {
    assert!(!window(960).get_narrow());
  }

  fn alt(ui: &AppWindow, text: &str) {
    let alt: SharedString = Key::Alt.into();
    ui.window()
      .dispatch_event(WindowEvent::KeyPressed { text: alt.clone() });
    send(ui, text);
    ui.window()
      .dispatch_event(WindowEvent::KeyReleased { text: alt });
  }

  fn counter() -> Rc<Cell<u32>> {
    Rc::new(Cell::new(0))
  }

  #[test]
  fn alt_keys_toggle_filters_and_alt_zero_clears_them() {
    let ui = window(960);
    let changes = counter();
    ui.on_filters_changed({
      let changes = changes.clone();
      move || changes.set(changes.get() + 1)
    });
    ui.set_categories(ModelRc::from(Rc::new(VecModel::from(vec![
      SharedString::from("All categories"),
      SharedString::from("instrument"),
    ]))));
    alt(&ui, "c");
    alt(&ui, "l");
    alt(&ui, "g");
    alt(&ui, "i");
    assert!(ui.get_filter_clap() && ui.get_filter_lv2() && !ui.get_filter_vst3());
    assert_eq!(ui.get_category_index(), 1);
    assert_eq!(ui.get_installed_index(), 1);
    alt(&ui, "g");
    assert_eq!(ui.get_category_index(), 0, "cycling wraps to all");
    alt(&ui, "0");
    assert!(!ui.get_filter_clap() && !ui.get_filter_lv2());
    assert_eq!(ui.get_installed_index(), 0);
    assert_eq!(changes.get(), 6);
    assert_eq!(
      ui.get_query(),
      "",
      "Alt keys never type into the search field"
    );
  }

  #[test]
  fn i_and_x_act_on_the_selected_package_but_not_from_the_search_field() {
    let ui = window(960);
    rows(&ui, 2);
    let installs = counter();
    let removals = counter();
    ui.on_install_requested({
      let installs = installs.clone();
      move || installs.set(installs.get() + 1)
    });
    ui.on_remove_requested({
      let removals = removals.clone();
      move || removals.set(removals.get() + 1)
    });

    send(&ui, "i");
    assert_eq!(installs.get(), 0, "in the search field it is a letter");
    assert_eq!(ui.get_query(), "i");

    send(&ui, Key::DownArrow);
    send(&ui, "i");
    assert_eq!(installs.get(), 1);
    send(&ui, "x");
    assert_eq!(
      removals.get(),
      0,
      "nothing to remove when it is not installed"
    );
    ui.set_detail_installed(true);
    send(&ui, Key::Delete);
    assert_eq!(removals.get(), 1);

    ui.set_job_running(true);
    send(&ui, "i");
    assert_eq!(installs.get(), 1, "not while another job runs");
  }

  #[test]
  fn number_keys_tick_only_the_formats_offered() {
    let ui = window(960);
    rows(&ui, 1);
    ui.set_offers_clap(true);
    ui.set_offers_vst3(true);
    ui.set_tick_clap(true);
    ui.set_tick_vst3(true);
    let ticks = counter();
    ui.on_ticks_changed({
      let ticks = ticks.clone();
      move || ticks.set(ticks.get() + 1)
    });
    send(&ui, Key::DownArrow);
    send(&ui, Key::Return);
    assert_eq!(ui.get_area(), Area::Detail);
    send(&ui, "1");
    assert!(!ui.get_tick_clap());
    send(&ui, "3");
    assert!(!ui.get_tick_lv2(), "LV2 is not offered");
    assert_eq!(ticks.get(), 2);
  }

  #[test]
  fn ctrl_3_and_4_open_updates_and_settings_where_keys_are_left_to_the_form() {
    let ui = window(960);
    rows(&ui, 2);
    ctrl(&ui, "3");
    assert_eq!(ui.get_page(), Page::Updates);
    assert_eq!(ui.get_area(), Area::List);
    ctrl(&ui, "4");
    assert_eq!(ui.get_page(), Page::Settings);
    assert_eq!(ui.get_area(), Area::Settings);
    let upgrades = counter();
    ui.on_upgrade_requested({
      let upgrades = upgrades.clone();
      move |_| upgrades.set(upgrades.get() + 1)
    });
    send(&ui, "U");
    send(&ui, "j");
    assert_eq!(upgrades.get(), 0, "letters belong to the form here");
    ctrl(&ui, "1");
    assert_eq!(ui.get_page(), Page::Search);
  }

  #[test]
  fn ctrl_h_and_ctrl_l_step_through_the_pages_and_wrap() {
    let ui = window(960);
    rows(&ui, 2);
    ctrl(&ui, "l");
    assert_eq!(ui.get_page(), Page::Installed);
    ctrl(&ui, "l");
    ctrl(&ui, "l");
    assert_eq!(ui.get_page(), Page::Settings);
    ctrl(&ui, "l");
    assert_eq!(ui.get_page(), Page::Search, "wraps to the first");
    ctrl(&ui, "h");
    assert_eq!(ui.get_page(), Page::Settings, "wraps to the last");
    ctrl(&ui, "h");
    assert_eq!(ui.get_page(), Page::Updates);
    assert_eq!(ui.get_query(), "", "nothing leaked into the search field");
  }

  #[test]
  fn shift_u_upgrades_all_and_u_the_selected_update_and_shift_a_tidies() {
    let ui = window(960);
    rows(&ui, 2);
    let all = counter();
    let one = counter();
    let tidy = counter();
    ui.on_upgrade_requested({
      let (all, one) = (all.clone(), one.clone());
      move |everything| {
        if everything {
          all.set(all.get() + 1)
        } else {
          one.set(one.get() + 1)
        }
      }
    });
    ui.on_autoremove_requested({
      let tidy = tidy.clone();
      move || tidy.set(tidy.get() + 1)
    });
    ctrl(&ui, "3");
    send(&ui, "u");
    send(&ui, "U");
    send(&ui, "A");
    assert_eq!((one.get(), all.get(), tidy.get()), (1, 1, 0));
    ctrl(&ui, "2");
    send(&ui, "u");
    send(&ui, "A");
    assert_eq!(
      (one.get(), tidy.get()),
      (1, 1),
      "u only on Updates, A only on Installed"
    );
  }
  #[test]
  fn the_confirmation_takes_every_key_until_answered() {
    let ui = window(960);
    rows(&ui, 2);
    let accepted = counter();
    let dismissed = counter();
    ui.on_dialog_accepted({
      let accepted = accepted.clone();
      move || accepted.set(accepted.get() + 1)
    });
    ui.on_dialog_dismissed({
      let dismissed = dismissed.clone();
      move || dismissed.set(dismissed.get() + 1)
    });
    send(&ui, Key::DownArrow);
    ui.set_dialog_open(true);
    ui.set_dialog_confirm("Install".into());
    send(&ui, "j");
    assert_eq!(ui.get_current(), 0, "the list does not move under it");
    send(&ui, Key::Return);
    assert_eq!(accepted.get(), 1);
    send(&ui, "y");
    assert_eq!(accepted.get(), 2);

    // A refusal can only be closed.
    ui.set_dialog_confirm("".into());
    send(&ui, Key::Return);
    send(&ui, "y");
    assert_eq!(accepted.get(), 2);
    send(&ui, Key::Escape);
    assert_eq!(dismissed.get(), 1);
    send(&ui, "n");
    assert_eq!(dismissed.get(), 2);
  }

  fn newer(updated_by: UpdatedBy) -> NewerLuthier {
    NewerLuthier {
      current: "0.9.0".parse().unwrap(),
      latest: "0.9.1".parse().unwrap(),
      updated_by,
    }
  }

  #[test]
  fn an_appimage_is_offered_the_upgrade_in_the_window() {
    let (notice, upgradable) = luthier_notice(&newer(UpdatedBy::DesktopApp));
    assert_eq!(notice, "Luthier 0.9.1 is out (this is 0.9.0).");
    assert!(upgradable);
  }

  #[test]
  fn a_packaged_app_is_sent_to_a_terminal_for_its_upgrade() {
    let (notice, upgradable) = luthier_notice(&newer(UpdatedBy::UpgradeSelf));
    assert!(
      notice.starts_with("Luthier 0.9.1 is out (this is 0.9.0)."),
      "{notice}"
    );
    assert!(
      notice.contains("`luthier upgrade --self` in a terminal"),
      "{notice}"
    );
    assert!(!upgradable);
  }

  #[test]
  fn an_app_installed_otherwise_is_left_to_what_installed_it() {
    let (notice, upgradable) = luthier_notice(&newer(UpdatedBy::WhatInstalledIt));
    assert!(notice.contains("the way it was installed"), "{notice}");
    assert!(!notice.contains("upgrade --self"), "{notice}");
    assert!(!upgradable);
  }

  #[test]
  fn ctrl_u_asks_to_upgrade_luthier_only_when_the_window_can() {
    let ui = window(960);
    rows(&ui, 2);
    let asked = counter();
    ui.on_luthier_upgrade_requested({
      let asked = asked.clone();
      move || asked.set(asked.get() + 1)
    });
    ctrl(&ui, "u");
    assert_eq!(asked.get(), 0, "nothing is out, or it is not an AppImage");

    ui.set_luthier_notice("Luthier 0.9.1 is out (this is 0.9.0).".into());
    ui.set_luthier_upgradable(true);
    ctrl(&ui, "u");
    assert_eq!(asked.get(), 1);

    // Not while something else is being installed.
    ui.set_job_running(true);
    ctrl(&ui, "u");
    assert_eq!(asked.get(), 1);
  }

  #[test]
  fn ctrl_u_on_the_updates_page_upgrades_luthier_not_the_selected_package() {
    let ui = window(960);
    rows(&ui, 2);
    ctrl(&ui, "3");
    assert_eq!(ui.get_page(), Page::Updates);
    assert_eq!(ui.get_area(), Area::List);
    ui.set_has_detail(true);
    ui.set_luthier_upgradable(true);
    let luthier = counter();
    ui.on_luthier_upgrade_requested({
      let luthier = luthier.clone();
      move || luthier.set(luthier.get() + 1)
    });
    let packages = counter();
    ui.on_upgrade_requested({
      let packages = packages.clone();
      move |_| packages.set(packages.get() + 1)
    });

    ctrl(&ui, "u");
    assert_eq!(luthier.get(), 1);
    assert_eq!(packages.get(), 0, "Ctrl+U is not u");
    // u alone is still the selected package's.
    send(&ui, "u");
    assert_eq!(packages.get(), 1);
  }

  #[test]
  fn ctrl_and_a_number_in_the_details_changes_page_and_ticks_nothing() {
    let ui = window(960);
    rows(&ui, 1);
    ui.set_offers_clap(true);
    ui.set_tick_clap(true);
    let ticks = counter();
    ui.on_ticks_changed({
      let ticks = ticks.clone();
      move || ticks.set(ticks.get() + 1)
    });
    send(&ui, Key::DownArrow);
    send(&ui, Key::Return);
    assert_eq!(ui.get_area(), Area::Detail);

    ctrl(&ui, "2");
    assert_eq!(ui.get_page(), Page::Installed);
    assert!(ui.get_tick_clap());
    assert_eq!(ticks.get(), 0);
  }

  #[test]
  fn ctrl_i_and_ctrl_x_leave_the_selected_package_alone() {
    let ui = window(960);
    rows(&ui, 1);
    ui.set_detail_installed(true);
    let asked = counter();
    ui.on_install_requested({
      let asked = asked.clone();
      move || asked.set(asked.get() + 1)
    });
    ui.on_remove_requested({
      let asked = asked.clone();
      move || asked.set(asked.get() + 1)
    });
    send(&ui, Key::DownArrow);
    assert_eq!(ui.get_area(), Area::List);
    ctrl(&ui, "i");
    ctrl(&ui, "x");
    assert_eq!(asked.get(), 0);
    send(&ui, "i");
    send(&ui, "x");
    assert_eq!(asked.get(), 2, "i and x alone still ask");
  }

  /// A front end whose workers are gone: what it asks goes nowhere.
  fn front() -> Front {
    Front {
      generations: Arc::default(),
      lists: channel().0,
      refreshes: channel().0,
      updates: channel().0,
      details: channel().0,
      jobs: channel().0,
      background: channel().0,
      luthier: channel().0,
      selected: Arc::default(),
      pending: Arc::default(),
      rows: Arc::default(),
      ticks_due: Arc::default(),
      refreshed: Arc::default(),
      after_job: Arc::default(),
      location: "".into(),
    }
  }

  /// A window wired to quit as the program is, counting each time it would.
  fn quitting_window() -> (AppWindow, Rc<Cell<u32>>) {
    let ui = window(960);
    let quits = counter();
    handle_quitting(&ui, {
      let quits = quits.clone();
      move || quits.set(quits.get() + 1)
    });
    (ui, quits)
  }

  #[test]
  fn ctrl_q_quits_at_once_with_nothing_running() {
    let (ui, quits) = quitting_window();
    ctrl(&ui, "q");
    assert_eq!(quits.get(), 1);
    assert!(!ui.get_quit_open());
  }

  #[test]
  fn ctrl_q_during_a_job_asks_before_quitting() {
    let (ui, quits) = quitting_window();
    ui.set_job_running(true);
    ctrl(&ui, "q");
    assert_eq!(quits.get(), 0);
    assert!(ui.get_quit_open());
  }

  #[test]
  fn closing_the_window_with_nothing_running_closes_it() {
    let (ui, _) = quitting_window();
    ui.window().dispatch_event(WindowEvent::CloseRequested);
    assert!(!ui.window().is_visible());
  }

  #[test]
  fn closing_the_window_during_a_job_asks_before_closing() {
    let (ui, quits) = quitting_window();
    ui.set_job_running(true);
    ui.window().dispatch_event(WindowEvent::CloseRequested);
    assert!(ui.window().is_visible());
    assert!(ui.get_quit_open());
    assert_eq!(quits.get(), 0);
  }

  #[test]
  fn enter_or_y_in_the_quit_question_quits() {
    let (ui, quits) = quitting_window();
    ui.set_job_running(true);
    for (key, quit) in [(SharedString::from(Key::Return), 1), ("y".into(), 2)] {
      ctrl(&ui, "q");
      send(&ui, key.clone());
      assert_eq!(quits.get(), quit, "{key:?}");
    }
  }

  #[test]
  fn escape_or_n_in_the_quit_question_keeps_working() {
    let (ui, quits) = quitting_window();
    ui.set_job_running(true);
    for key in [SharedString::from(Key::Escape), "n".into()] {
      ui.window().dispatch_event(WindowEvent::CloseRequested);
      assert!(ui.get_quit_open(), "{key:?}");
      send(&ui, key.clone());
      assert!(!ui.get_quit_open(), "{key:?}");
      assert!(ui.window().is_visible(), "{key:?}");
    }
    assert_eq!(quits.get(), 0);
  }

  #[test]
  fn the_quit_question_takes_every_key_until_answered() {
    let (ui, _) = quitting_window();
    rows(&ui, 3);
    send(&ui, Key::DownArrow);
    ui.set_job_running(true);
    ctrl(&ui, "q");
    send(&ui, "j");
    send(&ui, Key::F1);
    assert_eq!(ui.get_current(), 0, "the list does not move under it");
    assert!(!ui.get_help_open());
    assert!(ui.get_quit_open());
  }

  #[test]
  fn the_quit_question_is_not_hidden_behind_the_list_of_keys() {
    let (ui, _) = quitting_window();
    send(&ui, Key::F1);
    assert!(ui.get_help_open());
    ui.set_job_running(true);
    ui.window().dispatch_event(WindowEvent::CloseRequested);
    assert!(ui.get_quit_open());
    assert!(
      !ui.get_help_open(),
      "drawn over the question it would hide it"
    );
  }

  #[test]
  fn the_quit_question_closes_when_the_job_ends() {
    let front = front();
    let (ui, quits) = quitting_window();
    for (done, quit) in [
      (
        Answer::Done {
          result: Ok("Installed Kick 1.0.0 as clap".into()),
        },
        1,
      ),
      (Answer::LuthierUpgraded(Ok("0.9.1".into())), 2),
    ] {
      ui.set_job_running(true);
      ctrl(&ui, "q");
      assert!(ui.get_quit_open());
      apply(&ui, done, &front);
      assert!(!ui.get_quit_open());
      assert_eq!(quits.get(), quit - 1, "ending the job is not an answer");
      ctrl(&ui, "q");
      assert_eq!(quits.get(), quit, "with nothing running, Ctrl+Q quits");
    }
  }

  fn settings_answer(change: Option<std::result::Result<(), String>>) -> Answer {
    Answer::Settings {
      locations: Ok(Vec::new()),
      formats: Ok(None),
      formats_set: false,
      change,
    }
  }

  #[test]
  fn opening_the_settings_does_not_say_they_were_saved() {
    let ui = window(960);
    let front = front();
    set_status(&ui, &front, "Ready");
    apply(&ui, settings_answer(None), &front);
    assert_eq!(ui.get_status(), "Ready");
  }

  #[test]
  fn a_change_of_settings_made_says_they_were_saved() {
    let ui = window(960);
    let front = front();
    apply(&ui, settings_answer(Some(Ok(()))), &front);
    assert_eq!(ui.get_status(), "Settings saved");
  }

  #[test]
  fn a_change_of_settings_refused_says_why() {
    let ui = window(960);
    let front = front();
    let why = "/mnt/x is not a directory";
    apply(&ui, settings_answer(Some(Err(why.into()))), &front);
    assert_eq!(ui.get_status(), why);
  }

  /// A confirmation of `count` lines in a window `height` high.
  fn long_confirmation(count: usize, height: u32) -> AppWindow {
    let ui = window(960);
    ui.window().set_size(PhysicalSize::new(960, height));
    let lines: Vec<String> = (0..count)
      .map(|i| format!("Package {i} 1.0.0: install"))
      .collect();
    open_dialog(
      &ui,
      "Install Package 0?",
      PlanSummary {
        lines,
        refusal: None,
        nothing_to_do: false,
      },
      "Install",
    );
    ui
  }

  #[test]
  fn a_long_confirmation_scrolls_with_the_keys_and_stops_at_both_ends() {
    let ui = long_confirmation(60, 320);
    assert_eq!(ui.get_dialog_scroll(), 0.0);
    send(&ui, "k");
    send(&ui, Key::UpArrow);
    send(&ui, Key::PageUp);
    assert_eq!(ui.get_dialog_scroll(), 0.0, "already at the top");

    send(&ui, "j");
    assert_eq!(ui.get_dialog_scroll(), -40.0);
    send(&ui, Key::DownArrow);
    assert_eq!(ui.get_dialog_scroll(), -80.0);
    send(&ui, "k");
    assert_eq!(ui.get_dialog_scroll(), -40.0);

    for _ in 0..100 {
      send(&ui, Key::PageDown);
    }
    let bottom = ui.get_dialog_scroll();
    assert!(bottom < -80.0, "{bottom}");
    send(&ui, "j");
    send(&ui, Key::PageDown);
    assert_eq!(ui.get_dialog_scroll(), bottom, "already at the bottom");
    send(&ui, Key::PageUp);
    assert!(ui.get_dialog_scroll() > bottom);
  }

  /// A left click at `x`, `y`, in logical pixels.
  fn click(ui: &AppWindow, x: f32, y: f32) {
    use slint::platform::PointerEventButton;
    let position = slint::LogicalPosition::new(x, y);
    ui.window()
      .dispatch_event(WindowEvent::PointerMoved { position });
    ui.window().dispatch_event(WindowEvent::PointerPressed {
      position,
      button: PointerEventButton::Left,
    });
    ui.window().dispatch_event(WindowEvent::PointerReleased {
      position,
      button: PointerEventButton::Left,
    });
  }

  #[test]
  fn a_closed_confirmation_leaves_the_mouse_to_the_window() {
    let ui = window(960);
    rows(&ui, 10);
    assert_eq!(ui.get_area(), Area::Search);
    click(&ui, 300.0, 400.0);
    assert_eq!(ui.get_area(), Area::List, "the click reached a row");
  }

  #[test]
  fn an_open_confirmation_keeps_the_mouse_from_the_window() {
    let ui = window(960);
    rows(&ui, 10);
    open_dialog(&ui, "Install Package 0?", PlanSummary::default(), "Install");
    click(&ui, 300.0, 400.0);
    assert_eq!(ui.get_area(), Area::Search, "the click reached no row");
  }

  #[test]
  fn a_short_confirmation_does_not_scroll() {
    let ui = long_confirmation(2, 640);
    send(&ui, "j");
    send(&ui, Key::PageDown);
    assert_eq!(ui.get_dialog_scroll(), 0.0);
  }

  #[test]
  fn a_confirmation_is_not_hidden_behind_the_list_of_keys() {
    let ui = window(960);
    send(&ui, Key::F1);
    assert!(ui.get_help_open());
    // A plan asked for before the list was opened arrives.
    open_dialog(&ui, "Install Kick?", PlanSummary::default(), "Install");
    assert!(ui.get_dialog_open());
    assert!(
      !ui.get_help_open(),
      "drawn over the confirmation it would hide it"
    );
  }

  #[test]
  fn a_new_confirmation_starts_at_its_top() {
    let ui = long_confirmation(60, 320);
    send(&ui, Key::PageDown);
    assert!(ui.get_dialog_scroll() < 0.0);
    ui.set_dialog_open(false);
    open_dialog(&ui, "Remove Package 1?", PlanSummary::default(), "Remove");
    assert_eq!(ui.get_dialog_scroll(), 0.0);
  }

  #[test]
  fn scrolling_a_confirmation_answers_nothing() {
    let ui = long_confirmation(60, 320);
    let answered = counter();
    ui.on_dialog_accepted({
      let answered = answered.clone();
      move || answered.set(answered.get() + 1)
    });
    ui.on_dialog_dismissed({
      let answered = answered.clone();
      move || answered.set(answered.get() + 1)
    });
    for key in [Key::DownArrow, Key::UpArrow, Key::PageDown, Key::PageUp] {
      send(&ui, key);
    }
    send(&ui, "j");
    send(&ui, "k");
    assert_eq!(answered.get(), 0);
    assert!(ui.get_dialog_open());
  }

  /// A package offering `offered`, installed by name in `installed` (none:
  /// not installed).
  fn package(offered: &[Format], installed: &[Format]) -> Selected {
    let offered: BTreeSet<Format> = offered.iter().cloned().collect();
    let installed: BTreeSet<Format> = installed.iter().cloned().collect();
    Selected {
      id: "kick".into(),
      name: "Kick".into(),
      shown: if installed.is_empty() {
        offered.clone()
      } else {
        installed.clone()
      },
      is_installed: !installed.is_empty(),
      offered,
      installed,
      ..Selected::default()
    }
  }

  fn formats(formats: &[Format]) -> BTreeSet<Format> {
    formats.iter().cloned().collect()
  }

  #[test]
  fn i_installs_a_package_that_is_not_installed() {
    let selected = package(&[Format::Clap], &[]);
    assert_eq!(
      install_request(&selected, &formats(&[Format::Clap])),
      Some((Action::Install, None))
    );
  }

  #[test]
  fn i_reinstalls_a_package_installed_by_name_in_the_formats_it_has() {
    let both = [Format::Clap, Format::Vst3];
    let selected = package(&both, &both);
    assert_eq!(
      install_request(&selected, &formats(&both)),
      Some((Action::Reinstall, None))
    );
  }

  #[test]
  fn i_reinstalls_a_package_with_one_format() {
    let selected = package(&[Format::Clap], &[Format::Clap]);
    assert_eq!(
      install_request(&selected, &formats(&[Format::Clap])),
      Some((Action::Reinstall, None))
    );
  }

  #[test]
  fn i_keeps_a_dependency_rather_than_reinstalling_it() {
    let selected = Selected {
      dependency: true,
      ..package(&[Format::Clap], &[Format::Clap])
    };
    assert_eq!(
      install_request(&selected, &formats(&[Format::Clap])),
      Some((Action::Install, None))
    );
  }

  #[test]
  fn i_with_a_format_added_installs_it_without_forcing() {
    let selected = package(&[Format::Clap, Format::Vst3], &[Format::Clap]);
    let asked = install_request(&selected, &formats(&[Format::Clap, Format::Vst3]));
    assert!(
      matches!(asked, Some((Action::Install, Some(_)))),
      "{asked:?}"
    );
  }

  #[test]
  fn i_with_a_format_taken_away_removes_it() {
    let both = [Format::Clap, Format::Vst3];
    let selected = package(&both, &both);
    assert_eq!(
      install_request(&selected, &formats(&[Format::Clap])),
      Some((Action::Remove, Some(formats(&[Format::Vst3]))))
    );
  }

  #[test]
  fn i_with_nothing_ticked_asks_nothing() {
    let both = [Format::Clap, Format::Vst3];
    let selected = package(&both, &[]);
    assert_eq!(install_request(&selected, &BTreeSet::new()), None);
  }

  /// `front` waiting on the plan of `name`, as asking for it leaves it.
  fn planning(front: &Front, name: &str) -> u64 {
    front.set_pending(Some(Pending::Planning { name: name.into() }));
    Generations::next(&front.generations.plan)
  }

  #[test]
  fn a_reinstall_is_confirmed_as_one() {
    let ui = window(960);
    let front = front();
    let generation = planning(&front, "Kick");
    apply(
      &ui,
      Answer::Plan {
        generation,
        action: Action::Reinstall,
        plan: Ok(Planned::Ask {
          summary: PlanSummary {
            lines: vec!["Kick 1.0.0: reinstall".into()],
            ..PlanSummary::default()
          },
          job: Job::Install {
            id: "kick".into(),
            formats: None,
            force: true,
            shown: Vec::new(),
          },
        }),
      },
      &front,
    );
    assert!(ui.get_dialog_open());
    assert_eq!(ui.get_dialog_title(), "Reinstall Kick?");
    assert_eq!(ui.get_dialog_confirm(), "Reinstall");
    assert!(matches!(
      front.pending.lock().unwrap().as_ref(),
      Some(Pending::Packages {
        job: Job::Install { force: true, .. },
        ..
      })
    ));
  }

  #[test]
  fn a_mark_recorded_is_said_and_asks_nothing() {
    let ui = window(960);
    let front = front();
    let generation = planning(&front, "Lib");
    let said = "LIB 1.0.0 is now kept as asked for by name";
    apply(
      &ui,
      Answer::Plan {
        generation,
        action: Action::Install,
        plan: Ok(Planned::Recorded(said.into())),
      },
      &front,
    );
    assert!(!ui.get_dialog_open());
    assert_eq!(ui.get_status(), said);
    assert!(front.pending.lock().unwrap().is_none());
  }

  #[test]
  fn a_mark_recorded_is_said_after_the_window_moved_on() {
    let ui = window(960);
    let front = front();
    let generation = planning(&front, "Lib");
    planning(&front, "Kick");
    let said = "LIB 1.0.0 is now kept as asked for by name";
    apply(
      &ui,
      Answer::Plan {
        generation,
        action: Action::Install,
        plan: Ok(Planned::Recorded(said.into())),
      },
      &front,
    );
    assert_eq!(ui.get_status(), said);
    assert!(
      matches!(
        front.pending.lock().unwrap().as_ref(),
        Some(Pending::Planning { name }) if name == "Kick"
      ),
      "the plan asked for later is still awaited"
    );
  }

  #[test]
  fn a_question_answered_after_the_window_moved_on_is_not_shown() {
    let ui = window(960);
    let front = front();
    let generation = planning(&front, "Lib");
    planning(&front, "Kick");
    apply(
      &ui,
      Answer::Plan {
        generation,
        action: Action::Install,
        plan: Ok(Planned::Ask {
          summary: PlanSummary::default(),
          job: Job::Install {
            id: "lib".into(),
            formats: None,
            force: false,
            shown: Vec::new(),
          },
        }),
      },
      &front,
    );
    assert!(!ui.get_dialog_open());
  }

  #[test]
  fn confirming_runs_the_job_the_plan_came_with() {
    let (sender, jobs) = channel();
    let front = Front {
      jobs: sender,
      ..front()
    };
    let ui = window(960);
    let generation = planning(&front, "every package installed by name");
    let plan = luthier_core::api::InstallPlan {
      roots: vec![luthier_manifest::PackageId::new("one").unwrap()],
      ..Default::default()
    };
    apply(
      &ui,
      Answer::Plan {
        generation,
        action: Action::Upgrade,
        plan: Ok(Planned::Ask {
          summary: PlanSummary::default(),
          job: Job::Upgrade {
            id: String::new(),
            plan: Box::new(plan),
          },
        }),
      },
      &front,
    );
    run_confirmed(&ui, &front);
    assert!(ui.get_job_running());
    let Ok(Request::Run {
      job: Job::Upgrade { plan, .. },
    }) = jobs.try_recv()
    else {
      panic!("not the upgrade shown");
    };
    assert_eq!(
      plan.roots,
      [luthier_manifest::PackageId::new("one").unwrap()]
    );
  }

  /// The details of a package tagged `tags`.
  fn info_tagged(tags: &[&str]) -> PackageInfo {
    PackageInfo {
      id: "kick".into(),
      name: "Kick".into(),
      kind: "plugin".into(),
      description: None,
      category: "instrument".into(),
      tags: tags.iter().map(|t| (*t).to_owned()).collect(),
      license: "MIT".into(),
      license_kind: "open-source".into(),
      homepage: None,
      repository: None,
      documentation: None,
      authors: Vec::new(),
      latest_version: Some("1.0.0".into()),
      available_versions: Vec::new(),
      formats: Vec::new(),
      image: None,
      target: "x86_64-linux".into(),
      registry: "extras".into(),
      installed_version: None,
      installed_formats: Vec::new(),
      shown_formats: Vec::new(),
      files: Vec::new(),
      detected_at: None,
      pinned: None,
      dependencies: Vec::new(),
      content: Vec::new(),
      played_by: Vec::new(),
      rules_reviewed: None,
      provisioning_hint: None,
      unknown_fields: Vec::new(),
    }
  }

  /// The labels of the details' fields, in order, with their values.
  fn fields_of(info: &PackageInfo) -> Vec<(String, String)> {
    use slint::Model;
    detail(info)
      .fields
      .iter()
      .map(|f| (f.label.to_string(), f.value.to_string()))
      .collect()
  }

  #[test]
  fn the_details_list_the_tags_after_the_category() {
    let fields = fields_of(&info_tagged(&["Drums", "Drum Machine"]));
    let category = fields
      .iter()
      .position(|(label, _)| label == "Category")
      .expect("a category");
    assert_eq!(
      fields[category + 1],
      ("Tags".to_owned(), "Drums, Drum Machine".to_owned()),
      "{fields:?}"
    );
  }

  #[test]
  fn a_package_with_one_tag_lists_it_alone() {
    let fields = fields_of(&info_tagged(&["Synth"]));
    assert!(
      fields.contains(&("Tags".to_owned(), "Synth".to_owned())),
      "{fields:?}"
    );
  }

  #[test]
  fn a_package_without_tags_has_no_tags_field() {
    let fields = fields_of(&info_tagged(&[]));
    assert!(
      !fields.iter().any(|(label, _)| label == "Tags"),
      "{fields:?}"
    );
  }

  #[test]
  fn ctrl_u_from_the_search_field_still_asks() {
    let ui = window(960);
    let asked = counter();
    ui.on_luthier_upgrade_requested({
      let asked = asked.clone();
      move || asked.set(asked.get() + 1)
    });
    ui.set_luthier_upgradable(true);
    assert_eq!(ui.get_area(), Area::Search);
    ctrl(&ui, "u");
    assert_eq!(asked.get(), 1);
    assert_eq!(ui.get_query(), "", "nothing was typed into the field");
  }

  fn linked(homepage: &str, repository: &str, documentation: &str) -> Vec<(String, String)> {
    let some = |url: &str| (!url.is_empty()).then(|| url.to_owned());
    let info = PackageInfo {
      homepage: some(homepage),
      repository: some(repository),
      documentation: some(documentation),
      ..info_tagged(&[])
    };
    links(&info)
      .iter()
      .map(|link| (link.label.to_string(), link.url.to_string()))
      .collect()
  }

  #[test]
  fn the_details_link_to_the_website_first() {
    let links = linked("https://a.example", "https://b.example", "http://c.example");
    let labels: Vec<&str> = links.iter().map(|(label, _)| label.as_str()).collect();
    assert_eq!(labels, ["Website", "Source code", "Manual"]);
  }

  #[test]
  fn a_page_named_twice_is_linked_once() {
    let links = linked("https://a.example", "https://a.example", "");
    assert_eq!(
      links,
      [("Website".to_owned(), "https://a.example".to_owned())]
    );
  }

  #[test]
  fn an_address_that_is_not_a_web_page_is_no_link() {
    assert!(linked("file:///etc/passwd", "javascript:alert(1)", "/bin/sh").is_empty());
  }

  #[test]
  fn a_package_without_addresses_has_no_links() {
    assert!(linked("", "", "").is_empty());
  }

  fn found(version: &str, installed: Option<&str>) -> SearchResult {
    SearchResult {
      id: "kick".into(),
      name: "Kick".into(),
      kind: "plugin".into(),
      category: "instrument".into(),
      tags: Vec::new(),
      description: Some("  A drum.\nMore of it.".into()),
      version: Some(version.into()),
      installed: installed.map(str::to_owned),
      formats: vec!["clap".into(), "library".into()],
    }
  }

  #[test]
  fn a_package_found_shows_its_category_formats_and_first_line() {
    let row = search_row(&found("1.0.0", None));
    assert_eq!(row.category, "instrument");
    assert_eq!(row.badge, "CLAP · Library");
    assert_eq!(row.summary, "A drum.");
    assert_eq!(row.standing, Standing::None);
  }

  #[test]
  fn a_package_found_that_is_installed_says_so() {
    let row = search_row(&found("1.0.0", Some("1.0.0")));
    assert_eq!(row.badge, "Installed");
    assert_eq!(row.standing, Standing::Installed);
  }

  #[test]
  fn a_package_found_that_is_installed_older_says_which() {
    let row = search_row(&found("1.1.0", Some("1.0.0")));
    assert_eq!(row.badge, "Installed 1.0.0");
  }

  fn listing(category: &str, description: &str) -> Listing {
    Listing::from([(
      "kick".to_owned(),
      worker::Listed {
        category: category.into(),
        description: description.into(),
      },
    )])
  }

  fn installed(reason: &str, pinned: Option<&str>) -> InstalledSummary {
    InstalledSummary {
      id: "kick".into(),
      name: "Kick".into(),
      version: "1.0.0".into(),
      formats: vec!["clap".into(), "vst3".into()],
      reason: reason.into(),
      pinned: pinned.map(str::to_owned),
      installed_at: String::new(),
      files: Vec::new(),
    }
  }

  #[test]
  fn an_installed_package_is_described_from_the_lists() {
    let row = installed_row(
      &installed("explicit", None),
      &listing("instrument", "A drum."),
    );
    assert_eq!(row.category, "instrument");
    assert_eq!(row.summary, "A drum.");
    assert_eq!(row.badge, "CLAP · VST3");
  }

  #[test]
  fn an_installed_package_no_list_carries_shows_its_formats() {
    let row = installed_row(&installed("explicit", None), &Listing::new());
    assert_eq!(row.category, "");
    assert_eq!(row.summary, "CLAP · VST3");
  }

  #[test]
  fn an_installed_dependency_says_so() {
    let row = installed_row(&installed("dependency", None), &Listing::new());
    assert_eq!(row.badge, "Dependency");
  }

  #[test]
  fn an_installed_package_that_is_pinned_says_at_what() {
    let row = installed_row(&installed("dependency", Some("1.0.0")), &Listing::new());
    assert_eq!(row.badge, "Pinned at 1.0.0");
    assert_eq!(row.standing, Standing::Pinned);
  }

  fn update(pinned: Option<&str>) -> AvailableUpdate {
    AvailableUpdate {
      id: "kick".into(),
      name: "Kick".into(),
      installed: "1.0.0".into(),
      available: "1.1.0".into(),
      pinned: pinned.map(str::to_owned),
    }
  }

  #[test]
  fn an_update_shows_both_versions() {
    let row = update_row(&update(None), &listing("effect", ""));
    assert_eq!(row.summary, "1.0.0 → 1.1.0");
    assert_eq!(row.badge, "1.1.0");
    assert_eq!(row.category, "effect");
    assert_eq!(row.standing, Standing::Update);
  }

  #[test]
  fn an_update_of_a_pinned_package_shows_the_pin() {
    let row = update_row(&update(Some("1.0.0")), &Listing::new());
    assert_eq!(row.badge, "Pinned at 1.0.0");
    assert_eq!(row.standing, Standing::Pinned);
  }

  #[test]
  fn the_updates_page_counts_only_what_an_upgrade_moves() {
    let ui = window(960);
    let front = front();
    let generation = Generations::next(&front.generations.list);
    apply(
      &ui,
      Answer::Outdated {
        generation,
        results: Ok(luthier_core::api::Outdated {
          updates: vec![update(None), update(Some("1.0.0"))],
          unavailable: Vec::new(),
        }),
        listing: Listing::new(),
        warnings: Vec::new(),
      },
      &front,
    );
    assert_eq!(ui.get_update_count(), 1);
    assert_eq!(ui.get_rows().row_count(), 2, "the pinned one is listed");
  }

  #[test]
  fn counting_updates_leaves_the_page_alone() {
    let ui = window(960);
    rows(&ui, 3);
    apply(&ui, Answer::UpdateCount(2), &front());
    assert_eq!(ui.get_update_count(), 2);
    assert_eq!(ui.get_rows().row_count(), 3);
  }

  #[test]
  fn a_page_just_opened_shows_no_rows_of_the_one_before() {
    let ui = window(960);
    rows(&ui, 3);
    clear_page(&ui, &front());
    assert_eq!(ui.get_rows().row_count(), 0);
    assert!(!ui.get_has_detail());
    assert!(ui.get_loading());
  }

  #[test]
  fn a_page_is_no_longer_loading_once_its_rows_arrive() {
    let ui = window(960);
    clear_page(&ui, &front());
    set_rows(&ui, &front(), Vec::new(), "Nothing is installed yet.");
    assert!(!ui.get_loading());
    assert_eq!(ui.get_empty_text(), "Nothing is installed yet.");
  }

  #[test]
  fn a_page_that_cannot_be_read_is_no_longer_loading() {
    let ui = window(960);
    let front = front();
    clear_page(&ui, &front);
    let generation = Generations::next(&front.generations.list);
    apply(
      &ui,
      Answer::Installed {
        generation,
        results: Err(luthier_core::Error::Io {
          operation: "read",
          path: "state.json".into(),
          source: std::io::Error::other("no"),
        }),
        listing: Listing::new(),
      },
      &front,
    );
    assert!(!ui.get_loading());
    assert!(ui.get_status().contains("Cannot read what is installed"));
  }

  /// The links opened, with the details of a package that has two.
  fn linking_window() -> (AppWindow, Rc<std::cell::RefCell<Vec<String>>>) {
    let ui = window(960);
    rows(&ui, 3);
    ui.set_detail(detail(&PackageInfo {
      id: "package-0".into(),
      homepage: Some("https://a.example".into()),
      repository: Some("https://b.example".into()),
      ..info_tagged(&[])
    }));
    let opened = Rc::new(std::cell::RefCell::new(Vec::new()));
    ui.on_open_link({
      let opened = opened.clone();
      move |url| opened.borrow_mut().push(url.to_string())
    });
    (ui, opened)
  }

  #[test]
  fn o_opens_the_website_from_the_list_and_from_the_details() {
    let (ui, opened) = linking_window();
    send(&ui, Key::DownArrow);
    send(&ui, "o");
    send(&ui, Key::Return);
    send(&ui, "o");
    assert_eq!(*opened.borrow(), ["https://a.example", "https://a.example"]);
  }

  #[test]
  fn o_in_the_search_field_is_a_letter() {
    let (ui, opened) = linking_window();
    send(&ui, "o");
    assert!(opened.borrow().is_empty());
    assert_eq!(ui.get_query(), "o");
  }

  #[test]
  fn o_opens_the_website_during_a_job() {
    let (ui, opened) = linking_window();
    ui.set_job_running(true);
    send(&ui, Key::DownArrow);
    send(&ui, "o");
    assert_eq!(opened.borrow().len(), 1);
  }

  #[test]
  fn o_does_nothing_for_a_package_without_links() {
    let (ui, opened) = linking_window();
    ui.set_detail(detail(&info_tagged(&[])));
    send(&ui, Key::DownArrow);
    send(&ui, "o");
    assert!(opened.borrow().is_empty());
  }

  #[test]
  fn a_click_in_the_sidebar_changes_the_page() {
    let ui = window(960);
    click(&ui, 32.0, 128.0);
    assert_eq!(ui.get_page(), Page::Installed);
    click(&ui, 32.0, 172.0);
    assert_eq!(ui.get_page(), Page::Updates);
    click(&ui, 32.0, 84.0);
    assert_eq!(ui.get_page(), Page::Search);
    assert_eq!(ui.get_area(), Area::Search);
  }

  #[test]
  fn a_click_along_the_top_of_a_narrow_window_changes_the_page() {
    let ui = window(400);
    click(&ui, 120.0, 26.0);
    assert_eq!(ui.get_page(), Page::Installed);
  }

  #[test]
  fn a_click_in_the_search_field_takes_the_keyboard_there() {
    let ui = window(960);
    rows(&ui, 3);
    send(&ui, Key::DownArrow);
    click(&ui, 250.0, 36.0);
    assert_eq!(ui.get_area(), Area::Search);
    send(&ui, "a");
    assert_eq!(ui.get_query(), "a");
  }

  #[test]
  fn a_click_on_a_filter_leaves_the_keyboard_where_it_was() {
    let ui = window(960);
    rows(&ui, 3);
    let changes = counter();
    ui.on_filters_changed({
      let changes = changes.clone();
      move || changes.set(changes.get() + 1)
    });
    send(&ui, Key::DownArrow);
    click(&ui, 100.0, 81.0);
    assert!(ui.get_filter_clap());
    assert_eq!(changes.get(), 1);
    send(&ui, "j");
    assert_eq!(ui.get_current(), 1, "the list still has the keyboard");
  }

  /// A window with its list of categories open, counting how often the
  /// packages were asked for with other filters.
  fn choosing_a_category() -> (AppWindow, Rc<Cell<u32>>) {
    let ui = window(960);
    ui.set_categories(ModelRc::from(Rc::new(VecModel::from(vec![
      SharedString::from("All categories"),
      SharedString::from("instrument"),
      SharedString::from("effect"),
    ]))));
    let changes = counter();
    ui.on_filters_changed({
      let changes = changes.clone();
      move || changes.set(changes.get() + 1)
    });
    click(&ui, 130.0, 121.0);
    (ui, changes)
  }

  /// A window whose category was chosen with these keys.
  fn category_chosen_with(keys: &[SharedString]) -> AppWindow {
    let (ui, _) = choosing_a_category();
    for key in keys {
      send(&ui, key.clone());
    }
    ui
  }

  #[test]
  fn a_category_chosen_with_the_mouse_filters_the_packages() {
    let (ui, changes) = choosing_a_category();
    // The second of the choices, under the control they opened from.
    click(&ui, 130.0, 195.0);
    assert_eq!(
      filter(&ui).categories,
      [luthier_manifest::Category::Instrument].into()
    );
    assert_eq!(changes.get(), 1);
  }

  #[test]
  fn a_category_chosen_with_the_keys_filters_the_packages() {
    let (ui, changes) = choosing_a_category();
    send(&ui, "j");
    assert_eq!(changes.get(), 0, "nothing is chosen yet");
    send(&ui, Key::Return);
    assert_eq!(ui.get_category_index(), 1);
    assert_eq!(changes.get(), 1);
  }

  #[test]
  fn a_list_of_choices_closed_unanswered_filters_nothing() {
    let (ui, changes) = choosing_a_category();
    send(&ui, "j");
    send(&ui, Key::Escape);
    assert_eq!(changes.get(), 0);
  }

  #[test]
  fn a_list_of_choices_is_answered_with_the_keys() {
    let ui = category_chosen_with(&["j".into(), Key::DownArrow.into(), Key::Return.into()]);
    assert_eq!(ui.get_category_index(), 2);
  }

  #[test]
  fn a_list_of_choices_stops_at_its_last() {
    let down: SharedString = Key::DownArrow.into();
    let keys = [down.clone(), down.clone(), down, Key::Return.into()];
    assert_eq!(category_chosen_with(&keys).get_category_index(), 2);
  }

  #[test]
  fn escape_closes_a_list_of_choices_and_chooses_nothing() {
    let ui = category_chosen_with(&["j".into(), Key::Escape.into()]);
    assert_eq!(ui.get_category_index(), 0);
    send(&ui, "a");
    assert_eq!(ui.get_query(), "a", "the keyboard is back in the search");
  }

  fn asked(action: Action) -> AppWindow {
    let ui = window(960);
    let front = front();
    let generation = planning(&front, "Kick");
    apply(
      &ui,
      Answer::Plan {
        generation,
        action,
        plan: Ok(Planned::Ask {
          summary: PlanSummary::default(),
          job: Job::Install {
            id: "kick".into(),
            formats: None,
            force: false,
            shown: Vec::new(),
          },
        }),
      },
      &front,
    );
    ui
  }

  #[test]
  fn a_removal_is_confirmed_with_a_warning_button() {
    assert!(asked(Action::Remove).get_dialog_destructive());
  }

  #[test]
  fn removing_the_unneeded_is_confirmed_with_a_warning_button() {
    assert!(asked(Action::Autoremove).get_dialog_destructive());
  }

  #[test]
  fn an_install_is_confirmed_without_a_warning() {
    assert!(!asked(Action::Install).get_dialog_destructive());
  }

  #[test]
  fn an_upgrade_is_confirmed_without_a_warning() {
    assert!(!asked(Action::Upgrade).get_dialog_destructive());
  }

  /// A package whose details are longer than the window.
  fn long_package(id: &str) -> PackageInfo {
    PackageInfo {
      id: id.into(),
      files: (0..200).map(|i| format!("/plugins/{id}/{i}")).collect(),
      ..info_tagged(&[])
    }
  }

  /// A window showing `kick`, with the keyboard in one of its values as
  /// after a click to copy it.
  fn copying_window() -> (AppWindow, Front) {
    let ui = window(960);
    let front = front();
    rows(&ui, 3);
    show_detail(&ui, &front, &long_package("kick"), false);
    // The version, the first of the values.
    click(&ui, 650.0, 260.0);
    assert_eq!(ui.get_area(), Area::Detail);
    (ui, front)
  }

  #[test]
  fn the_keys_still_work_when_the_value_being_copied_is_replaced() {
    let (ui, front) = copying_window();
    show_detail(&ui, &front, &long_package("kick"), false);
    send(&ui, Key::Escape);
    assert_eq!(ui.get_area(), Area::List);
  }

  #[test]
  fn the_keys_still_work_when_the_value_being_copied_is_dropped() {
    let (ui, front) = copying_window();
    set_rows(&ui, &front, Vec::new(), "");
    send(&ui, Key::F1);
    assert!(ui.get_help_open());
  }

  #[test]
  fn replacing_the_details_leaves_the_keyboard_in_the_search_field() {
    let ui = window(960);
    rows(&ui, 3);
    show_detail(&ui, &front(), &long_package("kick"), false);
    send(&ui, "a");
    assert_eq!(ui.get_area(), Area::Search);
    assert_eq!(ui.get_query(), "a");
  }

  /// The details of `kick`, scrolled down.
  fn scrolled_window() -> (AppWindow, Front) {
    let ui = window(960);
    let front = front();
    rows(&ui, 3);
    show_detail(&ui, &front, &long_package("kick"), false);
    send(&ui, Key::DownArrow);
    send(&ui, Key::Return);
    send(&ui, "j");
    assert_eq!(ui.get_detail_scroll(), -40.0);
    (ui, front)
  }

  #[test]
  fn another_package_is_shown_from_its_top() {
    let (ui, front) = scrolled_window();
    show_detail(&ui, &front, &long_package("snare"), false);
    assert_eq!(ui.get_detail_scroll(), 0.0);
  }

  #[test]
  fn the_same_package_read_again_stays_where_it_was_scrolled() {
    let (ui, front) = scrolled_window();
    show_detail(&ui, &front, &long_package("kick"), false);
    assert_eq!(ui.get_detail_scroll(), -40.0);
  }

  /// The settings with one location, at `path`.
  fn located(path: &str, change: Option<std::result::Result<(), String>>) -> Answer {
    Answer::Settings {
      locations: Ok(vec![luthier_core::api::LocationSummary {
        kind: LocationKind::Cache,
        paths: vec![path.into()],
        configured: None,
        available: true,
      }]),
      formats: Ok(None),
      formats_set: false,
      change,
    }
  }

  /// The Settings page with `/new` typed in its first location, and what
  /// Enter there has asked for so far.
  fn typing_a_location() -> (AppWindow, Front, Rc<std::cell::RefCell<Vec<String>>>) {
    let ui = window(960);
    let front = front();
    let asked = Rc::new(std::cell::RefCell::new(Vec::new()));
    ui.on_set_location({
      let asked = asked.clone();
      move |_, path| asked.borrow_mut().push(path.to_string())
    });
    ctrl(&ui, "4");
    apply(&ui, located("/old", None), &front);
    click(&ui, 200.0, 415.0);
    for key in ["/", "n", "e", "w"] {
      send(&ui, key);
    }
    send(&ui, Key::Return);
    assert_eq!(*asked.borrow(), ["/new"]);
    (ui, front, asked)
  }

  #[test]
  fn a_location_refused_leaves_what_was_typed_to_be_corrected() {
    let (ui, front, asked) = typing_a_location();
    apply(
      &ui,
      located("/old", Some(Err("/new is not a directory".into()))),
      &front,
    );
    send(&ui, "s");
    send(&ui, Key::Return);
    assert_eq!(asked.borrow().last().unwrap(), "/news");
  }

  #[test]
  fn a_location_set_clears_what_was_typed_and_keeps_the_keyboard() {
    let (ui, front, asked) = typing_a_location();
    apply(&ui, located("/new", Some(Ok(()))), &front);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(1));
    send(&ui, "a");
    send(&ui, Key::Return);
    assert_eq!(asked.borrow().last().unwrap(), "a");
  }

  /// The details with everything they can offer, in a window `width` wide.
  fn crowded_details(width: u32) -> AppWindow {
    let ui = window(width);
    ui.set_page(Page::Updates);
    rows(&ui, 3);
    let formats: Vec<String> = ["clap", "vst3", "lv2"].map(str::to_owned).into();
    show_detail(
      &ui,
      &front(),
      &PackageInfo {
        homepage: Some("https://a.example".into()),
        repository: Some("https://b.example".into()),
        documentation: Some("https://c.example".into()),
        formats: formats.clone(),
        installed_formats: formats.clone(),
        shown_formats: formats,
        installed_version: Some("1.0.0".into()),
        ..info_tagged(&[])
      },
      true,
    );
    send(&ui, Key::DownArrow);
    send(&ui, Key::Return);
    ui
  }

  #[test]
  fn the_details_fit_beside_the_list_in_the_least_width_that_shows_both() {
    let ui = crowded_details(680);
    assert!(!ui.get_narrow());
    assert!(ui.get_detail_fits());
  }

  #[test]
  fn the_details_fit_a_narrow_window() {
    assert!(crowded_details(400).get_detail_fits());
  }

  #[test]
  fn the_details_fit_the_narrowest_window() {
    assert!(crowded_details(320).get_detail_fits());
  }

  /// The Updates page after an answer that it could not be worked out.
  fn failed_updates() -> (AppWindow, Front) {
    let ui = window(960);
    let front = front();
    ui.set_page(Page::Updates);
    let generation = Generations::next(&front.generations.list);
    apply(
      &ui,
      Answer::Outdated {
        generation,
        results: Err(luthier_core::Error::Io {
          operation: "read",
          path: "state.json".into(),
          source: std::io::Error::other("no"),
        }),
        listing: Listing::new(),
        warnings: Vec::new(),
      },
      &front,
    );
    (ui, front)
  }

  #[test]
  fn updates_that_cannot_be_told_are_not_shown_as_none() {
    let (ui, _) = failed_updates();
    assert!(ui.get_failed());
    assert!(ui.get_empty_text().contains("Cannot tell what is outdated"));
  }

  #[test]
  fn a_page_read_again_after_a_failure_is_no_longer_failed() {
    let (ui, front) = failed_updates();
    set_rows(&ui, &front, Vec::new(), "Everything is up to date.");
    assert!(!ui.get_failed());
  }

  #[test]
  fn a_low_window_keeps_every_page_in_the_sidebar() {
    let ui = window(960);
    ui.window().set_size(PhysicalSize::new(960, 240));
    click(&ui, 32.0, 164.0);
    assert_eq!(ui.get_page(), Page::Settings);
  }

  #[test]
  fn the_lowest_window_that_holds_the_whole_sidebar_shows_it() {
    let ui = window(960);
    // The sidebar's 340, the status line's 34 and the line between.
    ui.window().set_size(PhysicalSize::new(960, 375));
    click(&ui, 32.0, 308.0);
    assert!(ui.get_help_open(), "the list of keys is its last");
  }

  #[test]
  fn what_nobody_asked_for_waits_in_no_ones_way() {
    let (jobs, jobs_receiver) = channel();
    let (background, background_receiver) = channel();
    let (luthier, luthier_receiver) = channel();
    let front = Front {
      jobs,
      background,
      luthier,
      ..front()
    };
    front.send(Request::CountUpdates);
    front.send(Request::NewerLuthier);
    front.send(Request::Plan {
      generation: 1,
      action: Action::Remove,
      id: "kick".into(),
      formats: None,
    });
    assert_eq!(background_receiver.try_iter().count(), 1);
    assert_eq!(luthier_receiver.try_iter().count(), 1);
    let planned: Vec<Request> = jobs_receiver.try_iter().collect();
    assert!(matches!(planned.as_slice(), [Request::Plan { .. }]));
  }

  /// The list of keys, in a window too low for it.
  fn low_help() -> AppWindow {
    let ui = window(960);
    ui.window().set_size(PhysicalSize::new(960, 320));
    send(&ui, Key::F1);
    ui
  }

  #[test]
  fn the_list_of_keys_scrolls_with_the_keys() {
    let ui = low_help();
    send(&ui, "j");
    send(&ui, Key::DownArrow);
    assert_eq!(ui.get_help_scroll(), -80.0);
    send(&ui, "k");
    send(&ui, Key::UpArrow);
    assert_eq!(ui.get_help_scroll(), 0.0);
  }

  #[test]
  fn the_list_of_keys_stops_at_its_top() {
    let ui = low_help();
    send(&ui, "k");
    send(&ui, Key::PageUp);
    assert_eq!(ui.get_help_scroll(), 0.0);
  }

  #[test]
  fn the_list_of_keys_stops_at_its_end() {
    let ui = low_help();
    for _ in 0..50 {
      send(&ui, Key::PageDown);
    }
    let end = ui.get_help_scroll();
    assert!(end < -80.0, "{end}");
    send(&ui, "j");
    assert_eq!(ui.get_help_scroll(), end);
  }

  #[test]
  fn the_list_of_keys_opens_at_its_top_again() {
    let ui = low_help();
    send(&ui, "j");
    send(&ui, Key::Escape);
    send(&ui, Key::F1);
    assert_eq!(ui.get_help_scroll(), 0.0);
  }

  #[test]
  fn a_list_of_keys_that_fits_does_not_scroll() {
    let ui = window(960);
    send(&ui, Key::F1);
    send(&ui, "j");
    assert_eq!(ui.get_help_scroll(), 0.0);
  }

  #[test]
  fn clear_filters_clears_every_filter_with_one_click() {
    let (ui, changes) = choosing_a_category();
    send(&ui, Key::Escape);
    ui.set_filter_clap(true);
    ui.set_category_index(2);
    ui.set_installed_index(1);
    click(&ui, 390.0, 157.0);
    assert_eq!(filter(&ui), SearchFilter::default());
    assert_eq!(changes.get(), 1);
  }

  #[test]
  fn the_cross_in_the_search_field_clears_it_and_searches_again() {
    let ui = window(960);
    send(&ui, "a");
    let edits = counter();
    ui.on_query_edited({
      let edits = edits.clone();
      move |_| edits.set(edits.get() + 1)
    });
    click(&ui, 406.0, 36.0);
    assert_eq!(ui.get_query(), "");
    assert_eq!(edits.get(), 1);
    send(&ui, "b");
    assert_eq!(ui.get_query(), "b", "the keyboard stays in it");
  }

  /// What a screen reader finds under `label`, which a release build of the
  /// window cannot tell.
  #[cfg(debug_assertions)]
  fn named(ui: &AppWindow, label: &str) -> Vec<i_slint_backend_testing::ElementHandle> {
    i_slint_backend_testing::ElementHandle::find_by_accessible_label(ui, label).collect()
  }

  #[cfg(debug_assertions)]
  #[test]
  fn a_choice_can_be_made_by_its_name() {
    let (ui, changes) = choosing_a_category();
    named(&ui, "effect")[0].invoke_accessible_default_action();
    assert_eq!(ui.get_category_index(), 2);
    assert_eq!(changes.get(), 1);
  }

  #[cfg(debug_assertions)]
  #[test]
  fn a_page_in_the_sidebar_is_a_tab() {
    use i_slint_backend_testing::AccessibleRole;
    let ui = window(960);
    let page = &named(&ui, "Installed")[0];
    assert_eq!(page.accessible_role(), Some(AccessibleRole::Tab));
    page.invoke_accessible_default_action();
    assert_eq!(ui.get_page(), Page::Installed);
  }

  #[cfg(debug_assertions)]
  #[test]
  fn updating_the_lists_from_the_sidebar_is_a_button() {
    use i_slint_backend_testing::AccessibleRole;
    let ui = window(960);
    let refreshes = counter();
    ui.on_refresh({
      let refreshes = refreshes.clone();
      move || refreshes.set(refreshes.get() + 1)
    });
    let button = &named(&ui, "Update lists")[0];
    assert_eq!(button.accessible_role(), Some(AccessibleRole::Button));
    button.invoke_accessible_default_action();
    assert_eq!(refreshes.get(), 1);
  }

  /// A narrow window with three packages and the details of the first.
  fn narrow_list() -> (AppWindow, Front) {
    let ui = window(400);
    let front = front();
    rows(&ui, 3);
    show_detail(&ui, &front, &long_package("package-0"), false);
    (ui, front)
  }

  /// Clicks a row of `narrow_list`.
  fn click_row(ui: &AppWindow, index: u8) {
    click(ui, 200.0, 254.0 + 64.0 * f32::from(index));
    assert_eq!(ui.get_current(), i32::from(index));
  }

  #[test]
  fn a_click_in_a_narrow_window_opens_the_details_it_has() {
    let (ui, _) = narrow_list();
    click_row(&ui, 0);
    assert_eq!(ui.get_area(), Area::Detail);
  }

  #[test]
  fn a_click_in_a_narrow_window_opens_the_details_once_they_arrive() {
    let (ui, front) = narrow_list();
    click_row(&ui, 1);
    assert_eq!(ui.get_area(), Area::List, "not another package's");
    show_detail(&ui, &front, &long_package("package-1"), false);
    assert_eq!(ui.get_area(), Area::Detail);
  }

  #[test]
  fn details_that_arrive_after_moving_on_from_a_click_do_not_open() {
    let (ui, front) = narrow_list();
    click_row(&ui, 1);
    send(&ui, "j");
    show_detail(&ui, &front, &long_package("package-2"), false);
    assert_eq!(ui.get_area(), Area::List);
  }

  #[test]
  fn details_that_cannot_be_read_do_not_open_after_a_click() {
    let (ui, front) = narrow_list();
    click_row(&ui, 1);
    drop_detail(&ui);
    show_detail(&ui, &front, &long_package("package-1"), false);
    assert_eq!(ui.get_area(), Area::List);
  }

  #[test]
  fn a_click_in_a_wide_window_leaves_the_keyboard_in_the_list() {
    let ui = window(960);
    rows(&ui, 10);
    show_detail(&ui, &front(), &long_package("package-0"), false);
    click(&ui, 300.0, 400.0);
    show_detail(&ui, &front(), &long_package("package-3"), false);
    assert_eq!(ui.get_area(), Area::List);
  }

  #[cfg(debug_assertions)]
  #[test]
  fn a_package_installed_older_shows_the_latest_version_too() {
    let ui = window(960);
    let row = search_row(&found("1.1.0", Some("1.0.0")));
    set_rows(&ui, &front(), vec![row], "");
    assert_eq!(named(&ui, "Installed 1.0.0").len(), 1);
    assert_eq!(named(&ui, "1.1.0").len(), 1);
  }

  #[test]
  fn a_mark_recorded_has_the_updates_counted_again() {
    let ui = window(960);
    let (background, asked) = channel();
    let front = Front {
      background,
      ..front()
    };
    apply(
      &ui,
      Answer::Plan {
        generation: 0,
        action: Action::Install,
        plan: Ok(Planned::Recorded("Kept".into())),
      },
      &front,
    );
    let asked: Vec<Request> = asked.try_iter().collect();
    assert!(matches!(asked.as_slice(), [Request::CountUpdates]));
  }

  /// Presses `key` with Shift held.
  fn shift(ui: &AppWindow, key: Key) {
    let shift: SharedString = Key::Shift.into();
    ui.window().dispatch_event(WindowEvent::KeyPressed {
      text: shift.clone(),
    });
    send(ui, key);
    ui.window()
      .dispatch_event(WindowEvent::KeyReleased { text: shift });
  }

  #[test]
  fn shift_and_an_arrow_in_a_value_stay_with_it() {
    let (ui, _) = copying_window();
    shift(&ui, Key::LeftArrow);
    assert_eq!(ui.get_area(), Area::Detail);
    shift(&ui, Key::DownArrow);
    assert_eq!(ui.get_detail_scroll(), 0.0);
  }

  #[test]
  fn an_arrow_alone_in_a_value_still_goes_back() {
    let (ui, _) = copying_window();
    send(&ui, Key::LeftArrow);
    assert_eq!(ui.get_area(), Area::List);
  }

  #[test]
  fn a_list_of_choices_keeps_the_keyboard_when_details_arrive() {
    let ui = window(960);
    let front = front();
    let labels = ["All categories", "instrument", "effect"].map(SharedString::from);
    ui.set_categories(ModelRc::from(Rc::new(VecModel::from(labels.to_vec()))));
    rows(&ui, 3);
    show_detail(&ui, &front, &long_package("kick"), false);
    send(&ui, Key::DownArrow);
    send(&ui, Key::Return);
    assert_eq!(ui.get_area(), Area::Detail);
    click(&ui, 130.0, 121.0);
    show_detail(&ui, &front, &long_package("kick"), false);
    send(&ui, "j");
    send(&ui, Key::Return);
    assert_eq!(ui.get_category_index(), 1);
  }

  /// Turns the wheel over the details, or the settings, by `by` pixels.
  fn wheel(ui: &AppWindow, by: f32) {
    ui.window().dispatch_event(WindowEvent::PointerScrolled {
      position: slint::LogicalPosition::new(650.0, 300.0),
      delta_x: 0.0,
      delta_y: by,
    });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_secs(1));
  }

  #[test]
  fn the_keys_still_work_after_a_value_is_scrolled_away_with_the_keys() {
    let (ui, _) = copying_window();
    send(&ui, Key::PageDown);
    send(&ui, Key::PageDown);
    send(&ui, Key::Escape);
    assert_eq!(ui.get_area(), Area::List);
  }

  #[test]
  fn the_keys_still_work_after_a_value_is_scrolled_away_with_the_wheel() {
    let (ui, _) = copying_window();
    wheel(&ui, -900.0);
    assert!(ui.get_detail_scroll() < -300.0);
    send(&ui, Key::F1);
    assert!(ui.get_help_open());
  }

  #[test]
  fn the_keys_still_work_after_a_button_is_scrolled_away() {
    let (ui, _) = scrolled_window();
    send(&ui, Key::Home);
    // To Install, the first Tab reaches.
    send(&ui, Key::Tab);
    wheel(&ui, -900.0);
    assert!(ui.get_detail_scroll() < -300.0);
    send(&ui, Key::F1);
    assert!(ui.get_help_open());
  }

  #[test]
  fn a_value_still_in_view_keeps_the_keyboard_when_scrolled() {
    let (ui, _) = copying_window();
    wheel(&ui, -20.0);
    let scrolled = ui.get_detail_scroll();
    assert!(scrolled < 0.0);
    // The value's own: it extends what is selected, and scrolls nothing.
    shift(&ui, Key::DownArrow);
    assert_eq!(ui.get_detail_scroll(), scrolled);
  }

  #[test]
  fn the_keys_still_work_after_a_location_being_typed_is_scrolled_away() {
    let (ui, _, _) = typing_a_location();
    // The first field stays; more below it make something to scroll.
    let rows = [
      LocationKind::Libraries,
      LocationKind::Plugins,
      LocationKind::Clap,
      LocationKind::Vst3,
      LocationKind::Lv2,
    ];
    let shown = ui.get_locations();
    let shown = shown
      .as_any()
      .downcast_ref::<VecModel<LocationRow>>()
      .unwrap();
    shown.extend(rows.map(|kind| LocationRow {
      kind: kind.label().into(),
      ..Default::default()
    }));
    ui.window().set_size(PhysicalSize::new(960, 520));
    wheel(&ui, -900.0);
    send(&ui, Key::F1);
    assert!(ui.get_help_open());
  }

  #[test]
  fn tab_walks_the_details_past_what_is_in_view() {
    let (ui, _) = copying_window();
    ui.window().set_size(PhysicalSize::new(960, 300));
    for _ in 0..6 {
      send(&ui, Key::Tab);
      i_slint_backend_testing::mock_elapsed_time(Duration::from_secs(1));
    }
    assert!(ui.get_detail_scroll() < 0.0, "{}", ui.get_detail_scroll());
    // Still in a value: with the keyboard in the pane itself, it scrolls.
    let scrolled = ui.get_detail_scroll();
    shift(&ui, Key::DownArrow);
    assert_eq!(ui.get_detail_scroll(), scrolled);
  }

  #[test]
  fn choices_opened_after_a_click_keep_the_keyboard_from_its_details() {
    let (ui, front) = narrow_list();
    let labels = ["All categories", "instrument", "effect"].map(SharedString::from);
    ui.set_categories(ModelRc::from(Rc::new(VecModel::from(labels.to_vec()))));
    click_row(&ui, 1);
    click(&ui, 60.0, 173.0);
    show_detail(&ui, &front, &long_package("package-1"), false);
    assert_eq!(ui.get_area(), Area::List);
    send(&ui, "j");
    send(&ui, Key::Return);
    assert_eq!(ui.get_category_index(), 1);
  }

  #[test]
  fn details_that_arrive_after_a_filter_is_changed_do_not_open() {
    let (ui, front) = narrow_list();
    click_row(&ui, 1);
    click(&ui, 40.0, 133.0);
    assert!(ui.get_filter_clap());
    show_detail(&ui, &front, &long_package("package-1"), false);
    assert_eq!(ui.get_area(), Area::List);
  }

  #[test]
  fn o_opens_nothing_while_the_details_are_of_the_row_just_left() {
    let (ui, opened) = linking_window();
    send(&ui, Key::DownArrow);
    send(&ui, "j");
    send(&ui, "o");
    assert!(opened.borrow().is_empty());
  }

  #[test]
  fn nothing_acts_on_the_package_of_the_row_just_left() {
    let ui = window(960);
    rows(&ui, 3);
    let asked = counter();
    let count = |asked: &Rc<Cell<u32>>| {
      let asked = asked.clone();
      move || asked.set(asked.get() + 1)
    };
    ui.on_install_requested(count(&asked));
    ui.on_remove_requested(count(&asked));
    ui.set_has_detail(true);
    ui.set_detail_installed(true);
    ui.set_detail(detail(&PackageInfo {
      id: "package-0".into(),
      ..info_tagged(&[])
    }));
    send(&ui, Key::DownArrow);
    ui.set_current(1);
    send(&ui, "i");
    send(&ui, "x");
    send(&ui, Key::Delete);
    assert_eq!(asked.get(), 0);

    ui.set_current(0);
    send(&ui, "i");
    send(&ui, "x");
    assert_eq!(asked.get(), 2);
  }

  #[test]
  fn what_a_job_came_to_is_not_replaced_by_the_page_read_after_it() {
    let ui = window(960);
    let front = front();
    ui.set_page(Page::Updates);
    let read_again = |front: &Front| {
      let generation = Generations::next(&front.generations.list);
      apply(
        &ui,
        Answer::Outdated {
          generation,
          results: Ok(luthier_core::api::Outdated::default()),
          listing: Listing::new(),
          warnings: vec!["no network".into()],
        },
        front,
      );
    };
    apply(
      &ui,
      Answer::Done {
        result: Ok("Installed Kick".into()),
      },
      &front,
    );
    read_again(&front);
    assert_eq!(ui.get_status(), "Installed Kick");

    request_page(&ui, &front);
    read_again(&front);
    assert_eq!(ui.get_status(), "no network");
  }

  #[test]
  fn o_opens_the_website_once_the_details_of_the_row_arrive() {
    let (ui, opened) = linking_window();
    send(&ui, Key::DownArrow);
    send(&ui, "j");
    ui.set_detail(detail(&PackageInfo {
      id: "package-1".into(),
      homepage: Some("https://c.example".into()),
      ..info_tagged(&[])
    }));
    send(&ui, "o");
    assert_eq!(*opened.borrow(), ["https://c.example"]);
  }

  /// The testing backend, with a text selected somewhere for a middle click
  /// to paste, which it has none of.
  #[cfg(debug_assertions)]
  struct WithSelection(i_slint_backend_testing::TestingBackend);

  #[cfg(debug_assertions)]
  impl slint::platform::Platform for WithSelection {
    fn create_window_adapter(
      &self,
    ) -> Result<Rc<dyn slint::platform::WindowAdapter>, slint::PlatformError> {
      self.0.create_window_adapter()
    }

    fn duration_since_start(&self) -> Duration {
      self.0.duration_since_start()
    }

    fn clipboard_text(&self, _: slint::platform::Clipboard) -> Option<String> {
      Some("PASTED".into())
    }
  }

  #[cfg(debug_assertions)]
  #[test]
  fn a_middle_click_pastes_nothing_into_a_value() {
    use i_slint_backend_testing::{ElementHandle, TestingBackend, TestingBackendOptions};
    use slint::platform::PointerEventButton;
    slint::platform::set_platform(Box::new(WithSelection(TestingBackend::new(
      TestingBackendOptions {
        mock_time: true,
        ..Default::default()
      },
    ))))
    .unwrap();
    let ui = AppWindow::new().unwrap();
    ui.window().set_size(PhysicalSize::new(960, 640));
    ui.show().unwrap();
    rows(&ui, 3);
    show_detail(&ui, &front(), &long_package("kick"), false);
    let position = slint::LogicalPosition::new(650.0, 260.0);
    let button = PointerEventButton::Middle;
    for event in [
      WindowEvent::PointerMoved { position },
      WindowEvent::PointerPressed { position, button },
      WindowEvent::PointerReleased { position, button },
    ] {
      ui.window().dispatch_event(event);
    }
    assert_eq!(ui.get_area(), Area::Detail, "the click reached the value");
    let shown: Vec<SharedString> = ElementHandle::find_by_element_id(&ui, "AppWindow::value")
      .filter_map(|value| value.accessible_value())
      .collect();
    assert_eq!(shown[0], "1.0.0");
  }

  #[test]
  fn a_click_on_nothing_leaves_the_keyboard_in_the_search_field() {
    let ui = window(960);
    send(&ui, "s");
    // Below the sidebar's pages, then the status line.
    click(&ui, 32.0, 400.0);
    send(&ui, "u");
    click(&ui, 300.0, 625.0);
    send(&ui, "r");
    assert_eq!(ui.get_query(), "sur");
  }

  #[test]
  fn a_confirmation_closes_a_list_of_choices_left_open() {
    let (ui, changes) = choosing_a_category();
    let accepted = counter();
    ui.on_dialog_accepted({
      let accepted = accepted.clone();
      move || accepted.set(accepted.get() + 1)
    });
    open_dialog(&ui, "Install Kick?", PlanSummary::default(), "Install");
    send(&ui, "j");
    send(&ui, Key::Return);
    assert_eq!(accepted.get(), 1);
    assert_eq!(changes.get(), 0, "nothing was chosen");
  }

  #[test]
  fn the_quit_question_closes_a_list_of_choices_left_open() {
    let (ui, changes) = choosing_a_category();
    let quits = counter();
    handle_quitting(&ui, {
      let quits = quits.clone();
      move || quits.set(quits.get() + 1)
    });
    ui.set_job_running(true);
    ui.window().dispatch_event(WindowEvent::CloseRequested);
    assert!(ui.get_quit_open());
    send(&ui, Key::Return);
    assert_eq!(quits.get(), 1);
    assert_eq!(changes.get(), 0, "nothing was chosen");
  }

  #[test]
  fn o_held_down_opens_the_website_once() {
    let (ui, opened) = linking_window();
    send(&ui, Key::DownArrow);
    let text = SharedString::from("o");
    ui.window()
      .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    for _ in 0..5 {
      ui.window()
        .dispatch_event(WindowEvent::KeyPressRepeated { text: text.clone() });
    }
    assert_eq!(opened.borrow().len(), 1);
  }

  /// The addresses among the details' fields, with their labels.
  fn spelled_out(homepage: &str, repository: &str, documentation: &str) -> Vec<(String, String)> {
    let some = |url: &str| (!url.is_empty()).then(|| url.to_owned());
    let mut fields = fields_of(&PackageInfo {
      homepage: some(homepage),
      repository: some(repository),
      documentation: some(documentation),
      ..info_tagged(&[])
    });
    fields.retain(|(_, value)| value.contains("://"));
    fields
  }

  #[test]
  fn the_details_spell_out_the_addresses_to_copy() {
    assert_eq!(
      spelled_out(
        "https://a.example",
        "https://b.example",
        "https://c.example"
      ),
      [
        ("Website", "https://a.example"),
        ("Source code", "https://b.example"),
        ("Manual", "https://c.example"),
      ]
      .map(|(label, url)| (label.to_owned(), url.to_owned()))
    );
  }

  #[test]
  fn an_address_no_browser_opens_is_still_spelled_out() {
    let git = "git://a.example/kick.git";
    assert_eq!(
      spelled_out("", git, ""),
      [("Source code".to_owned(), git.to_owned())]
    );
  }

  #[test]
  fn an_address_named_twice_is_spelled_out_once() {
    assert_eq!(
      spelled_out("https://a.example", "https://a.example", "").len(),
      1
    );
  }

  #[test]
  fn an_installed_package_with_no_release_left_says_which_version_it_is() {
    let row = search_row(&SearchResult {
      version: None,
      ..found("", Some("1.2.3"))
    });
    assert_eq!(row.badge, "Installed 1.2.3");
    assert_eq!(row.version, "");
  }

  /// Asks for what the page lists, and answers with these packages.
  fn list(ui: &AppWindow, front: &Front, ids: &[String]) {
    request_page(ui, front);
    let results = ids
      .iter()
      .map(|id| SearchResult {
        id: id.clone(),
        ..found("1.0.0", None)
      })
      .collect();
    let answer = Answer::Search {
      generation: front.generations.list.load(Ordering::SeqCst),
      results: Ok(results),
    };
    apply(ui, answer, front);
  }

  fn ids(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
  }

  /// A window listing `a`, `b` and `c`, with `b` selected.
  fn second_of_three(width: u32) -> (AppWindow, Front) {
    let ui = window(width);
    let front = front();
    list(&ui, &front, &ids(&["a", "b", "c"]));
    send(&ui, Key::DownArrow);
    send(&ui, "j");
    assert_eq!(ui.get_current(), 1);
    (ui, front)
  }

  #[test]
  fn a_page_read_again_keeps_the_package_selected() {
    let (ui, front) = second_of_three(960);
    list(&ui, &front, &ids(&["a", "new", "b", "c"]));
    assert_eq!(ui.get_current(), 2);
  }

  #[test]
  fn a_page_read_again_without_the_package_selected_goes_to_the_next() {
    let (ui, front) = second_of_three(960);
    list(&ui, &front, &ids(&["a", "c"]));
    assert_eq!(ui.get_current(), 1);
  }

  #[test]
  fn a_page_read_again_without_its_last_package_goes_to_the_one_before() {
    let (ui, front) = second_of_three(960);
    list(&ui, &front, &ids(&["a"]));
    assert_eq!(ui.get_current(), 0);
  }

  #[test]
  fn a_page_read_again_with_nothing_left_selects_nothing() {
    let (ui, front) = second_of_three(960);
    list(&ui, &front, &[]);
    assert_eq!(ui.get_current(), -1);
  }

  #[test]
  fn a_page_read_again_stays_where_it_was_scrolled() {
    let ui = window(960);
    let front = front();
    let many: Vec<String> = (0..50).map(|i| format!("package-{i}")).collect();
    list(&ui, &front, &many);
    send(&ui, Key::DownArrow);
    send(&ui, "G");
    list(&ui, &front, &many);
    assert_eq!(ui.get_current(), 49);
    click(&ui, 200.0, 400.0);
    assert!(ui.get_current() > 40, "{}", ui.get_current());
  }

  #[test]
  fn another_search_starts_at_its_first_package() {
    let (ui, front) = second_of_three(960);
    ui.set_query("x".into());
    list(&ui, &front, &ids(&["a", "b"]));
    assert_eq!(ui.get_current(), 0);
  }

  #[test]
  fn another_filter_starts_at_its_first_package() {
    let (ui, front) = second_of_three(960);
    ui.set_filter_clap(true);
    list(&ui, &front, &ids(&["a", "b"]));
    assert_eq!(ui.get_current(), 0);
  }

  #[test]
  fn a_page_opened_again_starts_at_its_first_package() {
    let (ui, front) = second_of_three(960);
    clear_page(&ui, &front);
    list(&ui, &front, &ids(&["a", "b"]));
    assert_eq!(ui.get_current(), 0);
  }

  /// `second_of_three` in a narrow window, with the details of `b` open.
  fn second_opened() -> (AppWindow, Front) {
    let (ui, front) = second_of_three(400);
    show_detail(&ui, &front, &long_package("b"), false);
    send(&ui, Key::Return);
    assert_eq!(ui.get_area(), Area::Detail);
    (ui, front)
  }

  #[test]
  fn details_open_in_a_narrow_window_stay_when_the_page_is_read_again() {
    let (ui, front) = second_opened();
    list(&ui, &front, &ids(&["a", "b", "c"]));
    assert_eq!(ui.get_area(), Area::Detail);
  }

  #[test]
  fn details_open_in_a_narrow_window_give_way_when_their_package_is_gone() {
    let (ui, front) = second_opened();
    list(&ui, &front, &ids(&["a", "c"]));
    assert_eq!(ui.get_area(), Area::List);
  }

  /// The settings as read, with every format saved.
  fn settings_with(formats_set: bool, change: Option<std::result::Result<(), String>>) -> Answer {
    Answer::Settings {
      locations: Ok(Vec::new()),
      formats: Ok(None),
      formats_set,
      change,
    }
  }

  /// The Settings page, with LV2 unticked and not saved.
  fn unticking_a_format() -> (AppWindow, Front) {
    let ui = window(960);
    let front = front();
    ui.set_page(Page::Settings);
    clear_page(&ui, &front);
    apply(&ui, settings_with(false, None), &front);
    assert!(ui.get_pref_lv2(), "every format is ticked");
    ui.set_pref_lv2(false);
    (ui, front)
  }

  #[test]
  fn a_format_unticked_stays_so_when_the_settings_are_read_again() {
    let (ui, front) = unticking_a_format();
    apply(&ui, settings_with(false, None), &front);
    assert!(!ui.get_pref_lv2());
  }

  #[test]
  fn a_format_unticked_stays_so_when_a_location_is_set() {
    let (ui, front) = unticking_a_format();
    apply(&ui, settings_with(false, Some(Ok(()))), &front);
    assert!(!ui.get_pref_lv2());
  }

  #[test]
  fn the_formats_saved_are_ticked_once_they_are_changed() {
    let (ui, front) = unticking_a_format();
    apply(&ui, settings_with(true, Some(Ok(()))), &front);
    assert!(ui.get_pref_lv2());
  }

  #[test]
  fn the_formats_saved_are_ticked_when_the_page_is_opened_again() {
    let (ui, front) = unticking_a_format();
    clear_page(&ui, &front);
    apply(&ui, settings_with(false, None), &front);
    assert!(ui.get_pref_lv2());
  }

  /// A window just started, and what it asks in the background.
  fn started() -> (AppWindow, Front, std::sync::mpsc::Receiver<Request>) {
    let ui = window(960);
    let (background, asked) = channel();
    let front = Front {
      background,
      ..front()
    };
    start(&ui, &front);
    (ui, front, asked)
  }

  #[test]
  fn updates_are_not_counted_from_lists_still_to_be_refreshed() {
    let (_, _, asked) = started();
    assert_eq!(asked.try_iter().count(), 0);
  }

  /// How often the updates are counted once the lists were looked at, with
  /// `answer` as what came of it.
  fn counts_after(answer: Answer) -> usize {
    let (ui, front, asked) = started();
    apply(&ui, answer, &front);
    asked
      .try_iter()
      .filter(|request| matches!(request, Request::CountUpdates))
      .count()
  }

  #[test]
  fn updates_are_counted_once_the_lists_are_found_up_to_date() {
    assert_eq!(counts_after(Answer::Ready { generation: 1 }), 1);
  }

  #[test]
  fn updates_are_counted_once_the_lists_are_refreshed() {
    assert_eq!(counts_after(refreshed(1)), 1);
  }

  /// The Updates page, and what it asks of the worker that finds updates.
  fn finding_updates() -> (AppWindow, Front, std::sync::mpsc::Receiver<Request>) {
    let ui = window(960);
    let (updates, asked) = channel();
    let front = Front { updates, ..front() };
    ui.set_page(Page::Updates);
    (ui, front, asked)
  }

  #[test]
  fn finding_updates_does_not_hold_back_a_search() {
    let (ui, front, asked) = finding_updates();
    let (lists, listed) = channel();
    let front = Front { lists, ..front };
    request_page(&ui, &front);
    ui.set_page(Page::Search);
    request_page(&ui, &front);
    let asked: Vec<Request> = asked.try_iter().collect();
    assert!(matches!(asked.as_slice(), [Request::Outdated { .. }]));
    let listed: Vec<Request> = listed.try_iter().collect();
    assert!(matches!(listed.as_slice(), [Request::Search { .. }]));
  }

  #[test]
  fn updates_are_not_looked_for_in_lists_being_refreshed() {
    let (ui, front, asked) = finding_updates();
    refresh(&front);
    request_page(&ui, &front);
    assert_eq!(asked.try_iter().count(), 0);
  }

  #[test]
  fn updates_are_looked_for_once_a_refresh_ends() {
    let (ui, front, asked) = finding_updates();
    let generation = refresh(&front);
    request_page(&ui, &front);
    apply(&ui, refreshed(generation), &front);
    assert_eq!(asked.try_iter().count(), 1);
  }

  #[test]
  fn updates_are_looked_for_once_the_lists_are_found_up_to_date() {
    let (ui, front, asked) = finding_updates();
    let generation = refresh(&front);
    request_page(&ui, &front);
    apply(&ui, Answer::Ready { generation }, &front);
    assert_eq!(asked.try_iter().count(), 1);
  }

  #[cfg(debug_assertions)]
  #[test]
  fn the_keys_still_work_after_a_button_is_scrolled_just_out_of_view() {
    let (ui, _) = scrolled_window();
    send(&ui, Key::Home);
    send(&ui, Key::Tab);
    let end = {
      let button = &named(&ui, "Install")[0];
      button.absolute_position().y + button.size().height
    };
    // One pixel past the button, which its focus ring reaches over.
    wheel(&ui, -(end + 1.0));
    assert_eq!(ui.get_detail_scroll(), -(end + 1.0));
    send(&ui, Key::F1);
    assert!(ui.get_help_open());
  }

  #[test]
  fn the_keys_still_work_after_home_scrolls_a_value_away() {
    for home in [SharedString::from("g"), Key::Home.into()] {
      std::thread::spawn(move || {
        let (ui, _) = copying_window();
        ui.window().set_size(PhysicalSize::new(960, 240));
        for _ in 0..4 {
          send(&ui, Key::Tab);
          i_slint_backend_testing::mock_elapsed_time(Duration::from_secs(1));
        }
        assert!(ui.get_detail_scroll() < 0.0);
        send(&ui, home);
        assert_eq!(ui.get_detail_scroll(), 0.0);
        send(&ui, Key::Escape);
        assert_eq!(ui.get_area(), Area::List);
      })
      .join()
      .unwrap();
    }
  }

  #[test]
  fn scrolling_with_the_keys_leaves_a_value_in_view_its_selection() {
    let (ui, _) = copying_window();
    send(&ui, "j");
    assert_eq!(ui.get_detail_scroll(), -40.0);
    // Still the value's own: it extends what is selected.
    shift(&ui, Key::DownArrow);
    assert_eq!(ui.get_detail_scroll(), -40.0);
  }

  #[test]
  fn details_open_in_a_narrow_window_give_way_when_nothing_is_left() {
    let (ui, front) = second_opened();
    list(&ui, &front, &[]);
    assert_eq!(ui.get_area(), Area::List);
  }

  /// Whether the row selected is among those the list has built, which are
  /// the ones in view.
  #[cfg(debug_assertions)]
  fn selected_in_view(ui: &AppWindow) -> bool {
    named(ui, "Kick")
      .iter()
      .any(|row| row.accessible_item_selected() == Some(true))
  }

  /// Fifty packages, and the same after ten that sort before them.
  #[cfg(debug_assertions)]
  fn many_then_more() -> (Vec<String>, Vec<String>) {
    let many: Vec<String> = (0..50).map(|i| format!("package-{i}")).collect();
    let more = (0..10).map(|i| format!("a-{i}")).chain(many.clone());
    (many, more.collect())
  }

  #[cfg(debug_assertions)]
  #[test]
  fn a_row_in_view_stays_so_when_packages_are_listed_before_it() {
    let ui = window(960);
    let front = front();
    let (many, more) = many_then_more();
    list(&ui, &front, &many);
    send(&ui, Key::DownArrow);
    list(&ui, &front, &more);
    assert_eq!(ui.get_current(), 10);
    assert!(selected_in_view(&ui));
  }

  #[cfg(debug_assertions)]
  #[test]
  fn a_list_scrolled_away_from_its_selection_stays_there_when_read_again() {
    let ui = window(960);
    let front = front();
    let (many, _) = many_then_more();
    list(&ui, &front, &many);
    ui.window().dispatch_event(WindowEvent::PointerScrolled {
      position: slint::LogicalPosition::new(200.0, 400.0),
      delta_x: 0.0,
      delta_y: -1500.0,
    });
    assert!(!selected_in_view(&ui));
    list(&ui, &front, &many);
    assert!(!selected_in_view(&ui));
  }

  /// `id`, offered as CLAP and LV2 and installed in `installed`.
  fn offered(id: &str, installed: &[&str]) -> PackageInfo {
    let shown = if installed.is_empty() {
      ids(&["clap", "lv2"])
    } else {
      ids(installed)
    };
    PackageInfo {
      id: id.into(),
      formats: ids(&["clap", "lv2"]),
      installed_version: (!installed.is_empty()).then(|| "1.0.0".into()),
      installed_formats: ids(installed),
      shown_formats: shown,
      ..info_tagged(&[])
    }
  }

  /// The details of `kick`, not installed, with LV2 unticked.
  fn unticking_in_the_details() -> (AppWindow, Front) {
    let ui = window(960);
    let front = front();
    rows(&ui, 3);
    ui.set_has_detail(false);
    show_detail(&ui, &front, &offered("kick", &[]), false);
    assert!(ui.get_tick_clap() && ui.get_tick_lv2());
    ui.set_tick_lv2(false);
    (ui, front)
  }

  #[test]
  fn a_format_unticked_in_the_details_stays_so_when_they_are_read_again() {
    let (ui, front) = unticking_in_the_details();
    show_detail(&ui, &front, &offered("kick", &[]), false);
    assert!(ui.get_tick_clap() && !ui.get_tick_lv2());
  }

  #[test]
  fn a_format_ticked_still_differs_when_the_details_are_read_again() {
    let (ui, front) = unticking_in_the_details();
    show_detail(&ui, &front, &offered("kick", &["clap"]), false);
    ui.set_tick_lv2(true);
    ui.set_ticks_differ(true);
    show_detail(&ui, &front, &offered("kick", &["clap"]), false);
    assert!(ui.get_ticks_differ(), "the button still says Apply formats");
  }

  #[test]
  fn the_details_tick_what_is_installed_once_that_changes() {
    let (ui, front) = unticking_in_the_details();
    show_detail(&ui, &front, &offered("kick", &["lv2"]), false);
    assert!(!ui.get_tick_clap() && ui.get_tick_lv2());
  }

  #[test]
  fn the_details_of_another_package_tick_its_own_formats() {
    let (ui, front) = unticking_in_the_details();
    show_detail(&ui, &front, &offered("snare", &[]), false);
    assert!(ui.get_tick_lv2());
  }

  /// Opens the menu of the text field at `x`, `y` with a right click.
  fn open_menu(ui: &AppWindow, x: f32, y: f32) {
    use slint::platform::PointerEventButton;
    let position = slint::LogicalPosition::new(x, y);
    let button = PointerEventButton::Right;
    for event in [
      WindowEvent::PointerMoved { position },
      WindowEvent::PointerPressed { position, button },
      WindowEvent::PointerReleased { position, button },
    ] {
      ui.window().dispatch_event(event);
    }
  }

  #[test]
  fn a_right_click_in_the_search_field_opens_its_menu() {
    let ui = window(960);
    send(&ui, "a");
    open_menu(&ui, 250.0, 36.0);
    // Select all is its last; what is typed next takes the text's place.
    send(&ui, Key::UpArrow);
    send(&ui, Key::Return);
    send(&ui, "b");
    assert_eq!(ui.get_query(), "b");
  }

  #[test]
  fn a_click_in_the_margin_of_the_search_field_takes_the_keyboard_there() {
    let ui = window(960);
    rows(&ui, 3);
    send(&ui, Key::DownArrow);
    // On the icon, past the sidebar.
    click(&ui, 100.0, 36.0);
    send(&ui, "a");
    assert_eq!(ui.get_query(), "a");
  }

  #[test]
  fn a_confirmation_closes_the_menu_of_the_search_field() {
    let ui = window(960);
    let accepted = counter();
    ui.on_dialog_accepted({
      let accepted = accepted.clone();
      move || accepted.set(accepted.get() + 1)
    });
    open_menu(&ui, 250.0, 36.0);
    open_dialog(&ui, "Install Kick?", PlanSummary::default(), "Install");
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(1));
    send(&ui, Key::Return);
    assert_eq!(accepted.get(), 1);
  }

  #[test]
  fn the_quit_question_closes_the_menu_of_a_location() {
    let (ui, _, _) = typing_a_location();
    let quits = counter();
    handle_quitting(&ui, {
      let quits = quits.clone();
      move || quits.set(quits.get() + 1)
    });
    ui.set_job_running(true);
    open_menu(&ui, 200.0, 415.0);
    ui.window().dispatch_event(WindowEvent::CloseRequested);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(1));
    send(&ui, Key::Return);
    assert_eq!(quits.get(), 1);
  }

  /// Asks for the lists as the refresh button does.
  fn refresh(front: &Front) -> u64 {
    let generation = Generations::next(&front.generations.refresh);
    front.send(Request::Refresh { generation });
    generation
  }

  fn refreshed(generation: u64) -> Answer {
    Answer::Refreshed {
      generation,
      status: "Updated".into(),
    }
  }

  #[test]
  fn updates_wait_for_the_last_of_two_refreshes() {
    let (ui, front, asked) = finding_updates();
    let first = refresh(&front);
    let second = refresh(&front);
    apply(&ui, refreshed(first), &front);
    assert_eq!(asked.try_iter().count(), 0, "the second still runs");
    apply(&ui, refreshed(second), &front);
    assert_eq!(asked.try_iter().count(), 1);
  }

  #[test]
  fn updates_are_counted_after_the_last_of_two_refreshes() {
    let (ui, front, asked) = started();
    let second = refresh(&front);
    let counts = || {
      asked
        .try_iter()
        .filter(|request| matches!(request, Request::CountUpdates))
        .count()
    };
    apply(&ui, Answer::Ready { generation: 1 }, &front);
    assert_eq!(counts(), 0, "the second still runs");
    apply(&ui, refreshed(second), &front);
    assert_eq!(counts(), 1);
  }

  #[test]
  fn looking_for_a_newer_luthier_holds_back_no_count_of_the_updates() {
    let ui = window(960);
    let (background, counted) = channel();
    let (luthier, looked) = channel();
    let front = Front {
      background,
      luthier,
      ..front()
    };
    start(&ui, &front);
    apply(&ui, Answer::Ready { generation: 1 }, &front);
    let counted: Vec<Request> = counted.try_iter().collect();
    assert!(matches!(counted.as_slice(), [Request::CountUpdates]));
    let looked: Vec<Request> = looked.try_iter().collect();
    assert!(matches!(looked.as_slice(), [Request::NewerLuthier]));
  }

  #[test]
  fn the_menu_of_a_field_gives_it_the_keyboard() {
    let ui = window(960);
    send(&ui, "a");
    rows(&ui, 3);
    send(&ui, Key::DownArrow);
    assert_eq!(ui.get_area(), Area::List);
    open_menu(&ui, 250.0, 36.0);
    send(&ui, Key::UpArrow);
    send(&ui, Key::Return);
    send(&ui, "x");
    assert_eq!(ui.get_query(), "x", "typed over what the menu selected");
  }

  #[test]
  fn the_menu_of_a_field_leaves_what_is_selected_in_it() {
    let ui = window(960);
    for key in ["a", "b", "c"] {
      send(&ui, key);
    }
    shift(&ui, Key::LeftArrow);
    open_menu(&ui, 250.0, 36.0);
    // Cut is its first.
    send(&ui, Key::DownArrow);
    send(&ui, Key::Return);
    assert_eq!(ui.get_query(), "ab");
  }

  /// Settings, with the keyboard on the button that upgrades Luthier.
  fn on_the_upgrade_button() -> AppWindow {
    let ui = window(960);
    let asked = counter();
    ui.on_luthier_upgrade_requested({
      let asked = asked.clone();
      move || asked.set(asked.get() + 1)
    });
    ctrl(&ui, "4");
    ui.set_luthier_notice("Luthier 9 is out".into());
    ui.set_luthier_upgradable(true);
    for _ in 0..20 {
      send(&ui, Key::Tab);
      send(&ui, Key::Return);
      if asked.get() > 0 {
        return ui;
      }
    }
    panic!("Tab never reached the button");
  }

  #[test]
  fn the_keys_still_work_once_luthier_is_upgraded_from_its_button() {
    let ui = on_the_upgrade_button();
    ui.set_job_running(true);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(1));
    apply(&ui, Answer::LuthierUpgraded(Ok("9.0.0".into())), &front());
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(1));
    send(&ui, Key::F1);
    assert!(ui.get_help_open());
  }

  #[test]
  fn a_search_being_typed_goes_on_once_luthier_is_upgraded() {
    let ui = window(960);
    ui.set_luthier_upgradable(true);
    send(&ui, "a");
    apply(&ui, Answer::LuthierUpgraded(Ok("9.0.0".into())), &front());
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(1));
    send(&ui, "b");
    assert_eq!(ui.get_query(), "ab");
  }

  #[test]
  fn refreshing_the_lists_does_not_hold_back_a_search() {
    let ui = window(960);
    let (lists, listed) = channel();
    let (refreshes, refreshed) = channel();
    let front = Front {
      lists,
      refreshes,
      ..front()
    };
    refresh(&front);
    request_page(&ui, &front);
    let listed: Vec<Request> = listed.try_iter().collect();
    assert!(matches!(listed.as_slice(), [Request::Search { .. }]));
    let refreshed: Vec<Request> = refreshed.try_iter().collect();
    assert!(matches!(refreshed.as_slice(), [Request::Refresh { .. }]));
  }

  /// Details of a package with a picture, which is shown.
  fn pictured() -> (AppWindow, Front, PackageInfo) {
    let ui = window(960);
    let front = front();
    let info = PackageInfo {
      image: Some("https://example.org/kick.png".into()),
      ..offered("kick", &[])
    };
    ui.set_has_detail(false);
    show_detail(&ui, &front, &info, false);
    assert!(!ui.get_has_picture(), "it is still to come");
    ui.set_has_picture(true);
    (ui, front, info)
  }

  #[test]
  fn a_picture_stays_while_its_details_are_read_again() {
    let (ui, front, info) = pictured();
    show_detail(&ui, &front, &info, false);
    assert!(ui.get_has_picture());
  }

  #[test]
  fn a_picture_goes_with_the_details_of_its_package() {
    let (ui, front, info) = pictured();
    let other = PackageInfo {
      id: "snare".into(),
      ..info
    };
    show_detail(&ui, &front, &other, false);
    assert!(!ui.get_has_picture());
  }

  #[test]
  fn a_picture_its_package_no_longer_has_goes() {
    let (ui, front, info) = pictured();
    let without = PackageInfo {
      image: None,
      ..info
    };
    show_detail(&ui, &front, &without, false);
    assert!(!ui.get_has_picture());
  }

  #[test]
  fn a_picture_that_cannot_be_had_any_more_goes() {
    let (ui, front, _) = pictured();
    let generation = front.generations.info.load(Ordering::SeqCst);
    let answer = Answer::Image {
      generation,
      path: None,
    };
    apply(&ui, answer, &front);
    assert!(!ui.get_has_picture());
  }

  #[test]
  fn a_filter_leaves_the_place_in_a_list_it_does_not_apply_to() {
    let ui = window(960);
    let front = front();
    ui.set_page(Page::Installed);
    request_page(&ui, &front);
    front.rows_arrived();
    ui.set_filter_clap(true);
    request_page(&ui, &front);
    assert!(front.rows_arrived(), "the same page, read again");
  }

  #[test]
  fn a_filter_makes_another_list_of_discover() {
    let ui = window(960);
    let front = front();
    request_page(&ui, &front);
    front.rows_arrived();
    ui.set_filter_clap(true);
    request_page(&ui, &front);
    assert!(!front.rows_arrived());
  }
}
