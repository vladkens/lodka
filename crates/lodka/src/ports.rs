// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! The guest's TCP and UDP ports on the Mac's localhost: what a container publishes on 8080
//! answers at localhost:8080. The guest asks for each port Docker publishes before the container
//! starts, and reports the ports it listens on; each gets a listener on 127.0.0.1 and ::1 whose
//! traffic goes into the guest over vsock, not to its address on the shared network: macOS lets a
//! process reach that address only with the Local Network permission. A TCP connection gets a
//! stream of its own; a UDP port's datagrams share one, each with its client's address, and the
//! guest keeps a flow for each client.
//! A port below 1024 listens on every address instead, for the Mac's own traffic only: macOS
//! lets a process that isn't root take such a port only on every address (since 10.14).
//! With the Mac's firewall on, macOS then asks whether lodka may take connections from the
//! network; the loopback works whatever the answer.
//! A port published on one of the Mac's own addresses (`-p 192.168.1.20:8080:80`) listens on
//! that address alone, for the network too, as on Docker Desktop; on one the Mac hasn't, or
//! below 1024, which only root may take on one address, it fails the container's start.
//! The other way, a container's connection to the Mac's address (`host.docker.internal`) comes
//! out of the guest over vsock and goes to the Mac's localhost (`reach`).

use std::collections::{HashMap, HashSet};
use std::io::{self, BufReader, Read, Write};
use std::net::{
  IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream, UdpSocket,
};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use lodka_proto::{DATAGRAM_HDR, DATAGRAM_MAX, Port, Proto};

/// Opens a stream to the guest's port for a connection to this address on the Mac, or for a UDP
/// port's datagrams there.
pub type Dial = Arc<dyn Fn(Proto, SocketAddr) -> io::Result<UnixStream> + Send + Sync>;

/// How often a relay looks again at the Unix socket it reads: under load, macOS now and then
/// doesn't wake a blocked reader when the other end writes or shuts down. A UDP port's listener
/// looks at whether it is closed as often.
const RECHECK: Duration = Duration::from_millis(250);

/// How long a listener waits after it fails to take a connection: out of files, it would spin.
pub const ACCEPT_AGAIN: Duration = Duration::from_millis(100);

/// How long the check for a server on the Mac waits for it to answer: on the loopback a port
/// nothing listens on refuses at once.
const PROBE_WAIT: Duration = Duration::from_millis(500);

/// How long closing a port waits for its listener to close.
const STOP_WAIT: Duration = Duration::from_secs(1);

/// What a UDP port's socket may send at once: macOS's default is 9216 bytes
/// (net.inet.udp.maxdgram), and a longer reply would fail.
const UDP_SNDBUF: libc::c_int = 128 << 10;

/// How long lodka tries to connect to a VPN's address for the guest, as Kiri does.
const VPN_WAIT: Duration = Duration::from_secs(10);
/// Where each port listens on the Mac.
const LOCAL: [IpAddr; 2] = [IpAddr::V4(Ipv4Addr::LOCALHOST), IpAddr::V6(Ipv6Addr::LOCALHOST)];

pub struct Ports {
  dial: Dial,
  /// Each port's listeners, one for each address of LOCAL the Mac has, or one on its own address.
  open: HashMap<(Proto, Port), Vec<Fwd>>,
  /// Those that couldn't be listened on, logged once.
  failed: HashSet<(Proto, Port)>,
}

impl Ports {
  pub fn new(dial: Dial) -> Ports {
    Ports { dial, open: HashMap::new(), failed: HashSet::new() }
  }

  /// The ports of a protocol the guest listens on now. The guest tells them again every few
  /// seconds, so a port taken on the Mac gets its listeners once it is free.
  pub fn update(&mut self, proto: Proto, ports: &[Port]) {
    let keep = |x: &(Proto, Port)| x.0 != proto || ports.contains(&x.1);
    self.open.retain(|x, _| keep(x));
    self.failed.retain(keep);
    for &port in ports {
      if self.open.contains_key(&(proto, port)) {
        continue;
      }

      if let Err(e) = self.add(proto, port)
        && self.failed.insert((proto, port))
      {
        eprintln!("lodka: port {e}");
      }
    }
  }

  /// A port Docker publishes, asked for before the container starts: listened on once this
  /// returns, or the reason it can't be, which fails the container's start, as on Docker Desktop.
  pub fn bind(&mut self, proto: Proto, port: Port) -> Result<(), String> {
    if self.open.contains_key(&(proto, port)) {
      return Ok(());
    }

    self.add(proto, port).map_err(|e| {
      eprintln!("lodka: port {e}");
      self.failed.insert((proto, port));
      format!("the Mac's {e}")
    })
  }

