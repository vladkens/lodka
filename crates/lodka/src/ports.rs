// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! The guest's TCP ports on the Mac's localhost: what a container publishes on 8080 answers at
//! localhost:8080. The guest asks for each port Docker publishes before the container starts,
//! and reports the ports it listens on; each gets a listener on 127.0.0.1 and ::1 whose
//! connections go into the guest over vsock, not to its address on the shared network: macOS
//! lets a process reach that address only with the Local Network permission.
//! A port below 1024 listens on every address instead, for the Mac's own connections only: macOS
//! lets a process that isn't root take such a port only on every address (since 10.14).
//! With the Mac's firewall on, macOS then asks whether lodka may take connections from the
//! network; the loopback works whatever the answer.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Duration;
use std::{io, thread};

/// Opens a stream to the guest's TCP port for a connection to this address on the Mac.
pub type Dial = Arc<dyn Fn(SocketAddr) -> io::Result<UnixStream> + Send + Sync>;

/// How often a relay looks again at the Unix socket it reads: under load, macOS now and then
/// doesn't wake a blocked reader when the other end writes or shuts down.
const RECHECK: Duration = Duration::from_millis(250);

/// How long a listener waits after it fails to take a connection: out of files, it would spin.
pub const ACCEPT_AGAIN: Duration = Duration::from_millis(100);

/// How long the check for a server on the Mac waits for it to answer: on the loopback a port
/// nothing listens on refuses at once.
const PROBE_WAIT: Duration = Duration::from_millis(500);

/// How long closing a port waits for its listener to close.
const STOP_WAIT: Duration = Duration::from_secs(1);

/// Where each port listens on the Mac.
const LOCAL: [IpAddr; 2] = [IpAddr::V4(Ipv4Addr::LOCALHOST), IpAddr::V6(Ipv6Addr::LOCALHOST)];

pub struct Ports {
  dial: Dial,
  /// Each port's listeners, one for each address of LOCAL the Mac has.
  open: HashMap<u16, Vec<Fwd>>,
  /// Those that couldn't be listened on, logged once.
  failed: HashSet<u16>,
}

impl Ports {
  pub fn new(dial: Dial) -> Ports {
    Ports { dial, open: HashMap::new(), failed: HashSet::new() }
  }

  /// The ports the guest listens on now. The guest tells them again every few seconds, so a port
  /// taken on the Mac gets its listeners once it is free.
  pub fn update(&mut self, ports: &[u16]) {
    self.open.retain(|x, _| ports.contains(x));
    self.failed.retain(|x| ports.contains(x));
    for &port in ports {
      if self.open.contains_key(&port) {
        continue;
      }

      if let Err(e) = self.add(port)
        && self.failed.insert(port)
      {
        eprintln!("lodka: port {e}");
      }
    }
  }

  /// A port Docker publishes, asked for before the container starts: listened on once this
  /// returns, or the reason it can't be, which fails the container's start, as on Docker Desktop.
  pub fn bind(&mut self, port: u16) -> Result<(), String> {
    if self.open.contains_key(&port) {
      return Ok(());
    }

    self.add(port).map_err(|e| {
      eprintln!("lodka: port {e}");
      self.failed.insert(port);
      format!("the Mac's {e}")
    })
  }

  /// Listens on the port at every address of LOCAL or at none: with one of them taken, localhost
  /// would reach the Mac's server on one and the guest's port on the other. The listeners are
  /// all bound before any is served, so a refused one leaves nothing open.
  fn add(&mut self, port: u16) -> io::Result<()> {
    let addrs = LOCAL.map(|ip| SocketAddr::new(ip, port));
    if let Some(addr) = addrs.into_iter().find(|&x| answers(x)) {
      let e = io::Error::from_raw_os_error(libc::EADDRINUSE);
      return Err(io::Error::new(e.kind(), format!("{addr}: {e}")));
    }

    let mut bound = Vec::new();
    for addr in addrs {
      match listen(addr) {
        Ok(x) => bound.push((x, addr)),
        Err(e) if e.kind() == io::ErrorKind::AddrNotAvailable => {} // a Mac without IPv6
        Err(e) => return Err(io::Error::new(e.kind(), format!("{addr}: {e}"))),
      }
    }

    let fwds = bound.into_iter().map(|(l, addr)| Fwd::start(l, addr, &self.dial));
    let fwds = fwds.collect::<io::Result<Vec<_>>>()?;
    self.failed.remove(&port);
    self.open.insert(port, fwds);
    Ok(())
  }
}

/// One address's listener; dropping it closes it.
struct Fwd {
  stop: Arc<AtomicBool>,
  addr: SocketAddr,
  /// Ends as the thread in `accept`, which owns the listener, returns.
  done: Receiver<()>,
}

