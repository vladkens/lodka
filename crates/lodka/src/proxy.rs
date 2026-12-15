// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! The Mac's system proxy for dockerd's own traffic: pulls, pushes and BuildKit's fetches. dockerd
//! gets `proxies` in its daemon.json pointing at a proxy of lodka's at `host.docker.internal`,
//! unless the user's daemon.json sets its own; it runs in `lodka _vm`. For each request lodka
//! asks CFNetwork where its URL goes, as Safari would: the HTTP or HTTPS proxy the Mac has set,
//! or straight for a host its bypass list names or with none set; so a proxy turned on or off
//! counts from the next request, with no restart of dockerd. Not a PAC file or a SOCKS proxy:
//! those go straight. Containers take a proxy from the Docker CLI's config.json, as before.

use std::ffi::c_void;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream, ToSocketAddrs};
use std::os::unix::net::UnixStream;
use std::ptr::{null, null_mut};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use serde_json::json;

use crate::ports::{self, ACCEPT_AGAIN};

/// What dockerd sends straight, past lodka's proxy: the Mac and the VM, Docker's networks, the
/// LAN, `.local` names; as Go's `NO_PROXY` takes them.
const NO_PROXY: &str = "localhost,127.0.0.0/8,::1,host.docker.internal,.local,10.0.0.0/8,\
                        172.16.0.0/12,192.168.0.0/16,100.64.0.0/10,169.254.0.0/16,fc00::/7,fe80::/10";
/// How long lodka waits for a proxy, or a server with none between, to take a connection.
const CONNECT_WAIT: Duration = Duration::from_secs(10);
/// The longest a request's head may be.
const HEAD_MAX: usize = 64 * 1024;

/// A port of the Mac's loopback for lodka's proxy, kept from the Mac's servers. The guest's way
/// to it is served in lodka (`ports::reach`); a connection to the port itself is dropped, so no
/// program on the Mac gets a proxy of the VM's.
pub fn reserve() -> io::Result<u16> {
  let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
  let port = l.local_addr()?.port();
  thread::Builder::new().name("proxy".into()).spawn(move || {
    loop {
      if l.accept().is_err() {
        thread::sleep(ACCEPT_AGAIN);
      }
    }
  })?;

  Ok(port)
}

/// The guest's files, packed, with `proxies` for lodka's proxy at `port` in daemon.json, unless
/// the user's sets its own.
pub fn for_dockerd(files: &str, port: u16) -> String {
  let Some(mut files) = lodka_proto::unpack(files) else { return files.to_string() };
  let url = format!("http://host.docker.internal:{port}");
  let proxies = json!({ "http-proxy": url, "https-proxy": url, "no-proxy": NO_PROXY });
  let i = files.iter().position(|(name, _)| name == "daemon.json");
  let text = i.map_or("{}", |i| files[i].1.as_str());
  let Some(text) = lodka_proto::daemon_json_adding(text, &["proxies"], "proxies", proxies) else {
    return lodka_proto::pack(&files);
  };

  match i {
    Some(i) => files[i].1 = text,
    None => files.push(("daemon.json".into(), text)),
  }

  lodka_proto::pack(&files)
}

/// The Mac's HTTP and HTTPS proxies as `lodka status` shows them; None with neither set.
pub fn describe() -> Option<String> {
  let s = settings()?;
  let servers = [
    ("HTTP", kCFNetworkProxiesHTTPEnable, kCFNetworkProxiesHTTPProxy, kCFNetworkProxiesHTTPPort),
    (
      "HTTPS",
      kCFNetworkProxiesHTTPSEnable,
      kCFNetworkProxiesHTTPSProxy,
      kCFNetworkProxiesHTTPSPort,
    ),
  ];
  let mut out = Vec::new();
  for (name, on, host, port) in servers {
    if number(get(s.0, on)).is_some_and(|x| x != 0) {
      let host = string(get(s.0, host)).unwrap_or_default();
      out.push(format!("{name} {host}:{}", number(get(s.0, port)).unwrap_or(0)));
    }
  }

  (!out.is_empty()).then(|| out.join(", "))
}

