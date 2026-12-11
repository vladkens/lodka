// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! The terminal's look: colors and marks when the output is a terminal and NO_COLOR isn't set
//! (https://no-color.org); plain text in a pipe or a log.

use std::fmt::Display;
use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

static OUT: LazyLock<bool> = LazyLock::new(|| colors(io::stdout().is_terminal()));
static ERR: LazyLock<bool> = LazyLock::new(|| colors(io::stderr().is_terminal()));

fn colors(tty: bool) -> bool {
  tty && std::env::var_os("NO_COLOR").is_none_or(|x| x.is_empty())
}

fn paint(on: bool, code: &str, s: impl Display) -> String {
  if on { format!("\x1b[{code}m{s}\x1b[0m") } else { s.to_string() }
}

/// For stdout: a name to stand out.
pub fn bold(s: impl Display) -> String {
  paint(*OUT, "1", s)
}

/// For stdout: what is there to read only if needed.
pub fn dim(s: impl Display) -> String {
  paint(*OUT, "2", s)
}

/// For stdout: a command or a line to type.
pub fn cmd(s: impl Display) -> String {
  paint(*OUT, "36", s)
}

pub fn green(s: impl Display) -> String {
  paint(*OUT, "32", s)
}

pub fn yellow(s: impl Display) -> String {
  paint(*OUT, "33", s)
}

/// A path with the home folder as `~`.
pub fn tilde(path: &Path) -> String {
  let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
  match path.strip_prefix(&home) {
    Ok(rest) if !home.as_os_str().is_empty() => format!("~/{}", rest.display()),
    _ => path.display().to_string(),
  }
}

/// A step done.
pub fn ok(msg: impl Display) {
  println!("{} {msg}", green("✓"));
}

/// Nothing to do, or nothing done.
pub fn note(msg: impl Display) {
  println!("{} {msg}", dim("•"));
}

/// Done, but something stands in the way of what the person wants.
pub fn warn(msg: impl Display) {
  eprintln!("{} {msg}", paint(*ERR, "33", "!"));
}

pub fn error(msg: impl Display) {
  eprintln!("{} {msg}", paint(*ERR, "1;31", "error:"));
}

/// A time span in two units at most: `42s`, `5m`, `3h 12m`, `2d 4h`.
pub fn span(t: Duration) -> String {
  let s = t.as_secs();
  match s {
    0..60 => format!("{s}s"),
    60..3600 => format!("{}m", s / 60),
    3600..86400 => format!("{}h {}m", s / 3600, s % 3600 / 60),
    _ => format!("{}d {}h", s / 86400, s % 86400 / 3600),
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn paints_only_when_on() {
    assert_eq!(paint(true, "32", "ok"), "\x1b[32mok\x1b[0m");
    assert_eq!(paint(false, "32", "ok"), "ok");
  }

  #[test]
  fn span_in_two_units_at_most() {
    for (s, want) in
      [(0, "0s"), (59, "59s"), (60, "1m"), (3599, "59m"), (3600, "1h 0m"), (7380, "2h 3m")]
    {
      assert_eq!(span(Duration::from_secs(s)), want);
    }

    assert_eq!(span(Duration::from_secs(2 * 86400 + 4 * 3600 + 59)), "2d 4h");
  }
}
