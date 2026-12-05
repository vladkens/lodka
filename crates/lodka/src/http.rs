// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! The bits of HTTP/1.1 a box's proxy and key gateway read and pass on: a message's head, and a
//! request's body as its head frames it, so nothing after it gets through with that head.
//! https://www.rfc-editor.org/rfc/rfc9112

use std::io::{self, BufRead, Read, Write};
use std::time::Duration;

use crate::bad;

/// The longest head lodka reads: request line or status line and headers.
const HEAD_MAX: usize = 64 * 1024;
/// The longest chunk-size line, with its extensions.
const LINE_MAX: usize = 4096;
/// How long a client of the box's may take over each read of its request: one that sends nothing
/// holds a thread of lodka's.
pub const REQUEST_WAIT: Duration = Duration::from_secs(60);

/// A request's or response's head: its first line and its headers, in order, as sent.
#[derive(Debug, Clone, PartialEq)]
pub struct Head {
  pub line: String,
  pub headers: Vec<(String, String)>,
}

impl Head {
  /// The next head on `r`; None when it ends before one starts.
  pub fn read(r: &mut impl BufRead) -> io::Result<Option<Head>> {
    let mut lines = Vec::new();
    let mut size = 0;
    loop {
      let mut x = Vec::new();
      let n = r.take((HEAD_MAX - size + 1) as u64).read_until(b'\n', &mut x)?;
      if n == 0 {
        return match lines.is_empty() {
          true => Ok(None),
          false => Err(bad("the head ended early")),
        };
      }

      size += n;
      if size > HEAD_MAX {
        return Err(bad("the head is too long"));
      }

      if !x.ends_with(b"\n") {
        return Err(bad("the head ended early"));
      }

      let x = String::from_utf8(x).map_err(|_| bad("a head's line isn't UTF-8"))?;
      let x = x.strip_suffix('\n').unwrap_or(&x);
      let x = x.strip_suffix('\r').unwrap_or(x);
      // A bare CR or NUL, which a server past lodka may read as a line's end.
      if x.bytes().any(|b| (b < 0x20 && b != b'\t') || b == 0x7f) {
        return Err(bad("a control character in the head"));
      }

      if x.is_empty() {
        break;
      }

      lines.push(x.to_string());
    }

    let mut lines = lines.into_iter();
    let line = lines.next().unwrap_or_default();
    let mut headers = Vec::new();
    for x in lines {
      // A line folded onto the one before (obs-fold) is refused, as RFC 9112 lets a proxy do.
      let (name, value) = x.split_once(':').ok_or_else(|| bad(format!("not a header: {x}")))?;
      if name.is_empty() || name.contains([' ', '\t']) {
        return Err(bad(format!("not a header: {x}")));
      }

      headers.push((name.to_string(), value.trim().to_string()));
    }

    Ok(Some(Head { line, headers }))
  }

  /// A request line's method, target and version.
  pub fn request(&self) -> io::Result<(&str, &str, &str)> {
    let mut it = self.line.split(' ');
    match (it.next(), it.next(), it.next(), it.next()) {
      (Some(m), Some(t), Some(v), None)
        if !m.is_empty() && !t.is_empty() && v.starts_with("HTTP/1.") =>
      {
        Ok((m, t, v))
      }
      _ => Err(bad(format!("not a request line: {}", self.line))),
    }
  }

  /// A status line's code.
  pub fn status(&self) -> io::Result<u16> {
    let mut it = self.line.split(' ');
    match (it.next(), it.next()) {
      (Some(v), Some(code)) if v.starts_with("HTTP/1.") => {
        code.parse().map_err(|_| bad(format!("not a status line: {}", self.line)))
      }
      _ => Err(bad(format!("not a status line: {}", self.line))),
    }
  }

  /// The first value of a header, by its name in any case.
  pub fn get(&self, name: &str) -> Option<&str> {
    self.headers.iter().find(|x| x.0.eq_ignore_ascii_case(name)).map(|x| x.1.as_str())
  }

  /// Every value of a header.
  fn all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> {
    self.headers.iter().filter(move |x| x.0.eq_ignore_ascii_case(name)).map(|x| x.1.as_str())
  }

