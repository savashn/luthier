//! `luthier-gui`: a prototype desktop front end.
//!
//! Read-only for now: search, the installed list and a package's details.
//! It calls `luthier_core::api` exactly as the CLI does and decides nothing
//! the CLI does not; what it adds is a window and a keyboard map.

mod worker;

use clap::Parser;
use luthier_core::api::{InstalledSummary, PackageInfo, SearchResult};
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Sender, channel};
use worker::{Answer, Options, Request};

slint::include_modules!();

#[derive(Parser)]
#[command(
  name = "luthier-gui",
  version,
  about = "Luthier's desktop front end (prototype)"
)]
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
}

impl Generations {
  fn next(counter: &AtomicU64) -> u64 {
    counter.fetch_add(1, Ordering::SeqCst) + 1
  }

  fn is_current(counter: &AtomicU64, generation: u64) -> bool {
    counter.load(Ordering::SeqCst) == generation
  }
}

fn main() -> Result<(), slint::PlatformError> {
  let args = Args::parse();
  let ui = AppWindow::new()?;
  let generations = Arc::new(Generations::default());
  let (requests, receiver) = channel::<Request>();

  {
    let weak = ui.as_weak();
    let generations = generations.clone();
    let requests = requests.clone();
    worker::spawn(
      Options {
        root: args.root,
        registry_path: args.registry_path,
        offline: args.offline,
      },
      receiver,
      move |answer| {
        let generations = generations.clone();
        let requests = requests.clone();
        let _ = weak.upgrade_in_event_loop(move |ui| apply(&ui, answer, &generations, &requests));
      },
    );
  }

  ui.on_query_edited({
    let weak = ui.as_weak();
    let generations = generations.clone();
    let requests = requests.clone();
    move |_| {
      if let Some(ui) = weak.upgrade() {
        request_page(&ui, &generations, &requests);
      }
    }
  });
  ui.on_page_changed({
    let weak = ui.as_weak();
    let generations = generations.clone();
    let requests = requests.clone();
    move |_| {
      if let Some(ui) = weak.upgrade() {
        ui.set_has_detail(false);
        request_page(&ui, &generations, &requests);
      }
    }
  });
  ui.on_current_changed({
    let weak = ui.as_weak();
    let generations = generations.clone();
    let requests = requests.clone();
    move |index| {
      let Some(ui) = weak.upgrade() else { return };
      let Some(row) = usize::try_from(index)
        .ok()
        .and_then(|i| ui.get_rows().row_data(i))
      else {
        return;
      };
      let generation = Generations::next(&generations.info);
      let _ = requests.send(Request::Info {
        generation,
        id: row.id.to_string(),
      });
    }
  });
  ui.on_refresh({
    let weak = ui.as_weak();
    let requests = requests.clone();
    move || {
      if let Some(ui) = weak.upgrade() {
        ui.set_busy(true);
      }
      let _ = requests.send(Request::Refresh);
    }
  });
  ui.on_quit(|| {
    let _ = slint::quit_event_loop();
  });

  ui.set_busy(true);
  ui.set_status("Checking the package lists…".into());
  let _ = requests.send(Request::Startup);
  request_page(&ui, &generations, &requests);

  ui.run()
}

/// Asks for what the current page lists.
fn request_page(ui: &AppWindow, generations: &Generations, requests: &Sender<Request>) {
  let generation = Generations::next(&generations.list);
  match ui.get_page() {
    Page::Search => {
      let query = ui.get_query().to_string();
      if query.trim().is_empty() {
        set_rows(ui, Vec::new(), "Type to search the package lists.");
        return;
      }
      let _ = requests.send(Request::Search { generation, query });
    }
    Page::Installed => {
      let _ = requests.send(Request::Installed { generation });
    }
  }
}

fn apply(ui: &AppWindow, answer: Answer, generations: &Generations, requests: &Sender<Request>) {
  match answer {
    Answer::Status(status) => {
      ui.set_busy(false);
      ui.set_status(status.into());
    }
    Answer::Refreshed(status) => {
      ui.set_busy(false);
      ui.set_status(status.into());
      request_page(ui, generations, requests);
    }
    Answer::Search {
      generation,
      results,
    } => {
      if !Generations::is_current(&generations.list, generation) {
        return;
      }
      match results {
        Ok(results) => {
          let empty = format!("Nothing matches “{}”.", ui.get_query());
          set_rows(ui, results.iter().map(search_row).collect(), &empty);
        }
        Err(e) => {
          set_rows(ui, Vec::new(), "");
          ui.set_status(format!("Search failed: {e}").into());
        }
      }
    }
    Answer::Installed {
      generation,
      results,
    } => {
      if !Generations::is_current(&generations.list, generation) {
        return;
      }
      match results {
        Ok(results) => set_rows(
          ui,
          results.iter().map(installed_row).collect(),
          "Nothing is installed yet.",
        ),
        Err(e) => {
          set_rows(ui, Vec::new(), "");
          ui.set_status(format!("Cannot read what is installed: {e}").into());
        }
      }
    }
    Answer::Info {
      generation,
      info,
      warnings,
    } => {
      if !Generations::is_current(&generations.info, generation) {
        return;
      }
      if !warnings.is_empty() {
        ui.set_status(warnings.join("; ").into());
      }
      match info {
        Ok(info) => {
          ui.set_detail(detail(&info));
          ui.set_has_detail(true);
        }
        Err(e) => {
          ui.set_has_detail(false);
          ui.set_status(format!("No details: {e}").into());
        }
      }
    }
  }
}

fn set_rows(ui: &AppWindow, rows: Vec<PackageRow>, empty: &str) {
  if rows.is_empty() {
    ui.set_has_detail(false);
  }
  ui.set_empty_text(empty.into());
  ui.set_rows(ModelRc::from(Rc::new(VecModel::from(rows))));
  ui.invoke_rows_replaced();
}

fn search_row(result: &SearchResult) -> PackageRow {
  let badge = match (&result.installed, &result.version) {
    (Some(installed), Some(latest)) if installed == latest => "installed".to_owned(),
    (Some(installed), _) => format!("installed {installed}"),
    (None, _) => result.formats.join(" · "),
  };
  PackageRow {
    id: result.id.as_str().into(),
    name: result.name.as_str().into(),
    summary: first_line(result.description.as_deref().unwrap_or("")).into(),
    version: result.version.as_deref().unwrap_or("").into(),
    badge: badge.into(),
  }
}

fn installed_row(package: &InstalledSummary) -> PackageRow {
  let badge = match &package.pinned {
    Some(pin) => format!("pinned {pin}"),
    None => package.reason.clone(),
  };
  PackageRow {
    id: package.id.as_str().into(),
    name: package.name.as_str().into(),
    summary: package.formats.join(" · ").into(),
    version: package.version.as_str().into(),
    badge: badge.into(),
  }
}

fn first_line(text: &str) -> &str {
  text.lines().next().unwrap_or("").trim()
}

fn detail(info: &PackageInfo) -> Detail {
  let mut fields: Vec<Field> = Vec::new();
  let mut add = |label: &str, value: String| {
    if !value.is_empty() {
      fields.push(Field {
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
  add("Formats", info.formats.join(", "));
  add("Category", info.category.clone());
  add("Kind", info.kind.clone());
  add(
    "Licence",
    format!("{} ({})", info.license, info.license_kind),
  );
  add("Authors", info.authors.join(", "));
  add("Homepage", optional(&info.homepage));
  add("Repository", optional(&info.repository));
  add("Documentation", optional(&info.documentation));
  add("Source", info.registry.clone());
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
    description: info.description.clone().unwrap_or_default().into(),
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
}
