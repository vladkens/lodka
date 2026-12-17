// Copyright (c) vladkens | MIT License | https://github.com/vladkens/lodka
//! Docker's API over its Unix socket, as the UI uses it: a small HTTP/1.1 client, a request a
//! connection, with a body of a fixed length, in chunks or to the connection's end; the events
//! and logs streams; and the fields of Docker's JSON the UI reads.

use std::collections::{BTreeMap, HashMap};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::thread;

use serde::de::{DeserializeOwned, IgnoredAny};
use serde::{Deserialize, Deserializer};

use super::widgets::{DAY, HOUR, MONTH, YEAR};
use crate::bad;

/// The API version every request asks for, so the answers keep their form whatever dockerd the
/// guest has. From 1.42 on a volumes prune takes anonymous volumes only.
const API: &str = "/v1.44";
/// Compose's labels on a project's containers and networks.
pub const PROJECT: &str = "com.docker.compose.project";
pub const WORKDIR: &str = "com.docker.compose.project.working_dir";
pub const SERVICE: &str = "com.docker.compose.service";
const DEPENDS: &str = "com.docker.compose.depends_on";
/// The label dockerd gives a volume made without a name.
const ANONYMOUS: &str = "com.docker.volume.anonymous";
/// `{"dangling":["false"]}`: every image no container uses, as `docker image prune -a`.
const UNUSED: &str = "%7B%22dangling%22%3A%5B%22false%22%5D%7D";

// MARK: Client

#[derive(Clone)]
pub struct Docker {
  sock: PathBuf,
}

/// An answer's head, and its body to read.
pub struct Reply {
  pub status: u16,
  /// Its Content-Type.
  pub kind: String,
  pub body: Body,
}

pub struct Body {
  r: BufReader<UnixStream>,
  left: Left,
}

enum Left {
  Fixed(u64),
  /// Bytes left of the chunk being read; at 0 the next chunk's size comes.
  Chunk(u64),
  /// All there is until the connection closes.
  End,
  Done,
}

impl Body {
  /// The next chunk's size, after the line end of the chunk before.
  fn chunk(&mut self) -> io::Result<u64> {
    let mut line = String::new();
    while line.trim().is_empty() {
      line.clear();
      if self.r.read_line(&mut line)? == 0 {
        return Err(io::ErrorKind::UnexpectedEof.into());
      }
    }

    let size = line.trim().split(';').next().unwrap_or_default();
    u64::from_str_radix(size, 16).map_err(|_| bad(format!("Docker's answer: chunk size {size}")))
  }
}

impl Read for Body {
  fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
    if buf.is_empty() {
      return Ok(0);
    }

    if let Left::Chunk(0) = self.left {
      self.left = match self.chunk()? {
        0 => Left::Done,
        n => Left::Chunk(n),
      };
    }

    let most = match self.left {
      Left::Done | Left::Fixed(0) => return Ok(0),
      Left::End => buf.len() as u64,
      Left::Fixed(n) | Left::Chunk(n) => n.min(buf.len() as u64),
    };

    let n = self.r.read(&mut buf[..most as usize])?;
    match &mut self.left {
      Left::Fixed(x) | Left::Chunk(x) if n > 0 => *x -= n as u64,
      // closed before the body's end
      Left::Fixed(_) | Left::Chunk(_) => return Err(io::ErrorKind::UnexpectedEof.into()),
      _ => {}
    }

    Ok(n)
  }
}

/// Sends a request on `s` and reads the answer's head.
pub fn ask(mut s: UnixStream, method: &str, path: &str) -> io::Result<Reply> {
  write!(s, "{method} {API}{path} HTTP/1.1\r\nHost: docker\r\nConnection: close\r\n\r\n")?;
  let mut r = BufReader::new(s);
  let mut line = String::new();
  r.read_line(&mut line)?;
  let status = line.split(' ').nth(1).and_then(|x| x.parse().ok());
  let status = status.ok_or_else(|| bad("Docker closed the connection"))?;

  let (mut left, mut kind) = (Left::End, String::new());
  loop {
    line.clear();
    r.read_line(&mut line)?;
    let Some((name, value)) = line.trim_end().split_once(':') else { break };
    let value = value.trim();
    match name.to_ascii_lowercase().as_str() {
      "content-length" => left = Left::Fixed(value.parse().unwrap_or(0)),
      "transfer-encoding" if value.eq_ignore_ascii_case("chunked") => left = Left::Chunk(0),
      "content-type" => kind = value.into(),
      _ => {}
    }
  }

  // No Content and Not Modified have no body
  if let 204 | 304 = status {
    left = Left::Done;
  }

  Ok(Reply { status, kind, body: Body { r, left } })
}

impl Docker {
  pub fn new(sock: PathBuf) -> Docker {
    Docker { sock }
  }

  /// A connection to Docker's socket: a sleeping VM wakes for it, and one that boots answers
  /// on it once dockerd is up.
  pub fn dial(&self) -> io::Result<UnixStream> {
    UnixStream::connect(&self.sock)
  }

  /// The answer's status and body.
  fn call(&self, method: &str, path: &str) -> io::Result<(u16, Vec<u8>)> {
    let mut rep = ask(self.dial()?, method, path)?;
    let mut body = Vec::new();
    rep.body.read_to_end(&mut body)?;
    Ok((rep.status, body))
  }

  /// The answer's body; an error says it in Docker's words. Done already (304) is done.
  fn send(&self, method: &str, path: &str) -> io::Result<Vec<u8>> {
    let (status, body) = self.call(method, path)?;
    if status < 400 { Ok(body) } else { Err(failed(status, &body)) }
  }

  fn get<T: DeserializeOwned>(&self, path: &str) -> io::Result<T> {
    let body = self.send("GET", path)?;
    serde_json::from_slice(&body).map_err(|e| bad(format!("Docker's answer to {path}: {e}")))
  }

  /// Every container, with what its status says in words read as of `now`.
  pub fn containers(&self, now: i64) -> io::Result<Vec<Container>> {
    let mut all: Vec<Container> = self.get("/containers/json?all=1")?;
    all.iter_mut().for_each(|x| x.settle(now));
    Ok(all)
  }

  pub fn images(&self) -> io::Result<Vec<Image>> {
    self.get("/images/json")
  }

  pub fn volumes(&self) -> io::Result<Vec<Volume>> {
    #[derive(Deserialize)]
    struct Volumes {
      #[serde(rename = "Volumes", deserialize_with = "or_default")]
      volumes: Vec<Volume>,
    }

    Ok(self.get::<Volumes>("/volumes")?.volumes)
  }

  /// What takes the disk: dockerd measures every volume and layer for it, which takes a while.
  pub fn df(&self) -> io::Result<Df> {
    self.get("/system/df")
  }

  /// A container's CPU time and memory now, without the second dockerd waits for a rate.
  pub fn stats(&self, id: &str) -> io::Result<Sample> {
    let x: Stats = self.get(&format!("/containers/{id}/stats?stream=false&one-shot=true"))?;
    Ok(Sample {
      cpu: x.cpu_stats.cpu_usage.total_usage,
      system: x.cpu_stats.system_cpu_usage,
      cpus: x.cpu_stats.online_cpus,
      // as `docker stats`: without the page cache the kernel gives back at once
      mem: x.memory_stats.usage.saturating_sub(x.memory_stats.stats.inactive_file),
    })
  }

  /// What Docker says of a container beyond its row: its environment, command, networks.
  pub fn inspect(&self, id: &str) -> io::Result<Inspect> {
    self.get(&format!("/containers/{id}/json"))
  }

  /// The steps image `id` was built with, the last first.
  pub fn history(&self, id: &str) -> io::Result<Vec<Step>> {
    self.get(&format!("/images/{id}/history"))
  }

