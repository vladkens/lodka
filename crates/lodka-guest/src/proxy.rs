// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! dockerd's userland proxy for a published port (`--userland-proxy-path`, main.rs): asks lodka on
//! the Mac to listen on the port before dockerd starts the container, so `docker run` returns
//! with the port open on the Mac, or fails with the reason when the Mac's port is taken, as on
//! Docker Desktop; a port published on one of the Mac's own addresses, which the guest hasn't,
//! there. For a TCP port it is docker-proxy's stand-in: it joins each connection to the
//! socket dockerd bound with one to the container, as docker-proxy does, and idles as one thread
//! in `accept`: a range of 1000 ports starts 2000 proxies, which at docker-proxy's 4.5 MB each
//! took the VM's memory. A UDP port then goes to docker-proxy itself, as SCTP does.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::time::Duration;
use std::{env, thread};

use lodka_proto::{Ctl, Port, Proto};

use crate::{agent, sys};

/// Docker's own proxy, for what lodka-guest doesn't proxy.
const DOCKER_PROXY: &str = "/usr/bin/docker-proxy";
/// dockerd's pipe for the proxy's state: "0\n" once it runs, else "1\n" and why it can't.
const STATE_FD: RawFd = 3;
/// With `-use-listen-fd`, the port's socket, which dockerd bound and listens on.
const LISTEN_FD: RawFd = 4;
/// How long the proxy waits for PID 1's answer, which waits for lodka's: dockerd gives the proxy
/// 16 s to start.
const ANSWER_WAIT: Duration = Duration::from_secs(10);
/// The pipe between two connections, as Go's splice uses (internal/poll/splice_linux.go): a fast
/// stream moves in fewer calls. Its pages are taken only for what is in it.
const PIPE_SIZE: usize = 1 << 20;

/// What dockerd starts its userland proxy with (daemon/libnetwork/portmapper/proxy_linux.go).
#[derive(Debug, PartialEq)]
struct Args {
  /// None for SCTP.
  proto: Option<Proto>,
  host: SocketAddr,
  container: SocketAddr,
  listen_fd: bool,
}

impl Args {
  /// dockerd's flags, as Go's flag package takes them: `-name value` or `-name=value`, `--` as
  /// well as `-`, and `-use-listen-fd` alone for true.
  fn parse(args: &[String]) -> Result<Args, String> {
    let (mut proto, mut listen_fd) = (Some(Proto::Tcp), false);
    let (mut host_ip, mut host_port, mut ip, mut port) = (None, None, None, None);
    let mut it = args.iter();
    while let Some(x) = it.next() {
      let flag = x.strip_prefix("--").or_else(|| x.strip_prefix('-'));
      let flag = flag.ok_or_else(|| format!("unexpected {x:?}"))?;
      let (name, value) = match flag.split_once('=') {
        Some((name, value)) => (name, Some(value)),
        None => (flag, None),
      };

      if name == "use-listen-fd" {
        listen_fd = value.is_none_or(|x| x == "true");
        continue;
      }

      let value = value.or_else(|| it.next().map(String::as_str));
      let value = value.ok_or_else(|| format!("{x}: no value"))?;
      let bad = || format!("{x} {value}: not valid");
      match name {
        "proto" => {
          proto = match value {
            "tcp" => Some(Proto::Tcp),
            "udp" => Some(Proto::Udp),
            _ => None,
          }
        }
        "host-ip" => host_ip = Some(value.parse::<IpAddr>().map_err(|_| bad())?),
        "host-port" => host_port = Some(value.parse::<u16>().map_err(|_| bad())?),
        "container-ip" => ip = Some(value.parse::<IpAddr>().map_err(|_| bad())?),
        "container-port" => port = Some(value.parse::<u16>().map_err(|_| bad())?),
        _ => return Err(format!("unknown flag {x}")),
      }
    }

    let (Some(host_ip), Some(host_port), Some(ip), Some(port)) = (host_ip, host_port, ip, port)
    else {
      return Err("-host-ip, -host-port, -container-ip and -container-port are needed".into());
    };

    let (host, container) = (SocketAddr::new(host_ip, host_port), SocketAddr::new(ip, port));
    Ok(Args { proto, host, container, listen_fd })
  }
}