  pub fn remove(&mut self, names: &[&str]) {
    self.headers.retain(|x| !names.iter().any(|n| x.0.eq_ignore_ascii_case(n)));
  }

  /// The header with this value alone.
  pub fn set(&mut self, name: &str, value: &str) {
    self.remove(&[name]);
    self.headers.push((name.to_string(), value.to_string()));
  }

  /// Whether a `Connection` header names this option, as `upgrade` or `close`.
  pub fn connection(&self, option: &str) -> bool {
    let mut opts = self.all("connection").flat_map(|x| x.split(','));
    opts.any(|x| x.trim().eq_ignore_ascii_case(option))
  }

  pub fn bytes(&self) -> Vec<u8> {
    let mut out = format!("{}\r\n", self.line);
    for (name, value) in &self.headers {
      out += &format!("{name}: {value}\r\n");
    }

    out += "\r\n";
    out.into_bytes()
  }

  /// How the body after this request's head ends.
  pub fn framing(&self) -> io::Result<Framing> {
    let te: Vec<&str> = self.all("transfer-encoding").collect();
    let lengths: Vec<&str> = self.all("content-length").collect();
    if !te.is_empty() {
      // Both would let one side see a body end where the other doesn't: a request smuggled in.
      if !lengths.is_empty() {
        return Err(bad("both Transfer-Encoding and Content-Length"));
      }

      let codings = te.join(",");
      let last = codings.rsplit(',').next().unwrap_or_default().trim();
      if !last.eq_ignore_ascii_case("chunked") {
        return Err(bad(format!("a request body in {codings}, not chunked")));
      }

      return Ok(Framing::Chunked);
    }

    let mut length = None;
    for x in lengths.iter().flat_map(|x| x.split(',')) {
      let x = x.trim();
      let n: u64 = match x.bytes().all(|b| b.is_ascii_digit()) {
        true => x.parse().map_err(|_| bad(format!("Content-Length {x}")))?,
        false => return Err(bad(format!("Content-Length {x}"))),
      };

      if length.is_some_and(|l| l != n) {
        return Err(bad("two Content-Lengths"));
      }

      length = Some(n);
    }

    Ok(Framing::Length(length.unwrap_or(0)))
  }
}

#[derive(Debug, PartialEq)]
pub enum Framing {
  Length(u64),
  Chunked,
}

/// Copies a request's body as `framing` says, and nothing after it.
pub fn body(framing: Framing, from: &mut impl BufRead, to: &mut impl Write) -> io::Result<()> {
  match framing {
    Framing::Length(n) => {
      if io::copy(&mut from.take(n), to)? < n {
        return Err(bad("the body ended early"));
      }
    }
    Framing::Chunked => while chunk(from, to)? {},
  }

  to.flush()
}

/// Copies a chunk of a chunked body, its size line and end written anew with CRLF and no
/// extensions; false after the last one, whose trailers are dropped.
fn chunk(from: &mut impl BufRead, to: &mut impl Write) -> io::Result<bool> {
  let size = chunk_size(&read_line(from)?).ok_or_else(|| bad("not a chunk's size"))?;
  to.write_all(format!("{size:x}\r\n").as_bytes())?;
  if size == 0 {
    while !end(&read_line(from)?) {}
    to.write_all(b"\r\n")?;
    return Ok(false);
  }

  if io::copy(&mut from.take(size), to)? < size {
    return Err(bad("the body ended early"));
  }

  if !end(&read_line(from)?) {
    return Err(bad("a chunk longer than its size"));
  }

  to.write_all(b"\r\n")?;
  Ok(true)
}

fn end(line: &[u8]) -> bool {
  line == b"\r\n" || line == b"\n"
}

/// A chunk's size, hex digits only (from_str_radix takes a `+` too), before any extension.
fn chunk_size(line: &[u8]) -> Option<u64> {
  let x = std::str::from_utf8(line).ok()?;
  let x = x.strip_suffix('\n')?;
  let x = x.strip_suffix('\r').unwrap_or(x);
  let x = x.split(';').next()?.trim_end_matches([' ', '\t']);
  let hex = !x.is_empty() && x.len() <= 16 && x.bytes().all(|b| b.is_ascii_hexdigit());
  hex.then(|| u64::from_str_radix(x, 16).ok()).flatten()
}

