// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! What keeps the VM from sleeping: a process of the person's, a Docker API connection, or a
//! container dockerd starts as it starts. Every process but the services PID 1 runs and dockerd's
//! containerd is the person's: a container, `docker exec`, a build's RUN step, a `lodka ssh`
//! session and what it left running, whatever listens on a forwarded port.

use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::services;
use crate::sys::{self, Proc};

/// dockerd's records of its containers, a folder each.
const CONTAINERS: &str = "/var/lib/docker/containers";
/// The Docker API connections open now, counted where the guest joins them to dockerd's socket.
pub static API: AtomicUsize = AtomicUsize::new(0);

/// Why the VM can't sleep now, if anything; with `policies`, the containers' restart policies
/// count too, which takes reading each container's records.
pub fn busy(policies: bool) -> Option<String> {
  if API.load(Ordering::Acquire) > 0 {
    return Some("a Docker API connection is open".into());
  }

  if let Some(p) = persons(&sys::procs(), &services()) {
    return Some(format!("{} runs (pid {})", p.name, p.pid));
  }

  if policies && let Some(id) = restarts() {
    return Some(format!("container {id} starts with dockerd"));
  }

  None
}

/// The first process that isn't a service or dockerd's containerd.
fn persons<'a>(procs: &'a [Proc], services: &[(u32, &str)]) -> Option<&'a Proc> {
  let service = |pid| services.iter().find(|x| x.0 == pid).map(|x| x.1);
  let ours = |p: &Proc| {
    service(p.pid).is_some() || (service(p.ppid) == Some("dockerd") && p.name == "containerd")
  };
  procs.iter().find(|p| !ours(p))
}

/// The first container dockerd starts as it starts, by its id: a wake starts dockerd, which
/// would bring back a container stopped by hand with `--restart always`. One whose records don't
/// read counts: it is being made or removed.
fn restarts() -> Option<String> {
  let dir = fs::read_dir(CONTAINERS).ok()?;
  dir.flatten().find_map(|x| {
    let read = |name| fs::read_to_string(x.path().join(name));
    let starts = match (read("hostconfig.json"), read("config.v2.json")) {
      (Ok(host), Ok(config)) => starts(&host, &config),
      _ => true,
    };

    let id = x.file_name().to_string_lossy().chars().take(12).collect();
    starts.then_some(id)
  })
}