  /// Listens on the port at every address of LOCAL or at none: with one of them taken, localhost
  /// would reach the Mac's server on one and the guest's port on the other. The listeners are
  /// all bound before any is served, so a refused one leaves nothing open.
  fn add(&mut self, proto: Proto, port: Port) -> io::Result<()> {
    let addrs = match port.ip {
      Some(ip) => vec![SocketAddr::new(ip, port.num)],
      None => LOCAL.map(|ip| SocketAddr::new(ip, port.num)).to_vec(),
    };

    // Before the check below, which would reach another machine at an address the Mac hasn't.
    if let Some(ip) = port.ip
      && UdpSocket::bind((ip, 0)).is_err_and(|e| e.kind() == io::ErrorKind::AddrNotAvailable)
    {
      let e = format!("{}{}: the Mac has no such address", addrs[0], proto.suffix());
      return Err(io::Error::new(io::ErrorKind::AddrNotAvailable, e));
    }

    // UDP's bind fails by itself beside a socket of the Mac's, on every address too.
    if proto == Proto::Tcp
      && let Some(&addr) = addrs.iter().find(|&&x| answers(x))
    {
      let e = io::Error::from_raw_os_error(libc::EADDRINUSE);
      return Err(io::Error::new(e.kind(), format!("{addr}: {e}")));
    }

    let mut bound = Vec::new();
    for &addr in &addrs {
      match listen(proto, addr, port.ip.is_none()) {
        Ok(x) => bound.push((x, addr)),
        Err(e) if e.kind() == io::ErrorKind::AddrNotAvailable && port.ip.is_none() => {} // no IPv6
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied && port.ip.is_some() => {
          let why =
            format!("{addr}{}: below 1024 only root may listen on one address", proto.suffix());
          return Err(io::Error::new(e.kind(), why));
        }
        Err(e) => return Err(io::Error::new(e.kind(), format!("{addr}{}: {e}", proto.suffix()))),
      }
    }

    let fwds = bound.into_iter().map(|(l, addr)| Fwd::start(l, addr, &self.dial));
    let fwds = fwds.collect::<io::Result<Vec<_>>>()?;
    self.failed.remove(&(proto, port));
    self.open.insert((proto, port), fwds);
    Ok(())
  }
}

/// A port's socket on one address.
enum Sock {
  Tcp(TcpListener),
  Udp(UdpSocket),
}

/// One address's listener; dropping it closes it.
struct Fwd {
  stop: Arc<AtomicBool>,
  addr: SocketAddr,
  proto: Proto,
  /// Ends as the thread that owns the socket returns.
  done: Receiver<()>,
}

impl Fwd {
  fn start(l: Sock, addr: SocketAddr, dial: &Dial) -> io::Result<Fwd> {
    let stop = Arc::new(AtomicBool::new(false));
    let (dial, s) = (dial.clone(), stop.clone());
    let name = format!("port-{}", addr.port());
    let (proto, run): (Proto, Box<dyn FnOnce() + Send>) = match l {
      Sock::Tcp(l) => {
        let (tx, rx) = mpsc::channel();
        thread::Builder::new().name(name.clone()).spawn(move || serve(rx, addr, &dial))?;
        // Should the other thread fail, `serve` ends as `tx` drops.
        (Proto::Tcp, Box::new(move || accept(l, addr, &tx, &s)))
      }
      Sock::Udp(l) => (Proto::Udp, Box::new(move || datagrams(&l, addr, &dial, &s))),
    };

    let (done_tx, done) = mpsc::channel();
    let run = move || {
      run();
      drop(done_tx);
    };
    thread::Builder::new().name(name).spawn(run)?;
    Ok(Fwd { stop, addr, proto, done })
  }
}

impl Drop for Fwd {
  /// Returns with the listener closed: a container replaced on its port has its proxy ask for
  /// the port again at once, and the old listener in the way failed its start.
  fn drop(&mut self) {
    self.stop.store(true, Ordering::Release);
    // Woken, the thread sees `stop` and returns, which closes the socket. The wait ends: the
    // wake-up can reach another socket on the port, as a root server's on 127.0.0.1 below 1024
    // where lodka listens on every address.
    let woken = match self.proto {
      Proto::Tcp => TcpStream::connect(self.addr).is_ok(),
      Proto::Udp => UdpSocket::bind(SocketAddr::new(self.addr.ip(), 0))
        .and_then(|x| x.send_to(&[], self.addr))
        .is_ok(),
    };

    if woken {
      let _ = self.done.recv_timeout(STOP_WAIT);
    }
  }
}

