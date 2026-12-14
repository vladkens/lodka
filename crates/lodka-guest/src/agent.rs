// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! The guest's side of the link to lodka on the Mac: the control channel (the clock, the SSH
//! key, power off and sleep; the guest's address, Docker's state, its listening ports and whether
//! it idles back, and the ports dockerd's proxies ask for), the connections lodka opens: Docker's
//! API, joined to dockerd's socket, and the forwarded ports: a TCP connection each, or a UDP
//! port's datagrams (udp.rs); and the Mac's SSH agent, joined to each connection to its socket in
//! the VM. A port published on one of the Mac's own addresses (`-p 192.168.1.20:8080:80`) is
//! bound by dockerd in the guest, which hasn't the address (`ip_nonlocal_bind`, main.rs), so no
//! connection reaches it there: lodka listens on the Mac's address, and the guest joins each
//! connection to the container, whose address the port's proxy tells.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::os::fd::OwnedFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};
use std::{fs, thread};

use lodka_proto::{
  AGENT_PORT, CONTROL_PORT, Ctl, DOCKER_PORT, FORWARD_LINE_MAX, FORWARD_PORT, Port, Proto,
};

use crate::{files, idle, log, mac, shutdown, sys, udp};

pub const DOCKER_SOCK: &str = "/run/docker.sock";
const AUTHORIZED_KEYS: &str = "/run/lodka/authorized_keys";
/// The ports below aren't the containers': sshd's and udhcpc's own.
const OWN_PORTS: &[(Proto, u16)] = &[(Proto::Tcp, 22), (Proto::Udp, 68)];
/// The ports are told again this often unchanged, so lodka tries again those it couldn't take.
const PORTS_AGAIN: Duration = Duration::from_secs(10);
/// Where dockerd's proxies (proxy.rs) ask for their ports.
pub const PROXY_SOCK: &str = "/run/lodka/proxy.sock";
/// How long a proxy's port waits for lodka's answer; dockerd gives a proxy 16 s to start.
const BIND_WAIT: Duration = Duration::from_secs(5);
/// The Mac's SSH agent, where Docker Desktop has it: a container that mounts it gets the agent.
pub const AGENT_SOCK: &str = "/run/host-services/ssh-auth.sock";

/// Where lodka's answer to a `bind` goes: the Mac's reason when it can't listen on the port.
type Answer = mpsc::Sender<Option<String>>;

/// The current control connection and what it was last told.
struct Link {
  out: Option<UnixStream>,
  addr: Option<String>,
  docker: bool,
  /// The ports last told, TCP's and UDP's, and when.
  ports: [Option<(Vec<Port>, Instant)>; 2],
  /// The `bind` lines waiting for lodka's answer: an id, the port, where the answer goes.
  asked: Vec<(u64, (Proto, Port), Answer)>,
  idle: Option<bool>,
  /// lodka knows why dockerd refused daemon.json.
  refused: bool,
}

impl Link {
  const fn new(out: Option<UnixStream>) -> Link {
    let (addr, ports, idle) = (None, [None, None], None);
    let (docker, refused) = (false, false);
    Link { out, addr, docker, ports, asked: Vec::new(), idle, refused }
  }

  /// Sends a line to lodka; false when it isn't connected.
  fn send(&mut self, msg: &Ctl) -> bool {
    let Some(out) = self.out.as_mut() else { return false };
    match writeln!(out, "{msg}") {
      Ok(()) => true,
      Err(_) => {
        self.out = None;
        false
      }
    }
  }
}

static LINK: Mutex<Link> = Mutex::new(Link::new(None));
/// Each port published on one of the Mac's addresses, and its container's address, from the
/// port's proxy; kept while dockerd's socket for the port is.
static TARGETS: Mutex<Vec<((Proto, SocketAddr), SocketAddr)>> = Mutex::new(Vec::new());
/// The `bind` lines sent, for each one's id.
static BINDS: AtomicU64 = AtomicU64::new(0);
/// Why the guest last didn't sleep, said once.
static NOT_ASLEEP: Mutex<String> = Mutex::new(String::new());
/// Docker answered since the boot.
static ANSWERED: AtomicBool = AtomicBool::new(false);