  /// What Docker says of image `id` beyond its row: its config, its platform, its tags.
  pub fn image(&self, id: &str) -> io::Result<ImageInspect> {
    self.get(&format!("/images/{id}/json"))
  }

  /// The processes in a container: dockerd runs `ps` in the VM, BusyBox's, which takes these
  /// columns, and keeps the lines of the container's pids.
  pub fn top(&self, id: &str) -> io::Result<Top> {
    self.get(&format!("/containers/{id}/top?ps_args=-o%20pid,user,rss,etime,args"))
  }

  pub fn start(&self, id: &str) -> io::Result<()> {
    self.send("POST", &format!("/containers/{id}/start")).map(drop)
  }

  pub fn stop(&self, id: &str) -> io::Result<()> {
    self.send("POST", &format!("/containers/{id}/stop")).map(drop)
  }

  pub fn restart(&self, id: &str) -> io::Result<()> {
    self.send("POST", &format!("/containers/{id}/restart")).map(drop)
  }

  /// Removes a container after a stop it can handle, as `docker compose down`: removed by force,
  /// a running one is killed at once. Its anonymous volumes stay, as with `docker rm`.
  pub fn remove(&self, id: &str) -> io::Result<()> {
    let path = format!("/containers/{id}");
    let (status, body) = self.call("POST", &format!("{path}/stop"))?;
    let (status, body) = if status < 400 { self.call("DELETE", &path)? } else { (status, body) };
    match status {
      // one run with `--rm` goes by itself once it stops: gone already, or going
      404 => Ok(()),
      409 if failed(status, &body).to_string().contains("already in progress") => self.gone(id),
      400.. => Err(failed(status, &body)),
      _ => Ok(()),
    }
  }

  /// Waits until container `id`, on its way out, is removed; why it isn't, when dockerd says.
  fn gone(&self, id: &str) -> io::Result<()> {
    #[derive(Deserialize)]
    struct Waited {
      #[serde(rename = "Error")]
      error: Option<Why>,
    }

    #[derive(Deserialize)]
    struct Why {
      #[serde(rename = "Message")]
      message: String,
    }

    let (status, body) = self.call("POST", &format!("/containers/{id}/wait?condition=removed"))?;
    match (status, serde_json::from_slice::<Waited>(&body)) {
      (404, _) => Ok(()),
      (400.., _) => Err(failed(status, &body)),
      (_, Ok(Waited { error: Some(x) })) => Err(bad(x.message)),
      _ => Ok(()),
    }
  }

  /// Removes a tag, and the image with its last one; an image without tags by its id.
  pub fn remove_image(&self, name: &str) -> io::Result<()> {
    self.send("DELETE", &format!("/images/{name}")).map(drop)
  }

  pub fn remove_volume(&self, name: &str) -> io::Result<()> {
    // an anonymous volume of a container run with `--rm` goes with it: gone already
    match self.call("DELETE", &format!("/volumes/{name}"))? {
      (404, _) => Ok(()),
      (status, body) if status >= 400 => Err(failed(status, &body)),
      _ => Ok(()),
    }
  }

  /// Removes the networks Compose made for `project`.
  pub fn remove_networks(&self, project: &str) -> io::Result<()> {
    #[derive(Deserialize)]
    struct Network {
      #[serde(rename = "Id")]
      id: String,
    }

    // a label is any text: one with a quote must not write a filter of its own
    let filter = serde_json::json!({ "label": [format!("{PROJECT}={project}")] }).to_string();
    let all: Vec<Network> = self.get(&format!("/networks?filters={}", encode(&filter)))?;
    all.iter().try_for_each(|x| self.send("DELETE", &format!("/networks/{}", x.id)).map(drop))
  }

  /// Removes what nothing uses of one kind; the bytes dockerd says it freed.
  pub fn prune(&self, what: Prune) -> io::Result<u64> {
    #[derive(Deserialize)]
    struct Pruned {
      #[serde(rename = "SpaceReclaimed", default)]
      freed: u64,
    }

    let path = match what {
      Prune::Build => "/build/prune?all=1".into(),
      Prune::Containers => "/containers/prune".into(),
      Prune::Images => format!("/images/prune?filters={UNUSED}"),
      Prune::Volumes => "/volumes/prune".into(),
    };

    let body = self.send("POST", &path)?;
    let done: Pruned = serde_json::from_slice(&body).map_err(|e| bad(format!("{path}: {e}")))?;
    Ok(done.freed)
  }

  /// Runs `f` for every id at once; the first error of any.
  pub fn each(
    &self,
    ids: &[String],
    f: impl Fn(&Docker, &str) -> io::Result<()> + Sync,
  ) -> io::Result<()> {
    thread::scope(|s| {
      let jobs: Vec<_> = ids.iter().map(|id| s.spawn(|| f(self, id))).collect();
      let done =
        jobs.into_iter().map(|x| x.join().unwrap_or_else(|_| Err(bad("a request failed"))));
      done.collect::<io::Result<Vec<()>>>().map(drop)
    })
  }
}

/// What a clean removes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Prune {
  Build,
  Containers,
  Images,
  Volumes,
}

/// Docker's events on `s`, a JSON object a line, until the connection closes.
pub fn events(s: UnixStream) -> io::Result<impl Iterator<Item = io::Result<String>>> {
  let rep = ask(s, "GET", "/events")?;
  if rep.status != 200 {
    return Err(bad(format!("Docker's events answered {}", rep.status)));
  }

  Ok(BufReader::new(rep.body).lines())
}

/// Whether an event changes what the UI shows: a container made, started, ended or removed, its
/// health, an image, a volume, the build cache; not a health check's exec nor a network joined.
pub fn matters(line: &str) -> bool {
  #[derive(Deserialize)]
  struct Event {
    #[serde(rename = "Type")]
    kind: String,
    #[serde(rename = "Action")]
    action: String,
  }

  let Ok(x) = serde_json::from_str::<Event>(line) else { return false };
  let action = x.action.split(':').next().unwrap_or_default();
  match x.kind.as_str() {
    "container" => {
      let shown =
        ["create", "start", "die", "destroy", "rename", "pause", "unpause", "health_status"];
      shown.contains(&action)
    }
    "volume" => action == "create" || action == "destroy",
    "image" | "builder" => true,
    _ => false,
  }
}

/// Why Docker refused, in its words: the `message` of its answer.
fn failed(status: u16, body: &[u8]) -> io::Error {
  #[derive(Deserialize)]
  struct Failed {
    message: String,
  }

  bad(match serde_json::from_slice::<Failed>(body) {
    Ok(x) => x.message,
    Err(_) => format!("Docker answered {status}"),
  })
}

/// The last `tail` lines of a container's logs on `s`, each after the time Docker took it; with
/// `follow`, then the new ones as they come. The stream, and whether it is in frames (not a
/// TTY's).
pub fn logs(s: UnixStream, id: &str, tail: usize, follow: bool) -> io::Result<(Body, bool)> {
  let more = if follow { "&follow=1" } else { "" };
  let path = format!("/containers/{id}/logs?stdout=1&stderr=1&timestamps=1&tail={tail}{more}");
  let mut rep = ask(s, "GET", &path)?;
  if rep.status != 200 {
    let mut body = Vec::new();
    rep.body.read_to_end(&mut body)?;
    return Err(failed(rep.status, &body));
  }

  let framed = rep.kind.contains("multiplexed");
  Ok((rep.body, framed))
}

/// The text of a logs stream in frames: stdout and stderr as they came, each frame 8 bytes of
/// head (the stream, three zeros, the length) and its text.
#[derive(Default)]
pub struct Frames {
  buf: Vec<u8>,
}