/// The Mac's proxy settings now, as `scutil --proxy` shows them.
fn settings() -> Option<Cf> {
  Cf::own(CFNetworkCopySystemProxySettings())
}

/// The HTTP or HTTPS proxy the Mac's settings pick for `url`, as host and port; None for
/// straight: a host the bypass list names, none set, or only a PAC file or SOCKS proxy.
fn hop(url: &str) -> Option<(String, u16)> {
  let (s, u) = (settings()?, url_of(url)?);
  // SAFETY: a URL and settings held here; the list is ours to release.
  let list = Cf::own(unsafe { CFNetworkCopyProxiesForURL(u.0, s.0) })?;
  items(&list).into_iter().find_map(|x| {
    let kind = get(x, kCFProxyTypeKey);
    if !same(kind, kCFProxyTypeHTTP) && !same(kind, kCFProxyTypeHTTPS) {
      return None;
    }

    let host = string(get(x, kCFProxyHostNameKey))?;
    Some((host, u16::try_from(number(get(x, kCFProxyPortNumberKey))?).ok()?))
  })
}

// MARK: Requests

/// What a request to a proxy asks for: a tunnel (CONNECT), or a plain HTTP request with its whole
/// URL, as dockerd sends them; with the host, port and URL the Mac's settings are asked about.
#[derive(Debug, PartialEq)]
struct Target {
  tunnel: bool,
  host: String,
  port: u16,
  url: String,
}

impl Target {
  fn parse(first: &str) -> Option<Target> {
    let mut words = first.split(' ');
    let (method, target) = (words.next()?, words.next()?);
    let (tunnel, authority, default) = match method {
      "CONNECT" => (true, target, 443),
      _ => {
        let rest = target.strip_prefix("http://")?;
        (false, rest.split('/').next()?, 80)
      }
    };

    let (host, port) = match authority.rsplit_once(':') {
      Some((h, p)) if !h.is_empty() && (!h.contains(':') || h.ends_with(']')) => {
        (h, p.parse().ok()?)
      }
      _ if !tunnel => (authority, default),
      _ => return None,
    };

    let scheme = if tunnel { "https" } else { "http" };
    let url = match port == default {
      true => format!("{scheme}://{host}/"),
      false => format!("{scheme}://{host}:{port}/"),
    };

    Some(Target { tunnel, host: host.into(), port, url })
  }
}

/// A connection of dockerd's to lodka's proxy, from the guest.
pub fn serve(x: UnixStream) -> io::Result<()> {
  serve_with(x, hop)
}

/// One of dockerd's requests: to the proxy `pick` names for its URL, as it came, or straight.
/// One that can't be opened gets a 502 that says why.
fn serve_with(x: UnixStream, pick: fn(&str) -> Option<(String, u16)>) -> io::Result<()> {
  let mut r = BufReader::new(x.try_clone()?);
  let head = head(&mut r)?;
  let first = String::from_utf8_lossy(&head);
  let first = first.lines().next().unwrap_or_default();
  let Some(t) = Target::parse(first) else {
    return refuse(&x, &format!("not a request lodka takes: {first}"));
  };

  noted(describe());
  let via = pick(&t.url);
  let (host, port) = via.clone().unwrap_or((t.host.clone(), t.port));
  let to = match dial(&host, port) {
    Ok(x) => x,
    Err(e) => return refuse(&x, &format!("{host}:{port}: {e}")),
  };

  // What the reader took in past the head goes after it.
  let rest = r.buffer().to_vec();
  drop(r);
  match t.tunnel {
    true if via.is_none() => (&x).write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")?,
    true => (&to).write_all(&head)?,
    false => return plain(x, to, &[closing(&head), rest].concat()),
  }

  (&to).write_all(&rest)?;
  ports::relay(to, x)
}