/// Whether Docker answered since the boot: a dockerd that exits before is one that can't start.
pub fn docker_answered() -> bool {
  ANSWERED.load(Ordering::Relaxed)
}

pub fn start(agent: Option<UnixListener>) {
  if let Some(x) = agent {
    let run = move || ssh_agent(x);
    if let Err(e) = thread::Builder::new().name("agent".into()).spawn(run) {
      log!("agent: {e}");
    }
  }

  spawn("control", control);
  spawn("report", report);
  spawn("proxies", proxies);
  spawn("docker", || listen(DOCKER_PORT, docker));
  spawn("forward", || listen(FORWARD_PORT, forward));
}

fn spawn(name: &str, f: fn()) {
  if let Err(e) = thread::Builder::new().name(name.into()).spawn(f) {
    log!("{name}: {e}");
  }
}

// MARK: Control

fn control() {
  loop {
    if let Err(e) = sys::vsock_connect(CONTROL_PORT).and_then(serve) {
      log!("control: {e}");
    }

    thread::sleep(Duration::from_millis(500));
  }
}

fn serve(stream: UnixStream) -> io::Result<()> {
  {
    let mut link = LINK.lock().unwrap();
    *link = Link::new(Some(stream.try_clone()?));
    link.send(&Ctl::Hello { version: env!("CARGO_PKG_VERSION").into() });
  }

  for line in BufReader::new(stream).lines() {
    let line = line?;
    match Ctl::parse(&line) {
      Some(Ctl::Time { secs, nanos }) => {
        if sys::set_time(secs, nanos)? {
          log!("clock set from the Mac's");
        }
      }
      Some(Ctl::Key(key)) => {
        std::fs::create_dir_all("/run/lodka")?;
        std::fs::write(AUTHORIZED_KEYS, format!("{key}\n"))?;
      }
      Some(Ctl::Poweroff) => shutdown(false),
      Some(Ctl::Sleep) => sleep(),
      Some(Ctl::Bound { proto, port, error }) => answered(proto, port, error),
      Some(Ctl::Mtu(mtu)) => match sys::set_mtu("eth0", mtu) {
        Ok(true) => log!("eth0's MTU now {mtu}, the Mac's route's"),
        Ok(false) => {}
        Err(e) => log!("eth0's MTU {mtu}: {e}"),
      },
      Some(Ctl::Vpn(routes)) => mac::set_vpn(routes),
      _ => log!("control: unexpected {line:?}"),
    }
  }

  LINK.lock().unwrap().out = None;
  Ok(())
}

fn report() {
  loop {
    tell();
    // Every 10 ms until lodka knows Docker is up: it holds Docker's socket until then, so this is
    // how late `lodka start` sees Docker.
    let told = LINK.lock().unwrap().docker;
    thread::sleep(Duration::from_millis(if told { 1000 } else { 10 }));
  }
}

/// lodka saw the guest idle a while: if it still is, policies counted, it says `sleep` and powers
/// off, telling lodka nothing more; else it says `awake`. Under the link's lock, so a `busy` that
/// crossed lodka's `sleep` is a no too: lodka keeps Docker's socket closed until the answer.
fn sleep() {
  let mut link = LINK.lock().unwrap();
  let why = match link.idle {
    Some(true) => idle::busy(true),
    _ => Some("busy since lodka asked".into()),
  };

  let Some(why) = why else {
    if link.send(&Ctl::Sleep) {
      link.out = None;
      drop(link);
      log!("going to sleep");
      shutdown(false)
    }

    return;
  };

  // lodka forgets the guest's idle: the next report tells it again.
  if link.send(&Ctl::Awake) {
    link.idle = None;
  }

  drop(link);
  let mut said = NOT_ASLEEP.lock().unwrap();
  if *said != why {
    log!("not going to sleep: {why}");
    *said = why;
  }
}

