// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! A TLS client connection over Network.framework: the key gateway's way to the models' APIs,
//! with the Mac's own trust store and no TLS library in lodka. Its callbacks run on a queue of
//! the connection's own; reads and writes here wait for them.

use std::ffi::{CString, c_char, c_void};
use std::io::{self, Read, Write};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use block2::{Block, RcBlock};

use crate::bad;

/// How long a connection may take: DNS, TCP and the handshake.
const CONNECT_WAIT: Duration = Duration::from_secs(30);
/// How long a read or a write may wait: a model may think long before its first byte, and a
/// streamed answer sends pings in between.
const IO_WAIT: Duration = Duration::from_secs(15 * 60);
/// TCP keepalive's idle time, probes and their interval, in seconds: a server gone without a FIN
/// (the Mac asleep, another network) fails a WebSocket, which waits forever, in two minutes.
const KEEPALIVE: (u32, u32, u32) = (60, 4, 15);

type Handle = *mut c_void;

// nw_connection_state_t and nw_error_domain_t, from Network.framework's connection.h and error.h.
const WAITING: i32 = 1;
const READY: i32 = 3;
const FAILED: i32 = 4;
const CANCELLED: i32 = 5;
const POSIX: i32 = 1;
const DNS: i32 = 2;
const TLS: i32 = 3;

#[link(name = "Network", kind = "framework")]
unsafe extern "C" {
  static _nw_parameters_configure_protocol_default_configuration: Handle;
  static _nw_content_context_default_message: Handle;
  static _nw_content_context_final_send: Handle;
  fn nw_parameters_create_secure_tcp(tls: Handle, tcp: &Block<dyn Fn(Handle)>) -> Handle;
  fn nw_tcp_options_set_enable_keepalive(options: Handle, enable: bool);
  fn nw_tcp_options_set_keepalive_idle_time(options: Handle, seconds: u32);
  fn nw_tcp_options_set_keepalive_count(options: Handle, count: u32);
  fn nw_tcp_options_set_keepalive_interval(options: Handle, seconds: u32);
  fn nw_endpoint_create_host(host: *const c_char, port: *const c_char) -> Handle;
  fn nw_connection_create(endpoint: Handle, parameters: Handle) -> Handle;
  fn nw_connection_set_queue(conn: Handle, queue: Handle);
  fn nw_connection_set_state_changed_handler(conn: Handle, handler: &Block<dyn Fn(i32, Handle)>);
  fn nw_connection_start(conn: Handle);
  fn nw_connection_cancel(conn: Handle);
  fn nw_connection_send(
    conn: Handle,
    content: Handle,
    context: Handle,
    is_complete: bool,
    completion: &Block<dyn Fn(Handle)>,
  );
  fn nw_connection_receive(
    conn: Handle,
    min: u32,
    max: u32,
    completion: &Block<dyn Fn(Handle, Handle, u8, Handle)>,
  );
  fn nw_error_get_error_code(error: Handle) -> i32;
  fn nw_error_get_error_domain(error: Handle) -> i32;
  fn nw_release(obj: Handle);
}

unsafe extern "C" {
  fn dispatch_queue_create(label: *const c_char, attr: Handle) -> Handle;
  fn dispatch_data_create(buf: *const c_void, size: usize, queue: Handle, free: Handle) -> Handle;
  fn dispatch_data_create_map(data: Handle, buf: *mut *const c_void, size: *mut usize) -> Handle;
  fn dispatch_release(obj: Handle);
}

/// A TLS connection to a host, its certificate checked as Safari checks it. Read and written
/// through `&Tls`, from two threads at once if need be; cancelled when dropped.
pub struct Tls {
  conn: Handle,
  queue: Handle,
  eof: AtomicBool,
  /// Reads wait as long as the server is quiet, not IO_WAIT: a WebSocket's.
  forever: AtomicBool,
}

// SAFETY: a connection's functions may be called from any thread; its callbacks run on its
// queue, and nothing here is changed but `eof` and `forever`, atomics.
unsafe impl Send for Tls {}
// SAFETY: as for Send.
unsafe impl Sync for Tls {}