/// A socket on `addr`, or for the Mac's localhost (`local`) on every address of its family where
/// macOS refuses a port below 1024 on the loopback: the port then drops what doesn't come from
/// the Mac.
fn listen(proto: Proto, addr: SocketAddr, local: bool) -> io::Result<Sock> {
  let bind = |addr| match proto {
    Proto::Tcp => TcpListener::bind(addr).map(Sock::Tcp),
    Proto::Udp => udp_bind(addr).map(Sock::Udp),
  };

  match bind(addr) {
    Err(e) if e.kind() == io::ErrorKind::PermissionDenied && addr.port() < 1024 && local => {
      let any =
        if addr.is_ipv4() { Ipv4Addr::UNSPECIFIED.into() } else { Ipv6Addr::UNSPECIFIED.into() };
      bind(SocketAddr::new(any, addr.port()))
    }
    x => x,
  }
}

/// A UDP port's socket, which sends replies up to UDP's longest. Bound without SO_REUSEADDR, as
/// std binds a UDP socket: the bind fails beside any socket of the Mac's on the port.
fn udp_bind(addr: SocketAddr) -> io::Result<UdpSocket> {
  let x = UdpSocket::bind(addr)?;
  let (size, len) = (UDP_SNDBUF, size_of::<libc::c_int>() as libc::socklen_t);
  // SAFETY: setsockopt reads one c_int.
  let rc = unsafe {
    libc::setsockopt(
      x.as_raw_fd(),
      libc::SOL_SOCKET,
      libc::SO_SNDBUF,
      (&raw const size).cast(),
      len,
    )
  };
  if rc != 0 {
    return Err(io::Error::last_os_error());
  }

  Ok(x)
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

/// Whether a connection or datagram comes from the Mac itself: an IPv6 socket sees 127.0.0.1 as
/// ::ffff:127.0.0.1.
fn from_mac(peer: SocketAddr) -> bool {
  peer.ip().to_canonical().is_loopback()
}

/// Takes the listener's connections for `serve` as fast as they come: macOS queues at most 128
/// that a listener hasn't taken (kern.ipc.somaxconn) and resets some past that, and a burst comes
/// faster than threads are made.
fn accept(l: TcpListener, addr: SocketAddr, to: &Sender<TcpStream>, stop: &AtomicBool) {
  let any = l.local_addr().is_ok_and(|x| x.ip().is_unspecified());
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

    // A listener on every address takes the Mac's own alone: the others close as they drop.
    if !any || x.peer_addr().is_ok_and(from_mac) {
      let _ = to.send(x);
    }
  }
}

/// Joins each connection to the guest's port on a thread of its own.
fn serve(rx: Receiver<TcpStream>, addr: SocketAddr, dial: &Dial) {
  for x in rx {
    let dial = dial.clone();
    let run = move || {
      if let Err(e) = dial(Proto::Tcp, addr).and_then(|y| relay(x, y)) {
        eprintln!("lodka: port {addr}: {e}");
      }
    };
    // Out of threads, the connection closes as `run` drops.
    if let Err(e) = thread::Builder::new().spawn(run) {
      eprintln!("lodka: port {addr}: {e}");
    }
  }
}

/// A connection from the guest to the Mac's localhost: its first line names the port, which
/// lodka connects to on 127.0.0.1, else on ::1 (Node's `localhost`), or an address and port, one
/// `vpn` says is a VPN's; it answers a line, empty once it did, else why not; then joins the two.
pub fn reach(mut x: UnixStream, vpn: impl Fn(Ipv4Addr) -> bool) -> io::Result<()> {
  let mut line = Vec::new();
  let mut b = [0u8; 1];
  // A byte at a time: what follows the line is the connection's own data.
  loop {
    x.read_exact(&mut b)?;
    if b[0] == b'\n' {
      break;
    }

    if line.len() == "255.255.255.255:65535".len() {
      return Err(io::Error::other("the port line is too long"));
    }

    line.push(b[0]);
  }

  let port: Port = std::str::from_utf8(&line)
    .ok()
    .and_then(|x| x.parse().ok())
    .ok_or_else(|| io::Error::other(format!("bad port {line:?}")))?;
  let tcp = match port.ip {
    None => TcpStream::connect(&LOCAL.map(|ip| SocketAddr::new(ip, port.num))[..]),
    Some(IpAddr::V4(ip)) if vpn(ip) => {
      TcpStream::connect_timeout(&SocketAddr::new(ip.into(), port.num), VPN_WAIT)
    }
    Some(ip) => Err(io::Error::other(format!("{ip}: not a VPN's address"))),
  };

  match tcp {
    Ok(tcp) => {
      x.write_all(b"\n")?;
      relay(tcp, x)
    }
    Err(e) => writeln!(x, "{e}"),
  }
}

