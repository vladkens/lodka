// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! The key gateway: a box's requests to a model's API, plain HTTP to the guest's port 3129 as
//! `http://127.0.0.1:3129/NAME/…`, which lodka on the Mac sends on over TLS to the API NAME
//! stands for, with the user's key in place of whatever the agent sent. The key never enters the
//! box: the agent holds a stand-in, and a key of its own goes nowhere. One request per
//! connection, its body as its head frames it and no further, so nothing after it gets the key.

use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::{fs, thread};

use crate::egress;
use crate::http::{self, Head};
use crate::ports::Patient;
use crate::tls::Tls;

/// What the agent holds in place of a key: anything would do.
pub const STAND_IN: &str = "lodka";
/// A `claude setup-token` token, a year's OAuth token for a Claude subscription, starts so; it
/// goes as a bearer with this beta, as Claude Code sends it.
const OAUTH_PREFIX: &str = "sk-ant-oat";
const OAUTH_BETA: &str = "oauth-2025-04-20";

/// The headers that may carry a key, or the agent's own state, which never reach the API: any
/// key is the user's. And those of this connection alone.
const DROP: [&str; 13] = [
  "authorization",
  "x-api-key",
  "x-goog-api-key",
  "api-key",
  "proxy-authorization",
  "cookie",
  "host",
  "connection",
  "keep-alive",
  "proxy-connection",
  "te",
  "trailer",
  "expect",
];

/// An API the gateway reaches: by its name, at its URL, with the key in a header.
#[derive(Debug, Clone, PartialEq)]
pub struct Api {
  pub name: String,
  pub host: String,
  pub port: u16,
  /// The URL's path, which each request's goes after: none or `/…`, no `/` at the end.
  pub base: String,
  /// Lowercase; `authorization` takes `Bearer KEY`.
  pub header: String,
}

/// Query parameters that carry a key, Google's `key` among them: a key of the agent's own
/// there would go beside the user's.
const KEY_PARAMS: [&str; 5] = ["key", "api_key", "apikey", "api-key", "access_token"];

/// Those built in, by name, URL and header.
const BUILT_IN: [(&str, &str, &str); 3] = [
  ("anthropic", "https://api.anthropic.com", "x-api-key"),
  ("openai", "https://api.openai.com", "authorization"),
  ("gemini", "https://generativelanguage.googleapis.com", "x-goog-api-key"),
];

impl Api {
  /// A `key = NAME URL [HEADER]` line's value.
  pub fn parse(value: &str) -> Result<Api, String> {
    let words: Vec<&str> = value.split_whitespace().collect();
    match words[..] {
      [name, url] => Api::new(name, url, "authorization"),
      [name, url, header] => Api::new(name, url, header),
      _ => Err(format!("key = NAME URL [HEADER]: {value}")),
    }
  }

  fn new(name: &str, url: &str, header: &str) -> Result<Api, String> {
    if !valid_name(name) {
      return Err(format!("{name}: a name of a-z, 0-9 and -"));
    }

    let rest = url.strip_prefix("https://").ok_or_else(|| format!("{url}: not https://"))?;
    let (authority, base) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let (host, port) = match authority.rsplit_once(':') {
      Some((host, port)) => (host, port.parse().map_err(|_| format!("{url}: not a port"))?),
      None => (authority, 443),
    };

    let token = |x: &str| !x.is_empty() && x.bytes().all(|b| b.is_ascii_graphic());
    if host.is_empty() || !token(host) || host.contains(['/', '@', '?', '#', '[']) {
      return Err(format!("{url}: no host"));
    }

    if !base.bytes().all(|b| b.is_ascii_graphic()) || base.contains(['?', '#']) {
      return Err(format!("{url}: not a path"));
    }

    if !token(header) || header.contains(':') {
      return Err(format!("{header}: not a header"));
    }

    Ok(Api {
      name: name.into(),
      host: host.to_ascii_lowercase(),
      port,
      base: base.trim_end_matches('/').into(),
      header: header.to_ascii_lowercase(),
    })
  }

  /// The headers with the key: `Bearer KEY` in `authorization`, else the key as it is.
  fn auth(&self, key: &str) -> Vec<(String, String)> {
    if self.name == "anthropic" && key.starts_with(OAUTH_PREFIX) {
      return vec![("authorization".into(), format!("Bearer {key}"))];
    }

    match self.header.as_str() {
      "authorization" => vec![(self.header.clone(), format!("Bearer {key}"))],
      _ => vec![(self.header.clone(), key.into())],
    }
  }
}

/// An API's name, a key file's too.
pub fn valid_name(x: &str) -> bool {
  (1..=32).contains(&x.len())
    && x.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    && !x.starts_with('-')
}