impl Tls {
  /// Connects to `host:port` with TLS 1.2 or 1.3, offering no ALPN: the server speaks HTTP/1.1.
  pub fn connect(host: &str, port: u16) -> io::Result<Tls> {
    let c_host = CString::new(host).map_err(|_| bad(format!("{host:?}: not a host")))?;
    let c_port = CString::new(port.to_string()).map_err(|_| bad("not a port"))?;
    let (tx, rx) = mpsc::sync_channel(4);
    let changed = RcBlock::new(move |state: i32, error: Handle| {
      let res = match state {
        READY => Ok(()),
        WAITING | FAILED => Err(error_of(error)),
        CANCELLED => Err(io::Error::from(io::ErrorKind::ConnectionAborted)),
        _ => return,
      };

      let _ = tx.try_send(res);
    });

    let tcp = RcBlock::new(|options: Handle| {
      let (idle, count, interval) = KEEPALIVE;
      // SAFETY: Network.framework calls this with the TCP options it is making the parameters of.
      unsafe {
        nw_tcp_options_set_enable_keepalive(options, true);
        nw_tcp_options_set_keepalive_idle_time(options, idle);
        nw_tcp_options_set_keepalive_count(options, count);
        nw_tcp_options_set_keepalive_interval(options, interval);
      }
    });

    // SAFETY: each object made here is released once: the endpoint and parameters when the
    // connection holds them, the connection and its queue by Tls's drop.
    let tls = unsafe {
      let params = nw_parameters_create_secure_tcp(
        _nw_parameters_configure_protocol_default_configuration,
        &tcp,
      );
      let endpoint = nw_endpoint_create_host(c_host.as_ptr(), c_port.as_ptr());
      if params.is_null() || endpoint.is_null() {
        return Err(bad(format!("{host}:{port}: no endpoint")));
      }

      let conn = nw_connection_create(endpoint, params);
      nw_release(endpoint);
      nw_release(params);
      if conn.is_null() {
        return Err(bad(format!("{host}:{port}: no connection")));
      }

      let queue = dispatch_queue_create(c"lodka.tls".as_ptr(), null_mut());
      nw_connection_set_queue(conn, queue);
      nw_connection_set_state_changed_handler(conn, &changed);
      nw_connection_start(conn);
      Tls { conn, queue, eof: AtomicBool::new(false), forever: AtomicBool::new(false) }
    };

    match rx.recv_timeout(CONNECT_WAIT) {
      Ok(Ok(())) => Ok(tls),
      Ok(Err(e)) => Err(io::Error::new(e.kind(), format!("{host}:{port}: {e}"))),
      Err(_) => Err(io::Error::new(io::ErrorKind::TimedOut, format!("{host}:{port}: timed out"))),
    }
  }

  pub fn wait_forever(&self) {
    self.forever.store(true, Ordering::Relaxed);
  }

  /// Closes the sending side, a TCP FIN after TLS's close_notify; reads go on.
  pub fn close_write(&self) -> io::Result<()> {
    // SAFETY: the connection is open until dropped; a send with no content ends the stream.
    let context = unsafe { _nw_content_context_final_send };
    self.send(null_mut(), context)
  }

  fn send(&self, data: Handle, context: Handle) -> io::Result<()> {
    let (tx, rx) = mpsc::sync_channel(1);
    let done = RcBlock::new(move |error: Handle| {
      let _ = tx.try_send(if error.is_null() { Ok(()) } else { Err(error_of(error)) });
    });

    // SAFETY: the connection holds `data` as long as it needs it.
    unsafe { nw_connection_send(self.conn, data, context, true, &done) };
    wait(rx)
  }
}

impl Read for &Tls {
  fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
    if buf.is_empty() || self.eof.load(Ordering::Relaxed) {
      return Ok(0);
    }

    let (tx, rx) = mpsc::sync_channel(1);
    // A C bool, which objc2 takes as a byte: Rust's bool isn't safe in a block.
    let done = RcBlock::new(move |content: Handle, _: Handle, complete: u8, error: Handle| {
      let data = bytes(content);
      let res = match error.is_null() || !data.is_empty() {
        true => Ok((data, complete != 0)),
        false => Err(error_of(error)),
      };

      let _ = tx.try_send(res);
    });

    let max = buf.len().min(u32::MAX as usize) as u32;
    // SAFETY: the connection is open until dropped; the completion runs once, on its queue.
    unsafe { nw_connection_receive(self.conn, 1, max, &done) };
    // A receive that timed out would take the next bytes with it: the connection ends then.
    let (data, complete) = match self.forever.load(Ordering::Relaxed) {
      true => rx.recv().map_err(|_| io::Error::from(io::ErrorKind::ConnectionAborted))??,
      false => wait(rx)?,
    };
    // On a stream, complete is its end: the server's FIN.
    if complete {
      self.eof.store(true, Ordering::Relaxed);
    }

