// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! lodka: a small, fast Docker VM for Apple silicon Macs. Its own VMM, `lodka-vmm`, runs a small
//! Linux with Docker and SSH; the Mac reaches it over a vmnet network, Docker's socket over
//! vsock. `lodka box` runs an agent in a VM of its own, with no network but lodka's proxy.

mod args;
mod cli;
mod context;
mod dirs;
mod egress;
mod gateway;
mod http;
mod ports;
mod sandbox;
mod share;
mod tls;
mod ui;
mod vm;

#[cfg(test)]
mod tests;

use std::io;
use std::process::ExitCode;

use args::{BoxCmd, Cmd};

fn main() -> ExitCode {
  let res = Cmd::parse(std::env::args().skip(1)).and_then(run);
  match res {
    Ok(()) => ExitCode::SUCCESS,
    Err(e) => {
      ui::error(e);
      ExitCode::FAILURE
    }
  }
}

fn run(cmd: Cmd) -> io::Result<()> {
  match cmd {
    Cmd::Help => println!("{}", args::help()),
    Cmd::Version => println!("lodka {}", env!("CARGO_PKG_VERSION")),
    Cmd::Start { cpus, memory, disk } => cli::start(cpus, memory, disk)?,
    Cmd::Stop { force } => cli::stop(force)?,
    Cmd::Status => cli::status()?,
    Cmd::Ssh { cmd } => cli::ssh(&cmd)?,
    Cmd::Delete { force } => cli::delete(force)?,
    Cmd::Box(BoxCmd::Run(cmd)) => sandbox::run(&cmd)?,
    Cmd::Box(BoxCmd::Fetch) => sandbox::fetch()?,
    Cmd::Box(BoxCmd::Stop { name, force }) => sandbox::stop(name.as_deref(), force)?,
    Cmd::Box(BoxCmd::Delete { name, force }) => sandbox::delete(name.as_deref(), force)?,
    Cmd::Box(BoxCmd::Key(name)) => sandbox::key(&name)?,
    Cmd::Vm => {
      if let Ok(x) = std::env::var(dirs::BOX_VAR) {
        dirs::set_box(&x);
      }

      vm::serve()?
    }
  }

  Ok(())
}

pub fn bad(msg: impl Into<String>) -> io::Error {
  io::Error::other(msg.into())
}