/// Tells lodka what changed: the address, Docker coming up, the ports, whether the guest idles.
fn tell() {
  let addr = sys::ipv4("eth0").map(|x| x.to_string());
  let up = !LINK.lock().unwrap().docker && docker_up();
  if up {
    ANSWERED.store(true, Ordering::Relaxed);
  }

  let idle = idle::busy(false).is_none();
  let mut link = LINK.lock().unwrap();
  if link.out.is_none() {
    return;
  }

  if let Some(x) = &addr
    && addr != link.addr
    && link.send(&Ctl::Addr(x.clone()))
  {
    link.addr = addr;
  }

  // Before `docker`: lodka says why once Docker is up.
  if !link.refused
    && let Some(why) = files::refused()
    && link.send(&Ctl::Refused(why))
  {
    link.refused = true;
  }

  if up && link.send(&Ctl::Docker) {
    link.docker = true;
  }

  // Under the lock `bind` sends with: dockerd listens on a port before it starts its proxy, so
  // a `ports` line after the proxy's `bind` lists the port, and lodka keeps it open.
  for proto in [Proto::Tcp, Proto::Udp] {
    let Some(ports) = published(proto) else { continue };
    let told = link.ports[proto as usize].as_ref();
    let stale = told.is_none_or(|(x, at)| *x != ports || at.elapsed() >= PORTS_AGAIN);
    if stale && link.send(&Ctl::Ports(proto, ports.clone())) {
      link.ports[proto as usize] = Some((ports, Instant::now()));
    }
  }

  if link.idle != Some(idle) && link.send(if idle { &Ctl::Idle } else { &Ctl::Busy }) {
    link.idle = Some(idle);
  }
}

/// The ports lodka listens on: those on every address or the loopback, but the guest's own, and
/// those published on the Mac's addresses; None when the scan fails. Their containers are
/// forgotten as their sockets go, under TARGETS' lock: a proxy tells one after dockerd binds its
/// port, so the next scan sees it.
fn published(proto: Proto) -> Option<Vec<Port>> {
  let mut targets = TARGETS.lock().unwrap();
  let ports = sys::listening_ports(proto).ok()?;
  let at = |x: SocketAddr| Port { ip: Some(x.ip()), num: x.port() };
  targets.retain(|x| x.0.0 != proto || ports.contains(&at(x.0.1)));
  let known = |ip, num| targets.iter().any(|x| x.0 == (proto, SocketAddr::new(ip, num)));
  let wanted = |x: &Port| match x.ip {
    Some(ip) => known(ip, x.num),
    None => !OWN_PORTS.contains(&(proto, x.num)),
  };
  Some(ports.into_iter().filter(wanted).collect())
}

fn docker_up() -> bool {
  let ping = || -> io::Result<bool> {
    let mut s = UnixStream::connect(DOCKER_SOCK)?;
    s.set_read_timeout(Some(Duration::from_secs(1)))?;
    s.write_all(b"GET /_ping HTTP/1.1\r\nHost: docker\r\nConnection: close\r\n\r\n")?;
    let mut rep = Vec::new();
    s.read_to_end(&mut rep)?;
    Ok(rep.starts_with(b"HTTP/1.1 200"))
  };

  ping().unwrap_or(false)
}

// MARK: Proxies

/// Answers dockerd's proxies, each on a thread of its own: a `bind` line in, lodka's `bound`
/// line out.
fn proxies() {
  let _ = fs::remove_file(PROXY_SOCK);
  let l = match fs::create_dir_all("/run/lodka").and_then(|()| UnixListener::bind(PROXY_SOCK)) {
    Ok(x) => x,
    Err(e) => return log!("{PROXY_SOCK}: {e}"),
  };

  for x in l.incoming() {
    let x = match x {
      Ok(x) => x,
      Err(e) => {
        log!("{PROXY_SOCK}: {e}");
        thread::sleep(Duration::from_millis(100));
        continue;
      }
    };

    let run = move || {
      if let Err(e) = proxy(x) {
        log!("{PROXY_SOCK}: {e}");
      }
    };
    // Out of threads, the connection closes as `run` drops: the proxy goes on without lodka.
    if let Err(e) = thread::Builder::new().spawn(run) {
      log!("{PROXY_SOCK}: {e}");
    }
  }
}