/// A plain request's connection: dockerd's side to the server as it comes, the server's answer
/// back with `Connection: close` in its head, past any 1xx. Go keeps a connection to a proxy for
/// plain requests to any server, but this one is joined to the first one's server or proxy.
fn plain(x: UnixStream, to: TcpStream, sent: &[u8]) -> io::Result<()> {
  (&to).write_all(sent)?;
  let _ = x.set_read_timeout(Some(ports::RECHECK));
  let (x2, to2) = (x.try_clone()?, to.try_clone()?);
  let up = thread::Builder::new().spawn(move || {
    let _ = ports::copy(&mut &x2, &mut &to2);
    let _ = to2.shutdown(Shutdown::Write);
  })?;

  let mut r = BufReader::new(&to);
  let back = loop {
    let h = match head(&mut r) {
      Ok(x) => x,
      Err(e) => break Err(e),
    };

    let code = h.get(9..12).unwrap_or_default();
    if code.starts_with(b"1") && code != b"101" {
      (&x).write_all(&h)?;
      continue;
    }

    let h = if code == b"101" { h } else { closing(&h) };
    (&x).write_all(&[&h[..], r.buffer()].concat())?;
    break ports::copy(&mut r.into_inner(), &mut &x);
  };

  let _ = x.shutdown(Shutdown::Write);
  let _ = up.join();
  back
}

/// A head with `Connection: close` in place of what it said of the connection.
fn closing(head: &[u8]) -> Vec<u8> {
  let text = String::from_utf8_lossy(head);
  let mut out = String::new();
  for line in text.split_inclusive('\n') {
    let name = line.split(':').next().unwrap_or_default().trim().to_ascii_lowercase();
    if ["connection", "proxy-connection", "keep-alive"].contains(&name.as_str()) {
      continue;
    }

    if line.trim().is_empty() {
      out.push_str("Connection: close\r\n");
    }

    out.push_str(line);
  }

  out.into_bytes()
}

/// Logs the Mac's proxy as it changes, so the VM's log tells when it did.
fn noted(now: Option<String>) {
  static LAST: Mutex<Option<Option<String>>> = Mutex::new(None);
  let mut last = LAST.lock().unwrap_or_else(PoisonError::into_inner);
  if last.as_ref() != Some(&now) {
    eprintln!("lodka: the Mac's proxy: {}", now.as_deref().unwrap_or("none"));
    *last = Some(now);
  }
}

fn refuse(x: &UnixStream, why: &str) -> io::Result<()> {
  let body = format!("lodka: {why}\n");
  let head = "HTTP/1.1 502 Bad Gateway\r\nContent-Type: text/plain\r\nConnection: close";
  write!(&*x, "{head}\r\nContent-Length: {}\r\n\r\n{body}", body.len())
}

/// A request's head, up to and with its empty line.
fn head(r: &mut impl BufRead) -> io::Result<Vec<u8>> {
  let mut head = Vec::new();
  while !head.ends_with(b"\r\n\r\n") && !head.ends_with(b"\n\n") {
    if head.len() >= HEAD_MAX {
      return Err(io::Error::other("a request's head too long"));
    }

    let n = r.take((HEAD_MAX - head.len()) as u64).read_until(b'\n', &mut head)?;
    if n == 0 {
      return Err(io::ErrorKind::UnexpectedEof.into());
    }
  }

  Ok(head)
}

/// The first of the host's addresses that takes the connection in time.
fn dial(host: &str, port: u16) -> io::Result<TcpStream> {
  let host = host.trim_start_matches('[').trim_end_matches(']');
  let mut last = io::Error::other("no address");
  for addr in (host, port).to_socket_addrs()? {
    match TcpStream::connect_timeout(&addr, CONNECT_WAIT) {
      Ok(x) => return Ok(x),
      Err(e) => last = e,
    }
  }

  Err(last)
}

// MARK: CoreFoundation

/// A CoreFoundation object this code owns, released as it drops.
struct Cf(*const c_void);

impl Cf {
  fn own(x: *const c_void) -> Option<Cf> {
    // Made only when there is one: a Cf of null would release it as it drops.
    (!x.is_null()).then(|| Cf(x))
  }
}