/// Copies between the two connections both ways until both are done.
fn relay(a: TcpStream, b: UnixStream) -> io::Result<()> {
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

// MARK: UDP

/// A UDP port's stream into the guest, and the thread that sends the replies on it.
struct Stream(UnixStream, Option<JoinHandle<()>>);

impl Drop for Stream {
  /// Ends both, and returns once the thread did, with its copy of the port's socket: the port
  /// is free when its listener is.
  fn drop(&mut self) {
    let _ = self.0.shutdown(Shutdown::Both);
    if let Some(x) = self.1.take() {
      let _ = x.join();
    }
  }
}

/// Sends the Mac's datagrams to a UDP port into the guest, each with its client's address, on
/// one stream, opened at the first and again should the guest end it.
fn datagrams(l: &UdpSocket, addr: SocketAddr, dial: &Dial, stop: &AtomicBool) {
  let _ = l.set_read_timeout(Some(RECHECK));
  let any = l.local_addr().is_ok_and(|x| x.ip().is_unspecified());
  let mut buf = vec![0u8; DATAGRAM_HDR + DATAGRAM_MAX];
  let (mut guest, mut failing) = (None::<Stream>, false);
  loop {
    let got = l.recv_from(&mut buf[DATAGRAM_HDR..]);
    if stop.load(Ordering::Acquire) {
      return;
    }

    let (n, from) = match got {
      Ok(x) => x,
      Err(e)
        if matches!(
          e.kind(),
          io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
        ) =>
      {
        continue;
      }
      Err(e) => {
        eprintln!("lodka: port {addr}/udp: {e}");
        thread::sleep(ACCEPT_AGAIN);
        continue;
      }
    };

    // A socket on every address takes the Mac's own alone.
    if any && !from_mac(from) {
      continue;
    }

    let frame = lodka_proto::frame(&mut buf, n, from);
    if let Some(x) = &guest
      && send(&x.0, frame, stop).is_ok()
    {
      continue;
    }

    if stop.load(Ordering::Acquire) {
      return;
    }

    let sent = open(l, addr, dial).and_then(|x| {
      send(&x.0, frame, stop)?;
      Ok(x)
    });
    // Logged once until a datagram goes again: they may come thousands a second.
    match sent {
      Ok(x) => (guest, failing) = (Some(x), false),
      Err(e) if !failing => {
        eprintln!("lodka: port {addr}/udp: {e}");
        (guest, failing) = (None, true);
      }
      Err(_) => guest = None,
    }
  }
}

/// A stream into the guest for a UDP port's datagrams, and a thread that sends each reply on it
/// to its client, from the port, as the client expects.
fn open(l: &UdpSocket, addr: SocketAddr, dial: &Dial) -> io::Result<Stream> {
  let x = dial(Proto::Udp, addr)?;
  // Neither way blocks: a send to a guest that takes a little at a time would wait, holding the
  // port, for as long as it goes on (macOS restarts a send's timeout at each bit taken, and
  // ignores MSG_DONTWAIT on a Unix socket).
  x.set_nonblocking(true)?;
  let (from, l) = (x.try_clone()?, l.try_clone()?);
  let run = move || replies(from, &l);
  let replies = thread::Builder::new().name(format!("udp-{}", addr.port())).spawn(run)?;
  Ok(Stream(x, Some(replies)))
}

/// Writes a datagram's frame on the stream whole, or none of it when the guest takes nothing for
/// RECHECK: that datagram is dropped, as UDP may. One cut short waits for the guest until `stop`
/// is set.
fn send(x: &UnixStream, frame: &[u8], stop: &AtomicBool) -> io::Result<()> {
  let mut sent = 0;
  while sent < frame.len() {
    match (&*x).write(&frame[sent..]) {
      Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
      Ok(n) => sent += n,
      Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
      Err(e) if e.kind() != io::ErrorKind::WouldBlock => return Err(e),
      Err(e) if stop.load(Ordering::Acquire) => return Err(e),
      Err(_) if !ready(x, libc::POLLOUT) && sent == 0 => return Ok(()),
      Err(_) => {}
    }
  }

  Ok(())
}

/// Whether the stream can be read (POLLIN) or written (POLLOUT) within RECHECK.
fn ready(x: &UnixStream, events: libc::c_short) -> bool {
  let mut p = libc::pollfd { fd: x.as_raw_fd(), events, revents: 0 };
  // SAFETY: poll reads and writes the one pollfd it is given.
  unsafe { libc::poll(&mut p, 1, RECHECK.as_millis() as libc::c_int) > 0 }
}

/// A non-blocking stream that waits up to RECHECK for something to read.
struct Waiting<'a>(&'a UnixStream);