/// A proxy's `bind` line; for a port on one of the Mac's addresses, a line with its container's
/// address follows.
fn proxy(x: UnixStream) -> io::Result<()> {
  let mut r = BufReader::new(&x);
  let mut line = String::new();
  r.read_line(&mut line)?;
  let Some(Ctl::Bind(proto, port)) = Ctl::parse(&line) else {
    return Err(io::Error::other(format!("unexpected {line:?}")));
  };

  let mut key = None;
  if let Some(ip) = port.ip {
    line.clear();
    r.read_line(&mut line)?;
    let to = line.trim_end().parse().map_err(|_| io::Error::other(format!("bad {line:?}")))?;
    let at = (proto, SocketAddr::new(ip, port.num));
    let mut targets = TARGETS.lock().unwrap();
    targets.retain(|x| x.0 != at);
    targets.push((at, to));
    key = Some(at);
  }

  let error = bind(proto, port);
  if let Some(at) = key
    && error.is_some()
  {
    TARGETS.lock().unwrap().retain(|x| x.0 != at);
  }

  writeln!(&x, "{}", Ctl::Bound { proto, port, error })
}

/// Asks lodka to listen on a port dockerd publishes, before the container starts: None once it
/// does, or when it isn't connected or doesn't answer within BIND_WAIT (one older than this
/// guest doesn't): the port then reaches the Mac with the next scan, as any other.
fn bind(proto: Proto, port: Port) -> Option<String> {
  let id = BINDS.fetch_add(1, Ordering::Relaxed);
  let (tx, rx) = mpsc::channel();
  {
    let mut link = LINK.lock().unwrap();
    if !link.send(&Ctl::Bind(proto, port)) {
      return None;
    }

    link.asked.push((id, (proto, port), tx));
    // lodka listens on the port whatever the last `ports` line said: the next one goes even
    // unchanged, so a container gone before a scan saw its port doesn't leave it open.
    link.ports[proto as usize] = None;
  }

  let answer = rx.recv_timeout(BIND_WAIT);
  LINK.lock().unwrap().asked.retain(|x| x.0 != id);
  match answer {
    Ok(x) => x,
    Err(RecvTimeoutError::Timeout) => {
      log!("port {port}{}: no answer from lodka in {}s", proto.suffix(), BIND_WAIT.as_secs());
      None
    }
    Err(RecvTimeoutError::Disconnected) => None, // a new control connection
  }
}

/// lodka's answer about a port, for each `bind` of it waiting.
fn answered(proto: Proto, port: Port, error: Option<String>) {
  let link = LINK.lock().unwrap();
  for (_, _, tx) in link.asked.iter().filter(|x| x.1 == (proto, port)) {
    let _ = tx.send(error.clone());
  }
}

// MARK: SSH agent

/// The SSH agent's socket, made before dockerd starts: a container it starts at boot that mounts
/// the path finds it there, where Docker would make a folder. Any user of a container that mounts
/// it may use it, root or not (a devcontainer's `vscode`); its folder is root's.
pub fn agent_socket() -> io::Result<UnixListener> {
  let dir = Path::new(AGENT_SOCK).parent().unwrap_or(Path::new("/"));
  fs::create_dir_all(dir)?;
  fs::set_permissions(dir, fs::Permissions::from_mode(0o755))?;
  let l = UnixListener::bind(AGENT_SOCK)?;
  fs::set_permissions(AGENT_SOCK, fs::Permissions::from_mode(0o777))?;
  Ok(l)
}

/// Joins each connection to the agent's socket to the Mac's agent, which lodka connects to anew
/// each time. One lodka refuses, with no agent on the Mac or its agent gone, closes.
fn ssh_agent(l: UnixListener) {
  for x in l.incoming() {
    let x = match x {
      Ok(x) => x,
      Err(e) => {
        log!("{AGENT_SOCK}: {e}");
        thread::sleep(Duration::from_millis(100));
        continue;
      }
    };

    let run = move || {
      if let Ok(mac) = sys::vsock_connect(AGENT_PORT) {
        let _ = sys::splice(x, mac);
      }
    };
    // Out of threads, the connection closes as `run` drops.
    if let Err(e) = thread::Builder::new().spawn(run) {
      log!("{AGENT_SOCK}: {e}");
    }
  }
}