pub fn main() -> ! {
  let args: Vec<String> = env::args().skip(1).collect();
  let a = match pick(&args, state_fd()) {
    Ok(x) => x,
    Err(e) => fail(&format!("runs as the VM's init or as dockerd's userland proxy: {e}")),
  };

  stop_on_signals();

  if let Some(a) = &a
    && let Some(proto) = a.proto
    && let Some(port) = on_mac(a.host)
    && let Some(e) = ask(proto, port, a.container)
  {
    fail(&e);
  }

  // Docker's proxy gets the same descriptors.
  let Some(a) = a.filter(|x| x.proto == Some(Proto::Tcp)) else {
    let e = Command::new(DOCKER_PROXY).args(&args).exec();
    fail(&format!("{DOCKER_PROXY}: {e}"))
  };

  // SAFETY: the socket dockerd passes as fd 4, which nothing else here owns.
  let l = TcpListener::from(unsafe { OwnedFd::from_raw_fd(LISTEN_FD) });
  if let Err(e) = l.set_nonblocking(false) {
    fail(&format!("fd {LISTEN_FD}: {e}"));
  }

  ready();
  serve(&l, a.container)
}

/// The port dockerd's flags are for, TCP or UDP from dockerd's socket, which lodka listens on
/// first; None for Docker's proxy alone: SCTP, or a newer dockerd's flags, which would fail every
/// published port here. Run by hand (no state pipe), flags it doesn't know are an error.
fn pick(args: &[String], from_dockerd: bool) -> Result<Option<Args>, String> {
  match Args::parse(args) {
    Ok(a) if a.proto.is_some() && a.listen_fd => Ok(Some(a)),
    Ok(_) => Ok(None),
    Err(e) if from_dockerd => {
      eprintln!("lodka-guest: {e}: Docker's proxy takes the port");
      Ok(None)
    }
    Err(e) => Err(e),
  }
}

/// Where the Mac listens for a port published at `host`: on its localhost for every address or
/// the loopback; on that address for any other the guest hasn't, one of the Mac's own; None
/// for one of the guest's, as a network's gateway (`-p 172.17.0.1:8080:80`).
fn on_mac(host: SocketAddr) -> Option<Port> {
  let ip = host.ip();
  match sys::forwarded(ip) {
    true => Some(host.port().into()),
    false => (!sys::has_address(ip)).then_some(Port { ip: Some(ip), num: host.port() }),
  }
}

/// Asks PID 1 for lodka to listen on the port, and tells it the container for one on the Mac's
/// address: the Mac's reason when it can't. Without an answer the proxy goes on: the port
/// reaches the Mac once PID 1 finds it listening.
fn ask(proto: Proto, port: Port, container: SocketAddr) -> Option<String> {
  let ask = || -> io::Result<Option<String>> {
    let s = UnixStream::connect(agent::PROXY_SOCK)?;
    s.set_read_timeout(Some(ANSWER_WAIT))?;
    writeln!(&s, "{}", Ctl::Bind(proto, port))?;
    if port.ip.is_some() {
      writeln!(&s, "{container}")?;
    }

    let mut line = String::new();
    BufReader::new(&s).read_line(&mut line)?;
    match Ctl::parse(&line) {
      Some(Ctl::Bound { error, .. }) => Ok(error),
      _ => Ok(None),
    }
  };

  ask().ok().flatten()
}

/// dockerd's pipe for the proxy's state, closed as it drops; none when run by hand.
fn state() -> Option<File> {
  if !state_fd() {
    return None;
  }

  // SAFETY: the pipe dockerd passes as fd 3, which nothing else here owns; taken once, by
  // `ready` or `fail`.
  Some(unsafe { File::from_raw_fd(STATE_FD) })
}

/// Whether fd 3 is open: dockerd's state pipe, when it started this.
fn state_fd() -> bool {
  // SAFETY: F_GETFD only reads the descriptor's flags.
  unsafe { libc::fcntl(STATE_FD, libc::F_GETFD) >= 0 }
}

/// Tells dockerd the proxy runs: it starts the container then.
fn ready() {
  if let Some(mut x) = state() {
    let _ = x.write_all(b"0\n");
  }
}

/// Tells dockerd why the proxy can't run, which fails the container's start, and exits.
fn fail(why: &str) -> ! {
  eprintln!("lodka-guest: {why}");
  if let Some(mut x) = state() {
    let _ = write!(x, "1\n{why}");
  }

  std::process::exit(1)
}

