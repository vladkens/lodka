// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! A published UDP port's datagrams from the Mac: lodka sends those to each of the port's
//! addresses on one stream, each with its client's address. Each client gets a flow, a socket of
//! its own connected to the port on the guest's loopback, whose replies go back on the stream. A
//! flow ends after FLOW_IDLE with no datagram either way, as docker-proxy's do.

use std::collections::HashMap;
use std::io::{self, BufReader, BufWriter, Write};
use std::net::{Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, UdpSocket};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use lodka_proto::{DATAGRAM_HDR, DATAGRAM_MAX, Proto};

use crate::log;
use crate::sys::{self, Epoll};

/// How long a flow lasts with no datagram either way: docker-proxy's, which the proxy behind the
/// port also keeps, and vpnkit's and Lima's.
const FLOW_IDLE: Duration = Duration::from_secs(90);
/// How often the idle flows end, and the replies' thread sees the stream ended.
const SWEEP: Duration = Duration::from_secs(1);

struct Flow {
  id: u64,
  sock: UdpSocket,
  client: SocketAddr,
  /// When a datagram last went either way, in ms since the stream opened.
  last: AtomicU64,
}

/// A stream's flows, by client and by the id epoll gives.
#[derive(Default)]
struct Flows {
  by_client: HashMap<SocketAddr, Arc<Flow>>,
  by_id: HashMap<u64, Arc<Flow>>,
  next: u64,
}

impl Flows {
  fn add(
    &mut self,
    sock: UdpSocket,
    client: SocketAddr,
    now: u64,
    ep: &Epoll,
  ) -> io::Result<Arc<Flow>> {
    let id = self.next;
    self.next += 1;
    ep.add(&sock, id)?;
    let flow = Arc::new(Flow { id, sock, client, last: AtomicU64::new(now) });
    self.by_client.insert(client, flow.clone());
    self.by_id.insert(id, flow.clone());
    Ok(flow)
  }

  /// Ends the flows idle for FLOW_IDLE at `now`; each socket closes once no thread holds it.
  fn sweep(&mut self, now: u64) {
    let idle =
      |x: &Flow| now.saturating_sub(x.last.load(Ordering::Relaxed)) >= FLOW_IDLE.as_millis() as u64;
    let gone: Vec<Arc<Flow>> = self.by_id.values().filter(|x| idle(x)).cloned().collect();
    for x in gone {
      self.by_id.remove(&x.id);
      self.by_client.remove(&x.client);
    }
  }
}

/// Serves the stream of a UDP port's datagrams to `addr`, the Mac's address of the port, until
/// it ends: to the port on the guest's loopback, or to `target`, the container published on one
/// of the Mac's own addresses.
pub fn serve(x: UnixStream, addr: SocketAddr, target: Option<SocketAddr>) -> io::Result<()> {
  let (ep, flows) = (Arc::new(Epoll::new()?), Arc::new(Mutex::new(Flows::default())));
  let (ended, t0) = (Arc::new(AtomicBool::new(false)), Instant::now());
  let (e, f, done, out) = (ep.clone(), flows.clone(), ended.clone(), x.try_clone()?);
  thread::Builder::new().name("udp".into()).spawn(move || replies(&e, &f, &out, &done, t0))?;
  let r = datagrams(&x, (addr, target), &ep, &flows, t0);
  ended.store(true, Ordering::Release);
  r
}

fn ms(t0: Instant) -> u64 {
  t0.elapsed().as_millis() as u64
}

/// Sends each datagram on the stream from its client's flow, made at its first.
fn datagrams(
  x: &UnixStream,
  (addr, target): (SocketAddr, Option<SocketAddr>),
  ep: &Epoll,
  flows: &Mutex<Flows>,
  t0: Instant,
) -> io::Result<()> {
  let mut r = BufReader::with_capacity(256 << 10, x);
  let mut buf = vec![0u8; DATAGRAM_MAX];
  while let Some((n, client)) = lodka_proto::read_datagram(&mut r, &mut buf)? {
    let found = flows.lock().unwrap().by_client.get(&client).cloned();
    let sock = || target.map_or_else(|| connect(addr), sys::udp_connect);
    let made = || flows.lock().unwrap().add(sock()?, client, ms(t0), ep);
    let flow = match found.map_or_else(made, Ok) {
      Ok(x) => x,
      Err(e) => {
        log!("udp {addr}: {e}");
        continue;
      }
    };

    flow.last.store(ms(t0), Ordering::Relaxed);
    // An earlier datagram's ICMP port unreachable fails the next send: sent again, as
    // docker-proxy does. One the socket can't take now is dropped, as UDP may.
    if let Err(e) = flow.sock.send(&buf[..n])
      && e.raw_os_error() == Some(libc::ECONNREFUSED)
    {
      let _ = flow.sock.send(&buf[..n]);
    }
  }

  Ok(())
}

/// A flow's socket, connected to the port on the guest's loopback of the family that has a
/// socket there, the Mac's address's first: `-p 127.0.0.1:53:53/udp` has no ::1.
fn connect(addr: SocketAddr) -> io::Result<UdpSocket> {
  let port = addr.port();
  let (v4, v6) =
    (SocketAddr::from((Ipv4Addr::LOCALHOST, port)), (Ipv6Addr::LOCALHOST, port).into());
  let to = if addr.is_ipv6() { [v6, v4] } else { [v4, v6] };
  let up = sys::listening(Proto::Udp);
  let has = |x: &SocketAddr| up.iter().any(|y| y.port() == port && y.is_ipv4() == x.is_ipv4());
  sys::udp_connect(to.into_iter().find(has).unwrap_or(to[0]))
}

