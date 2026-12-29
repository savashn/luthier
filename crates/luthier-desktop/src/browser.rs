//! Opening a package's page in the user's browser.
//!
//! Slint can do it (`Platform.open-url`), but hands the browser this
//! process's environment, and in two of the ways Luthier ships that holds an
//! `LD_LIBRARY_PATH` meant for this program alone: the Nix package's, with
//! the display libraries, and the AppImage's, with the libxkbcommon it
//! carries. A browser built against others loads those first, and may not
//! start.

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus, Stdio};

/// What `LD_LIBRARY_PATH` was before a wrapper added to it, empty for unset.
/// `nix/desktop.nix` and `packaging/appimage-AppRun` set it.
const ORIGINAL_LIBRARY_PATH: &str = "LUTHIER_LD_LIBRARY_PATH";

/// A program that opens an address in the browser the user chose.
struct Opener {
  command: &'static [&'static str],
  failure: Failure,
}

/// Which exit codes of an opener say that it opened nothing.
#[derive(Debug, Clone, Copy)]
enum Failure {
  /// These; any other may be the browser's own, long after.
  Codes(&'static [i32]),
  /// Any but success: it hands the address over and ends.
  AnyError,
  /// None: it is the browser itself.
  Untold,
}

/// The openers, in the order tried.
const OPENERS: [Opener; 4] = [
  Opener {
    command: &["xdg-open"],
    // It found no browser, or opening failed.
    failure: Failure::Codes(&[3, 4]),
  },
  Opener {
    command: &["gio", "open"],
    failure: Failure::AnyError,
  },
  Opener {
    command: &["kde-open"],
    failure: Failure::AnyError,
  },
  Opener {
    command: &["x-www-browser"],
    failure: Failure::Untold,
  },
];

/// Opens `url` with the first of the openers that is installed. `failed` is
/// called, from another thread, when it ran and says it could not.
pub fn open(url: &str, failed: impl FnOnce() + Send + 'static) -> io::Result<()> {
  let original = std::env::var_os(ORIGINAL_LIBRARY_PATH);
  let (mut child, failure) = first_started(OPENERS.iter().map(|opener| {
    (
      command(opener.command, url, original.as_deref()),
      opener.failure,
    )
  }))?;
  // It may be the browser itself, open for hours: waited for so that it does
  // not stay behind as a zombie, and never by the window.
  std::thread::Builder::new()
    .name("browser".into())
    .spawn(move || {
      if child.wait().is_ok_and(|status| failure.is(status)) {
        failed();
      }
    })?;
  Ok(())
}

/// `opener` on `url`, in the environment this process was started from. No
/// shell reads the address.
fn command(opener: &[&str], url: &str, original: Option<&OsStr>) -> Command {
  let mut command = Command::new(opener[0]);
  command
    .args(&opener[1..])
    .arg(url)
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    // Ctrl+C in the terminal Luthier runs in is not for the browser.
    .process_group(0)
    .env_remove(ORIGINAL_LIBRARY_PATH);
  match original {
    Some(path) if path.is_empty() => command.env_remove("LD_LIBRARY_PATH"),
    Some(path) => command.env("LD_LIBRARY_PATH", OsString::from(path)),
    // Nothing wrapped this process, so what it has is the user's own.
    None => &mut command,
  };
  command
}

/// Starts the first of `commands` whose program there is, and says which exit
/// codes of it are a failure.
fn first_started(
  commands: impl Iterator<Item = (Command, Failure)>,
) -> io::Result<(Child, Failure)> {
  for (mut command, failure) in commands {
    match command.spawn() {
      Err(e) if e.kind() == io::ErrorKind::NotFound => {}
      started => return started.map(|child| (child, failure)),
    }
  }
  Err(io::Error::new(
    io::ErrorKind::NotFound,
    "nothing that opens one is installed, such as xdg-open",
  ))
}

impl Failure {
  /// Whether `status` says that nothing was opened. One that was killed says
  /// nothing.
  fn is(self, status: ExitStatus) -> bool {
    match (self, status.code()) {
      (Self::Codes(codes), Some(code)) => codes.contains(&code),
      (Self::AnyError, Some(code)) => code != 0,
      _ => false,
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::os::unix::process::ExitStatusExt;

  const URL: &str = "https://a.example/?q=$(id);&x='y'";

  /// What `command` sets `name` to: `None` when it leaves it alone, and
  /// `Some(None)` when it takes it out.
  fn set(command: &Command, name: &str) -> Option<Option<OsString>> {
    command
      .get_envs()
      .find(|(key, _)| *key == name)
      .map(|(_, value)| value.map(OsStr::to_owned))
  }

  #[test]
  fn the_address_is_one_argument_as_it_is() {
    let command = command(&["gio", "open"], URL, None);
    assert_eq!(command.get_program(), "gio");
    assert_eq!(command.get_args().collect::<Vec<_>>(), ["open", URL]);
  }

  #[test]
  fn the_browser_gets_the_library_path_from_before_the_wrapper() {
    let command = command(&["xdg-open"], URL, Some(OsStr::new("/usr/mine")));
    assert_eq!(
      set(&command, "LD_LIBRARY_PATH"),
      Some(Some("/usr/mine".into()))
    );
  }

  #[test]
  fn the_browser_gets_no_library_path_where_there_was_none() {
    let command = command(&["xdg-open"], URL, Some(OsStr::new("")));
    assert_eq!(set(&command, "LD_LIBRARY_PATH"), Some(None));
  }

  #[test]
  fn without_a_wrapper_the_library_path_is_the_users_own() {
    let command = command(&["xdg-open"], URL, None);
    assert_eq!(set(&command, "LD_LIBRARY_PATH"), None);
  }

  #[test]
  fn what_a_wrapper_saved_is_not_passed_on() {
    let command = command(&["xdg-open"], URL, Some(OsStr::new("")));
    assert_eq!(set(&command, ORIGINAL_LIBRARY_PATH), Some(None));
  }

  #[test]
  fn an_opener_that_is_not_installed_is_passed_over() {
    let commands = [
      ("luthier-no-such-opener", Failure::Untold),
      ("true", Failure::AnyError),
    ]
    .map(|(program, failure)| (Command::new(program), failure));
    let (mut child, failure) = first_started(commands.into_iter()).unwrap();
    assert!(
      matches!(failure, Failure::AnyError),
      "of the one that started"
    );
    assert!(child.wait().unwrap().success());
  }

  #[test]
  fn no_opener_at_all_is_an_error_that_says_so() {
    let error =
      first_started([(Command::new("luthier-no-such-opener"), Failure::AnyError)].into_iter())
        .unwrap_err();
    assert!(error.to_string().contains("xdg-open"), "{error}");
  }

  /// Whether `program` ending with `code` is told as a failure.
  fn told(program: &str, code: i32) -> bool {
    let opener = OPENERS
      .iter()
      .find(|opener| opener.command[0] == program)
      .unwrap();
    opener.failure.is(ExitStatus::from_raw(code << 8))
  }

  #[test]
  fn only_xdg_opens_own_failures_are_told() {
    assert!(told("xdg-open", 3) && told("xdg-open", 4));
    assert!(!told("xdg-open", 0) && !told("xdg-open", 1));
  }

  #[test]
  fn any_error_of_an_opener_that_only_hands_over_is_told() {
    for program in ["gio", "kde-open"] {
      assert!(told(program, 1) && told(program, 2), "{program}");
      assert!(!told(program, 0), "{program}");
    }
  }

  #[test]
  fn how_the_browser_itself_ended_is_not_told() {
    assert!(!told("x-www-browser", 0) && !told("x-www-browser", 1));
  }

  #[test]
  fn an_opener_that_was_killed_is_not_told() {
    let killed = ExitStatus::from_raw(15);
    assert!(OPENERS.iter().all(|opener| !opener.failure.is(killed)));
  }
}