/// Whether dockerd starts the container as it starts, by its `hostconfig.json` and
/// `config.v2.json`, as moby's `restore` and `ShouldRestart` decide. A policy it doesn't know
/// counts, as does a record it can't read.
fn starts(host: &str, config: &str) -> bool {
  let bool = |x: &str| x.parse::<bool>().ok();
  let number = |x: &str| x.parse::<i64>().ok();
  let name = |x: &str| x.strip_prefix(r#"{"Name":""#)?.strip_suffix('"').map(String::from);
  let started = field(config, "HasBeenStartedBefore", bool) != Some(false);
  let by_hand = field(config, "HasBeenManuallyStopped", bool) == Some(true);
  // The first one is the State's, the record's first field.
  let exit = field(config, "ExitCode", number).unwrap_or(0);
  let count = field(config, "RestartCount", number).unwrap_or(0);
  let most = field(host, "MaximumRetryCount", number).unwrap_or(0);
  started
    && match field(host, "RestartPolicy", name).as_deref() {
      Some("" | "no") => false,
      Some("unless-stopped") => !by_hand,
      Some("on-failure") => exit != 0 && (most == 0 || count < most),
      _ => true,
    }
}

/// The first value of `key` in compact JSON, as Go writes it, that `parse` takes, a value being
/// what follows the key to the next `,`, `}` or `]`. A key of the same name in a map of strings
/// (labels, options) has a string's value, which a number or a bool's `parse` doesn't take.
fn field<T>(json: &str, key: &str, parse: impl Fn(&str) -> Option<T>) -> Option<T> {
  let pat = format!("\"{key}\":");
  json.match_indices(&pat).find_map(|(i, _)| {
    let rest = &json[i + pat.len()..];
    parse(&rest[..rest.find([',', '}', ']']).unwrap_or(rest.len())])
  })
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn only_the_persons_processes_count() {
    let p = |pid, ppid, name: &str| Proc { pid, ppid, name: name.into() };
    let services = [(120, "udhcpc"), (130, "sshd"), (140, "dockerd")];
    let base = vec![p(120, 1, "udhcpc"), p(130, 1, "sshd"), p(140, 1, "dockerd")];
    let idle = [base.clone(), vec![p(150, 140, "containerd")]].concat();
    assert_eq!(persons(&idle, &services), None);

    for x in [
      p(160, 1, "containerd-shim"), // a container
      p(170, 130, "sshd-session"),  // lodka ssh
      p(180, 1, "sleep"),           // left by one
      p(190, 140, "runc"),          // a build's step
      p(200, 1, "containerd"),      // not dockerd's
    ] {
      let all = [idle.clone(), vec![x.clone()]].concat();
      assert_eq!(persons(&all, &services), Some(&x));
    }
  }

  /// The records as dockerd 29 writes them, cut to the fields read and their neighbours.
  fn records(policy: &str, retries: u32, state: &str, top: &str) -> (String, String) {
    let host = format!(
      r#"{{"Binds":null,"LogConfig":{{"Type":"json-file","Config":{{}}}},"NetworkMode":"bridge","PortBindings":{{}},"RestartPolicy":{{"Name":"{policy}","MaximumRetryCount":{retries}}},"AutoRemove":false}}"#
    );
    let config = format!(
      r#"{{"StreamConfig":{{}},"State":{{"Running":false,"Paused":false,"Restarting":false,"OOMKilled":false,"RemovalInProgress":false,"Dead":false,"Pid":0,{state},"Error":"","StartedAt":"2026-12-09T10:00:00Z","FinishedAt":"2026-12-09T10:05:00Z","Health":{{"Status":"unhealthy","FailingStreak":3,"Log":[{{"Start":"2026-12-09T10:04:00Z","End":"2026-12-09T10:04:01Z","ExitCode":1,"Output":""}}]}}}},"ID":"ab12","Config":{{"Labels":{{"RestartCount":"9","HasBeenStartedBefore":"false","ExitCode":"0"}}}},{top},"MountPoints":{{}}}}"#
    );
    (host, config)
  }

  #[test]
  fn restart_policies_as_moby_reads_them() {
    let ran = r#""RestartCount":0,"HasBeenStartedBefore":true,"HasBeenManuallyStopped":false"#;
    let by_hand = r#""RestartCount":0,"HasBeenStartedBefore":true,"HasBeenManuallyStopped":true"#;
    let never = r#""RestartCount":0,"HasBeenStartedBefore":false,"HasBeenManuallyStopped":false"#;
    let tried = r#""RestartCount":3,"HasBeenStartedBefore":true,"HasBeenManuallyStopped":false"#;
    let (ok, failed) = (r#""ExitCode":0"#, r#""ExitCode":1"#);
    for (policy, retries, state, top, want) in [
      ("always", 0, ok, by_hand, true),
      ("always", 0, ok, never, false), // made, never started
      ("unless-stopped", 0, ok, ran, true),
      ("unless-stopped", 0, ok, by_hand, false),
      ("on-failure", 0, failed, ran, true),
      ("on-failure", 0, ok, ran, false), // the health check's exit code is not the State's
      ("on-failure", 3, failed, tried, false),
      ("on-failure", 5, failed, tried, true),
      ("no", 0, failed, ran, false),
      ("", 0, failed, ran, false),
      ("sometimes", 0, ok, ran, true), // a policy of a later dockerd
    ] {
      let (host, config) = records(policy, retries, state, top);
      assert_eq!(starts(&host, &config), want, "{policy} {retries} {state} {top}");
    }

    assert!(starts("{}", r#"{"HasBeenStartedBefore":true}"#), "no policy read");
    assert!(starts(r#"{"RestartPolicy":{"Name":"always"}}"#, "{}"), "no start read");
  }
}