impl Read for Waiting<'_> {
  fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
    let mut x = self.0;
    let r = x.read(buf);
    if r.as_ref().is_err_and(|e| e.kind() == io::ErrorKind::WouldBlock) {
      ready(x, libc::POLLIN);
    }

    r
  }
}

fn replies(from: UnixStream, l: &UdpSocket) {
  let mut from = BufReader::with_capacity(256 << 10, Waiting(&from));
  let mut buf = vec![0u8; DATAGRAM_MAX];
  // A send to a client gone fails unseen: an unconnected socket gets no ICMP errors.
  while let Ok(Some((n, to))) = lodka_proto::read_datagram(&mut from, &mut buf) {
    let _ = l.send_to(&buf[..n], to);
  }
}

#[cfg(test)]
mod tests {
  use std::sync::Mutex;
  use std::sync::atomic::AtomicUsize;

  use super::*;

  #[test]
  fn forwards_and_closes() {
    let _lock = crate::tests::binding();
    // The guest's side: echoes four bytes.
    let free = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let dial: Dial = Arc::new(move |_, addr| {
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
    ports.update(Proto::Tcp, &[free.into()]);
    let mut c = TcpStream::connect(("127.0.0.1", free)).unwrap();
    c.write_all(b"ping").unwrap();
    let mut buf = [0u8; 4];
    c.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"ping");

    ports.update(Proto::Tcp, &[]);
    assert!(TcpListener::bind(("127.0.0.1", free)).is_ok());
  }

  #[test]
  fn reaches_the_macs_localhost() {
    let _lock = crate::tests::binding();
    // A server on 127.0.0.1, then one on ::1 alone, as Node's `localhost`: each echoes.
    let four = TcpListener::bind("127.0.0.1:0").unwrap();
    let six = TcpListener::bind("[::1]:0").unwrap();
    for l in [four, six] {
      let port = l.local_addr().unwrap().port();
      thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        let mut buf = [0u8; 4];
        s.read_exact(&mut buf).unwrap();
        s.write_all(&buf).unwrap();
      });

      let (guest, mac) = UnixStream::pair().unwrap();
      thread::spawn(move || reach(mac, |_| false));
      (&guest).write_all(format!("{port}\nping").as_bytes()).unwrap();
      let mut buf = [0u8; 5];
      (&guest).read_exact(&mut buf).unwrap();
      assert_eq!(&buf, b"\nping", "{port}");
    }

    // Nothing listens: the reason, then the end.
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let (guest, mac) = UnixStream::pair().unwrap();
    thread::spawn(move || reach(mac, |_| false));
    (&guest).write_all(format!("{port}\n").as_bytes()).unwrap();
    let mut rep = String::new();
    (&guest).read_to_string(&mut rep).unwrap();
    assert!(rep.contains("refused") && rep.ends_with('\n'), "{rep}");

    // A VPN's address: here the Mac's own on its LAN, which no packet needs to find; none when
    // it has no network.
    let probe = UdpSocket::bind("0.0.0.0:0").unwrap();
    if let Ok(ip) = probe.connect("192.0.2.1:9").and_then(|_| probe.local_addr()).map(|x| x.ip()) {
      let l = TcpListener::bind((ip, 0)).unwrap();
      let to = l.local_addr().unwrap();
      thread::spawn(move || l.accept().unwrap().0.write_all(b"pong").unwrap());

      let (guest, mac) = UnixStream::pair().unwrap();
      thread::spawn(move || reach(mac, |_| true));
      (&guest).write_all(format!("{to}\n").as_bytes()).unwrap();
      let mut buf = [0u8; 5];
      (&guest).read_exact(&mut buf).unwrap();
      assert_eq!(&buf, b"\npong", "{to}");
    }