/// A line of a chunked body, with its end.
fn read_line(r: &mut impl BufRead) -> io::Result<Vec<u8>> {
  let mut x = Vec::new();
  r.take(LINE_MAX as u64).read_until(b'\n', &mut x)?;
  if !x.ends_with(b"\n") {
    return Err(bad("the body ended early"));
  }

  Ok(x)
}

/// Passes on the response to a request sent with `Connection: close`, `close` for the client
/// too, and all after it; a 1xx before it as it is. Returns the status: at 101 the caller joins
/// the two connections, `from`'s buffer first.
pub fn response(from: &mut impl BufRead, to: &mut impl Write) -> io::Result<u16> {
  let mut head = loop {
    let head = Head::read(from)?.ok_or_else(|| bad("no response"))?;
    match head.status()? {
      100 | 102..=199 => to.write_all(&head.bytes())?,
      _ => break head,
    }
  };

  let status = head.status()?;
  if status != 101 {
    head.remove(&["keep-alive"]);
    head.set("connection", "close");
  }

  to.write_all(&head.bytes())?;
  if status != 101 {
    io::copy(from, to)?;
  }

  to.flush()?;
  Ok(status)
}

/// Whether a request waits for `100 Continue` before it sends its body.
pub fn continues(head: &Head) -> bool {
  head.get("expect").is_some_and(|x| x.eq_ignore_ascii_case("100-continue"))
}

/// Answers a request lodka won't pass on, and why, in a body of plain text.
pub fn refuse(to: &mut impl Write, status: u16, reason: &str, why: &str) -> io::Result<()> {
  let body = format!("lodka: {why}\n");
  let head = format!(
    "HTTP/1.1 {status} {reason}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: \
     {}\r\nConnection: close\r\n\r\n",
    body.len()
  );
  to.write_all(head.as_bytes())?;
  to.write_all(body.as_bytes())?;
  to.flush()
}

#[cfg(test)]
mod tests {
  use std::io::BufReader;

  use super::*;

  fn head(text: &str) -> io::Result<Option<Head>> {
    Head::read(&mut BufReader::new(text.as_bytes()))
  }

  #[test]
  fn reads_a_head_and_leaves_the_body() {
    let text = "POST /v1/messages HTTP/1.1\r\nHost: x\r\nX-Api-Key:  k \r\n\r\nbody";
    let mut r = BufReader::new(text.as_bytes());
    let h = Head::read(&mut r).unwrap().unwrap();
    assert_eq!(h.request().unwrap(), ("POST", "/v1/messages", "HTTP/1.1"));
    assert_eq!(h.get("x-api-key"), Some("k"));
    let mut rest = String::new();
    r.read_to_string(&mut rest).unwrap();
    assert_eq!(rest, "body");

    assert_eq!(head("").unwrap(), None);
    for x in [
      "GET / HTTP/1.1\r\nHost: x\r\n",
      "GET / HTTP/1.1\r\n folded\r\n\r\n",
      "GET / HTTP/1.1\r\nBad Name: x\r\n\r\n",
      "GET / HTTP/1.1\r\nX: a\rb\r\n\r\n",
      "GET /\r HTTP/1.1\r\n\r\n",
      "GET / HTTP/1.1\r\nX\0: a\r\n\r\n",
      "GET / HTTP/1.1\r\nX: a\x7f\r\n\r\n",
    ] {
      assert!(head(x).is_err(), "{x:?}");
    }

    let long = format!("GET / HTTP/1.1\r\nX: {}\r\n\r\n", "a".repeat(HEAD_MAX));
    assert!(head(&long).is_err());
    for x in ["GET /", "GET / HTTP/2", "GET  / HTTP/1.1", "GET / HTTP/1.1 x"] {
      let h = Head { line: x.into(), headers: vec![] };
      assert!(h.request().is_err(), "{x}");
    }
  }