impl Drop for Cf {
  fn drop(&mut self) {
    // SAFETY: an object of ours, released once.
    unsafe { CFRelease(self.0) };
  }
}

/// kCFStringEncodingUTF8.
const UTF8: u32 = 0x0800_0100;
/// kCFNumberSInt64Type.
const SINT64: isize = 4;

fn url_of(s: &str) -> Option<Cf> {
  // SAFETY: bytes of a str, copied by CoreFoundation.
  let s =
    Cf::own(unsafe { CFStringCreateWithBytes(null(), s.as_ptr(), s.len() as isize, UTF8, 0) })?;
  // SAFETY: a string held here.
  Cf::own(unsafe { CFURLCreateWithString(null(), s.0, null()) })
}

/// A dictionary's value for `key`, not ours; null when it has none or isn't one.
fn get(dict: *const c_void, key: *const c_void) -> *const c_void {
  // SAFETY: type checks on a live object before it is read as a dictionary.
  unsafe {
    if dict.is_null() || CFGetTypeID(dict) != CFDictionaryGetTypeID() {
      return null();
    }

    CFDictionaryGetValue(dict, key)
  }
}

fn same(a: *const c_void, b: *const c_void) -> bool {
  // SAFETY: CFEqual on live objects.
  !a.is_null() && !b.is_null() && unsafe { CFEqual(a, b) }
}

/// An array's items, not ours.
fn items(list: &Cf) -> Vec<*const c_void> {
  // SAFETY: an array held here, read within its count.
  unsafe {
    if CFGetTypeID(list.0) != CFArrayGetTypeID() {
      return Vec::new();
    }

    (0..CFArrayGetCount(list.0)).map(|i| CFArrayGetValueAtIndex(list.0, i)).collect()
  }
}

fn string(x: *const c_void) -> Option<String> {
  // SAFETY: a live string, its bytes read into a buffer of the length it asks for.
  unsafe {
    if x.is_null() || CFGetTypeID(x) != CFStringGetTypeID() {
      return None;
    }

    let range = CfRange { location: 0, length: CFStringGetLength(x) };
    let mut used = 0;
    CFStringGetBytes(x, range, UTF8, 0, 0, null_mut(), 0, &mut used);
    let mut out = vec![0u8; used.max(0) as usize];
    let range = CfRange { location: 0, length: CFStringGetLength(x) };
    CFStringGetBytes(x, range, UTF8, 0, 0, out.as_mut_ptr(), used, &mut used);
    String::from_utf8(out).ok()
  }
}

fn number(x: *const c_void) -> Option<i64> {
  // SAFETY: a live number, read into an i64.
  unsafe {
    if x.is_null() || CFGetTypeID(x) != CFNumberGetTypeID() {
      return None;
    }

    let mut n = 0i64;
    CFNumberGetValue(x, SINT64, (&raw mut n).cast()).then_some(n)
  }
}

#[repr(C)]
struct CfRange {
  location: isize,
  length: isize,
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
  fn CFRelease(x: *const c_void);
  fn CFGetTypeID(x: *const c_void) -> usize;
  fn CFEqual(a: *const c_void, b: *const c_void) -> bool;
  fn CFStringGetTypeID() -> usize;
  fn CFNumberGetTypeID() -> usize;
  fn CFArrayGetTypeID() -> usize;
  fn CFDictionaryGetTypeID() -> usize;
  fn CFStringCreateWithBytes(
    alloc: *const c_void,
    b: *const u8,
    len: isize,
    enc: u32,
    ext: u8,
  ) -> *const c_void;
  fn CFStringGetLength(s: *const c_void) -> isize;
  fn CFStringGetBytes(
    s: *const c_void,
    range: CfRange,
    enc: u32,
    loss: u8,
    ext: u8,
    buf: *mut u8,
    max: isize,
    used: *mut isize,
  ) -> isize;
  fn CFURLCreateWithString(
    alloc: *const c_void,
    s: *const c_void,
    base: *const c_void,
  ) -> *const c_void;
  fn CFArrayGetCount(a: *const c_void) -> isize;
  fn CFArrayGetValueAtIndex(a: *const c_void, i: isize) -> *const c_void;
  fn CFDictionaryGetValue(d: *const c_void, key: *const c_void) -> *const c_void;
  fn CFNumberGetValue(n: *const c_void, kind: isize, out: *mut c_void) -> bool;
}

