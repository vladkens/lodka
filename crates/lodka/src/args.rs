// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! The command line.

use std::io;

use crate::{bad, ui};

/// `lodka help`: the commands, how Docker reaches the VM, the folders and lodka's files.
pub fn help() -> String {
  let (b, c) = (|x: &str| ui::bold(x), |x: &str| ui::cmd(x));
  let cmds = [
    ("start", "Start the VM and point Docker at it".to_string()),
    ("", format!("{}: sizes, kept for later starts", c("--cpus <n> --memory <GiB> --disk <GiB>"))),
    ("stop", format!("Power the VM off; {} kills it", c("--force"))),
    ("status", "Show whether the VM runs, its sizes, folders, address and Docker socket".into()),
    ("ssh", format!("Open a root shell in the VM; {} runs one there", c("lodka ssh -- <command>"))),
    ("delete", "Delete the VM's disk with all images, containers and volumes".into()),
    ("", format!("{} asks nothing", c("--force"))),
    ("version", "Show lodka's version".into()),
  ];
  let cmds: Vec<String> = (cmds.iter())
    .map(|(name, what)| format!("  {}{} {what}", c(name), " ".repeat(8 - name.len())))
    .collect();
  let shares =
    [("share = ~/Code", ""), ("share = ~/.config/gh:ro", "  read-only"), ("share = none", "")];
  let shares: Vec<String> =
    shares.iter().map(|(x, what)| format!("    {}{}", c(x), ui::dim(what))).collect();
  let files = [
    ("~/.config/lodka/lodka.conf", "settings ($XDG_CONFIG_HOME)"),
    ("~/.local/share/lodka      ", "the disk and SSH key ($XDG_DATA_HOME)"),
    ("~/.local/state/lodka      ", "logs and the Docker socket ($XDG_STATE_HOME)"),
  ];
  let files: Vec<String> =
    files.iter().map(|(path, what)| format!("  {}  {what}", c(path))).collect();

  format!(
    "{} {}: a small, fast Docker VM for Apple silicon Macs\n\n\
     {} lodka <command>\n\n\
     {}\n{}\n\n\
     {}\n  {} makes {} Docker's current context, for {} in every shell;\n  \
     DOCKER_HOST set in a shell wins over it.\n\n\
     {}\n  Your home is in the VM at the same path, without ~/Library and the dot names in ~\n  \
     (~/.ssh, ~/.zshrc). {} lines in lodka.conf share exactly what they list instead, from\n  \
     the next start; only folders under /Users and /Volumes:\n{}\n\n\
     {}\n{}",
    b("lodka"),
    env!("CARGO_PKG_VERSION"),
    b("Usage:"),
    b("Commands:"),
    cmds.join("\n"),
    b("Docker:"),
    c("lodka start"),
    b("lodka"),
    c("docker"),
    b("Folders:"),
    c("share"),
    shares.join("\n"),
    b("Files:"),
    files.join("\n"),
  )
}

/// Docker's commands, which a person may try as lodka's: `lodka ps`. Not those lodka could mean
/// too (`restart`, `rm`, `kill`).
const DOCKER: [&str; 24] = [
  "attach",
  "build",
  "buildx",
  "compose",
  "container",
  "cp",
  "create",
  "exec",
  "image",
  "images",
  "info",
  "inspect",
  "login",
  "logs",
  "network",
  "ps",
  "pull",
  "push",
  "run",
  "stats",
  "system",
  "tag",
  "top",
  "volume",
];

#[derive(Debug, PartialEq)]
pub enum Cmd {
  Help,
  Version,
  Start {
    cpus: Option<u32>,
    memory: Option<u32>,
    disk: Option<u32>,
  },
  Stop {
    force: bool,
  },
  Status,
  Ssh {
    cmd: Vec<String>,
  },
  Delete {
    force: bool,
  },
  /// The process that runs the VM, started by `start`.
  Vm,
}