// MARK: Connections

/// Serves each connection lodka opens on vsock `port` with `join`, on a thread of its own.
fn listen(port: u32, join: fn(UnixStream) -> io::Result<()>) {
  let l = match sys::VsockListener::bind(port) {
    Ok(x) => x,
    Err(e) => return log!("vsock {port}: {e}"),
  };

  loop {
    match l.accept() {
      Ok(x) => {
        let run = move || {
          if let Err(e) = join(x) {
            log!("vsock {port}: {e}");
          }
        };
        // Out of threads, the connection closes as `run` drops.
        if let Err(e) = thread::Builder::new().spawn(run) {
          log!("vsock {port}: {e}");
        }
      }
      Err(e) => {
        log!("vsock {port}: {e}");
        thread::sleep(Duration::from_millis(100));
      }
    }
  }
}

/// Joins a connection to dockerd's socket. One that comes while dockerd doesn't listen, once
/// lodka's gate gives up waiting for it, closes unlogged.
fn docker(x: UnixStream) -> io::Result<()> {
  idle::API.fetch_add(1, Ordering::AcqRel);
  let r = match UnixStream::connect(DOCKER_SOCK) {
    Ok(d) => sys::splice(x, d),
    Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) => {
      Ok(())
    }
    Err(e) => Err(e),
  };

  idle::API.fetch_sub(1, Ordering::AcqRel);
  r
}

/// Joins a connection to the port of the Mac's address its first line names, on the guest's
/// loopback of the same family first: a container that has only `[::]:8080` and another with
/// only `0.0.0.0:8080` each get theirs; one on another of the Mac's addresses, to the container
/// published there. Whatever listens on every address answers there too. UDP's go to udp.rs.
fn forward(mut x: UnixStream) -> io::Result<()> {
  let mut line = Vec::new();
  let mut b = [0u8; 1];
  // A byte at a time: what follows the line is the connection's own data.
  loop {
    x.read_exact(&mut b)?;
    if b[0] == b'\n' {
      break;
    }

    if line.len() == FORWARD_LINE_MAX {
      return Err(io::Error::other("forward: the address line is too long"));
    }

    line.push(b[0]);
  }

  let (proto, addr) = std::str::from_utf8(&line)
    .ok()
    .and_then(lodka_proto::parse_forward)
    .ok_or_else(|| io::Error::other(format!("forward: bad address {line:?}")))?;
  let target = match sys::forwarded(addr.ip()) {
    true => None,
    false => {
      let targets = TARGETS.lock().unwrap();
      let to = targets.iter().find(|x| x.0 == (proto, addr)).map(|x| x.1);
      Some(to.ok_or_else(|| io::Error::other(format!("forward: nothing published at {addr}")))?)
    }
  };

  if proto == Proto::Udp {
    return udp::serve(x, addr, target);
  }

  let port = addr.port();
  let (v4, v6) =
    (SocketAddr::from((Ipv4Addr::LOCALHOST, port)), (Ipv6Addr::LOCALHOST, port).into());
  let to = match target {
    Some(x) => vec![x],
    None if addr.is_ipv6() => vec![v6, v4],
    None => vec![v4, v6],
  };

  let tcp = TcpStream::connect(&to[..])?;
  tcp.set_nodelay(true)?;
  // As the vsock streams: a UnixStream only reads, writes and shuts down its descriptor.
  sys::splice(x, UnixStream::from(OwnedFd::from(tcp)))
}

#[cfg(test)]
mod tests {
  use super::*;

  /// The tests that set LINK, one at a time.
  static SERIAL: Mutex<()> = Mutex::new(());