/// A key, as it can go in a header: printable ASCII, no spaces.
pub fn valid_key(x: &str) -> bool {
  !x.is_empty() && x.len() <= 4096 && x.bytes().all(|b| b.is_ascii_graphic())
}

/// The built-in APIs and lodka.conf's `key` lines, a line taking a built-in's name in its place.
pub fn apis(custom: &[Api]) -> Vec<Api> {
  let mut out: Vec<Api> = BUILT_IN
    .iter()
    .filter(|x| !custom.iter().any(|c| c.name == x.0))
    .map(|&(name, url, header)| Api::new(name, url, header).expect("a built-in API"))
    .collect();
  out.extend(custom.iter().cloned());
  out
}

/// The user's key for an API, if they set one in `dir`: `lodka box key NAME`.
pub fn key(dir: &Path, name: &str) -> Option<String> {
  let x = fs::read_to_string(dir.join(name)).ok()?;
  Some(x.trim().to_string()).filter(|x| valid_key(x))
}

/// Serves one connection from the box: one request to an API, with the key from `keys`, and its
/// answer.
pub fn serve(apis: &[Api], keys: &Path, s: UnixStream) -> io::Result<()> {
  let mut r = BufReader::new(Patient::new(s.try_clone()?, Some(http::REQUEST_WAIT))?);
  let mut w = s.try_clone()?;
  let Some(head) = Head::read(&mut r)? else { return Ok(()) };
  let continues = http::continues(&head);
  let (api, head) = match request(apis, head, |x| key(keys, x)) {
    Ok(x) => x,
    Err((status, reason, why)) => {
      egress::log(&format!("gateway: {why}"));
      return http::refuse(&mut w, status, reason, &why);
    }
  };

  let framing = match head.framing() {
    Ok(x) => x,
    Err(e) => return http::refuse(&mut w, 400, "Bad Request", &e.to_string()),
  };

  let line = head.line.split('?').next().unwrap_or_default().to_string();
  let tls = match Tls::connect(&api.host, api.port) {
    Ok(x) => x,
    Err(e) => {
      egress::log(&format!("gateway: {}: {e}", api.name));
      return http::refuse(&mut w, 502, "Bad Gateway", &format!("{}: {e}", api.name));
    }
  };

  if continues {
    w.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
  }

  let mut up = BufWriter::with_capacity(64 * 1024, &tls);
  up.write_all(&head.bytes())?;
  http::body(framing, &mut r, &mut up)?;
  drop(up);

  let mut down = BufReader::with_capacity(64 * 1024, &tls);
  let status = http::response(&mut down, &mut w)?;
  egress::log(&format!("gateway: {} {line} {status}", api.name));
  if status != 101 {
    return Ok(());
  }

  // A WebSocket: both ways until each side is done, however long it is quiet.
  r.get_mut().wait = None;
  tls.wait_forever();
  w.write_all(down.buffer())?;
  let n = down.buffer().len();
  down.consume(n);
  thread::scope(|sc| {
    sc.spawn(|| {
      let _ = io::copy(&mut r, &mut &tls);
      let _ = tls.close_write();
    });
    let _ = io::copy(&mut down, &mut w);
    let _ = s.shutdown(Shutdown::Write);
  });

  Ok(())
}