    let n = data.len().min(buf.len());
    buf[..n].copy_from_slice(&data[..n]);
    Ok(n)
  }
}

impl Write for &Tls {
  fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
    if buf.is_empty() {
      return Ok(0);
    }

    // SAFETY: with no destructor given, dispatch_data_create copies `buf`; released here once
    // the send has it.
    let data =
      unsafe { dispatch_data_create(buf.as_ptr().cast(), buf.len(), null_mut(), null_mut()) };
    // SAFETY: as in close_write.
    let context = unsafe { _nw_content_context_default_message };
    let res = self.send(data, context);
    // SAFETY: made above, released once.
    unsafe { dispatch_release(data) };
    res.map(|()| buf.len())
  }

  fn flush(&mut self) -> io::Result<()> {
    Ok(())
  }
}

impl Drop for Tls {
  fn drop(&mut self) {
    // SAFETY: made in connect, released once; the connection holds its queue until it's done.
    unsafe {
      nw_connection_cancel(self.conn);
      nw_release(self.conn);
      dispatch_release(self.queue);
    }
  }
}

fn wait<T>(rx: mpsc::Receiver<io::Result<T>>) -> io::Result<T> {
  match rx.recv_timeout(IO_WAIT) {
    Ok(x) => x,
    Err(_) => Err(io::Error::from(io::ErrorKind::TimedOut)),
  }
}

/// A dispatch_data_t's bytes, copied: it is valid only while the callback that got it runs.
fn bytes(data: Handle) -> Vec<u8> {
  if data.is_null() {
    return Vec::new();
  }

  let (mut ptr, mut size) = (null::<c_void>(), 0usize);
  // SAFETY: the map is one buffer of `size` bytes at `ptr`, valid until it is released.
  unsafe {
    let map = dispatch_data_create_map(data, &mut ptr, &mut size);
    let out = match ptr.is_null() || size == 0 {
      true => Vec::new(),
      false => std::slice::from_raw_parts(ptr.cast::<u8>(), size).to_vec(),
    };

    if !map.is_null() {
      dispatch_release(map);
    }

    out
  }
}

/// An nw_error_t as io::Error: a POSIX error as one, DNS and TLS errors with their codes.
fn error_of(error: Handle) -> io::Error {
  if error.is_null() {
    return bad("the connection failed");
  }

  // SAFETY: the error is valid while the callback that got it runs.
  let (domain, code) =
    unsafe { (nw_error_get_error_domain(error), nw_error_get_error_code(error)) };
  match domain {
    POSIX => io::Error::from_raw_os_error(code),
    DNS => bad(format!("DNS error {code}")),
    // An OSStatus, as Security's SecBase.h has them: -9807 is an untrusted certificate.
    TLS => bad(format!("TLS error {code}")),
    _ => bad(format!("network error {domain}:{code}")),
  }
}

#[cfg(test)]
mod tests {
  use std::net::TcpListener;
  use std::thread;

  use super::*;

  #[test]
  fn a_server_without_tls_fails() {
    let _lock = crate::tests::binding();
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    thread::spawn(move || {
      let (mut c, _) = l.accept().unwrap();
      let _ = c.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
    });

    assert!(Tls::connect("127.0.0.1", port).is_err());
  }

  #[test]
  fn a_closed_port_fails() {
    let _lock = crate::tests::binding();
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let e = Tls::connect("127.0.0.1", port).err().unwrap();
    assert!(e.to_string().starts_with(&format!("127.0.0.1:{port}: ")), "{e}");
  }

  #[test]
  #[ignore = "reaches example.com"]
  fn a_request_over_tls() {
    let tls = Tls::connect("example.com", 443).unwrap();
    (&tls).write_all(b"GET / HTTP/1.1\r\nHost: example.com\r\nConnection: close\r\n\r\n").unwrap();
    let mut out = String::new();
    (&tls).read_to_string(&mut out).unwrap();
    assert!(out.starts_with("HTTP/1.1 200 "), "{out}");
    assert!(out.contains("</html>"));
  }
}