/// dockerd stops the proxy with SIGINT, and with SIGTERM should it die: the proxy exits at once,
/// and its connections with it, as docker-proxy does.
fn stop_on_signals() {
  extern "C" fn stop(_: libc::c_int) {
    // SAFETY: _exit is async-signal-safe.
    unsafe { libc::_exit(0) };
  }

  let handler = stop as extern "C" fn(libc::c_int) as libc::sighandler_t;
  // SAFETY: a handler that only calls _exit; the signals unblocked, should dockerd's mask hold
  // them, as it would then wait for the proxy forever.
  unsafe {
    let mut set: libc::sigset_t = std::mem::zeroed();
    libc::sigemptyset(&mut set);
    for x in [libc::SIGINT, libc::SIGTERM] {
      libc::signal(x, handler);
      libc::sigaddset(&mut set, x);
    }

    libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
  }
}

/// Joins each connection to the port with one to the container, on threads of its own.
fn serve(l: &TcpListener, to: SocketAddr) -> ! {
  loop {
    match l.accept() {
      Ok((x, _)) => {
        let run = move || {
          let _ = join(x, to);
        };
        // Out of threads, the connection closes as `run` drops.
        let _ = thread::Builder::new().spawn(run);
      }
      Err(e) if e.kind() == io::ErrorKind::ConnectionAborted => {}
      Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
      // Out of files: a pause, not a spin.
      Err(_) => thread::sleep(Duration::from_millis(100)),
    }
  }
}

/// A connection joined to the container's port, closed when that refuses it, as docker-proxy
/// does; both without Nagle's delay, as Go's connections are.
fn join(x: TcpStream, to: SocketAddr) -> io::Result<()> {
  let y = TcpStream::connect(to)?;
  x.set_nodelay(true)?;
  y.set_nodelay(true)?;
  let (x2, y2) = (x.try_clone()?, y.try_clone()?);
  let one = thread::Builder::new().spawn(move || pump(&x, &y2))?;
  let _ = pump(&y, &x2);
  let _ = one.join();
  Ok(())
}

/// Moves what `from` sends to `to` until it ends, then ends `to`'s side too. The bytes go by
/// splice(2) through a pipe, never copied into this process, as Go's io.Copy between two TCP
/// connections moves them in docker-proxy: a copy here cost 7% of a stream's speed.
fn pump(from: &TcpStream, to: &TcpStream) -> io::Result<()> {
  let done = pipe().and_then(|(r, w)| {
    loop {
      let mut left = splice(from.as_raw_fd(), w.as_raw_fd(), PIPE_SIZE)?;
      if left == 0 {
        return Ok(());
      }

      while left > 0 {
        match splice(r.as_raw_fd(), to.as_raw_fd(), left)? {
          0 => return Err(io::ErrorKind::WriteZero.into()),
          n => left -= n,
        }
      }
    }
  });

  let _ = to.shutdown(Shutdown::Write);
  done
}

/// Moves up to `len` bytes from one descriptor to another, one of them a pipe; 0 at the end.
fn splice(from: RawFd, to: RawFd, len: usize) -> io::Result<usize> {
  loop {
    // SAFETY: a splice between two open descriptors, neither at an offset.
    let n = unsafe {
      libc::splice(from, std::ptr::null_mut(), to, std::ptr::null_mut(), len, libc::SPLICE_F_MOVE)
    };
    if n >= 0 {
      return Ok(n as usize);
    }

    let e = io::Error::last_os_error();
    if e.kind() != io::ErrorKind::Interrupted {
      return Err(e);
    }
  }
}

/// A pipe of PIPE_SIZE, or of the kernel's size should it refuse that: its read and write ends.
fn pipe() -> io::Result<(OwnedFd, OwnedFd)> {
  let mut fds = [0; 2];
  // SAFETY: pipe2 fills two descriptors, owned below.
  if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
    return Err(io::Error::last_os_error());
  }

  // SAFETY: fresh descriptors nothing else owns.
  let (r, w) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
  // SAFETY: sets the pipe's size; a failure leaves it as it was.
  unsafe { libc::fcntl(w.as_raw_fd(), libc::F_SETPIPE_SZ, PIPE_SIZE as libc::c_int) };
  Ok((r, w))
}

#[cfg(test)]
mod tests {
  use std::io::Read;
  use std::net::Shutdown;

  use super::*;

  fn args(x: &str) -> Vec<String> {
    x.split_whitespace().map(String::from).collect()
  }