type Refusal = (u16, &'static str, String);

/// The API a request is for and its head as the API gets it, with the user's key; or why not.
fn request(
  apis: &[Api],
  mut head: Head,
  key: impl Fn(&str) -> Option<String>,
) -> Result<(Api, Head), Refusal> {
  let bad = |e: io::Error| (400, "Bad Request", e.to_string());
  let (method, target, _) = head.request().map_err(bad)?;
  let path =
    target.strip_prefix('/').ok_or((400, "Bad Request", format!("{target}: not a path")))?;
  let (name, rest) = path.split_at(path.find(['/', '?']).unwrap_or(path.len()));
  let rest = if rest.starts_with('/') { rest.to_string() } else { format!("/{rest}") };
  let rest = without_keys(&rest);
  let Some(api) = apis.iter().find(|x| x.name == name) else {
    let names: Vec<&str> = apis.iter().map(|x| x.name.as_str()).collect();
    let why = format!("no API {name:?}: {}, or a key line in lodka.conf", names.join(", "));
    return Err((404, "Not Found", why));
  };

  let Some(key) = key(name) else {
    let why = format!("no key for {name}: lodka box key {name} on the Mac sets it");
    return Err((401, "Unauthorized", why));
  };

  let upgrade = head.connection("upgrade") && head.get("upgrade").is_some();
  let line = format!("{method} {}{rest} HTTP/1.1", api.base);
  let mut beta: Vec<String> = head
    .headers
    .iter()
    .filter(|x| x.0.eq_ignore_ascii_case("anthropic-beta"))
    .flat_map(|x| x.1.split(',').map(|x| x.trim().to_string()))
    .filter(|x| !x.is_empty())
    .collect();

  head.line = line;
  head.remove(&DROP);
  head.remove(&[api.header.as_str()]);
  if !upgrade {
    head.remove(&["upgrade"]);
  }

  let host = match api.port {
    443 => api.host.clone(),
    port => format!("{}:{port}", api.host),
  };

  head.set("host", &host);
  let auth = api.auth(&key);
  for (name, value) in &auth {
    head.set(name, value);
  }

  // The subscription's token goes with its beta, which Claude Code sends: another agent may not.
  if api.name == "anthropic"
    && key.starts_with(OAUTH_PREFIX)
    && !beta.iter().any(|x| x == OAUTH_BETA)
  {
    beta.push(OAUTH_BETA.into());
    head.set("anthropic-beta", &beta.join(","));
  }

  head.set("connection", if upgrade { "upgrade" } else { "close" });
  Ok((api.clone(), head))
}

/// A path without the query parameters that carry a key, their names compared decoded.
fn without_keys(target: &str) -> String {
  let Some((path, query)) = target.split_once('?') else { return target.into() };
  let key = |x: &&str| {
    let name = decode(x.split('=').next().unwrap_or_default());
    KEY_PARAMS.iter().any(|k| name.eq_ignore_ascii_case(k))
  };

  let kept: Vec<&str> = query.split('&').filter(|x| !key(x)).collect();
  match kept.is_empty() {
    true => path.into(),
    false => format!("{path}?{}", kept.join("&")),
  }
}

/// Percent-decoding (RFC 3986, section 2.1), `+` as a space as forms have it; bytes as Latin-1.
fn decode(x: &str) -> String {
  let (b, mut out, mut i) = (x.as_bytes(), String::new(), 0);
  while i < b.len() {
    let hex = b.get(i + 1..i + 3).filter(|x| x.iter().all(u8::is_ascii_hexdigit));
    let hex = hex.and_then(|x| u8::from_str_radix(std::str::from_utf8(x).ok()?, 16).ok());
    match (b[i], hex) {
      (b'%', Some(x)) => {
        out.push(x as char);
        i += 3;
        continue;
      }
      (b'+', _) => out.push(' '),
      (x, _) => out.push(x as char),
    }

    i += 1;
  }

  out
}

#[cfg(test)]
mod tests {
  use std::io::Read;

  use super::*;

  fn head(text: &str) -> Head {
    Head::read(&mut BufReader::new(text.as_bytes())).unwrap().unwrap()
  }

  fn sent(apis: &[Api], text: &str, key: &str) -> Result<String, u16> {
    let key = key.to_string();
    let got = request(apis, head(text), |_| Some(key.clone()).filter(|x| !x.is_empty()));
    got.map(|x| String::from_utf8(x.1.bytes()).unwrap()).map_err(|e| e.0)
  }

  #[test]
  fn the_users_key_goes_in_place_of_the_agents() {
    let apis = apis(&[]);
    let req = "POST /anthropic/v1/messages?beta=true HTTP/1.1\r\nHost: 127.0.0.1:3129\r\n\
               X-Api-Key: lodka\r\nAuthorization: Bearer theirs\r\nCookie: c\r\n\
               Anthropic-Beta: a, b\r\nContent-Length: 2\r\nConnection: keep-alive\r\n\r\n";
    let want = "POST /v1/messages?beta=true HTTP/1.1\r\nAnthropic-Beta: a, b\r\n\
                Content-Length: 2\r\nhost: api.anthropic.com\r\nx-api-key: sk-ant-api03-k\r\n\
                connection: close\r\n\r\n";
    assert_eq!(sent(&apis, req, "sk-ant-api03-k").unwrap(), want);

    let want = "POST /v1/messages?beta=true HTTP/1.1\r\nContent-Length: 2\r\n\
                host: api.anthropic.com\r\nauthorization: Bearer sk-ant-oat01-k\r\n\
                anthropic-beta: a,b,oauth-2025-04-20\r\nconnection: close\r\n\r\n";
    assert_eq!(sent(&apis, req, "sk-ant-oat01-k").unwrap(), want);

    let req = "GET /openai/v1/models HTTP/1.1\r\nAuthorization: Bearer lodka\r\n\r\n";
    let want = "GET /v1/models HTTP/1.1\r\nhost: api.openai.com\r\nauthorization: Bearer sk-o\r\n\
                connection: close\r\n\r\n";
    assert_eq!(sent(&apis, req, "sk-o").unwrap(), want);

    let req = "GET /gemini HTTP/1.1\r\nX-Goog-Api-Key: lodka\r\n\r\n";
    let want = "GET / HTTP/1.1\r\nhost: generativelanguage.googleapis.com\r\nx-goog-api-key: g\r\n\
                connection: close\r\n\r\n";
    assert_eq!(sent(&apis, req, "g").unwrap(), want);

    assert_eq!(sent(&apis, "GET /nope/v1 HTTP/1.1\r\n\r\n", "k"), Err(404));
    assert_eq!(sent(&apis, "GET /openai/v1 HTTP/1.1\r\n\r\n", ""), Err(401));
    assert_eq!(sent(&apis, "GET http://x/openai/v1 HTTP/1.1\r\n\r\n", "k"), Err(400));
    assert_eq!(sent(&apis, "GET /openai-x/v1 HTTP/1.1\r\n\r\n", "k"), Err(404));
  }

  #[test]
  fn no_key_in_the_query() {
    for (x, want) in [
      ("/v1beta/models?key=theirs", "/v1beta/models"),
      ("/v1/x?a=1&KEY=k&b=2&api_key=k&access_token=t", "/v1/x?a=1&b=2"),
      ("/v1/x?k%65y=k&%6B%45%59=k&keys=1&pageToken=p", "/v1/x?keys=1&pageToken=p"),
      ("/v1/x?a=%zz&key", "/v1/x?a=%zz"),
      ("/v1/x", "/v1/x"),
    ] {
      assert_eq!(without_keys(x), want, "{x}");
    }

    let req = "GET /gemini/v1beta/models?key=theirs HTTP/1.1\r\n\r\n";
    assert!(sent(&apis(&[]), req, "g").unwrap().starts_with("GET /v1beta/models HTTP/1.1\r\n"));
  }

  #[test]
  fn an_upgrade_stays() {
    let apis = apis(&[]);
    let req =
      "GET /openai/v1/responses HTTP/1.1\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n";
    let got = sent(&apis, req, "k").unwrap();
    assert!(got.contains("Upgrade: websocket\r\n") && got.ends_with("connection: upgrade\r\n\r\n"));
    let req = "GET /openai/v1 HTTP/1.1\r\nUpgrade: h2c\r\n\r\n";
    assert!(!sent(&apis, req, "k").unwrap().contains("h2c"));
  }

  #[test]
  fn key_lines() {
    let x = Api::parse("deepseek https://api.deepseek.com/v1/").unwrap();
    assert_eq!(
      x,
      Api {
        name: "deepseek".into(),
        host: "api.deepseek.com".into(),
        port: 443,
        base: "/v1".into(),
        header: "authorization".into()
      }
    );
    let x = Api::parse("zai https://API.z.ai:8443/api/anthropic X-Api-Key").unwrap();
    assert_eq!((x.port, x.base.as_str(), x.header.as_str()), (8443, "/api/anthropic", "x-api-key"));
    for x in [
      "",
      "a",
      "A https://x.com",
      "-a https://x.com",
      "a http://x.com",
      "a https://",
      "a https://u@x.com",
      "a https://x.com:port",
      "a https://x.com/p?q",
      "a https://x.com bad:header",
      "a https://x.com h extra",
    ] {
      assert!(Api::parse(x).is_err(), "{x}");
    }

    // A line takes a built-in's place.
    let mine = Api::parse("openai https://openrouter.ai/api").unwrap();
    let all = apis(std::slice::from_ref(&mine));
    assert_eq!(all.iter().filter(|x| x.name == "openai").collect::<Vec<_>>(), [&mine]);
    assert_eq!(all.len(), 3);

    let req = "POST /openai/v1/chat HTTP/1.1\r\n\r\n";
    assert!(
      sent(&all, req, "k")
        .unwrap()
        .starts_with("POST /api/v1/chat HTTP/1.1\r\nhost: openrouter.ai\r\n")
    );
  }

  #[test]
  fn keys_go_in_a_header() {
    for x in ["sk-ant-oat01-AbC_d-1", "AIza0", "a.b/c+d="] {
      assert!(valid_key(x), "{x}");
    }

    for x in ["", "a b", "a\r\nX-Evil: 1", "ключ", "a\tb"] {
      assert!(!valid_key(x), "{x:?}");
    }
  }

  /// The gateway's side of a connection the API refused before it began: the agent's request
  /// gets an answer it reads, not a closed connection.
  #[test]
  fn a_refusal_is_an_answer() {
    let (a, b) = UnixStream::pair().unwrap();
    let t = thread::spawn(move || serve(&apis(&[]), Path::new("/nonexistent"), b));
    (&a).write_all(b"GET /nope/v1 HTTP/1.1\r\n\r\n").unwrap();
    let mut out = String::new();
    (&a).read_to_string(&mut out).unwrap();
    t.join().unwrap().unwrap();
    assert!(out.starts_with("HTTP/1.1 404 Not Found\r\n"), "{out}");
    assert!(out.ends_with(
      "lodka: no API \"nope\": anthropic, openai, gemini, or a key line in lodka.conf\n"
    ));
  }
}