impl Fwd {
  fn start(l: TcpListener, addr: SocketAddr, dial: &Dial) -> io::Result<Fwd> {
    let stop = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel();
    let (dial, s) = (dial.clone(), stop.clone());
    let name = format!("port-{}", addr.port());
    thread::Builder::new().name(name.clone()).spawn(move || serve(rx, addr, &dial))?;
    // Should this one fail, `serve` ends as `tx` drops.
    let (done_tx, done) = mpsc::channel();
    let run = move || {
      accept(l, addr, &tx, &s);
      drop(done_tx);
    };
    thread::Builder::new().name(name).spawn(run)?;
    Ok(Fwd { stop, addr, done })
  }
}

impl Drop for Fwd {
  /// Returns with the listener closed: a container replaced on its port has its proxy ask for
  /// the port again at once, and the old listener in the way failed its start.
  fn drop(&mut self) {
    self.stop.store(true, Ordering::Release);
    // Woken, `accept` sees `stop` and returns, which closes the listener. The wait ends: the
    // wake-up can reach another listener on the port, as a root server's on 127.0.0.1 below
    // 1024 where lodka listens on every address.
    if TcpStream::connect(self.addr).is_ok() {
      let _ = self.done.recv_timeout(STOP_WAIT);
    }
  }
}

/// A listener for `addr`, a loopback address, or for every address of its family where macOS
/// refuses a port below 1024 on the loopback: `accept` then drops what doesn't come from the Mac.
fn listen(addr: SocketAddr) -> io::Result<TcpListener> {
  match TcpListener::bind(addr) {
    Err(e) if e.kind() == io::ErrorKind::PermissionDenied && addr.port() < 1024 => {
      let any =
        if addr.is_ipv4() { Ipv4Addr::UNSPECIFIED.into() } else { Ipv6Addr::UNSPECIFIED.into() };
      TcpListener::bind(SocketAddr::new(any, addr.port()))
    }
    x => x,
  }
}

/// Whether a server on the Mac answers at this address, asked before lodka listens: with
/// SO_REUSEADDR, which a port's rebind past its TIME_WAIT needs, macOS lets 127.0.0.1 be bound
/// beside a server on every address, and every address below 1024 beside one on 127.0.0.1.
fn answers(addr: SocketAddr) -> bool {
  match TcpStream::connect_timeout(&addr, PROBE_WAIT) {
    Ok(_) => true,
    Err(e) => e.kind() == io::ErrorKind::TimedOut, // a listener whose queue is full
  }
}

/// Whether a connection comes from the Mac itself: an IPv6 listener sees 127.0.0.1 as
/// ::ffff:127.0.0.1.
fn from_mac(peer: SocketAddr) -> bool {
  peer.ip().to_canonical().is_loopback()
}

/// Takes the listener's connections for `serve` as fast as they come: macOS queues at most 128
/// that a listener hasn't taken (kern.ipc.somaxconn) and resets some past that, and a burst comes
/// faster than threads are made.
fn accept(l: TcpListener, addr: SocketAddr, to: &Sender<TcpStream>, stop: &AtomicBool) {
  for x in l.incoming() {
    if stop.load(Ordering::Acquire) {
      return;
    }

    let x = match x {
      Ok(x) => x,
      Err(e) if e.kind() == io::ErrorKind::ConnectionAborted => continue,
      // Out of files: macOS closes the connection it couldn't take; a pause, not a spin.
      Err(e) => {
        eprintln!("lodka: port {addr}: {e}");
        thread::sleep(ACCEPT_AGAIN);
        continue;
      }
    };

    // Only a listener on every address gets others than the Mac's: they close as they drop.
    if x.peer_addr().is_ok_and(from_mac) {
      let _ = to.send(x);
    }
  }
}

/// Joins each connection to the guest's port on a thread of its own.
fn serve(rx: Receiver<TcpStream>, addr: SocketAddr, dial: &Dial) {
  for x in rx {
    let dial = dial.clone();
    let run = move || {
      if let Err(e) = dial(addr).and_then(|y| relay(x, y)) {
        eprintln!("lodka: port {addr}: {e}");
      }
    };
    // Out of threads, the connection closes as `run` drops.
    if let Err(e) = thread::Builder::new().spawn(run) {
      eprintln!("lodka: port {addr}: {e}");
    }
  }
}

/// Copies between the two connections both ways until both are done.
pub(crate) fn relay(a: TcpStream, b: UnixStream) -> io::Result<()> {
  let _ = a.set_nodelay(true);
  let _ = b.set_read_timeout(Some(RECHECK));
  let (a2, b2) = (a.try_clone()?, b.try_clone()?);
  let one = thread::Builder::new().spawn(move || {
    let _ = copy(&mut &a, &mut &b2);
    let _ = b2.shutdown(Shutdown::Write);
  })?;

  let _ = copy(&mut &b, &mut &a2);
  let _ = a2.shutdown(Shutdown::Write);
  let _ = one.join();
  Ok(())
}