/// Sends what the flows' sockets get back on the stream, each with its client's address, and
/// ends the idle flows, until the stream ends; then ends it both ways.
fn replies(ep: &Epoll, flows: &Mutex<Flows>, out: &UnixStream, ended: &AtomicBool, t0: Instant) {
  let mut w = BufWriter::with_capacity(256 << 10, out);
  let mut buf = vec![0u8; DATAGRAM_HDR + DATAGRAM_MAX];
  let (mut ids, mut swept) = (Vec::new(), Instant::now());
  'run: while !ended.load(Ordering::Acquire) {
    if let Err(e) = ep.wait(&mut ids, SWEEP) {
      log!("udp: {e}");
      break;
    }

    for id in &ids {
      let Some(flow) = flows.lock().unwrap().by_id.get(id).cloned() else { continue };
      loop {
        match flow.sock.recv(&mut buf[DATAGRAM_HDR..]) {
          Ok(n) => {
            flow.last.store(ms(t0), Ordering::Relaxed);
            if w.write_all(lodka_proto::frame(&mut buf, n, flow.client)).is_err() {
              break 'run;
            }
          }
          // Nothing listened for an earlier datagram (ICMP port unreachable).
          Err(e) if e.raw_os_error() == Some(libc::ECONNREFUSED) => {}
          Err(_) => break, // WouldBlock: all read
        }
      }
    }

    // What the wait found goes in one write.
    if w.flush().is_err() {
      break;
    }

    if swept.elapsed() >= SWEEP {
      flows.lock().unwrap().sweep(ms(t0));
      swept = Instant::now();
    }
  }

  // The Mac gone: its datagrams' reader ends too.
  let _ = out.shutdown(Shutdown::Both);
}

#[cfg(test)]
mod tests {
  use std::io::Read;

  use super::*;

  /// A datagram on the stream, and the reply that comes back on it.
  fn ask(mac: &UnixStream, client: SocketAddr, data: &[u8]) -> (Vec<u8>, SocketAddr) {
    let mut buf = vec![0u8; DATAGRAM_HDR + DATAGRAM_MAX];
    buf[DATAGRAM_HDR..][..data.len()].copy_from_slice(data);
    (&*mac).write_all(lodka_proto::frame(&mut buf, data.len(), client)).unwrap();
    let mut got = vec![0u8; DATAGRAM_MAX];
    let (n, to) = lodka_proto::read_datagram(&mut &*mac, &mut got).unwrap().unwrap();
    (got[..n].to_vec(), to)
  }

  #[test]
  fn a_flow_for_each_client() {
    // The port on 127.0.0.1 only: it answers each datagram with where it came from.
    let port = UdpSocket::bind("127.0.0.1:0").unwrap();
    let at = port.local_addr().unwrap();
    thread::spawn(move || {
      let mut buf = [0u8; 64];
      while let Ok((_, from)) = port.recv_from(&mut buf) {
        port.send_to(from.to_string().as_bytes(), from).unwrap();
      }
    });

    // From the Mac's ::1: the flows go to 127.0.0.1, where the port is.
    let (mac, guest) = UnixStream::pair().unwrap();
    mac.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let served =
      thread::spawn(move || serve(guest, SocketAddr::from((Ipv6Addr::LOCALHOST, at.port())), None));
    let (a, b): (SocketAddr, SocketAddr) =
      ("127.0.0.1:1000".parse().unwrap(), "[::1]:2000".parse().unwrap());
    let (from_a, to) = ask(&mac, a, b"x");
    assert_eq!(to, a);
    let (from_b, to) = ask(&mac, b, b"y");
    assert_eq!(to, b);
    assert_ne!(from_a, from_b, "a socket each");
    assert_eq!(ask(&mac, a, b"z").0, from_a, "the same flow again");
    assert!(String::from_utf8(from_a).unwrap().starts_with("127.0.0.1:"));

    mac.shutdown(Shutdown::Write).unwrap();
    served.join().unwrap().unwrap();
    // The replies' thread ends the stream within SWEEP.
    assert_eq!((&mac).read(&mut [0; 1]).unwrap(), 0);
  }

  #[test]
  fn idle_flows_end() {
    let ep = Epoll::new().unwrap();
    let mut flows = Flows::default();
    let sock = || UdpSocket::bind("127.0.0.1:0").unwrap();
    let idle = FLOW_IDLE.as_millis() as u64;
    let a = flows.add(sock(), "127.0.0.1:1".parse().unwrap(), 0, &ep).unwrap();
    let b = flows.add(sock(), "127.0.0.1:2".parse().unwrap(), 0, &ep).unwrap();
    b.last.store(idle, Ordering::Relaxed);
    flows.sweep(idle);
    assert!(!flows.by_id.contains_key(&a.id) && !flows.by_client.contains_key(&a.client));
    assert!(flows.by_id.contains_key(&b.id) && flows.by_client.contains_key(&b.client));
    flows.sweep(2 * idle);
    assert!(flows.by_id.is_empty() && flows.by_client.is_empty());
  }
}