impl Frames {
  /// The texts of the whole frames in what came so far; the rest waits for more.
  pub fn push(&mut self, data: &[u8]) -> Vec<Vec<u8>> {
    self.buf.extend_from_slice(data);
    let (mut out, mut at) = (Vec::new(), 0);
    while let Some(head) = self.buf.get(at..at + 8) {
      let len = u32::from_be_bytes([head[4], head[5], head[6], head[7]]) as usize;
      let Some(text) = self.buf.get(at + 8..at + 8 + len) else { break };
      out.push(text.to_vec());
      at += 8 + len;
    }

    self.buf.drain(..at);
    out
  }
}

/// When Docker took a line of the logs: seconds since 1970, and nanoseconds. Lines are in the
/// order of their times.
pub type Stamp = (i64, u32);

/// A piece of the logs as Docker took it: a line, or 16K of a line that goes on; with its time
/// when the piece starts with one.
pub type Entry = (Option<Stamp>, Vec<u8>);

/// Bytes a time takes at most, with the space after it.
const STAMP: usize = 40;
/// Docker's buffer for a line: a longer one comes in pieces of it, each after a time.
const PIECE: usize = 16 << 10;

/// The time `data` starts with in logs asked with timestamps, and the bytes it takes with the
/// space after it: `2026-12-16T22:29:06.611038024Z `.
fn stamp(data: &[u8]) -> Option<(Stamp, usize)> {
  let n = data.iter().take(STAMP).position(|x| *x == b' ')?;
  let text = std::str::from_utf8(&data[..n]).ok()?;
  let part = text.get(19..)?.strip_prefix('.').unwrap_or_default();
  let digits = part.bytes().take_while(u8::is_ascii_digit).take(9).enumerate();
  let nanos = digits.map(|(i, x)| u32::from(x - b'0') * 10u32.pow(8 - i as u32)).sum();
  Some(((epoch(text)?, nanos), n + 1))
}

/// The entries of a logs stream asked with timestamps: one a frame; in a TTY's raw stream, which
/// is the text alone, one up to its `\n` or to the end of Docker's buffer.
pub struct Entries {
  frames: Option<Frames>,
  buf: Vec<u8>,
  /// Bytes taken of the raw entry being read; 0 between two.
  taken: usize,
}

impl Entries {
  pub fn new(framed: bool) -> Entries {
    Entries { frames: framed.then(Frames::default), buf: vec![], taken: 0 }
  }

  /// The entries in what came so far. A raw one comes as far as it is, its time with its start.
  pub fn push(&mut self, data: &[u8]) -> Vec<Entry> {
    if let Some(frames) = &mut self.frames {
      let entry = |x: Vec<u8>| match stamp(&x) {
        Some((at, n)) => (Some(at), x[n..].to_vec()),
        None => (None, x),
      };

      return frames.push(data).into_iter().map(entry).collect();
    }

    self.buf.extend_from_slice(data);
    let (mut out, mut at) = (vec![], 0);
    loop {
      let rest = &self.buf[at..];
      let (time, skip) = match self.taken {
        // a read may cut the time: it waits for its end, and for a byte of its text
        0 if rest.len() < STAMP && !rest.iter().any(|x| *x == b' ' || *x == b'\n') => break,
        0 => stamp(rest).map_or((None, 0), |x| (Some(x.0), x.1)),
        _ => (None, 0),
      };

      let text = &rest[skip..];
      if text.is_empty() {
        break;
      }

      let line = text.iter().position(|x| *x == b'\n').map_or(text.len(), |i| i + 1);
      let n = line.min(PIECE - self.taken);
      out.push((time, text[..n].to_vec()));
      at += skip + n;
      let whole = text[n - 1] == b'\n' || self.taken + n == PIECE;
      self.taken = if whole { 0 } else { self.taken + n };
    }

    self.buf.drain(..at);
    out
  }
}

/// `text` for a URL's query: all but letters, digits and `-_.~` as `%XX`.
fn encode(text: &str) -> String {
  let mut out = String::new();
  for b in text.bytes() {
    match b {
      b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
      _ => out.push_str(&format!("%{b:02X}")),
    }
  }

  out
}

// MARK: Models