#[link(name = "CFNetwork", kind = "framework")]
unsafe extern "C" {
  safe fn CFNetworkCopySystemProxySettings() -> *const c_void;
  fn CFNetworkCopyProxiesForURL(url: *const c_void, settings: *const c_void) -> *const c_void;
  safe static kCFProxyTypeKey: *const c_void;
  safe static kCFProxyHostNameKey: *const c_void;
  safe static kCFProxyPortNumberKey: *const c_void;
  safe static kCFProxyTypeHTTP: *const c_void;
  safe static kCFProxyTypeHTTPS: *const c_void;
  safe static kCFNetworkProxiesHTTPEnable: *const c_void;
  safe static kCFNetworkProxiesHTTPProxy: *const c_void;
  safe static kCFNetworkProxiesHTTPPort: *const c_void;
  safe static kCFNetworkProxiesHTTPSEnable: *const c_void;
  safe static kCFNetworkProxiesHTTPSProxy: *const c_void;
  safe static kCFNetworkProxiesHTTPSPort: *const c_void;
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn what_a_request_asks_for() {
    let t = |tunnel, host: &str, port, url: &str| {
      Some(Target { tunnel, host: host.into(), port, url: url.into() })
    };
    let cases = [
      (
        "CONNECT registry-1.docker.io:443 HTTP/1.1",
        t(true, "registry-1.docker.io", 443, "https://registry-1.docker.io/"),
      ),
      ("CONNECT r.example:5000 HTTP/1.1", t(true, "r.example", 5000, "https://r.example:5000/")),
      (
        "CONNECT [2001:db8::1]:443 HTTP/1.1",
        t(true, "[2001:db8::1]", 443, "https://[2001:db8::1]/"),
      ),
      (
        "GET http://deb.debian.org/debian/x HTTP/1.1",
        t(false, "deb.debian.org", 80, "http://deb.debian.org/"),
      ),
      (
        "HEAD http://r.example:5000/v2/ HTTP/1.1",
        t(false, "r.example", 5000, "http://r.example:5000/"),
      ),
    ];
    for (line, want) in cases {
      assert_eq!(Target::parse(line), want, "{line}");
    }

    for x in [
      "",
      "GET / HTTP/1.1",
      "GET https://a/ HTTP/1.1",
      "CONNECT a HTTP/1.1",
      "CONNECT a:x HTTP/1.1",
    ] {
      assert_eq!(Target::parse(x), None, "{x}");
    }
  }

  #[test]
  fn proxies_for_dockerd_unless_its_own() {
    let proxies = |files: &str| {
      let files = lodka_proto::unpack(&for_dockerd(files, 4321)).unwrap();
      let json = &files.iter().find(|x| x.0 == "daemon.json").unwrap().1;
      let v: serde_json::Value = serde_json::from_str(json).unwrap();
      (files.len(), v["proxies"].clone(), v["debug"].clone())
    };

    let (n, p, _) = proxies(&lodka_proto::pack(&[("ca/a.crt".into(), "x".into())]));
    assert_eq!(n, 2);
    assert_eq!(p["https-proxy"], "http://host.docker.internal:4321");
    assert_eq!(p["no-proxy"], NO_PROXY);
    let (n, p, debug) =
      proxies(&lodka_proto::pack(&[("daemon.json".into(), "{\"debug\": true}".into())]));
    assert_eq!((n, debug), (1, json!(true)));
    assert_eq!(p["http-proxy"], "http://host.docker.internal:4321");
    let mine = "{\"proxies\": {\"https-proxy\": \"http://p:1\"}}";
    let (_, p, _) = proxies(&lodka_proto::pack(&[("daemon.json".into(), mine.into())]));
    assert_eq!(p, json!({ "https-proxy": "http://p:1" }));
  }

  #[test]
  fn a_plain_request_closes() {
    let head = "GET http://a/x HTTP/1.1\r\nHost: a\r\nProxy-Connection: Keep-Alive\r\nconnection: \
                keep-alive\r\nAccept: */*\r\n\r\n";
    let want = "GET http://a/x HTTP/1.1\r\nHost: a\r\nAccept: */*\r\nConnection: close\r\n\r\n";
    assert_eq!(String::from_utf8(closing(head.as_bytes())).unwrap(), want);
  }

  /// dockerd's requests: a tunnel straight, one to a stand-in proxy as it came, and one that
  /// can't be opened.
  #[test]
  fn serves_requests() {
    let ask = |pick: fn(&str) -> Option<(String, u16)>, req: &[u8]| {
      let (mut c, x) = UnixStream::pair().unwrap();
      let server = thread::spawn(move || serve_with(x, pick).unwrap());
      c.write_all(req).unwrap();
      (c, server)
    };

    // The server the tunnel or the proxy is: it echoes what it gets.
    let far = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = far.local_addr().unwrap().port();
    thread::spawn(move || {
      for x in far.incoming().take(2) {
        let mut x = x.unwrap();
        let mut buf = [0u8; 256];
        let n = x.read(&mut buf).unwrap();
        x.write_all(&buf[..n]).unwrap();
      }
    });

    let straight: fn(&str) -> Option<(String, u16)> = |_| None;
    let req = format!("CONNECT 127.0.0.1:{port} HTTP/1.1\r\nHost: x\r\n\r\nhello");
    let (mut c, s) = ask(straight, req.as_bytes());
    let mut got = vec![0u8; "HTTP/1.1 200 Connection established\r\n\r\nhello".len()];
    c.read_exact(&mut got).unwrap();
    assert_eq!(got, b"HTTP/1.1 200 Connection established\r\n\r\nhello");
    drop(c);
    s.join().unwrap();

    static PORT: std::sync::OnceLock<u16> = std::sync::OnceLock::new();
    PORT.set(port).unwrap();
    let via: fn(&str) -> Option<(String, u16)> = |_| Some(("127.0.0.1".into(), *PORT.get()?));
    let req = b"CONNECT registry.example:443 HTTP/1.1\r\n\r\n";
    let (mut c, s) = ask(via, req);
    let mut got = vec![0u8; req.len()];
    c.read_exact(&mut got).unwrap();
    assert_eq!(got, req);
    drop(c);
    s.join().unwrap();

    // A plain request to a server that keeps its connections: it says so, and lodka says close.
    let keeps = TcpListener::bind("127.0.0.1:0").unwrap();
    let kport = keeps.local_addr().unwrap().port();
    let server = thread::spawn(move || {
      let (x, _) = keeps.accept().unwrap();
      let got = head(&mut BufReader::new(&x)).unwrap();
      let answer = "HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nConnection: keep-alive\r\n\
                    Content-Length: 2\r\n\r\nok";
      (&x).write_all(answer.as_bytes()).unwrap();
      String::from_utf8(got).unwrap()
    });

    let req = format!("GET http://127.0.0.1:{kport}/v2/ HTTP/1.1\r\nHost: a\r\n\r\n");
    let (c, s) = ask(straight, req.as_bytes());
    let want = "HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 2\r\n\
                Connection: close\r\n\r\nok";
    let mut got = vec![0u8; want.len()];
    (&c).read_exact(&mut got).unwrap();
    assert_eq!(String::from_utf8(got).unwrap(), want);
    assert!(server.join().unwrap().ends_with("Host: a\r\nConnection: close\r\n\r\n"));
    drop(c);
    s.join().unwrap();

    // Nothing at the server's port.
    let (mut c, s) = ask(straight, b"CONNECT 127.0.0.1:1 HTTP/1.1\r\n\r\n");
    let mut got = String::new();
    c.read_to_string(&mut got).unwrap();
    assert!(got.starts_with("HTTP/1.1 502 Bad Gateway\r\n"), "{got}");
    s.join().unwrap();
  }
}