    // An address that isn't a VPN's.
    let (guest, mac) = UnixStream::pair().unwrap();
    thread::spawn(move || reach(mac, |_| false));
    (&guest).write_all(format!("127.0.0.1:{port}\n").as_bytes()).unwrap();
    let mut rep = String::new();
    (&guest).read_to_string(&mut rep).unwrap();
    assert!(rep.contains("not a VPN's address"), "{rep}");

    for bad in ["http\n", "70000\n", "123456\n"] {
      let (guest, mac) = UnixStream::pair().unwrap();
      (&guest).write_all(bad.as_bytes()).unwrap();
      assert!(reach(mac, |_| false).is_err(), "{bad}");
    }
  }

  #[test]
  fn forwards_many_at_once() {
    let _lock = crate::tests::binding();
    // As a load test: 500 connections open at once, each answered with what it sent.
    lodka_vmm::raise_nofile();
    let free = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let dial: Dial = Arc::new(|_, _| {
      let (a, mut b) = UnixStream::pair()?;
      thread::spawn(move || {
        let mut buf = [0u8; 4];
        b.read_exact(&mut buf).unwrap();
        b.write_all(&buf).unwrap();
      });

      Ok(a)
    });

    let mut ports = Ports::new(dial);
    ports.update(Proto::Tcp, &[free.into()]);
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
    let dial: Dial = Arc::new(|_, _| {
      let (a, mut b) = UnixStream::pair()?;
      thread::spawn(move || b.write_all(b"hi").unwrap());
      Ok(a)
    });

    let mut ports = Ports::new(dial);
    ports.update(Proto::Tcp, &[port.into()]);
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
    let dial: Dial = Arc::new(|_, _| Ok(UnixStream::pair()?.0));
    let taken = TcpListener::bind("[::1]:0").unwrap();
    let port = taken.local_addr().unwrap().port();
    let mut ports = Ports::new(dial);
    ports.update(Proto::Tcp, &[port.into()]);
    assert!(ports.open.is_empty());
    assert!(TcpStream::connect(("127.0.0.1", port)).is_err());

    drop(taken);
    ports.update(Proto::Tcp, &[port.into()]);
    assert_eq!(ports.open[&(Proto::Tcp, port.into())].len(), 2);
    assert!(ports.failed.is_empty());
  }

  #[test]
  fn rebinds_a_port_just_closed() {
    let _lock = crate::tests::binding();
    // A container replaced on its port: the guest's scan drops the port, then the new
    // container's proxy asks for it at once.
    let dial: Dial = Arc::new(|_, _| Ok(UnixStream::pair()?.0));
    let mut ports = Ports::new(dial);
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    for _ in 0..100 {
      assert_eq!(ports.bind(Proto::Tcp, port.into()), Ok(()));
      ports.update(Proto::Tcp, &[]);
    }
  }

  #[test]
  fn stops_whatever_the_wake_up_reaches() {
    let _lock = crate::tests::binding();
    // The wake-up reaches another socket, which never lets the listener know: closing returns.
    let dial: Dial = Arc::new(|_, _| Ok(UnixStream::pair()?.0));
    let other = TcpListener::bind("127.0.0.1:0").unwrap();
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let tcp = Fwd::start(Sock::Tcp(l), other.local_addr().unwrap(), &dial).unwrap();

    let other = UdpSocket::bind("127.0.0.1:0").unwrap();
    let l = UdpSocket::bind("127.0.0.1:0").unwrap();
    let udp = Fwd::start(Sock::Udp(l), other.local_addr().unwrap(), &dial).unwrap();
    for fwd in [tcp, udp] {
      let (tx, rx) = mpsc::channel();
      thread::spawn(move || {
        drop(fwd);
        tx.send(()).unwrap();
      });
      assert!(rx.recv_timeout(Duration::from_secs(5)).is_ok());
    }
  }

  #[test]
  fn refuses_a_port_the_mac_serves_everywhere() {
    let _lock = crate::tests::binding();
    // A server on every address (`python3 -m http.server`, node's `listen(8080)`): macOS lets
    // 127.0.0.1 and ::1 be bound beside it, which would take localhost from it.
    let dial: Dial = Arc::new(|_, _| Ok(UnixStream::pair()?.0));
    let mut ports = Ports::new(dial);
    for any in ["0.0.0.0:0", "[::]:0"] {
      let server = TcpListener::bind(any).unwrap();
      let port = server.local_addr().unwrap().port();
      let e = ports.bind(Proto::Tcp, port.into()).unwrap_err();
      assert!(e.starts_with("the Mac's ") && e.contains("Address already in use"), "{e}");
      assert!(!ports.open.contains_key(&(Proto::Tcp, port.into())), "{any}");
    }
  }

  #[test]
  fn binds_a_published_port() {
    let _lock = crate::tests::binding();
    let dial: Dial = Arc::new(|_, _| Ok(UnixStream::pair()?.0));
    let mut ports = Ports::new(dial);
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    assert_eq!(ports.bind(Proto::Tcp, port.into()), Ok(()));
    for ip in LOCAL {
      assert!(TcpStream::connect((ip, port)).is_ok(), "{ip}");
    }

    // Asked again, by dockerd's proxy for the other family: the same listeners.
    assert_eq!(ports.bind(Proto::Tcp, port.into()), Ok(()));
    ports.update(Proto::Tcp, &[port.into()]);
    assert_eq!(ports.open[&(Proto::Tcp, port.into())].len(), 2);

    // Taken on 127.0.0.1, as by a server on the Mac: refused, and ::1 not taken either.
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port();
    let e = ports.bind(Proto::Tcp, port.into()).unwrap_err();
    assert!(e.starts_with(&format!("the Mac's 127.0.0.1:{port}: ")), "{e}");
    assert!(TcpStream::connect(("::1", port)).is_err());
    assert!(!ports.open.contains_key(&(Proto::Tcp, port.into())));
  }

  /// A guest's side of a UDP port: answers each datagram with `echo ` and it, one past 1000
  /// bytes with 20 000; counts the streams opened.
  fn udp_guest(dials: Arc<AtomicUsize>) -> Dial {
    Arc::new(move |proto, _| {
      assert_eq!(proto, Proto::Udp);
      dials.fetch_add(1, Ordering::Relaxed);

      let (a, b) = UnixStream::pair()?;
      thread::spawn(move || {
        let mut r = BufReader::new(&b);
        let mut buf = vec![0u8; DATAGRAM_HDR + DATAGRAM_MAX];
        let mut got = vec![0u8; DATAGRAM_MAX];
        while let Ok(Some((n, client))) = lodka_proto::read_datagram(&mut r, &mut got) {
          let rep = if n > 1000 { vec![b'x'; 20_000] } else { [b"echo ", &got[..n]].concat() };
          buf[DATAGRAM_HDR..][..rep.len()].copy_from_slice(&rep);
          if (&b).write_all(lodka_proto::frame(&mut buf, rep.len(), client)).is_err() {
            return;
          }
        }
      });

      Ok(a)
    })
  }

  /// A datagram from a socket of its own on `ip`: the reply and where it came from.
  fn ask(ip: IpAddr, port: u16, data: &[u8]) -> (Vec<u8>, SocketAddr) {
    let c = UdpSocket::bind((ip, 0)).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    c.send_to(data, (ip, port)).unwrap();

    let mut buf = vec![0u8; 1 << 16];
    let (n, from) = c.recv_from(&mut buf).unwrap();
    (buf[..n].to_vec(), from)
  }

  #[test]
  fn forwards_datagrams_both_ways() {
    let _lock = crate::tests::binding();
    let dials = Arc::new(AtomicUsize::new(0));
    let mut ports = Ports::new(udp_guest(dials.clone()));
    let port = UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    ports.update(Proto::Udp, &[port.into()]);
    for ip in LOCAL {
      for i in 0..3 {
        let (rep, from) = ask(ip, port, format!("hi {i}").as_bytes());
        assert_eq!(rep, format!("echo hi {i}").as_bytes());
        assert_eq!(from, SocketAddr::new(ip, port), "from the port");
      }

      // Past macOS's 9216 bytes, which the port's socket sends.
      assert_eq!(ask(ip, port, &[b'y'; 2000]).0.len(), 20_000);
    }

    assert_eq!(dials.load(Ordering::Relaxed), 2, "a stream for each address, not each client");
    assert!(TcpStream::connect(("127.0.0.1", port)).is_err(), "no TCP");
    ports.update(Proto::Udp, &[]);
    for ip in LOCAL {
      assert!(UdpSocket::bind((ip, port)).is_ok(), "{ip}");
    }
  }

  #[test]
  fn refuses_a_udp_port_the_mac_holds() {
    let _lock = crate::tests::binding();
    let mut ports = Ports::new(udp_guest(Arc::default()));
    let (v4, v6) = (Some(LOCAL[0]), Some(LOCAL[1]));
    for (at, other) in [("0.0.0.0:0", v6), ("[::]:0", None), ("127.0.0.1:0", v6), ("[::1]:0", v4)] {
      let mac = UdpSocket::bind(at).unwrap();
      let port = mac.local_addr().unwrap().port();
      let e = ports.bind(Proto::Udp, port.into()).unwrap_err();
      assert!(e.starts_with("the Mac's ") && e.contains("/udp: Address already in use"), "{e}");
      assert!(!ports.open.contains_key(&(Proto::Udp, port.into())), "{at}");
      // Nothing of lodka's left on the other address; [::] holds 127.0.0.1 too.
      if let Some(ip) = other {
        assert!(UdpSocket::bind((ip, port)).is_ok(), "{at}: {ip}");
      }
    }
  }

  #[test]
  fn closes_a_udp_port_the_guest_doesnt_read() {
    let _lock = crate::tests::binding();
    // A guest that never reads its stream, and one that takes 1 KiB at a time: the Mac's
    // datagrams fill it, and the port closes at once all the same.
    for slow in [false, true] {
      let (held, dials) = (Arc::new(Mutex::new(Vec::new())), Arc::new(AtomicUsize::new(0)));
      let (h, d) = (held.clone(), dials.clone());
      let mut ports = Ports::new(Arc::new(move |_, _| {
        d.fetch_add(1, Ordering::Relaxed);
        let (a, b) = UnixStream::pair()?;
        if !slow {
          h.lock().unwrap().push(b);
          return Ok(a);
        }

        thread::spawn(move || {
          while (&b).read(&mut [0; 1024]).is_ok_and(|n| n > 0) {
            thread::sleep(Duration::from_millis(200));
          }
        });
        Ok(a)
      }));
      let port = UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
      assert_eq!(ports.bind(Proto::Udp, port.into()), Ok(()));
      let c = udp_bind("127.0.0.1:0".parse().unwrap()).unwrap();
      for _ in 0..20 {
        c.send_to(&[0; 60_000], ("127.0.0.1", port)).unwrap();
      }

      thread::sleep(Duration::from_millis(300));
      ports.update(Proto::Udp, &[]);
      assert!(UdpSocket::bind(("127.0.0.1", port)).is_ok(), "slow {slow}: the port free");
      assert_eq!(dials.load(Ordering::Relaxed), 1, "slow {slow}: the stream kept");
    }
  }

  #[test]
  fn rebinds_a_udp_port_just_closed() {
    let _lock = crate::tests::binding();
    // A container replaced on its port, its port's stream open: the port is free at once.
    let mut ports = Ports::new(udp_guest(Arc::default()));
    let port = UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    for i in 0..100 {
      assert_eq!(ports.bind(Proto::Udp, port.into()), Ok(()), "round {i}");
      assert_eq!(ask(LOCAL[i % 2], port, b"x").0, b"echo x");
      ports.update(Proto::Udp, &[]);
    }
  }

  #[test]
  fn forwards_a_low_udp_port() {
    let _lock = crate::tests::binding();
    let mut ports = Ports::new(udp_guest(Arc::default()));
    let port = (900..1024).find(|&p| ports.bind(Proto::Udp, p.into()).is_ok()).unwrap();
    for ip in LOCAL {
      assert_eq!(ask(ip, port, b"low"), (b"echo low".to_vec(), SocketAddr::new(ip, port)));
    }
  }

  #[test]
  fn a_low_port_on_one_address_says_why() {
    let _lock = crate::tests::binding();
    let mut ports = Ports::new(Arc::new(|_, _| Ok(UnixStream::pair()?.0)));
    // Below the other tests' low ports.
    let port = (800..900).find(|&p| TcpListener::bind(("0.0.0.0", p)).is_ok()).unwrap();
    if TcpListener::bind(("127.0.0.1", port)).is_ok() {
      return; // run as root
    }

    let e = ports.bind(Proto::Tcp, Port { ip: Some(Ipv4Addr::LOCALHOST.into()), num: port });
    assert_eq!(
      e,
      Err(format!("the Mac's 127.0.0.1:{port}: below 1024 only root may listen on one address"))
    );
  }
}