/// A list or a map that Docker writes as `null` when it is empty.
fn or_default<'de, D: Deserializer<'de>, T: Deserialize<'de> + Default>(
  d: D,
) -> Result<T, D::Error> {
  Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct Container {
  pub id: String,
  #[serde(deserialize_with = "or_default")]
  pub names: Vec<String>,
  pub image: String,
  #[serde(rename = "ImageID")]
  pub image_id: String,
  pub command: String,
  pub created: i64,
  /// `running`, `exited`, `created`, `restarting`, `paused`, `removing`, `dead`.
  pub state: String,
  /// The state in words: `Up 2 hours (unhealthy)`, `Exited (3) 5 days ago`.
  pub status: String,
  #[serde(deserialize_with = "or_default")]
  pub ports: Vec<Port>,
  #[serde(deserialize_with = "or_default")]
  pub labels: HashMap<String, String>,
  #[serde(deserialize_with = "or_default")]
  pub mounts: Vec<Mount>,
  pub network_settings: Networks,
  /// When it started, or ended, as the status says it.
  #[serde(skip)]
  pub since: Option<i64>,
  /// The exit code of one that ended.
  #[serde(skip)]
  pub code: i64,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct Port {
  pub private_port: u16,
  /// 0 for a port that isn't published.
  pub public_port: u16,
  #[serde(rename = "Type")]
  pub kind: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct Mount {
  /// `bind` for a folder, `volume`.
  #[serde(rename = "Type")]
  pub kind: String,
  /// A volume's name.
  pub name: String,
  pub source: String,
  pub destination: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct Networks {
  #[serde(deserialize_with = "or_default")]
  pub networks: HashMap<String, IgnoredAny>,
}

/// `docker inspect` of a container, what the container page shows of it.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct Inspect {
  pub config: Config,
  pub host_config: HostConfig,
  pub state: State,
  pub network_settings: Settings,
  pub restart_count: u64,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct Config {
  /// `NAME=value`, the image's first.
  #[serde(deserialize_with = "or_default")]
  pub env: Vec<String>,
  #[serde(deserialize_with = "or_default")]
  pub entrypoint: Vec<String>,
  #[serde(deserialize_with = "or_default")]
  pub cmd: Vec<String>,
  pub working_dir: String,
  pub user: String,
  #[serde(deserialize_with = "or_default")]
  pub labels: BTreeMap<String, String>,
  /// `80/tcp`, as keys.
  #[serde(deserialize_with = "or_default")]
  pub exposed_ports: BTreeMap<String, IgnoredAny>,
  #[serde(deserialize_with = "or_default")]
  pub volumes: BTreeMap<String, IgnoredAny>,
  pub healthcheck: Option<Healthcheck>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct Healthcheck {
  /// `["CMD-SHELL", "curl -f …"]`, `["CMD", "pg_isready"]`, `["NONE"]`.
  #[serde(deserialize_with = "or_default")]
  pub test: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct HostConfig {
  pub restart_policy: Restart,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct Restart {
  /// `no`, `always`, `unless-stopped`, `on-failure`.
  pub name: String,
  pub maximum_retry_count: u64,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct State {
  /// `0001-01-01T00:00:00Z` before the first start.
  pub started_at: String,
  pub finished_at: String,
  #[serde(rename = "OOMKilled")]
  pub oom_killed: bool,
  pub health: Option<Health>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct Health {
  /// `starting`, `healthy`, `unhealthy`.
  pub status: String,
  pub failing_streak: u64,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct Settings {
  #[serde(deserialize_with = "or_default")]
  pub networks: BTreeMap<String, Endpoint>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Endpoint {
  #[serde(rename = "IPAddress")]
  pub ip: String,
}

/// What `docker top` lists: a row of the columns asked for each process.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct Top {
  #[serde(deserialize_with = "or_default")]
  pub titles: Vec<String>,
  #[serde(deserialize_with = "or_default")]
  pub processes: Vec<Vec<String>>,
}

/// Bytes of a size `ps` writes: KiB, or above 9999 KiB BusyBox's four characters, `9.8m`,
/// `21m`, `1.5g`, as its `smart_ulltoa4` scales them.
pub fn rss(text: &str) -> Option<u64> {
  let (n, unit) = match text.char_indices().last()? {
    (i, 'm') => (&text[..i], 1u64 << 20),
    (i, 'g') => (&text[..i], 1 << 30),
    (i, 't') => (&text[..i], 1 << 40),
    _ => (text, 1 << 10),
  };

  // in tenths of the unit: `9.8` is 98
  let (whole, tenth) = n.split_once('.').unwrap_or((n, "0"));
  let tenth = tenth.parse::<u64>().ok().filter(|&x| x < 10)?;
  Some((whole.parse::<u64>().ok()? * 10 + tenth) * unit / 10)
}

impl Container {
  pub fn name(&self) -> &str {
    self.names.first().map_or(&self.id[..self.id.len().min(12)], |x| x.trim_start_matches('/'))
  }

  /// Its Compose project.
  pub fn project(&self) -> Option<&str> {
    self.labels.get(PROJECT).map(String::as_str)
  }

  /// Whether its processes are there: running, between two runs, or paused.
  pub fn up(&self) -> bool {
    matches!(self.state.as_str(), "running" | "restarting" | "paused")
  }

  pub fn unhealthy(&self) -> bool {
    self.status.contains("(unhealthy)")
  }

  /// Reads what the status says in words: how long ago it started or ended, and its exit code.
  fn settle(&mut self, now: i64) {
    self.since = told(&self.status).map(|x| now - x);
    let code = self.status.split_once('(').and_then(|x| x.1.split_once(')'));
    self.code = code.and_then(|x| x.0.parse().ok()).unwrap_or(0);
  }

  /// Its published ports as `8080→80`, each once (Docker lists one for IPv4 and one for IPv6).
  pub fn published(&self) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for p in self.ports.iter().filter(|x| x.public_port != 0) {
      let udp = if p.kind == "udp" { "/udp" } else { "" };
      let shown = format!("{}→{}{udp}", p.public_port, p.private_port);
      if !out.contains(&shown) {
        out.push(shown);
      }
    }

    out
  }

  /// Its first published TCP port, as the Mac has it.
  pub fn web(&self) -> Option<u16> {
    self.ports.iter().find(|x| x.public_port != 0 && x.kind == "tcp").map(|x| x.public_port)
  }
}

/// The ids of a project's `containers` in the order to start them: one after those its service
/// depends on.
pub fn ordered(containers: &[&Container]) -> Vec<String> {
  waves(containers).concat()
}

/// The ids of a project's `containers` in the waves Compose starts them in: each wave after
/// those its services depend on, as Compose's label says; a circle, or a service not there, in
/// the list's order. Backwards they are the waves to stop in: what depends on a service first.
pub fn waves(containers: &[&Container]) -> Vec<Vec<String>> {
  let service = |x: &Container| x.labels.get(SERVICE).cloned().unwrap_or_default();
  let needs = |x: &Container| -> Vec<String> {
    let deps = x.labels.get(DEPENDS).map(String::as_str).unwrap_or_default();
    deps.split(',').filter_map(|d| d.split(':').next()).map(String::from).collect()
  };

  let mut left: Vec<&Container> = containers.to_vec();
  let mut out: Vec<Vec<String>> = Vec::new();
  while !left.is_empty() {
    let waits = |x: &Container| needs(x).iter().any(|d| left.iter().any(|y| &service(y) == d));
    let ready: Vec<&Container> = left.iter().copied().filter(|x| !waits(x)).collect();
    let ready = if ready.is_empty() { left.clone() } else { ready };
    left.retain(|x| !ready.iter().any(|y| y.id == x.id));
    out.push(ready.iter().map(|x| x.id.clone()).collect());
  }

  out
}

/// Seconds in the time a status says in words, as go-units' HumanDuration writes it: `Up 2
/// hours`, `Exited (0) 3 weeks ago`, `Up About a minute`, `Up Less than a second`.
fn told(status: &str) -> Option<i64> {
  let words: Vec<&str> = status.split_whitespace().collect();
  let (at, unit) = words.iter().enumerate().find_map(|(i, x)| {
    let unit = match x.trim_end_matches('s') {
      "second" => 1,
      "minute" => 60,
      "hour" => HOUR,
      "day" => DAY,
      "week" => 7 * DAY,
      "month" => MONTH,
      "year" => YEAR,
      _ => return None,
    };

    Some((i, unit))
  })?;

  // `a`, `an`: one
  let n = at.checked_sub(1).and_then(|i| words[i].parse().ok()).unwrap_or(1);
  Some(n * unit)
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct Image {
  pub id: String,
  #[serde(deserialize_with = "or_default")]
  pub repo_tags: Vec<String>,
  pub created: i64,
  pub size: i64,
  /// What it shares with other images, in the disk usage answer; -1 when not counted.
  pub shared_size: i64,
}

impl Image {
  /// Its tags; Docker's `<none>:<none>` is none.
  pub fn tags(&self) -> impl Iterator<Item = &str> {
    self.repo_tags.iter().map(String::as_str).filter(|x| *x != "<none>:<none>")
  }

  /// Its id as Docker shows it: 12 characters, without `sha256:`.
  pub fn short(&self) -> &str {
    let id = self.id.strip_prefix("sha256:").unwrap_or(&self.id);
    &id[..id.len().min(12)]
  }
}

/// A step of an image's build as its history keeps it: what made it, as the builder wrote it,
/// and the bytes it adds, 0 for one that only sets the config.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct Step {
  pub created: i64,
  pub created_by: String,
  pub size: i64,
}

/// `docker image inspect`, what the image page shows of it.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct ImageInspect {
  pub id: String,
  #[serde(deserialize_with = "or_default")]
  pub repo_tags: Vec<String>,
  /// As RFC 3339.
  pub created: String,
  pub os: String,
  pub architecture: String,
  pub variant: String,
  #[serde(deserialize_with = "or_default")]
  pub config: Config,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct Volume {
  pub name: String,
  /// As RFC 3339: `2026-12-15T07:00:25+02:00`.
  pub created_at: String,
  #[serde(deserialize_with = "or_default")]
  pub labels: HashMap<String, String>,
  /// In the disk usage answer.
  #[serde(deserialize_with = "or_default")]
  pub usage_data: Usage,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct Usage {
  /// -1 when dockerd didn't measure it.
  pub size: i64,
}

impl Default for Usage {
  fn default() -> Usage {
    Usage { size: -1 }
  }
}

impl Volume {
  /// Made without a name, as a volumes prune tells them.
  pub fn anonymous(&self) -> bool {
    self.labels.contains_key(ANONYMOUS)
  }

  pub fn created(&self) -> Option<i64> {
    epoch(&self.created_at)
  }
}

/// What takes the disk, as `docker system df` reads it.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct Df {
  /// All the images' layers, each counted once.
  pub layers_size: i64,
  #[serde(deserialize_with = "or_default")]
  pub images: Vec<Image>,
  #[serde(deserialize_with = "or_default")]
  pub containers: Vec<Written>,
  #[serde(deserialize_with = "or_default")]
  pub volumes: Vec<Volume>,
  #[serde(deserialize_with = "or_default")]
  pub build_cache: Vec<Cache>,
}

/// What a container wrote over its image.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct Written {
  pub id: String,
  pub size_rw: i64,
}

/// A record of the build cache.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct Cache {
  pub size: i64,
  pub in_use: bool,
  /// Its bytes are an image's too.
  pub shared: bool,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Stats {
  cpu_stats: Cpu,
  memory_stats: Memory,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Cpu {
  cpu_usage: CpuUsage,
  system_cpu_usage: u64,
  online_cpus: u64,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct CpuUsage {
  total_usage: u64,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Memory {
  usage: u64,
  stats: MemoryStats,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct MemoryStats {
  inactive_file: u64,
}

/// A container's CPU time and memory at a moment.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Sample {
  /// ns of CPU time it has used.
  pub cpu: u64,
  /// ns of CPU time of the whole VM, all its cores.
  pub system: u64,
  pub cpus: u64,
  /// Bytes.
  pub mem: u64,
}

impl Sample {
  /// Percent of one core used since `before`, as `docker stats` counts it.
  pub fn load(&self, before: &Sample) -> Option<f64> {
    let cpu = self.cpu.checked_sub(before.cpu)?;
    let system = self.system.checked_sub(before.system).filter(|x| *x > 0)?;
    Some(cpu as f64 / system as f64 * self.cpus as f64 * 100.0)
  }
}

/// Seconds since 1970 of an RFC 3339 time: `2026-12-15T07:00:25+02:00`, `…T05:00:26.38Z`.
pub fn epoch(text: &str) -> Option<i64> {
  let number = |at: std::ops::Range<usize>| text.get(at)?.parse::<i64>().ok();
  let (year, mon, day) = (number(0..4)?, number(5..7)?, number(8..10)?);
  let (hour, min, sec) = (number(11..13)?, number(14..16)?, number(17..19)?);
  let zone = text.get(19..)?.trim_start_matches(|c: char| c == '.' || c.is_ascii_digit());
  let offset = match zone.as_bytes().first()? {
    b'Z' => 0,
    sign => {
      let (h, m) = (zone.get(1..3)?.parse::<i64>().ok()?, zone.get(4..6)?.parse::<i64>().ok()?);
      (h * 3600 + m * 60) * if *sign == b'-' { -1 } else { 1 }
    }
  };

  // days since 1970 of a date: https://howardhinnant.github.io/date_algorithms.html#days_from_civil
  let y = if mon <= 2 { year - 1 } else { year };
  let (era, yoe) = (y.div_euclid(400), y.rem_euclid(400));
  let doy = (153 * (if mon > 2 { mon - 3 } else { mon + 9 }) + 2) / 5 + day - 1;
  let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
  let days = era * 146_097 + doe - 719_468;
  Some(days * DAY + hour * HOUR + min * 60 + sec - offset)
}

#[cfg(test)]
pub mod tests {
  use std::os::unix::net::UnixListener;
  use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
  use std::sync::{Arc, Mutex};

  use super::*;

  pub const CONTAINERS: &[u8] = include_bytes!("testdata/containers.raw");
  pub const IMAGES: &str = include_str!("testdata/images.json");
  pub const VOLUMES: &str = include_str!("testdata/volumes.json");
  pub const DF: &str = include_str!("testdata/df.json");
  /// nginx:alpine's history and inspect, as dockerd 29 answers them.
  pub const HISTORY: &str = include_str!("testdata/history.json");
  pub const IMAGE: &str = include_str!("testdata/image.json");
  /// A container's inspect, with what its page shows.
  pub const INSPECT: &str = r#"{
    "Config": {
      "Env": ["PATH=/usr/local/bin:/usr/bin", "SHOP_MODE=dev", "EMPTY="],
      "Entrypoint": ["/docker-entrypoint.sh"], "Cmd": ["nginx", "-g", "daemon off;"],
      "WorkingDir": "/srv", "User": "", "Labels": {"com.docker.compose.project": "shop"}
    },
    "HostConfig": {"RestartPolicy": {"Name": "on-failure", "MaximumRetryCount": 3}},
    "State": {
      "StartedAt": "2025-06-01T10:00:00.5Z", "FinishedAt": "0001-01-01T00:00:00Z",
      "OOMKilled": false, "Health": {"Status": "unhealthy", "FailingStreak": 4}
    },
    "NetworkSettings": {"Networks": {"shop_default": {"IPAddress": "172.18.0.3"}}},
    "RestartCount": 2
  }"#;
  /// `docker top` in the VM: BusyBox's `ps` writes sizes over 9999 KiB in MiB.
  pub const TOP: &str = r#"{
    "Titles": ["PID", "USER", "RSS", "ELAPSED", "COMMAND"],
    "Processes": [
      ["4242", "0", "21m", "1h02", "nginx: master process nginx -g daemon off;"],
      ["4250", "101", "7140", "1h02", "nginx: worker process"]
    ]
  }"#;
  pub const EVENTS: &[u8] = include_bytes!("testdata/events.raw");
  pub const LOGS_FRAMED: &[u8] = include_bytes!("testdata/logs_api.raw");
  pub const LOGS_TTY: &[u8] = include_bytes!("testdata/logs_notes.raw");
  const STATS: [&str; 2] =
    [include_str!("testdata/stats_1.json"), include_str!("testdata/stats_2.json")];

  /// A Docker for tests: a socket that answers a request with the first answer whose route fits
  /// its line, keeps a stream's connection until the client closes it, and counts.
  pub struct Fake {
    pub docker: Docker,
    /// Connections open now.
    pub open: Arc<AtomicUsize>,
    /// The requests so far, as `GET /containers/json?all=1`.
    pub asked: Arc<Mutex<Vec<String>>>,
    /// Streams stay open after what was recorded, as Docker's do, until the client closes them.
    pub hold: Arc<AtomicBool>,
  }

  /// An answer with a JSON body, as Docker writes a short one.
  pub fn json(status: &str, body: &str) -> Vec<u8> {
    let head = format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\n");
    format!("{head}Content-Length: {}\r\n\r\n{body}", body.len()).into_bytes()
  }

  pub fn empty(status: &str) -> Vec<u8> {
    format!("HTTP/1.1 {status}\r\n\r\n").into_bytes()
  }

  /// What the VM recorded on the test Mac answers: the lists, the disk usage, the streams; and
  /// what Docker answers when asked to do something.
  pub fn recorded() -> Vec<(&'static str, Vec<u8>)> {
    let pruned = |what: &str, freed: u64| {
      json("200 OK", &format!(r#"{{"{what}":null,"SpaceReclaimed":{freed}}}"#))
    };
    vec![
      ("GET /containers/json", CONTAINERS.to_vec()),
      ("GET /images/json", json("200 OK", IMAGES)),
      ("GET /volumes", json("200 OK", VOLUMES)),
      ("GET /system/df", json("200 OK", DF)),
      ("GET /events", EVENTS.to_vec()),
      ("GET /networks", json("200 OK", r#"[{"Name":"shop_default","Id":"41856c8725be"}]"#)),
      ("~/stats?", json("200 OK", STATS[1])),
      ("~/top?", json("200 OK", TOP)),
      ("~/history", json("200 OK", HISTORY)),
      ("GET /images/sha256:", json("200 OK", IMAGE)),
      ("~/json", json("200 OK", INSPECT)),
      ("GET /containers/tty/logs", LOGS_TTY.to_vec()),
      ("~/logs?", LOGS_FRAMED.to_vec()),
      ("POST /containers/prune", pruned("ContainersDeleted", 16_384)),
      ("POST /images/prune", pruned("ImagesDeleted", 8_409_779)),
      ("POST /volumes/prune", pruned("VolumesDeleted", 0)),
      ("POST /build/prune", pruned("CachesDeleted", 21_949_377)),
      ("POST ", empty("204 No Content")),
      ("DELETE ", empty("204 No Content")),
    ]
  }

  pub fn fake(routes: Vec<(&'static str, Vec<u8>)>) -> Fake {
    static N: AtomicUsize = AtomicUsize::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let sock = std::env::temp_dir().join(format!("lodka-tui-{}-{n}.sock", std::process::id()));
    let _ = std::fs::remove_file(&sock);
    let listener = UnixListener::bind(&sock).unwrap();

    let (open, asked) = (Arc::new(AtomicUsize::new(0)), Arc::new(Mutex::new(Vec::new())));
    let hold = Arc::new(AtomicBool::new(false));
    let f = Fake { docker: Docker::new(sock), open, asked, hold };
    let (open, asked, hold) = (f.open.clone(), f.asked.clone(), f.hold.clone());
    thread::spawn(move || {
      for s in listener.incoming().flatten() {
        let (routes, open, asked, hold) =
          (routes.clone(), open.clone(), asked.clone(), hold.clone());
        open.fetch_add(1, Ordering::SeqCst);
        thread::spawn(move || {
          let _ = serve(s, &routes, &asked, hold.load(Ordering::SeqCst));
          open.fetch_sub(1, Ordering::SeqCst);
        });
      }
    });

    f
  }

  fn serve(
    mut s: UnixStream,
    routes: &[(&'static str, Vec<u8>)],
    asked: &Mutex<Vec<String>>,
    hold: bool,
  ) -> io::Result<()> {
    let mut r = BufReader::new(s.try_clone()?);
    let mut line = String::new();
    r.read_line(&mut line)?;
    let line = line.trim_end().trim_end_matches(" HTTP/1.1").replacen(API, "", 1);
    let mut head = String::new();
    while r.read_line(&mut head)? > 2 {
      head.clear();
    }

    asked.lock().unwrap().push(line.clone());
    // a route is the start of the request's line, or after `~` a part of it
    let fits = |route: &str| match route.strip_prefix('~') {
      Some(part) => line.contains(part),
      None => line.starts_with(route),
    };

    let rep = routes.iter().find(|x| fits(x.0)).map(|x| x.1.clone());
    let rep = rep.unwrap_or_else(|| json("404 Not Found", r#"{"message":"no such route"}"#));
    // a stream's answer without its end, then nothing more until the client goes
    let stream = hold && (line.contains("/events") || line.contains("follow=1"));
    let rep = match rep.strip_suffix(b"0\r\n\r\n") {
      Some(x) if stream => x,
      _ => &rep,
    };

    s.write_all(rep)?;
    if stream {
      let _ = r.read(&mut [0; 1]);
    }

    Ok(())
  }

  impl Fake {
    pub fn asked(&self) -> Vec<String> {
      self.asked.lock().unwrap().clone()
    }

    /// Waits for `n` connections to be open, as a thread opens or closes one.
    pub fn wait_open(&self, n: usize) {
      for _ in 0..500 {
        if self.open.load(Ordering::SeqCst) == n {
          return;
        }

        thread::sleep(std::time::Duration::from_millis(10));
      }

      panic!("{} connections open, not {n}", self.open.load(Ordering::SeqCst));
    }
  }

  /// Docker's answer with lines `line N` of a container's logs in frames, the line's number in
  /// its time.
  pub fn logged(lines: std::ops::RangeInclusive<usize>) -> Vec<u8> {
    let kind = "Content-Type: application/vnd.docker.multiplexed-stream";
    let mut out = format!("HTTP/1.1 200 OK\r\n{kind}\r\nTransfer-Encoding: chunked\r\n\r\n");
    for i in lines {
      let text = format!("2026-12-15T05:{:02}:{:02}.000000000Z line {i}\n", i / 60, i % 60);
      let size = String::from_utf8((text.len() as u32).to_be_bytes().to_vec()).unwrap();
      out.push_str(&format!("{:x}\r\n\x01\0\0\0{size}{text}\r\n", 8 + text.len()));
    }

    out.push_str("0\r\n\r\n");
    out.into_bytes()
  }

  /// The recorded lists, read as of the moment they were recorded.
  pub fn lists() -> (Vec<Container>, Vec<Image>, Vec<Volume>, Df) {
    let f = fake(recorded());
    let d = &f.docker;
    (d.containers(NOW).unwrap(), d.images().unwrap(), d.volumes().unwrap(), d.df().unwrap())
  }

  /// When the answers were recorded.
  pub const NOW: i64 = 1_797_312_549;

  #[test]
  fn reads_the_recorded_lists() {
    let (containers, images, volumes, df) = lists();
    let names: Vec<&str> = containers.iter().map(|x| x.name()).collect();
    assert!(names.contains(&"shop-web-1") && names.contains(&"failed"), "{names:?}");

    let web = containers.iter().find(|x| x.name() == "shop-web-1").unwrap();
    assert_eq!((web.project(), web.up(), web.state.as_str()), (Some("shop"), true, "running"));
    assert_eq!((web.published(), web.web()), (vec!["8080→80".to_string()], Some(8080)));
    assert_eq!(web.labels[WORKDIR], "/private/tmp/lodka-tui/demo/shop");
    assert_eq!(web.mounts[0].kind, "bind");
    assert!(web.network_settings.networks.contains_key("shop_default"));

    let failed = containers.iter().find(|x| x.name() == "failed").unwrap();
    assert_eq!((failed.up(), failed.code), (false, 3));
    let sick = containers.iter().find(|x| x.name() == "sick").unwrap();
    assert!(sick.unhealthy() && sick.up());
    let made = containers.iter().find(|x| x.name() == "made").unwrap();
    assert_eq!((made.up(), made.web(), made.since), (false, None, None));

    // one port on both of the Mac's addresses, one of UDP, one not published
    let ports = r#"[{"IP":"0.0.0.0","PrivatePort":5432,"PublicPort":5432,"Type":"tcp"},
      {"IP":"::","PrivatePort":5432,"PublicPort":5432,"Type":"tcp"}, {"PrivatePort":80,"Type":"tcp"},
      {"IP":"127.0.0.1","PrivatePort":9000,"PublicPort":9001,"Type":"udp"}]"#;
    let c = Container { ports: serde_json::from_str(ports).unwrap(), ..Container::default() };
    assert_eq!(
      (c.published(), c.web()),
      (vec!["5432→5432".into(), "9001→9000/udp".into()], Some(5432))
    );

    assert!(images.iter().any(|x| x.tags().any(|t| t == "nginx:alpine")));
    let built = images.iter().find(|x| x.tags().any(|t| t == "demo/built:1")).unwrap();
    assert_eq!((built.tags().count(), built.short().len()), (2, 12));

    let anonymous = volumes.iter().filter(|x| x.anonymous()).count();
    assert_eq!((volumes.len() > anonymous, anonymous > 0), (true, true));
    assert!(volumes.iter().all(|x| x.created().is_some() && x.usage_data.size == -1));

    assert!(df.layers_size > 0 && !df.build_cache.is_empty());
    assert!(df.volumes.iter().all(|x| x.usage_data.size >= 0));
    assert!(df.containers.iter().any(|x| x.size_rw > 0));
  }

  #[test]
  fn reads_an_images_history_and_inspect() {
    let f = fake(recorded());
    let id = "sha256:25a0ee122bb000ec1286aa01f6dd34c8e01fb1a2c730e723398c513093cdc2c8";
    let steps = f.docker.history(id).unwrap();
    let last = &steps[0];
    assert_eq!((steps.len(), last.size, last.created), (20, 51_482_624, 1_796_851_769));
    assert!(last.created_by.starts_with("RUN /bin/sh -c set -x "), "{}", last.created_by);
    assert_eq!(steps.iter().filter(|x| x.size > 0).count(), 8);

    let x = f.docker.image(id).unwrap();
    assert_eq!((x.id.as_str(), x.repo_tags.as_slice()), (id, &["nginx:alpine".to_string()][..]));
    assert_eq!(
      (x.os.as_str(), x.architecture.as_str(), x.variant.as_str()),
      ("linux", "arm64", "v8")
    );
    let c = &x.config;
    assert_eq!(
      (c.env.len(), c.exposed_ports.keys().map(String::as_str).collect::<Vec<_>>()),
      (7, vec!["80/tcp"])
    );
    assert!(c.volumes.is_empty() && c.healthcheck.is_none());
    assert_eq!(epoch(&x.created), Some(1_796_851_769));

    // an image with no config, as one built from scratch may be
    let x: ImageInspect = serde_json::from_str(r#"{"Id":"x","Config":null}"#).unwrap();
    assert!(x.config.cmd.is_empty());
  }

  #[test]
  fn reads_bodies_of_each_kind() {
    let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\n[1, \r\n3;x=y\r\n2]\n\r\n0\r\n\r\n";
    let to_the_end = b"HTTP/1.1 200 OK\r\n\r\n[1, 2]";
    for rep in [chunked.to_vec(), json("200 OK", "[1, 2]"), to_the_end.to_vec()] {
      let f = fake(vec![("GET /x", rep)]);
      assert_eq!(f.docker.get::<Vec<u8>>("/x").unwrap(), [1, 2]);
    }

    // a body cut short is an error, not half an answer
    let f = fake(vec![("GET /x", b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\n[1, 2".to_vec())]);
    assert_eq!(f.docker.send("GET", "/x").unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
  }

  #[test]
  fn says_an_error_in_dockers_words() {
    let in_use = r#"{"message":"conflict: unable to delete nginx:alpine (must be forced) - container 02c8706b9079 is using its referenced image 25a0ee122bb0"}"#;
    let f = fake(vec![
      ("DELETE /images/nginx:alpine", json("409 Conflict", in_use)),
      ("POST /containers/a/stop", empty("304 Not Modified")),
      ("POST /containers/a/start", empty("204 No Content")),
      ("POST /containers/b/start", b"HTTP/1.1 500 Internal Server Error\r\n\r\noops".to_vec()),
      (
        "POST /volumes/prune",
        json("200 OK", r#"{"VolumesDeleted":["7bf3"],"SpaceReclaimed":4096}"#),
      ),
      ("GET /networks", json("200 OK", r#"[{"Name":"shop_default","Id":"18391729"}]"#)),
      ("DELETE /networks/18391729", empty("204 No Content")),
    ]);
    let d = &f.docker;
    let e = d.remove_image("nginx:alpine").unwrap_err().to_string();
    assert!(e.starts_with("conflict: unable to delete nginx:alpine"), "{e}");
    assert!(d.stop("a").is_ok() && d.start("a").is_ok());
    assert_eq!(d.start("b").unwrap_err().to_string(), "Docker answered 500");
    assert_eq!(d.prune(Prune::Volumes).unwrap(), 4096);
    assert_eq!(
      d.each(&["a".into(), "b".into()], Docker::start).unwrap_err().to_string(),
      "Docker answered 500"
    );

    d.remove_networks("shop").unwrap();
    let asked = f.asked();
    let filter =
      "GET /networks?filters=%7B%22label%22%3A%5B%22com.docker.compose.project%3Dshop%22%5D%7D";
    assert!(asked.contains(&filter.to_string()), "{asked:?}");
    assert_eq!(asked.last().unwrap(), "DELETE /networks/18391729");

    // a label with a quote stays one label
    d.remove_networks(r#"a"],"dangling":["true"#).unwrap();
    let filter = "GET /networks?filters=%7B%22label%22%3A%5B%22com.docker.compose.project%3Da\
                  %5C%22%5D%2C%5C%22dangling%5C%22%3A%5B%5C%22true%22%5D%7D";
    assert!(f.asked().contains(&filter.to_string()), "{:?}", f.asked());

    // a container goes after a stop; one run with --rm is gone by then, or going
    let going = r#"{"message":"removal of container c is already in progress"}"#;
    let f = fake(vec![
      ("DELETE /containers/a", empty("204 No Content")),
      ("DELETE /containers/b", json("404 Not Found", r#"{"message":"No such container: b"}"#)),
      ("DELETE /containers/c", json("409 Conflict", going)),
      ("POST /containers/c/wait", json("200 OK", r#"{"StatusCode":137}"#)),
      ("DELETE /containers/f", json("409 Conflict", going)),
      ("POST /containers/f/wait", json("200 OK", r#"{"Error":{"Message":"its files are busy"}}"#)),
      ("DELETE /containers/g", json("409 Conflict", going)),
      ("POST /containers/g/wait", json("404 Not Found", r#"{"message":"No such container: g"}"#)),
      ("POST /containers/d/stop", json("404 Not Found", r#"{"message":"No such container: d"}"#)),
      ("DELETE /containers/e", json("409 Conflict", r#"{"message":"container e is paused"}"#)),
      ("POST ", empty("204 No Content")),
    ]);
    let d = &f.docker;
    assert!(["a", "b", "c", "d"].iter().all(|x| d.remove(x).is_ok()));
    assert_eq!(d.remove("e").unwrap_err().to_string(), "container e is paused");
    assert_eq!(d.remove("f").unwrap_err().to_string(), "its files are busy");
    assert!(d.remove("g").is_ok());
    let asked = f.asked();
    assert_eq!(asked[..2], ["POST /containers/a/stop", "DELETE /containers/a"]);
    assert_eq!(
      asked[4..8],
      [
        "POST /containers/c/stop",
        "DELETE /containers/c",
        "POST /containers/c/wait?condition=removed",
        "POST /containers/d/stop",
      ]
    );

    // no VM at the socket
    let gone = Docker::new("/nonexistent/docker.sock".into());
    assert!(gone.images().is_err());
  }

  #[test]
  fn tells_the_events_that_matter() {
    let f = fake(recorded());
    let lines: Vec<String> =
      events(f.docker.dial().unwrap()).unwrap().map_while(Result::ok).collect();
    assert!(lines.len() > 50, "{}", lines.len());
    let kinds = |on: bool| -> Vec<String> {
      let mut out: Vec<String> = lines
        .iter()
        .filter(|x| matters(x) == on)
        .map(|x| {
          let v: serde_json::Value = serde_json::from_str(x).unwrap();
          let action = v["Action"].as_str().unwrap().split(':').next().unwrap().to_string();
          format!("{} {action}", v["Type"].as_str().unwrap())
        })
        .collect();
      out.sort();
      out.dedup();
      out
    };

    let (shown, quiet) = (kinds(true), kinds(false));
    for x in [
      "container start",
      "container die",
      "container destroy",
      "container health_status",
      "image pull",
      "volume destroy",
      "builder prune",
    ] {
      assert!(shown.iter().any(|y| y == x), "{x}: {shown:?}");
    }

    for x in ["container exec_start", "container kill", "network connect", "volume mount"] {
      assert!(quiet.iter().any(|y| y == x), "{x}: {quiet:?}");
    }

    assert!(!matters("not json") && !matters("{}"));
  }

  #[test]
  fn reads_both_kinds_of_logs() {
    let f = fake(recorded());
    let read = |id: &str, follow: bool| {
      let (mut body, framed) = logs(f.docker.dial().unwrap(), id, 1000, follow).unwrap();
      let mut data = Vec::new();
      // the fake ends a stream by closing, where Docker keeps it for more
      let _ = body.read_to_end(&mut data);
      (data, framed)
    };

    // a TTY's raw stream: each line after its time
    let (data, framed) = read("tty", true);
    assert!(!framed && data.starts_with(b"2026-12-15T05:29:00.611038024Z \x1b[32mnote\x1b[0m "));
    let text = |x: &[Entry]| String::from_utf8(x.iter().flat_map(|x| x.1.clone()).collect());
    let times = |x: &[Entry]| x.iter().filter_map(|x| x.0).collect::<Vec<_>>();
    let all = Entries::new(false).push(&data);
    assert!(text(&all).unwrap().starts_with("\x1b[32mnote\x1b[0m 1\r\r\n\x1b[32mnote\x1b[0m 2\r"));
    assert_eq!(
      (all.len(), times(&all).len(), times(&all)[0]),
      (11, 11, (1_797_312_540, 611_038_024))
    );
    assert!(times(&all).is_sorted());

    // frames, whole or cut anywhere
    let (data, framed) = read("api", false);
    assert!(framed);
    let all = Entries::new(true).push(&data);
    let whole = text(&all).unwrap();
    assert!(whole.starts_with("GET /orders/") && whole.contains("\nwarn slow query "), "{whole}");
    assert!(!whole.contains('\0') && !whole.contains("2026-") && whole.ends_with('\n'));
    assert_eq!((all.len(), times(&all).len()), (12, 12));
    for cut in [1, 7, 8, 9, 30] {
      let mut entries = Entries::new(true);
      let parts: Vec<Entry> = data.chunks(cut).flat_map(|x| entries.push(x)).collect();
      assert_eq!(parts, all, "{cut}");
    }

    let asked = f.asked();
    assert!(asked[0].ends_with("/logs?stdout=1&stderr=1&timestamps=1&tail=1000&follow=1"));
    assert!(asked[1].ends_with("/logs?stdout=1&stderr=1&timestamps=1&tail=1000"), "{asked:?}");
  }

  #[test]
  fn takes_the_time_off_each_piece_of_a_raw_stream() {
    let at = |sec: i64| (1_797_460_146 + sec, 611_038_024);
    assert_eq!(stamp(b"2026-12-16T22:29:06.611038024Z text"), Some((at(0), 31)));
    assert_eq!(stamp(b"2026-12-17T00:29:07.5+02:00 text"), Some(((at(1).0, 500_000_000), 28)));
    assert_eq!(stamp(b"2026-12-16T22:29:06Z "), Some(((at(0).0, 0), 21)));
    for none in
      [&b"GET /orders/1 200"[..], b"2026-12-16T22:29:06.611038024Z", b"2026-12-16 text", b""]
    {
      assert_eq!(stamp(none), None, "{}", String::from_utf8_lossy(none));
    }

    // a line longer than Docker's buffer comes in pieces of it, each after a time
    let long = "x".repeat(40_000);
    let end = format!("{}\n", &long[2 * PIECE..]);
    let mut data = Vec::new();
    for (i, text) in ["one\r\n", &long[..PIECE], &long[..PIECE], &end, "la st\n"].iter().enumerate()
    {
      data.extend(format!("2026-12-16T22:29:{:02}.611038024Z {text}", 6 + i).bytes());
    }

    for cut in [1, 7, 31, 4096, PIECE, data.len()] {
      let mut entries = Entries::new(false);
      let got: Vec<Entry> = data.chunks(cut).flat_map(|x| entries.push(x)).collect();
      let text: Vec<u8> = got.iter().flat_map(|x| x.1.clone()).collect();
      assert!(text == format!("one\r\n{long}\nla st\n").into_bytes(), "{cut}");
      let times: Vec<Stamp> = got.iter().filter_map(|x| x.0).collect();
      assert_eq!(times, [at(0), at(1), at(2), at(3), at(4)], "{cut}");
    }
  }

  #[test]
  fn counts_the_load_between_two_samples() {
    let f = fake(vec![
      ("GET /containers/a/stats", json("200 OK", STATS[0])),
      ("GET /containers/b/stats", json("200 OK", STATS[1])),
    ]);
    let (a, b) = (f.docker.stats("a").unwrap(), f.docker.stats("b").unwrap());
    assert_eq!((b.cpus, b.mem > 1 << 20, b.mem < 64 << 20), (2, true, true));
    let load = b.load(&a).unwrap();
    assert!((0.0..200.0).contains(&load), "{load}");

    let at = |cpu, system| Sample { cpu, system, cpus: 2, mem: 0 };
    // half of one core: 1 s of CPU in 2 s of two cores
    assert_eq!(at(1_500, 6_000).load(&at(500, 2_000)), Some(50.0));
    assert_eq!(at(500, 2_000).load(&at(500, 2_000)), None);
    assert_eq!(at(0, 100).load(&at(500, 2_000)), None, "another run of the container");
  }

  #[test]
  fn reads_times_and_statuses() {
    for (text, want) in [
      ("1970-01-01T00:00:00Z", 0),
      ("2026-12-15T07:00:25+02:00", 1_797_310_825),
      ("2026-12-15T05:00:26.38441934Z", 1_797_310_826),
      ("2024-02-29T23:59:59-08:00", 1_709_279_999),
    ] {
      assert_eq!(epoch(text), Some(want), "{text}");
    }

    assert_eq!((epoch(""), epoch("yesterday"), epoch("2026-12-15T07:00:25")), (None, None, None));

    for (status, want) in [
      ("Up 9 seconds", Some(9)),
      ("Up Less than a second", Some(1)),
      ("Up About a minute", Some(60)),
      ("Up 2 hours (unhealthy)", Some(2 * HOUR)),
      ("Up About an hour (Paused)", Some(HOUR)),
      ("Exited (3) 5 days ago", Some(5 * DAY)),
      ("Restarting (1) 2 seconds ago", Some(2)),
      ("Exited (0) 3 weeks ago", Some(21 * DAY)),
      ("Exited (137) 14 months ago", Some(14 * MONTH)),
      ("Created", None),
      ("Dead", None),
    ] {
      assert_eq!(told(status), want, "{status}");
    }
  }

  #[test]
  fn starts_a_project_in_the_order_of_its_dependencies() {
    let c = |service: &str, deps: &str| {
      let labels = [(SERVICE.to_string(), service.to_string()), (DEPENDS.to_string(), deps.into())];
      Container { id: service.into(), labels: labels.into(), ..Container::default() }
    };

    let (web, api, db) = (
      c("web", "api:service_started:false"),
      c("api", "db:service_healthy:true,cache:service_started:false"),
      c("db", ""),
    );
    assert_eq!(ordered(&[&web, &api, &db]), ["db", "api", "web"]);

    // what has nothing between it starts together, and stops so: a cache beside the database
    let cache = c("cache", "");
    assert_eq!(waves(&[&web, &api, &db, &cache]), [vec!["db", "cache"], vec!["api"], vec!["web"]]);

    // a circle, and the recorded project
    let (a, b) = (c("a", "b:service_started:false"), c("b", "a:service_started:false"));
    assert_eq!(ordered(&[&a, &b]), ["a", "b"]);
    let (containers, ..) = lists();
    let shop: Vec<&Container> = containers.iter().filter(|x| x.project() == Some("shop")).collect();
    let order = ordered(&shop);
    let at = |name: &str| {
      let id = &shop.iter().find(|x| x.name() == name).unwrap().id;
      order.iter().position(|x| x == id).unwrap()
    };

    assert!(at("shop-api-1") < at("shop-web-1") && order.len() == 3);
  }
}