  #[test]
  fn a_proxy_waits_for_lodka() {
    let _serial = SERIAL.lock().unwrap();
    let (guest, mac) = UnixStream::pair().unwrap();
    *LINK.lock().unwrap() = Link::new(Some(guest));
    LINK.lock().unwrap().ports =
      [Some((Vec::new(), Instant::now())), Some((vec![53.into()], Instant::now()))];
    let (proxy_end, ours) = UnixStream::pair().unwrap();
    let served = thread::spawn(move || proxy(ours));
    writeln!(&proxy_end, "{}", Ctl::Bind(Proto::Tcp, 8080.into())).unwrap();

    // lodka gets the port and answers; another port's answer isn't this one's, nor UDP's.
    let mut line = String::new();
    BufReader::new(&mac).read_line(&mut line).unwrap();
    assert_eq!(Ctl::parse(&line), Some(Ctl::Bind(Proto::Tcp, 8080.into())));
    answered(Proto::Tcp, 80.into(), None);
    answered(Proto::Udp, 8080.into(), None);
    let e = Some("the Mac's 127.0.0.1:8080: Address in use".into());
    answered(Proto::Tcp, 8080.into(), e);
    served.join().unwrap().unwrap();

    let mut line = String::new();
    BufReader::new(&proxy_end).read_line(&mut line).unwrap();
    let error = Some("the Mac's 127.0.0.1:8080: Address in use".into());
    assert_eq!(Ctl::parse(&line), Some(Ctl::Bound { proto: Proto::Tcp, port: 8080.into(), error }));
    assert!(LINK.lock().unwrap().asked.is_empty());

    let link = LINK.lock().unwrap();
    assert!(link.ports[0].is_none() && link.ports[1].is_some(), "TCP's ports told again");
    drop(link);

    // Not connected: the proxy goes on without lodka.
    *LINK.lock().unwrap() = Link::new(None);
    assert_eq!(bind(Proto::Udp, 53.into()), None);
  }

  #[test]
  fn a_port_on_the_macs_address_goes_to_its_container() {
    let _serial = SERIAL.lock().unwrap();
    let ask = |at: &str, to: &str| {
      let (proxy_end, ours) = UnixStream::pair().unwrap();
      let served = thread::spawn(move || proxy(ours));
      writeln!(&proxy_end, "{}\n{to}", Ctl::Bind(Proto::Udp, at.parse().unwrap())).unwrap();
      served.join().unwrap().unwrap();
    };

    // Not connected: the container is kept for the port, the newest one's.
    *LINK.lock().unwrap() = Link::new(None);
    ask("192.168.1.20:5353", "172.17.0.2:53");
    ask("192.168.1.20:5353", "172.17.0.3:53");
    let at: SocketAddr = "192.168.1.20:5353".parse().unwrap();
    let to: SocketAddr = "172.17.0.3:53".parse().unwrap();
    assert_eq!(*TARGETS.lock().unwrap(), [((Proto::Udp, at), to)]);

    // Refused: forgotten. Gone from the guest's sockets: forgotten by the next scan.
    let (guest, mac) = UnixStream::pair().unwrap();
    *LINK.lock().unwrap() = Link::new(Some(guest));
    let (proxy_end, ours) = UnixStream::pair().unwrap();
    let served = thread::spawn(move || proxy(ours));
    let bind = Ctl::Bind(Proto::Tcp, "192.168.1.30:80".parse().unwrap());
    writeln!(&proxy_end, "{bind}\n172.17.0.4:80").unwrap();

    let mut line = String::new();
    BufReader::new(&mac).read_line(&mut line).unwrap();
    assert_eq!(Ctl::parse(&line), Some(bind));
    let port = "192.168.1.30:80".parse().unwrap();
    answered(
      Proto::Tcp,
      port,
      Some("the Mac's 192.168.1.30:80: the Mac has no such address".into()),
    );
    served.join().unwrap().unwrap();
    assert_eq!(TARGETS.lock().unwrap().len(), 1);
    assert!(!published(Proto::Udp).unwrap().iter().any(|x| x.ip.is_some()));
    assert!(TARGETS.lock().unwrap().is_empty());
  }
}