impl Cmd {
  pub fn parse(args: impl IntoIterator<Item = String>) -> io::Result<Cmd> {
    let mut args = args.into_iter();
    let Some(cmd) = args.next() else { return Ok(Cmd::Help) };
    let mut rest: Vec<String> = args.collect();

    if DOCKER.contains(&cmd.as_str()) {
      let line = [&[cmd.clone()][..], &rest].concat().join(" ");
      return Err(bad(format!("unknown command {cmd}: lodka runs Docker, so run docker {line}")));
    }

    if cmd == "ssh" {
      if rest.first().is_some_and(|x| x == "--") {
        rest.remove(0);
      }

      return Ok(Cmd::Ssh { cmd: rest });
    }

    let mut flags = Vec::new();
    let mut it = rest.into_iter();
    while let Some(x) = it.next() {
      match x.as_str() {
        "--cpus" | "--memory" | "--disk" => {
          let value = it.next().ok_or_else(|| bad(format!("{x}: no value given")))?;
          flags.push((x, Some(value)));
        }
        "--force" | "-f" | "-h" | "--help" => flags.push((x, None)),
        _ if x.starts_with('-') => return Err(bad(format!("unknown flag {x}"))),
        _ => return Err(bad(format!("{cmd}: unexpected argument {x}"))),
      }
    }

    let help = |x: &str| ["help", "-h", "--help"].contains(&x);
    if help(&cmd) || flags.iter().any(|(x, _)| help(x)) {
      return Ok(Cmd::Help);
    }

    let force = flags.iter().any(|(x, _)| x == "--force" || x == "-f");
    let number = |name: &str| -> io::Result<Option<u32>> {
      let Some((_, Some(x))) = flags.iter().find(|(x, _)| x == name) else { return Ok(None) };
      match x.parse() {
        Ok(0) | Err(_) => Err(bad(format!("{name}: not a positive number: {x}"))),
        Ok(n) => Ok(Some(n)),
      }
    };

    let cmd = match cmd.as_str() {
      "-V" | "--version" | "version" => Cmd::Version,
      "start" => {
        Cmd::Start { cpus: number("--cpus")?, memory: number("--memory")?, disk: number("--disk")? }
      }
      "stop" => Cmd::Stop { force },
      "status" => Cmd::Status,
      "delete" => Cmd::Delete { force },
      "_vm" => Cmd::Vm,
      _ => return Err(bad(format!("unknown command {cmd}: see lodka help"))),
    };

    Ok(cmd)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn args(line: &str) -> io::Result<Cmd> {
    Cmd::parse(line.split_whitespace().map(String::from))
  }

  #[test]
  fn commands() {
    assert_eq!(args("").unwrap(), Cmd::Help);
    assert_eq!(args("start --help").unwrap(), Cmd::Help);
    assert_eq!(args("--version").unwrap(), Cmd::Version);
    assert_eq!(args("start").unwrap(), Cmd::Start { cpus: None, memory: None, disk: None });
    assert_eq!(
      args("start --cpus 4 --memory 8 --disk 100").unwrap(),
      Cmd::Start { cpus: Some(4), memory: Some(8), disk: Some(100) }
    );
    assert_eq!(args("stop -f").unwrap(), Cmd::Stop { force: true });
    assert_eq!(args("delete").unwrap(), Cmd::Delete { force: false });
    assert_eq!(args("ssh").unwrap(), Cmd::Ssh { cmd: vec![] });
    assert_eq!(args("ssh -- ls -la").unwrap(), Cmd::Ssh { cmd: vec!["ls".into(), "-la".into()] });
    assert_eq!(args("ssh uname -a").unwrap(), Cmd::Ssh { cmd: vec!["uname".into(), "-a".into()] });
  }

  #[test]
  fn a_docker_command_says_to_run_it_with_docker() {
    let err = args("ps -a").unwrap_err().to_string();
    assert_eq!(err, "unknown command ps: lodka runs Docker, so run docker ps -a");
    assert_eq!(args("nope").unwrap_err().to_string(), "unknown command nope: see lodka help");
  }

  #[test]
  fn errors() {
    for x in
      ["nope", "start --cpus", "start --cpus 0", "start --memory lots", "stop now", "stop --x"]
    {
      assert!(args(x).is_err(), "{x}");
    }
  }
}