  #[test]
  fn dockerds_flags() {
    let a = "-proto tcp -host-ip 0.0.0.0 -host-port 8080 -container-ip 172.17.0.2 \
             -container-port 80 -use-listen-fd";
    let want = Args {
      proto: Some(Proto::Tcp),
      host: "0.0.0.0:8080".parse().unwrap(),
      container: "172.17.0.2:80".parse().unwrap(),
      listen_fd: true,
    };
    assert_eq!(Args::parse(&args(a)), Ok(want));

    let a = "--proto=udp -host-ip :: -host-port 53 -container-ip fd00::2 -container-port=53";
    let a = Args::parse(&args(a)).unwrap();
    assert_eq!(
      (a.proto, a.host, a.listen_fd),
      (Some(Proto::Udp), "[::]:53".parse().unwrap(), false)
    );
    assert_eq!(a.container, "[fd00::2]:53".parse().unwrap());
    let sctp = "-proto sctp -host-ip :: -host-port 1 -container-ip fd00::2 -container-port 1";
    assert_eq!(Args::parse(&args(sctp)).unwrap().proto, None);

    let ok = "-host-ip ::1 -host-port 1 -container-ip 172.17.0.2 -container-port 2";
    assert!(Args::parse(&args(ok)).is_ok());
    for x in [
      "",
      "-host-ip ::1 -host-port 1 -container-ip 172.17.0.2",
      "-host-ip 300.0.0.1 -host-port 1 -container-ip 172.17.0.2 -container-port 2",
      "-host-ip ::1 -host-port 70000 -container-ip 172.17.0.2 -container-port 2",
      "-host-ip ::1 -host-port 1 -container-ip 172.17.0.2 -container-port 2 -v",
      "-host-ip ::1 -host-port 1 -container-ip 172.17.0.2 -container-port 2 extra",
      "-host-ip",
    ] {
      assert!(Args::parse(&args(x)).is_err(), "{x}");
    }
  }

  #[test]
  fn picks_the_proxy() {
    let tcp = "-proto tcp -host-ip 0.0.0.0 -host-port 80 -container-ip 172.17.0.2 \
               -container-port 80 -use-listen-fd";
    assert!(pick(&args(tcp), true).unwrap().is_some());
    let udp = "-proto udp -host-ip 0.0.0.0 -host-port 53 -container-ip 172.17.0.2 \
               -container-port 53";
    let udp_fd = format!("{udp} -use-listen-fd");
    assert_eq!(pick(&args(&udp_fd), true).unwrap().unwrap().proto, Some(Proto::Udp));
    assert_eq!(pick(&args(udp), true), Ok(None), "a socket of its own: an older dockerd");
    let sctp = udp_fd.replace("udp", "sctp");
    assert_eq!(pick(&args(&sctp), true), Ok(None));

    // A flag of a newer dockerd: Docker's proxy, made for it; by hand, an error.
    let newer = format!("{tcp} -new-flag x");
    assert_eq!(pick(&args(&newer), true), Ok(None));
    assert!(pick(&args(&newer), false).is_err());
  }

  #[test]
  fn joins_the_container() {
    // The container echoes what it gets, then closes.
    let c = TcpListener::bind("127.0.0.1:0").unwrap();
    let to = c.local_addr().unwrap();
    thread::spawn(move || {
      for x in c.incoming() {
        let x = x.unwrap();
        thread::spawn(move || io::copy(&mut &x, &mut &x).unwrap());
      }
    });

    // The socket dockerd bound for the port.
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap();
    thread::spawn(move || serve(&l, to));
    let all: Vec<TcpStream> = (0..50).map(|_| TcpStream::connect(port).unwrap()).collect();
    for (i, mut x) in all.into_iter().enumerate() {
      x.write_all(format!("ping {i}").as_bytes()).unwrap();
      x.shutdown(Shutdown::Write).unwrap();
      let mut got = String::new();
      x.read_to_string(&mut got).unwrap();
      assert_eq!(got, format!("ping {i}"));
    }

    // More than a pipe holds, each way at once.
    let sent: Vec<u8> = (0..20 << 20).map(|i: u32| (i % 251) as u8).collect();
    let x = TcpStream::connect(port).unwrap();
    let (mut w, data) = (x.try_clone().unwrap(), sent.clone());
    let writer = thread::spawn(move || {
      w.write_all(&data).unwrap();
      w.shutdown(Shutdown::Write).unwrap();
    });
    let mut got = Vec::new();
    (&x).read_to_end(&mut got).unwrap();
    writer.join().unwrap();
    assert!(got == sent, "{} of {} bytes back", got.len(), sent.len());
  }
}