/// A Unix stream read as `relay` reads it, looking again every RECHECK; a read that gets nothing
/// for `wait` fails with TimedOut.
pub(crate) struct Patient {
  pub s: UnixStream,
  pub wait: Option<Duration>,
}

impl Patient {
  pub fn new(s: UnixStream, wait: Option<Duration>) -> io::Result<Patient> {
    s.set_read_timeout(Some(RECHECK))?;
    Ok(Patient { s, wait })
  }
}

impl Read for Patient {
  fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
    let t0 = std::time::Instant::now();
    loop {
      match self.s.read(buf) {
        Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => {
          if self.wait.is_some_and(|x| t0.elapsed() > x) {
            return Err(io::Error::from(io::ErrorKind::TimedOut));
          }
        }
        x => return x,
      }
    }
  }
}

/// io::copy with a buffer of 256 KiB, not 8: a fast stream moves in fewer calls.
fn copy(from: &mut impl Read, to: &mut impl Write) -> io::Result<()> {
  let mut buf = vec![0u8; 256 * 1024];
  loop {
    match from.read(&mut buf) {
      Ok(0) => return Ok(()),
      Ok(n) => to.write_all(&buf[..n])?,
      Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
      Err(e) if e.kind() == io::ErrorKind::WouldBlock => {} // RECHECK's timeout
      Err(e) => return Err(e),
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn forwards_and_closes() {
    let _lock = crate::tests::binding();
    // The guest's side: echoes four bytes.
    let free = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let dial: Dial = Arc::new(move |addr| {
      assert_eq!(addr, SocketAddr::from((Ipv4Addr::LOCALHOST, free)));
      let (a, mut b) = UnixStream::pair()?;
      thread::spawn(move || {
        let mut buf = [0u8; 4];
        b.read_exact(&mut buf).unwrap();
        b.write_all(&buf).unwrap();
      });

      Ok(a)
    });

    let mut ports = Ports::new(dial);
    ports.update(&[free]);
    let mut c = TcpStream::connect(("127.0.0.1", free)).unwrap();
    c.write_all(b"ping").unwrap();
    let mut buf = [0u8; 4];
    c.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"ping");

    ports.update(&[]);
    assert!(TcpListener::bind(("127.0.0.1", free)).is_ok());
  }

  #[test]
  fn forwards_many_at_once() {
    let _lock = crate::tests::binding();
    // As a load test: 500 connections open at once, each answered with what it sent.
    lodka_vmm::raise_nofile();
    let free = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let dial: Dial = Arc::new(|_| {
      let (a, mut b) = UnixStream::pair()?;
      thread::spawn(move || {
        let mut buf = [0u8; 4];
        b.read_exact(&mut buf).unwrap();
        b.write_all(&buf).unwrap();
      });

      Ok(a)
    });

    let mut ports = Ports::new(dial);
    ports.update(&[free]);
    let mut all: Vec<TcpStream> = (0..500u32)
      .map(|i| {
        let mut c = TcpStream::connect(("127.0.0.1", free)).unwrap();
        c.write_all(&i.to_le_bytes()).unwrap();
        c
      })
      .collect();
    for (i, c) in all.iter_mut().enumerate() {
      let mut buf = [0u8; 4];
      c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
      c.read_exact(&mut buf).unwrap();
      assert_eq!(u32::from_le_bytes(buf), i as u32);
    }
  }

  #[test]
  fn forwards_a_low_port() {
    let _lock = crate::tests::binding();
    // A port below 1024 free on every address: macOS refuses it on 127.0.0.1 to all but root, so
    // the loopback is checked by connecting. std binds with SO_REUSEADDR, which takes 0.0.0.0
    // while a program holds 127.0.0.1 (a CI runner had 900).
    let taken = |p| LOCAL.iter().any(|&ip| TcpStream::connect((ip, p)).is_ok());
    let free = |p| TcpListener::bind((Ipv4Addr::UNSPECIFIED, p)).is_ok() && !taken(p);
    let port = (900..1024).find(|&p| free(p)).unwrap();
    let dial: Dial = Arc::new(|_| {
      let (a, mut b) = UnixStream::pair()?;
      thread::spawn(move || b.write_all(b"hi").unwrap());
      Ok(a)
    });

    let mut ports = Ports::new(dial);
    ports.update(&[port]);
    assert!(ports.failed.is_empty(), "{:?}", ports.failed);
    for ip in LOCAL {
      let mut buf = [0u8; 2];
      TcpStream::connect((ip, port)).unwrap().read_exact(&mut buf).unwrap();
      assert_eq!(&buf, b"hi");
    }

    // From the Mac's own network address, as another machine connects: nothing from the guest.
    // A firewall may hold the connection instead, which gives nothing too.
    let wait = Duration::from_secs(2);
    let lan = std::net::UdpSocket::bind("0.0.0.0:0").and_then(|x| {
      x.connect("192.0.2.1:9")?;
      x.local_addr()
    });
    if let Ok(lan) = lan
      && let Ok(mut x) = TcpStream::connect_timeout(&SocketAddr::new(lan.ip(), port), wait)
    {
      let mut buf = Vec::new();
      x.set_read_timeout(Some(wait)).unwrap();
      let _ = x.read_to_end(&mut buf);
      assert!(buf.is_empty(), "{lan}: {buf:?}");
    }
  }

  #[test]
  fn only_the_mac_connects() {
    let _lock = crate::tests::binding();
    for (peer, want) in [
      ("127.0.0.1:5000", true),
      ("[::1]:5000", true),
      ("[::ffff:127.0.0.1]:5000", true),
      ("192.168.1.20:5000", false),
      ("[::ffff:192.168.1.20]:5000", false),
      ("[fe80::1]:5000", false),
    ] {
      assert_eq!(from_mac(peer.parse().unwrap()), want, "{peer}");
    }
  }

  #[test]
  fn retries_a_taken_port() {
    let _lock = crate::tests::binding();
    // Taken on ::1: 127.0.0.1 stays closed too, then both open once it is free.
    let dial: Dial = Arc::new(|_| Ok(UnixStream::pair()?.0));
    let taken = TcpListener::bind("[::1]:0").unwrap();
    let port = taken.local_addr().unwrap().port();
    let mut ports = Ports::new(dial);
    ports.update(&[port]);
    assert!(ports.open.is_empty());
    assert!(TcpStream::connect(("127.0.0.1", port)).is_err());

    drop(taken);
    ports.update(&[port]);
    assert_eq!(ports.open[&port].len(), 2);
    assert!(ports.failed.is_empty());
  }

  #[test]
  fn rebinds_a_port_just_closed() {
    let _lock = crate::tests::binding();
    // A container replaced on its port: the guest's scan drops the port, then the new
    // container's proxy asks for it at once.
    let dial: Dial = Arc::new(|_| Ok(UnixStream::pair()?.0));
    let mut ports = Ports::new(dial);
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    for _ in 0..100 {
      assert_eq!(ports.bind(port), Ok(()));
      ports.update(&[]);
    }
  }

  #[test]
  fn stops_whatever_the_wake_up_reaches() {
    let _lock = crate::tests::binding();
    // The wake-up reaches another listener, which never lets `accept` know: closing returns.
    let dial: Dial = Arc::new(|_| Ok(UnixStream::pair()?.0));
    let other = TcpListener::bind("127.0.0.1:0").unwrap();
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let fwd = Fwd::start(l, other.local_addr().unwrap(), &dial).unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
      drop(fwd);
      tx.send(()).unwrap();
    });
    assert!(rx.recv_timeout(Duration::from_secs(5)).is_ok());
  }

  #[test]
  fn refuses_a_port_the_mac_serves_everywhere() {
    let _lock = crate::tests::binding();
    // A server on every address (`python3 -m http.server`, node's `listen(8080)`): macOS lets
    // 127.0.0.1 and ::1 be bound beside it, which would take localhost from it.
    let dial: Dial = Arc::new(|_| Ok(UnixStream::pair()?.0));
    let mut ports = Ports::new(dial);
    for any in ["0.0.0.0:0", "[::]:0"] {
      let server = TcpListener::bind(any).unwrap();
      let port = server.local_addr().unwrap().port();
      let e = ports.bind(port).unwrap_err();
      assert!(e.starts_with("the Mac's ") && e.contains("Address already in use"), "{e}");
      assert!(!ports.open.contains_key(&port), "{any}");
    }
  }

  #[test]
  fn binds_a_published_port() {
    let _lock = crate::tests::binding();
    let dial: Dial = Arc::new(|_| Ok(UnixStream::pair()?.0));
    let mut ports = Ports::new(dial);
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    assert_eq!(ports.bind(port), Ok(()));
    for ip in LOCAL {
      assert!(TcpStream::connect((ip, port)).is_ok(), "{ip}");
    }

    // Asked again, by dockerd's proxy for the other family: the same listeners.
    assert_eq!(ports.bind(port), Ok(()));
    ports.update(&[port]);
    assert_eq!(ports.open[&port].len(), 2);

    // Taken on 127.0.0.1, as by a server on the Mac: refused, and ::1 not taken either.
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port();
    let e = ports.bind(port).unwrap_err();
    assert!(e.starts_with(&format!("the Mac's 127.0.0.1:{port}: ")), "{e}");
    assert!(TcpStream::connect(("::1", port)).is_err());
    assert!(!ports.open.contains_key(&port));
  }
}