  #[test]
  fn headers_change() {
    let mut h = head(
      "GET / HTTP/1.1\r\nA: 1\r\nCookie: c\r\na: 2\r\nConnection: keep-alive, Upgrade\r\n\r\n",
    )
    .unwrap()
    .unwrap();
    assert!(h.connection("upgrade") && !h.connection("close"));
    h.set("a", "3");
    h.remove(&["cookie"]);
    let want = "GET / HTTP/1.1\r\nConnection: keep-alive, Upgrade\r\na: 3\r\n\r\n";
    assert_eq!(String::from_utf8(h.bytes()).unwrap(), want);
  }

  /// The body as its head frames it, and what follows it left on the connection.
  fn framed(headers: &str, body: &str) -> io::Result<(String, String)> {
    let text = format!("POST / HTTP/1.1\r\n{headers}\r\n{body}");
    let mut r = BufReader::new(text.as_bytes());
    let h = Head::read(&mut r)?.unwrap();
    let mut out = Vec::new();
    super::body(h.framing()?, &mut r, &mut out)?;
    let mut rest = String::new();
    r.read_to_string(&mut rest)?;
    Ok((String::from_utf8(out).unwrap(), rest))
  }

  #[test]
  fn a_body_and_nothing_after_it() {
    let next = "GET /v1/files HTTP/1.1\r\nX-Api-Key: theirs\r\n\r\n";
    let (body, rest) = framed("Content-Length: 5\r\n", &format!("hello{next}")).unwrap();
    assert_eq!((body.as_str(), rest.as_str()), ("hello", next));

    let chunks = "5;x=y\r\nhello\n0\r\nT: v\r\n\r\n";
    let (body, rest) =
      framed("Transfer-Encoding: chunked\r\n", &format!("{chunks}{next}")).unwrap();
    assert_eq!((body.as_str(), rest.as_str()), ("5\r\nhello\r\n0\r\n\r\n", next));

    let (body, rest) = framed("", next).unwrap();
    assert_eq!((body.as_str(), rest.as_str()), ("", next));
    assert_eq!(framed("Content-Length: 5, 5\r\n", "hello").unwrap().0, "hello");
  }

  #[test]
  fn a_smuggling_body_is_refused() {
    for (headers, body) in [
      ("Content-Length: 5\r\nTransfer-Encoding: chunked\r\n", "0\r\n\r\n"),
      ("Content-Length: 5\r\nContent-Length: 6\r\n", "hello!"),
      ("Content-Length: -5\r\n", ""),
      ("Content-Length: +5\r\n", "hello"),
      ("Transfer-Encoding: chunked, gzip\r\n", ""),
      ("Transfer-Encoding: chunked\r\n", "5\r\nhello world\r\n0\r\n\r\n"),
      ("Transfer-Encoding: chunked\r\n", "zz\r\n"),
      ("Transfer-Encoding: chunked\r\n", "+5\r\nhello\r\n0\r\n\r\n"),
      ("Transfer-Encoding: chunked\r\n", " 5\r\nhello\r\n0\r\n\r\n"),
      ("Transfer-Encoding: chunked\r\n", "5\rx\r\nhello\r\n0\r\n\r\n"),
      ("Transfer-Encoding: chunked\r\n", "5\r\nhel"),
      ("Content-Length: 5\r\n", "hel"),
    ] {
      assert!(framed(headers, body).is_err(), "{headers:?} {body:?}");
    }
  }

  #[test]
  fn a_response_closes() {
    let up = "HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 429 Too Many Requests\r\nRetry-After: 3\r\n\
              Connection: keep-alive\r\nKeep-Alive: timeout=5\r\nContent-Length: 2\r\n\r\n{}";
    let mut out = Vec::new();
    assert_eq!(response(&mut BufReader::new(up.as_bytes()), &mut out).unwrap(), 429);
    let want = "HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 429 Too Many Requests\r\nRetry-After: 3\r\n\
                Content-Length: 2\r\nconnection: close\r\n\r\n{}";
    assert_eq!(String::from_utf8(out).unwrap(), want);

    let up =
      "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\nws";
    let mut r = BufReader::new(up.as_bytes());
    let mut out = Vec::new();
    assert_eq!(response(&mut r, &mut out).unwrap(), 101);
    assert!(String::from_utf8(out).unwrap().ends_with("Connection: Upgrade\r\n\r\n"));
    assert_eq!(r.buffer(), b"ws");
  }
}
