#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.12"
# dependencies = []
# ///
"""lodka against the cases where Docker VMs on a Mac break between the Mac and the VM.

    scripts/compat.py run [--cases P1,F*] [--keep] [--json FILE]
    scripts/compat.py list [--cases …]

The cases come from the issue trackers of Colima, Lima, OrbStack, Docker for Mac, Kiri, Podman and
Rancher Desktop: ports, the network, DNS, the engine's settings, folders, live reload of the Mac's
edits, Docker's socket, time, the disk, memory, the VM's life, builds and the guest's kernel. Each
prints a verdict:

- pass: works as on Linux or Docker Desktop;
- fail: a bug of lodka's;
- missing: a feature the other Docker VMs have and lodka hasn't;
- design: lodka's own choice, which differs from Docker Desktop;
- error: the case couldn't run (its setup failed), with why;
- skip: not on this Mac (no IPv6, no buildx, …), with why;
- manual: needs a person or other hardware (a VPN, sleep, a proxy); `list` shows the steps.

`run` starts lodka in folders of its own under `$COMPAT` (`/private/tmp/lodka-compat` by default):
`XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `XDG_STATE_HOME` and `DOCKER_CONFIG` there, so the Mac's own
lodka, its disk and its Docker config stay as they are. It refuses to start while any VM runs on
the Mac. The VM gets 4 CPUs, 4 GiB and a 32 GiB disk, never sleeps, the folders shared by
default, and a small exFAT disk image mounted under /Volumes and shared. The Mac-side files go in
`~/lodka-compat.noindex`. lodka is `$LODKA`, or `lodka` on the PATH, its guest files
`$LODKA_GUEST` or its own; images come from mirror.gcr.io.

The cases run in one VM, then those that stop and start it (settings that should survive, restart
policies, stop timeouts, binfmt, `share = none`, a killed VM), then one in a VM with a disk of its
own (a full disk, grown). Everything goes at the end unless `--keep`; `--json` saves the results.
A case during which dockerd died fails, whatever it checked; one during which Docker's API didn't
answer is an error. The cases that write gigabytes skip when the Mac has no room for them. A full
run takes about 50 minutes, 14 VM starts, and pulls about 3.5 GB.
"""

import argparse
import fnmatch
import ipaddress
import json
import os
import platform
import re
import resource
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
from collections.abc import Callable
from dataclasses import asdict, dataclass, field
from pathlib import Path
from statistics import median

import livereload

HOME = Path.home()
# Absolute: lodka ignores a relative XDG folder and would take the Mac's own.
ROOT = Path(os.environ.get("COMPAT", "/private/tmp/lodka-compat")).absolute()
WORK = HOME / "lodka-compat.noindex"  # under the home, so the VM shares it
LODKA = os.environ.get("LODKA", "lodka")
MIRROR = "mirror.gcr.io/library"
ALPINE = f"{MIRROR}/alpine:3.22"
NGINX = f"{MIRROR}/nginx:1-alpine"
REDIS = f"{MIRROR}/redis:7-alpine"
PY = f"{MIRROR}/python:3.13-alpine"
PY_GLIBC = f"{MIRROR}/python:3.13-slim"
POSTGRES = f"{MIRROR}/postgres:16-alpine"
MYSQL = f"{MIRROR}/mysql:8.4"
REGISTRY = f"{MIRROR}/registry:2"
DOCKER_CLI = f"{MIRROR}/docker:cli"
UBUNTU = f"{MIRROR}/ubuntu:24.04"
DEBIAN = f"{MIRROR}/debian:12"
HELLO = f"{MIRROR}/hello-world"
ELASTIC = f"{MIRROR}/elasticsearch:8.15.0"
MONGO = f"{MIRROR}/mongo:7"
TEMURIN = f"{MIRROR}/eclipse-temurin:21"
NODE = f"{MIRROR}/node:22-alpine"
BINFMT = "tonistiigi/binfmt:latest"
PULL = [ALPINE, NGINX, REDIS, PY, POSTGRES]  # the others as cases need them
MIN_FREE = 2  # GiB on the Mac to start; heavier cases ask for more
# Never asleep: cases idle minutes (M1, M3) and compare dockerd's pid across one; L5 sleeps.
CONF = "cpus = 4\nmemory = 4\ndisk = 32\nsleep = off\nshare = ~\nshare = /tmp\nshare = $TMPDIR\n"
CONF += "share = {volume}\n"
VOLUMES = {"shared": "LCSHARED", "unshared": "LCUNSHARED"}  # exFAT disk images, 64 MiB each
# What runs a VM on a Mac: lodka's, Virtualization.framework's, OrbStack's, Docker Desktop's,
# Lima's and QEMU's processes.
RUNS = [["-f", "lodka _vm"], ["-f", "com.apple.Virtualization.VirtualMachine"]]
RUNS += [["-f", "OrbStack Helper"], ["-f", "com.docker.backend"]]
RUNS += [["-f", "limactl hostagent"], ["-f", "qemu-system"]]
CA_DIR = "/usr/local/share/ca-certificates"
AGENT_KEY = "lodka-compat"  # the throwaway key's comment
VERDICTS = ["pass", "fail", "missing", "design", "error", "skip", "manual"]
SAVES = 200  # of each kind, for a dev server that follows the Mac's edits


# MARK: Commands on the Mac


def run(*cmd: str, timeout: float = 120, input: str | bytes | None = None, env=None, **kw):
    """A command's result, whatever its exit; a timeout is exit -9 with `timeout` as its error."""
    text = not isinstance(input, bytes)
    if input is None:
        kw.setdefault("stdin", subprocess.DEVNULL)  # not the caller's, which ssh would read
    try:
        return subprocess.run(
            cmd, capture_output=True, text=text, timeout=timeout, input=input, env=env, **kw
        )
    except subprocess.TimeoutExpired:
        return subprocess.CompletedProcess(cmd, -9, "", f"timeout after {timeout:.0f}s")
    except FileNotFoundError as e:
        return subprocess.CompletedProcess(cmd, 127, "", str(e))


PULLING = re.compile(r"^(Unable to find image|.*: Pulling from |[0-9a-f]{12}: |Digest: |Status: )")


def out(r: subprocess.CompletedProcess) -> str:
    """Both streams, without a pull's progress: the error is what's left."""
    text = f"{r.stdout or ''}\n{r.stderr or ''}"
    return "\n".join(x for x in text.splitlines() if not PULLING.match(x)).strip()


def trim(text: str, n: int = 240) -> str:
    """One line, at most n characters."""
    text = " ".join(str(text).split())
    return text if len(text) <= n else text[: n - 1] + "…"


def http(url: str, timeout: float = 5) -> str:
    """The HTTP status of a GET, `000` when nothing answers."""
    r = run("curl", "-s", "-m", str(timeout), "-o", "/dev/null", "-w", "%{http_code}", url)
    return r.stdout.strip() or "000"


def server(url: str) -> str:
    """Who answers: the `Server` header of a GET."""
    r = run("curl", "-s", "-m", "5", "-D", "-", "-o", "/dev/null", url)
    x = re.search(r"^server:\s*(.+?)\s*$", r.stdout, re.I | re.M)
    return x[1] if x else "nothing"


def until(fn: Callable[[], bool], secs: float, step: float = 0.2) -> bool:
    end = time.monotonic() + secs
    while True:
        if fn():
            return True

        if time.monotonic() > end:
            return False

        time.sleep(step)


def wait_http(url: str, secs: float = 10) -> str:
    """The status once it is 200, or the last one after `secs`."""
    code = ["000"]

    def ok() -> bool:
        code[0] = http(url, 2)
        return code[0] == "200"

    until(ok, secs, 0.3)
    return code[0]


def connects(host: str, port: int, timeout: float = 0.5) -> bool:
    family = socket.AF_INET6 if ":" in host else socket.AF_INET
    with socket.socket(family) as s:
        s.settimeout(timeout)
        return s.connect_ex((host, port)) == 0


def pgrep(*args: str) -> set[int]:
    r = run("pgrep", *args)
    return {int(x) for x in r.stdout.split()}


def vms_running() -> list[str]:
    """The processes that run a VM on this Mac now, as `pid name`."""
    pids = set().union(*(pgrep(*x) for x in RUNS))
    if not pids:
        return []

    r = run("ps", "-o", "pid=,comm=", "-p", ",".join(map(str, sorted(pids))))
    return [f"{x.split()[0]} {Path(x.split(maxsplit=1)[1]).name}" for x in r.stdout.splitlines()]


def lan() -> tuple[str | None, str | None]:
    """The Mac's address on its default route, and that route's gateway."""
    r = run("route", "-n", "get", "default")
    iface = re.search(r"interface:\s*(\S+)", r.stdout)
    gw = re.search(r"gateway:\s*(\S+)", r.stdout)
    ip = run("ipconfig", "getifaddr", iface[1]).stdout.strip() if iface else ""
    return ip or None, gw[1] if gw else None


def cputime(pid: int) -> float:
    """A process's CPU seconds so far."""
    text = run("ps", "-o", "cputime=", "-p", str(pid)).stdout.strip()
    secs = 0.0
    for x in text.split(":"):
        secs = secs * 60 + float(x)

    return secs


def footprint(pid: int) -> str:
    """What Activity Monitor shows for a process: its physical footprint."""
    r = run("top", "-l", "1", "-pid", str(pid), "-stats", "mem")
    return r.stdout.strip().splitlines()[-1] if r.stdout.strip() else "?"


def need(gib: float):
    """Skips a case that writes more than the Mac has room for: the VM's disk is a file there."""
    free = shutil.disk_usage(ROOT).free / 2**30
    if free < gib:
        raise Skip(f"needs {gib:.0f} GiB free on the Mac, {free:.1f} GiB is")


def brew_plugins() -> Path | None:
    """Homebrew's folder of Docker CLI plugins, which the CLI doesn't look in by itself."""
    where = os.path.realpath(shutil.which("docker") or "docker")
    brew = Path(where.split("/Cellar/")[0]) / "lib/docker/cli-plugins"
    return brew if "/Cellar/" in where and brew.is_dir() else None


def files_open(pid: int) -> int:
    return len(run("lsof", "-p", str(pid)).stdout.splitlines()) - 1


def lift_files():
    """For load generators: room for many sockets."""
    resource.setrlimit(
        resource.RLIMIT_NOFILE, (8192, resource.getrlimit(resource.RLIMIT_NOFILE)[1])
    )


def shell_files():
    """The descriptor limit a Terminal shell starts with, launchd's 256: what `lodka start` gets
    from a person, so a VM process that doesn't raise its own shows it."""
    hard = resource.getrlimit(resource.RLIMIT_NOFILE)[1]
    resource.setrlimit(resource.RLIMIT_NOFILE, (min(256, hard), hard))


# MARK: Cases


@dataclass
class Result:
    verdict: str
    detail: str
    secs: float = 0.0


class Skip(Exception):
    pass


class Broken(Exception):
    """A case's setup failed: its verdict is `error`."""


@dataclass
class Case:
    id: str
    title: str
    kind: str  # bug, guard, feature or design: what a failure means
    group: str  # vm, last, restart, fresh or manual
    fn: Callable | None = None
    steps: str = ""


CASES: dict[str, Case] = {}
FAILS = {"bug": "fail", "guard": "fail", "feature": "missing", "design": "design"}


def case(id: str, title: str, kind: str, group: str = "vm"):
    """A case run by the script: its function returns (passed, evidence)."""

    def wrap(fn):
        CASES[id] = Case(id, title, kind, group, fn, (fn.__doc__ or "").strip())
        return fn

    return wrap


def manual(id: str, title: str, steps: str):
    CASES[id] = Case(id, title, "manual", "manual", None, steps.strip())


# MARK: The VM


@dataclass
class Lab:
    """lodka in folders of its own, its Docker at DOCKER_HOST, and what the cases leave."""

    root: Path = ROOT
    volumes: dict[str, Path] = field(default_factory=dict)
    servers: list[subprocess.Popen] = field(default_factory=list)
    agent: subprocess.Popen | None = None
    races: int = 0  # starts refused because the stopped VM still held its disk

    def __post_init__(self):
        self.env("data")

    def env(self, data: str):
        """lodka's folders, the data one by name: a case can have a disk of its own."""
        os.environ["XDG_CONFIG_HOME"] = str(self.root / "config")
        os.environ["XDG_DATA_HOME"] = str(self.root / data)
        os.environ["XDG_STATE_HOME"] = str(self.root / "state")
        os.environ["DOCKER_CONFIG"] = str(self.root / "docker")
        os.environ["DOCKER_HOST"] = f"unix://{self.sock}"
        os.environ.pop("DOCKER_CONTEXT", None)

    @property
    def sock(self) -> Path:
        return self.root / "state" / "lodka" / "docker.sock"

    @property
    def log(self) -> Path:
        return self.root / "state" / "lodka" / "lodka.log"

    @property
    def disk(self) -> Path:
        return Path(os.environ["XDG_DATA_HOME"]) / "lodka" / "data.img"

    def conf(self, text: str):
        path = self.root / "config" / "lodka" / "lodka.conf"
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)

    def lodka(self, *args: str, timeout: float = 180, env=None) -> subprocess.CompletedProcess:
        return run(LODKA, *args, timeout=timeout, env=env, preexec_fn=shell_files)

    def start(self, *flags: str) -> str:
        """Starts the VM, again while the stopped one still holds its disk: lodka stop returns
        before the VM's process lets the disk go (counted in `races`)."""
        for _ in range(20):
            r = self.lodka("start", *flags)
            if r.returncode == 0:
                break

            if "another VM uses it" not in out(r):
                raise Broken(f"lodka start: {trim(out(r))}")

            self.races += 1
            time.sleep(0.5)
        else:
            raise Broken("lodka start: the disk stayed taken 10 s after lodka stop")

        if not until(lambda: self.docker("info", timeout=10).returncode == 0, 60, 0.5):
            raise Broken("no Docker 60 s after lodka start")

        return out(r)

    def stop(self):
        r = self.lodka("stop", timeout=120)
        if r.returncode != 0 and "not running" not in out(r):
            raise Broken(f"lodka stop: {trim(out(r))}")

    def restart(self, *flags: str) -> str:
        self.stop()
        return self.start(*flags)

    def pid(self) -> int:
        pids = pgrep("-f", "lodka _vm")
        if len(pids) != 1:
            raise Broken(f"lodka _vm processes: {sorted(pids)}")

        return pids.pop()

    def docker(self, *args: str, check: bool = False, **kw) -> subprocess.CompletedProcess:
        r = run("docker", *args, **kw)
        if check and r.returncode != 0:
            raise Broken(f"docker {' '.join(args[:3])}: {trim(out(r))}")

        return r

    def d(self, *args: str, **kw) -> subprocess.CompletedProcess:
        """docker, its failure the case's error."""
        return self.docker(*args, check=True, **kw)

    def guest(self, script: str, timeout: float = 60) -> subprocess.CompletedProcess:
        """A shell script run as root in the VM: ssh hands it to the guest's shell whole."""
        return run(LODKA, "ssh", "--", script, timeout=timeout)

    def dockerd(self) -> str:
        """dockerd's pid in the guest, Docker's API waited for: lodka-guest restarts a dead one."""
        until(lambda: self.docker("info", timeout=10).returncode == 0, 90, 1)
        return self.guest("pidof dockerd").stdout.strip()

    def killed(self) -> str:
        """The guest kernel's last OOM kill, or nothing."""
        r = self.guest("dmesg | grep 'Out of memory: Killed' | tail -1")
        return trim(re.sub(r"total-vm.*", "", r.stdout), 100)

    def logged(self, needle: str) -> str:
        """lodka.log's last line with `needle`, or nothing."""
        lines = self.log.read_text(errors="replace").splitlines() if self.log.exists() else []
        found = [x for x in lines if needle in x]
        return trim(found[-1], 160) if found else ""

    def mac_server(self, port: int, bind: str) -> subprocess.Popen:
        """An HTTP server on the Mac: python's, whose `Server` header says SimpleHTTP."""
        cmd = [sys.executable, "-m", "http.server", str(port), "--bind", bind]
        p = subprocess.Popen(cmd, cwd=WORK, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        self.servers.append(p)
        host = "127.0.0.1" if bind in ("127.0.0.1", "0.0.0.0") else bind
        if not until(lambda: connects(host, port), 5):
            raise Broken(f"python's HTTP server on {bind}:{port} did not start")

        return p

    def tidy(self):
        """What the cases made in the VM and on the Mac."""
        for p in self.servers:
            p.kill()

        self.servers = []
        if self.docker("info", timeout=10).returncode != 0:
            return

        self.docker("swarm", "leave", "-f", timeout=30)
        ids = self.docker("ps", "-aq", "--filter", "name=^lc-").stdout.split()
        if ids:
            self.docker("rm", "-f", "-v", *ids, timeout=120)

        for kind in ("volume", "network"):
            names = self.docker(kind, "ls", "-q", "--filter", "name=^lc-").stdout.split()
            if names:
                self.docker(kind, "rm", *names, timeout=60)

    def attach(self):
        """The exFAT disk images under /Volumes: one shared, one not."""
        for key, name in VOLUMES.items():
            img = self.root / f"{name}.dmg"
            if not img.exists():
                r = run("hdiutil", "create", "-size", "64m", "-fs", "ExFAT", "-volname", name,
                        str(img))  # fmt: skip
                if r.returncode != 0:
                    raise Broken(f"hdiutil create: {trim(out(r))}")

            r = run("hdiutil", "attach", "-nobrowse", "-noautoopen", str(img))
            found = re.findall(r"(/Volumes/.+?)\s*$", r.stdout, re.M)
            if r.returncode != 0 or not found:
                raise Broken(f"hdiutil attach: {trim(out(r))}")

            self.volumes[key] = Path(found[-1])

    def detach(self):
        for x in self.volumes.values():
            run("hdiutil", "detach", "-force", str(x))

        self.volumes = {}

    def ssh_agent(self):
        """A throwaway SSH agent with a throwaway key for the VM, never the runner's own: lodka
        gives the VM the agent of the shell that ran `lodka start`."""
        sock, key = self.root / "agent.sock", self.root / "agent-key"
        r = run("ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-C", AGENT_KEY, "-f", str(key))
        if r.returncode != 0:
            raise Broken(f"ssh-keygen: {trim(out(r))}")

        cmd = ["ssh-agent", "-D", "-a", str(sock)]
        self.agent = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        if not until(sock.exists, 5):
            raise Broken("ssh-agent did not start")

        os.environ["SSH_AUTH_SOCK"] = str(sock)
        r = run("ssh-add", "-q", str(key))
        if r.returncode != 0:
            raise Broken(f"ssh-add: {trim(out(r))}")


def verdict(c: Case, lab: Lab) -> Result:
    if c.fn is None:
        return Result("manual", c.steps.splitlines()[0])

    t = time.monotonic()
    pid = lab.dockerd() if c.group in ("vm", "last") else ""
    try:
        x = c.fn(lab)
        res = x if isinstance(x, Result) else Result("pass" if x[0] else FAILS[c.kind], x[1])
    except Skip as e:
        res = Result("skip", str(e))
    except Broken as e:
        res = Result("error", str(e))
    except Exception as e:  # noqa: BLE001 - one case's slip shouldn't end the run
        res = Result("error", f"{type(e).__name__}: {e}")
    finally:
        try:
            lab.tidy()
        except Exception as e:  # noqa: BLE001 - a case's leftovers shouldn't stop the run
            print(f"  ({c.id}: tidy failed: {e})", file=sys.stderr)

    if "error during connect" in res.detail and res.verdict != "skip":
        res = Result("error", f"Docker's API didn't answer: {res.detail}")
    if pid and lab.dockerd() != pid:
        why = lab.killed() or "not by the OOM killer"
        res = Result("fail", f"dockerd died and lodka-guest restarted it ({why}); {res.detail}")

    res.secs = round(time.monotonic() - t, 1)
    return res


# MARK: Ports


@case("P1", "Ports below 1024 on localhost", "bug")
def p1(t: Lab):
    """docker run -p 80:80 nginx; then localhost:80 on the Mac."""
    if connects("127.0.0.1", 80) or connects("::1", 80):
        raise Skip("something on this Mac listens on 80")

    t.d("run", "-d", "--name", "lc-p1", "-p", "80:80", NGINX)
    v4, v6 = wait_http("http://127.0.0.1:80/"), wait_http("http://[::1]:80/", 2)
    log = t.logged(":80:")
    return v4 == v6 == "200", f"127.0.0.1:80 → {v4}, [::1]:80 → {v6}; lodka.log: {log or '-'}"


@case("P2", "Ports published on 127.0.0.1 or ::1 only", "guard")
def p2(t: Lab):
    t.d("run", "-d", "--name", "lc-p2a", "-p", "127.0.0.1:18081:80", NGINX)
    t.d("run", "-d", "--name", "lc-p2b", "-p", "[::1]:18082:80", NGINX)
    urls = ["127.0.0.1:18081", "[::1]:18081", "[::1]:18082", "127.0.0.1:18082"]
    got = {x: wait_http(f"http://{x}/") for x in urls}
    return all(x == "200" for x in got.values()), ", ".join(f"{k} → {v}" for k, v in got.items())


@case("P3", "A published port answers late after docker run -d", "bug")
def p3(t: Lab):
    """From `docker run -d` returning to the Mac's port taking connections, 10 times."""
    waits = []
    for _ in range(10):
        t.d("run", "-d", "--name", "lc-p3", "-p", "16390:6379", REDIS)
        t0 = time.monotonic()
        until(lambda: connects("127.0.0.1", 16390, 0.2), 10, 0.01)
        waits.append(time.monotonic() - t0)
        t.d("rm", "-f", "lc-p3")
        until(lambda: not connects("127.0.0.1", 16390, 0.2), 15)

    detail = f"median {median(waits):.2f} s, max {max(waits):.2f} s over 10 (Docker Desktop: 0)"
    return max(waits) < 0.1, detail


def udp_ask(host: str, port: int) -> str:
    """A datagram's reply and the port it came from, `nothing` when none comes."""
    family = socket.AF_INET6 if ":" in host else socket.AF_INET
    with socket.socket(family, socket.SOCK_DGRAM) as s:
        s.settimeout(0.5)
        s.sendto(b"hello", (host, port))
        try:
            data, frm = s.recvfrom(100)
        except OSError:
            return "nothing"

        return f"{data.decode()!r} from :{frm[1]}"


@case("P4", "UDP published ports", "feature")
def p4(t: Lab):
    """A datagram to the Mac's 127.0.0.1 and ::1 reaches the container; its reply comes back from
    the published port."""
    code = "import socket\ns=socket.socket(socket.AF_INET, socket.SOCK_DGRAM)\n"
    code += "s.bind(('0.0.0.0', 9999))\nwhile True:\n  b, a = s.recvfrom(100)\n"
    code += "  s.sendto(b'echo ' + b, a)\n"
    t.d("run", "-d", "--name", "lc-p4", "-p", "19999:9999/udp", PY, "python", "-c", code)
    got = {}
    for host in ("127.0.0.1", "::1"):
        until(lambda h=host: udp_ask(h, 19999) != "nothing", 10)
        got[host] = udp_ask(host, 19999)

    ok = all(x == "'echo hello' from :19999" for x in got.values())
    return ok, ", ".join(f"{k}:19999 → {v}" for k, v in got.items())


@case("P5", "Published ports on the Mac's LAN address", "design")
def p5(t: Lab):
    ip, _ = lan()
    if not ip:
        raise Skip("no LAN address")

    t.d("run", "-d", "--name", "lc-p5", "-p", "18083:80", NGINX)
    t.d("run", "-d", "--name", "lc-p5b", "-p", "127.0.0.1:18084:80", NGINX)
    wait_http("http://127.0.0.1:18083/")
    a, b = http(f"http://{ip}:18083/", 3), http(f"http://{ip}:18084/", 3)
    detail = f"-p 18083:80 at {ip} → {a} (Docker: 200), -p 127.0.0.1:18084:80 at {ip} → {b}"
    return a == "200" and b == "000", detail


@case("P6", "A host port already taken on the Mac", "bug")
def p6(t: Lab):
    t.mac_server(18085, "127.0.0.1")
    r = t.docker("run", "-d", "--name", "lc-p6", "-p", "18085:80", NGINX)
    time.sleep(4)
    v4, v6 = server("http://127.0.0.1:18085/"), server("http://[::1]:18085/")
    told = r.returncode != 0
    detail = f"docker run → exit {r.returncode}{': ' + trim(r.stderr, 120) if told else ''}; "
    detail += f"127.0.0.1 → {v4}, [::1] → {v6}; lodka.log: {t.logged(':18085') or '-'}"
    return told or v4 == v6, detail


@case("P7", "macOS AirPlay Receiver on 5000", "guard")
def p7(t: Lab):
    holder = run("lsof", "-nP", "-iTCP:5000", "-sTCP:LISTEN").stdout.splitlines()[1:]
    who = holder[0].split()[0] if holder else "nothing"
    r = t.docker("run", "-d", "--name", "lc-p7", "-p", "5000:5000", REGISTRY)
    if r.returncode != 0:
        # Taken on the Mac (by root too, which lsof doesn't show): refused with why, as on Linux and
        # Docker Desktop.
        if "5000" not in r.stderr or "already in use" not in r.stderr:
            raise Broken(f"docker run: {trim(r.stderr, 160)}")

        said = next(x for x in r.stderr.splitlines() if "already in use" in x)  # not the pull's
        return True, f"on the Mac's 5000 before: {who}; docker run → {trim(said, 160)}"

    code = wait_http("http://localhost:5000/v2/")
    return code == "200", f"on the Mac's 5000 before: {who}; localhost:5000/v2/ → {code}"


@case("P8", "localhost resolving to ::1 first", "guard")
def p8(t: Lab):
    t.d("run", "-d", "--name", "lc-p8", "-p", "18086:80", NGINX)
    got = {x: wait_http(f"http://{x}:18086/") for x in ("127.0.0.1", "[::1]", "localhost")}
    return all(x == "200" for x in got.values()), ", ".join(f"{k} → {v}" for k, v in got.items())


@case("P9", "Publishing on one of the Mac's own addresses", "feature")
def p9(t: Lab):
    ip, _ = lan()
    if not ip:
        raise Skip("no LAN address")

    r = t.docker("run", "-d", "--name", "lc-p9", "-p", f"{ip}:18087:80", NGINX)
    code = wait_http(f"http://{ip}:18087/", 5) if r.returncode == 0 else "-"
    detail = f"docker run -p {ip}:18087:80 → exit {r.returncode} {trim(r.stderr, 140)}; "
    return r.returncode == 0 and code == "200", detail + f"{ip}:18087 → {code}"


@case("P10", "A range of 1000 published ports", "guard")
def p10(t: Lab):
    t0 = time.monotonic()
    r = t.docker("run", "-d", "--name", "lc-p10", "-p", "20000-20999:20000-20999", ALPINE, "sleep",
                 "600", timeout=300)  # fmt: skip
    took = time.monotonic() - t0
    proxies = t.guest("pgrep docker-proxy | wc -l").stdout.strip()  # busybox's pgrep has no -c
    if r.returncode != 0:
        return False, f"docker run → exit {r.returncode}, {proxies} docker-proxy in the guest"

    probe = (20000, 20500, 20999)
    until(lambda: all(connects("127.0.0.1", x) for x in probe), 30)
    up = [x for x in probe if connects("127.0.0.1", x)]
    threads = len(run("ps", "-M", "-p", str(t.pid())).stdout.splitlines()) - 1
    t.d("rm", "-f", "lc-p10", timeout=120)
    freed = until(lambda: not connects("127.0.0.1", 20500), 30)
    detail = f"docker run {took:.1f} s, {proxies} docker-proxy; up on the Mac: {up}; "
    detail += f"lodka _vm threads: {threads}; "
    return len(up) == 3 and freed, detail + f"freed after rm: {freed}"


def load(t: Lab, port: int) -> tuple[bool, str]:
    """20 000 requests, 200 at a time, through a forwarded port: failures, the VM process's
    descriptors before, at most during and after, and its CPU after. macOS itself takes 200: ab
    at 500 fails against any server on the Mac, its listen queue being 128 (kern.ipc.somaxconn)."""
    t.d("run", "-d", "--name", f"lc-load{port}", "-p", f"{port}:80", NGINX)
    url = f"http://127.0.0.1:{port}/"
    if wait_http(url) != "200":
        raise Broken(f"{url} never answered")

    if not shutil.which("ab"):
        raise Skip("no ab (Apache Bench) on this Mac")

    pid = t.pid()
    before = files_open(pid)
    ab = subprocess.Popen(["ab", "-q", "-r", "-n", "20000", "-c", "200", url],
                          stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
                          preexec_fn=lift_files)  # fmt: skip
    peak = before
    while ab.poll() is None:
        peak = max(peak, files_open(pid))
        time.sleep(0.5)

    report = ab.stdout.read()
    done = re.search(r"Complete requests:\s+(\d+)", report)
    failed = re.search(r"Failed requests:\s+(\d+)", report)
    kinds = re.search(r"\(Connect: \d+, Receive: \d+, Length: \d+, Exceptions: \d+\)", report)
    time.sleep(5)
    after = files_open(pid)
    cpu0 = cputime(pid)
    time.sleep(10)
    cpu = (cputime(pid) - cpu0) / 10 * 100
    if not done:
        return False, f"ab: …{trim(report[-200:])}; descriptors {before} → peak {peak}"

    ok = int(done[1]) == 20000 and int(failed[1]) == 0 and after <= before + 20 and cpu < 5
    detail = f"{done[1]} done, {failed[1]} failed {kinds[0] if kinds else ''}; "
    detail += f"lodka _vm descriptors {before} → peak {peak} "
    return ok, detail + f"→ {after} after; CPU after {cpu:.0f}%"


@case("P11", "Load through a forwarded port", "bug")
def p11(t: Lab):
    return load(t, 18088)


@case("P12", "Ports of --network host containers", "guard")
def p12(t: Lab):
    t.d("run", "-d", "--name", "lc-p12", "--network", "host", PY, "python", "-m", "http.server",
        "18089")  # fmt: skip
    code = wait_http("http://localhost:18089/", 15)
    return code == "200", f"--network host on 18089, localhost:18089 → {code}"


# MARK: Network


@case("N1", "host.docker.internal", "feature")
def n1(t: Lab):
    """A server on the Mac's 127.0.0.1, from a container and from a build."""
    t.mac_server(18090, "127.0.0.1")
    get = "wget -qO /dev/null -T 5 http://host.docker.internal:18090/"
    r = t.docker("run", "--rm", ALPINE, "sh", "-c", get)
    b = t.docker("build", "-q", "--no-cache", "-", input=f"FROM {ALPINE}\nRUN {get}\n", timeout=180)
    detail = f"container: exit {r.returncode} {trim(r.stderr, 80)}; "
    return r.returncode == 0 and b.returncode == 0, detail + f"build: exit {b.returncode}"


@case("N2", "host-gateway reaches the Mac", "feature")
def n2(t: Lab):
    t.mac_server(18091, "0.0.0.0")
    sh = "grep host.docker.internal /etc/hosts; "
    sh += "wget -qO /dev/null -T 5 http://host.docker.internal:18091/ && echo reached"
    r = t.docker("run", "--rm", "--add-host", "host.docker.internal:host-gateway", ALPINE, "sh",
                 "-c", sh)  # fmt: skip
    hosts = r.stdout.split("\n")[0].split()
    to = hosts[0] if hosts else "?"
    return (
        "reached" in r.stdout,
        f"host-gateway is {to}; the Mac's server on 0.0.0.0:18091 → {trim(out(r), 100)}",
    )


@case("N3", "The LAN's gateway from containers", "guard")
def n3(t: Lab):
    _, gw = lan()
    if not gw:
        raise Skip("no default route")

    sh = f"ping -c1 -W2 {gw} >/dev/null && echo ping-ok; "
    sh += f"wget -qO /dev/null -T 5 http://{gw}/; echo wget=$?"
    r = t.docker("run", "--rm", ALPINE, "sh", "-c", sh)
    return "ping-ok" in r.stdout, f"gateway {gw}: {trim(out(r), 120)}"


def route(dest: str) -> ipaddress.IPv4Network:
    """A destination as netstat -rn prints it, short: `172.16/12`, `192.168.8` (a /24)."""
    addr, _, bits = dest.partition("/")
    parts = addr.split(".")
    if not 1 <= len(parts) <= 4 or not all(x.isdigit() for x in parts):
        raise ValueError(dest)

    prefix = int(bits) if bits else 8 * len(parts)
    return ipaddress.ip_network(".".join(parts + ["0"] * (4 - len(parts))) + f"/{prefix}", False)


@case("N5", "Docker's subnets against the Mac's routes", "guard")
def n5(t: Lab):
    t.d("network", "create", "lc-n5")
    subnet = t.d("network", "inspect", "lc-n5", "-f", "{{(index .IPAM.Config 0).Subnet}}").stdout
    net = ipaddress.ip_network(subnet.strip())
    routes = []
    for x in run("netstat", "-rn", "-f", "inet").stdout.splitlines():
        dest = x.split()[0] if x.split() else ""
        try:
            r = route(dest)
        except ValueError:
            continue

        if r.prefixlen and r.overlaps(net) and not r.is_loopback:
            routes.append(str(r))

    detail = f"a new network gets {net}; the Mac's routes over it: {routes or 'none'} "
    return not routes, detail + "(Docker's pools can't be set to last: R3)"


@case("N7", "Container IPs from the Mac", "feature")
def n7(t: Lab):
    t.d("run", "-d", "--name", "lc-n7", NGINX)
    fmt = "{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}"
    ip = t.d("inspect", "-f", fmt, "lc-n7").stdout.strip()
    time.sleep(2)
    code = http(f"http://{ip}/", 3)
    return code == "200", f"http://{ip}/ from the Mac → {code} (OrbStack: 200)"


@case("N8", "IPv6 from containers", "feature")
def n8(t: Lab):
    mac = [x for x in run("ifconfig").stdout.split("\n") if "inet6" in x and "autoconf" in x]
    if not [x for x in mac if not re.search(r"inet6 (fe80|fd|::1)", x)]:
        raise Skip("this Mac has no global IPv6")

    g = t.guest("ip -6 addr show eth0 scope global | grep -c inet6")
    t.d("network", "create", "--ipv6", "lc-n8")
    r = t.docker("run", "--rm", "--network", "lc-n8", ALPINE, "ping", "-6", "-c1", "-W3",
                 "ipv6.google.com")  # fmt: skip
    detail = f"the guest's global IPv6 addresses: {g.stdout.strip() or 0}; "
    return r.returncode == 0, detail + f"ping -6 from a container: {trim(out(r), 100)}"


# MARK: DNS


@case("D3", "The Mac's DNS search domains", "feature")
def d3(t: Lab):
    mac = sorted(
        set(re.findall(r"search domain\[\d+\]\s*:\s*(\S+)", run("scutil", "--dns").stdout))
    )
    r = t.d("run", "--rm", ALPINE, "cat", "/etc/resolv.conf")
    vm = sorted({y for x in r.stdout.splitlines() if x.startswith("search") for y in x.split()[1:]})
    return set(mac) <= set(vm), f"the Mac's: {mac or 'none'}; a container's: {vm or 'none'}"


@case("D4", "Large DNS answers and DNS over TCP", "guard")
def d4(t: Lab):
    sh = "apk add -q bind-tools && dig +short TXT google.com | wc -l && "
    sh += "dig +tcp +short TXT google.com | wc -l && dig +short SOA example.com"
    r = t.docker("run", "--rm", ALPINE, "sh", "-c", sh, timeout=120)
    lines = r.stdout.split("\n")
    udp, tcp = (lines + ["", ""])[:2]
    ok = r.returncode == 0 and udp.strip() not in ("", "0") and udp.strip() == tcp.strip()
    return ok and len(lines) > 2 and bool(
        lines[2]
    ), f"TXT over UDP {udp.strip()}, over TCP {tcp.strip()}; SOA: {trim(' '.join(lines[2:]), 80)}"


# MARK: Engine


@case("R1", "A proxy's root CA that survives a stop", "feature", "restart")
def r1(t: Lab):
    """A root CA in the Docker CLI's certs.d on the Mac, as Colima takes it, in the guest's bundle."""
    certs = t.root / "docker" / "certs.d"
    certs.mkdir(parents=True, exist_ok=True)
    crt, key = certs / "lc.crt", t.root / "lc.key"
    new = ["-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1", "-subj", "/CN=lodka compat R1"]
    r = run("openssl", "req", *new, "-keyout", str(key), "-out", str(crt))
    if r.returncode != 0:
        raise Broken(f"openssl: {trim(out(r))}")

    line = crt.read_text().splitlines()[2]  # one of the certificate's own
    try:
        t.restart()
        kept = t.guest(f"test -e {CA_DIR}/lc.crt").returncode == 0
        bundle = t.guest(f"grep -qF '{line}' /etc/ssl/certs/ca-certificates.crt").returncode == 0
    finally:
        crt.unlink()
        key.unlink()

    detail = f"a CA in certs.d on the Mac, after lodka stop and start: in {CA_DIR} {kept}, "
    return kept and bundle, detail + f"in the VM's bundle {bundle}"


@case("R3", "dockerd settings that survive a stop", "feature", "restart")
def r3(t: Lab):
    path = t.root / "config" / "lodka" / "daemon.json"
    path.write_text('{"insecure-registries": ["myreg.local:5000"]}\n')
    fmt = "{{json .RegistryConfig.IndexConfigs}}"
    try:
        t.restart()
        before = "myreg.local" in t.d("info", "-f", fmt).stdout
        t.restart()
        after = "myreg.local" in t.d("info", "-f", fmt).stdout
    finally:
        path.unlink()

    detail = f"insecure-registries from lodka's daemon.json: after a start {before}, "
    return before and after, detail + f"after another stop and start {after}"


# MARK: Folders


@case("F1", "Paths outside the shares mount an empty folder", "bug")
def f1(t: Lab):
    tmp = Path("/private/tmp/lodka-compat-f1")
    tmp.mkdir(exist_ok=True)
    (tmp / "a").write_text("hi\n")
    a = t.docker("run", "--rm", "-v", f"{tmp}:/d", ALPINE, "ls", "/d")
    var = Path(tempfile.mkdtemp())
    (var / "a").write_text("hi\n")
    b = t.docker("run", "--rm", "-v", f"{var}:/d", ALPINE, "cat", "/d/a")
    shutil.rmtree(tmp)
    shutil.rmtree(var)
    silent = a.returncode == 0 and not a.stdout.strip()
    detail = f"-v /tmp/… → exit {a.returncode}, ls {a.stdout.strip() or 'empty'!r}; "
    detail += f"-v $TMPDIR/… → exit {b.returncode} {trim(out(b), 80)}"
    return not silent and (b.returncode == 0 or "not shared" in out(b)), detail


@case("F2", "Dot folders in the home are hidden", "design")
def f2(t: Lab):
    d = HOME / ".lodka-compat-f2"
    d.mkdir(exist_ok=True)
    (d / "x").write_text("k\n")
    r = t.docker("run", "--rm", "-v", f"{d}:/d", ALPINE, "cat", "/d/x")
    shutil.rmtree(d)
    hint = "share" in out(r) or "lodka.conf" in out(r)
    detail = f"-v ~/.lodka-compat-f2 → exit {r.returncode} {trim(out(r), 140)}; "
    return r.returncode == 0, detail + f"the error names lodka.conf's share: {hint}"


@case("F3", "Projects through a symlink to an unshared volume, and ~/Library", "bug")
def f3(t: Lab):
    vol = t.volumes["unshared"]
    (vol / "proj").mkdir(exist_ok=True)
    (vol / "proj" / "f").write_text("x\n")
    link = WORK / "f3"
    link.unlink(missing_ok=True)
    link.symlink_to(vol / "proj")
    a = t.docker("run", "--rm", "-v", f"{link}:/d", ALPINE, "ls", "/d")
    b = t.docker("run", "--rm", "-v", f"{HOME}/Library/Caches:/d", ALPINE, "ls", "/d")
    silent = [
        x
        for x, r in (("symlink", a), ("~/Library", b))
        if r.returncode == 0 and not r.stdout.strip()
    ]
    detail = f"symlink → {vol.name}: exit {a.returncode} {trim(out(a), 70) or 'empty'}; "
    detail += f"~/Library/Caches: exit {b.returncode} {trim(out(b), 70) or 'empty'}"
    return not silent, detail


@case("F4", "/etc/localtime and /etc/timezone from the VM", "bug")
def f4(t: Lab):
    g = t.guest("ls -ld /etc/localtime /etc/timezone 2>&1")
    a = t.docker("run", "--rm", "-v", "/etc/localtime:/etc/localtime:ro", UBUNTU, "date")
    b = t.docker(
        "run", "--rm", "-v", "/etc/timezone:/etc/timezone:ro", DEBIAN, "cat", "/etc/timezone"
    )
    detail = (
        f"in the guest: {trim(g.stdout, 100)}; localtime: exit {a.returncode} {trim(out(a), 90)}; "
    )
    return (
        a.returncode == 0 and b.returncode == 0,
        detail + f"timezone: exit {b.returncode} {trim(out(b), 90)}",
    )


@case("F5", "inotify for edits made on the Mac", "guard")
def f5(t: Lab):
    d = WORK / "f5"
    shutil.rmtree(d, ignore_errors=True)
    d.mkdir()
    (d / "a").write_text("0\n")
    sh = "apk add -q inotify-tools && inotifywait -m -r /w"
    t.d("run", "-d", "--name", "lc-f5", "-v", f"{d}:/w", ALPINE, "sh", "-c", sh)
    if not until(lambda: "Watches established" in out(t.docker("logs", "lc-f5")), 60, 0.5):
        raise Broken(f"inotifywait never started: {trim(out(t.docker('logs', 'lc-f5')))}")

    steps = [
        lambda: (d / "a").open("a").write("1\n"),
        lambda: ((d / "b.tmp").write_text("x"), (d / "b.tmp").rename(d / "a")),
        lambda: (d / "d").mkdir(),
        lambda: (d / "d" / "n").touch(),
        lambda: (d / "d" / "n").unlink(),
        lambda: (d / "d").rmdir(),
    ]
    for step in steps:
        step()
        time.sleep(0.5)

    time.sleep(1)
    logs = t.docker("logs", "lc-f5").stdout
    want = ["/w/ MODIFY a", "/w/ MOVED_TO a", "/w/ CREATE,ISDIR d", "/w/d/ CREATE n",
            "/w/d/ DELETE n", "/w/ DELETE,ISDIR d"]  # fmt: skip
    lost = [x for x in want if x not in logs]
    seen = [x.removeprefix("/w/ ") for x in logs.splitlines() if x.endswith((" a", " b.tmp"))]
    t.d("restart", "lc-f5")
    until(lambda: out(t.docker("logs", "lc-f5")).count("Watches established") >= 2, 60, 0.5)
    mark = len(t.docker("logs", "lc-f5").stdout)
    (d / "a").open("a").write("2\n")
    time.sleep(1.5)
    again = "/w/ MODIFY a" in t.docker("logs", "lc-f5").stdout[mark:]
    detail = f"events lost: {lost or 'none'}; of a and b.tmp: {', '.join(seen)}; "
    detail += f"MODIFY after the container's restart: {again} "
    return not lost and again, detail + "(30 min idle not run here)"


@case("F6", "Stale content after edits on the Mac", "guard")
def f6(t: Lab):
    d = WORK / "f6"
    shutil.rmtree(d, ignore_errors=True)
    d.mkdir()
    for x in ("a", "d2"):
        (d / x).mkdir()

    (d / "s").write_text("same1")
    (d / "n").write_text("0\n")
    os.symlink("a", d / "cur")
    t.d("run", "-d", "--name", "lc-f6", "-v", f"{d}:/w", ALPINE, "sleep", "3600")
    t.d("exec", "lc-f6", "sh", "-c", "cat /w/s /w/n; readlink /w/cur")  # the guest caches them
    for i in range(1, 301):
        (d / "n").write_text(f"{i}\n")

    (d / "cur").unlink()  # ln -sfn d2 cur
    os.symlink("d2", d / "cur")
    st = (d / "s").stat()
    (d / "s.tmp").write_text("same2")
    os.utime(d / "s.tmp", ns=(st.st_atime_ns, st.st_mtime_ns))
    (d / "s.tmp").rename(d / "s")
    r = t.d("exec", "lc-f6", "sh", "-c", "cat /w/n /w/s; echo; readlink /w/cur")
    got = r.stdout.split()
    # A git branch switch: files of the same size whose content changes.
    git = ["git", "-C", str(d), "-c", "user.email=x@y", "-c", "user.name=x"]
    git += ["-c", "commit.gpgsign=false"]

    def g(*args: str):
        r = run(*git, *args)
        if r.returncode != 0:
            raise Broken(f"git {args[0]}: {trim(out(r))}")

    g("init", "-q", "-b", "one")
    for i in range(20):
        (d / f"g{i}").write_text(f"one-{i:04}\n")

    g("add", "-A")
    g("commit", "-qm", "one")
    g("checkout", "-qb", "two")
    for i in range(20):
        (d / f"g{i}").write_text(f"two-{i:04}\n")

    g("commit", "-qam", "two")
    t.d("exec", "lc-f6", "sh", "-c", "cat /w/g*")  # cached as branch two
    for branch in ["one", "two"] * 5 + ["one"]:
        g("checkout", "-q", branch)

    mac = run("sh", "-c", f"cd {d} && cat g*").stdout
    vm = t.d("exec", "lc-f6", "sh", "-c", "cat /w/g*").stdout
    ok = got == ["300", "same2", "d2"] and mac == vm
    detail = f"300 writes, a same-mtime replace, a relinked symlink: {got} (want 300 same2 d2); "
    return ok, detail + f"after 11 git checkouts the container sees the Mac's files: {mac == vm}"


@case("F7", "A single-file mount after an atomic save on the Mac", "guard")
def f7(t: Lab):
    f = WORK / "f7.conf"
    f.write_text("v1\n")
    t.d("run", "-d", "--name", "lc-f7", "-v", f"{f}:/conf:ro", ALPINE, "sleep", "3600")
    (WORK / "f7.tmp").write_text("v2\n")
    (WORK / "f7.tmp").rename(f)
    time.sleep(1)
    r = t.docker("exec", "lc-f7", "cat", "/conf")
    return r.returncode == 0, f"cat /conf after the rename → exit {r.returncode} {trim(out(r), 80)}"


@case("F8", "Postgres and MySQL data in bind mounts, restarted", "guard")
def f8(t: Lab):
    need(3)
    pg, my = WORK / "f8" / "pg", WORK / "f8" / "my"
    shutil.rmtree(WORK / "f8", ignore_errors=True)
    pg.mkdir(parents=True)
    my.mkdir(parents=True)
    t.d("run", "-d", "--name", "lc-f8pg", "-e", "POSTGRES_PASSWORD=x", "-v",
        f"{pg}:/var/lib/postgresql/data", POSTGRES)  # fmt: skip
    t.d("run", "-d", "--name", "lc-f8my", "-e", "MYSQL_ROOT_PASSWORD=x", "-v",
        f"{my}:/var/lib/mysql", MYSQL)  # fmt: skip
    ready = {"lc-f8pg": "ready to accept connections", "lc-f8my": "ready for connections"}

    def up(name: str, since: str = "") -> bool:
        logs = out(t.docker("logs", *(["--since", since] if since else []), name))
        return ready[name] in logs and (name != "lc-f8my" or "port: 3306" in logs)

    first = {x: until(lambda x=x: up(x), 180, 1) for x in ready}
    since = t.d("info", "-f", "{{.SystemTime}}").stdout.strip()
    t.d("restart", *ready, timeout=120)
    again = {x: until(lambda x=x: up(x, since), 120, 1) for x in ready}
    denied = [x for x in ready if "Operation not permitted" in out(t.docker("logs", x))]
    t.tidy()
    t.docker("rmi", MYSQL, timeout=120)  # the VM's disk gives the space back to the Mac
    detail = (
        f"ready: {first}; after a restart: {again}; 'Operation not permitted': {denied or 'none'}"
    )
    return all(first.values()) and all(again.values()) and not denied, detail


@case("F9", "Root in a container against the Mac's permissions", "guard")
def f9(t: Lab):
    d = WORK / "f9"
    shutil.rmtree(d, ignore_errors=True)
    d.mkdir()
    (d / "ro").write_text("x")
    (d / "ro").chmod(0o444)
    code = "import os\nflags = os.O_CREAT | os.O_EXCL | os.O_WRONLY\n"
    code += "os.close(os.open('/w/z', flags, 0)); print('create0 ok')\n"
    code += "try:\n open('/w/ro', 'w').write('y'); print('ro written')\n"
    code += "except OSError as e: print('ro', e.strerror)"
    r = t.docker("run", "--rm", "-v", f"{d}:/w", PY, "python", "-c", code)
    gone = False
    with_z = d / "z"
    if with_z.exists():
        with_z.unlink()
        gone = not with_z.exists()

    (d / "ro").chmod(0o644)
    detail = f"{trim(out(r), 120)}; z removable on the Mac: {gone} "
    detail += "(root over a 444 file gets EACCES: the Mac's rule)"
    return "create0 ok" in r.stdout and gone, detail


@case("F10", "Unix sockets inside bind mounts", "guard")
def f10(t: Lab):
    d = WORK / "f10"
    shutil.rmtree(d, ignore_errors=True)
    d.mkdir()
    srv = "import socket; s=socket.socket(socket.AF_UNIX); s.bind('/w/app.sock'); s.listen(); "
    srv += "c,_=s.accept(); c.send(b'pong')"
    t.d("run", "-d", "--name", "lc-f10", "-v", f"{d}:/w", PY, "python", "-c", srv)
    time.sleep(3)
    cli = (
        "import socket; s=socket.socket(socket.AF_UNIX); s.connect('/w/app.sock'); print(s.recv(4))"
    )
    r = t.docker("run", "--rm", "-v", f"{d}:/w", PY, "python", "-c", cli)
    return "pong" in r.stdout, f"one container's socket from another → {trim(out(r), 120)}"


@case("F11", "Symlinks, hard links, tar and RENAME_EXCHANGE in bind mounts", "guard")
def f11(t: Lab):
    d = WORK / "f11"
    shutil.rmtree(d, ignore_errors=True)
    d.mkdir()
    sh = "mkdir t && cd t && ln -s ../nowhere dangling && echo 1 > f && ln f hard && "
    sh += "tar -cf /tmp/x.tar . && mkdir ../u && tar -xf /tmp/x.tar -C ../u && "
    sh += "readlink ../u/dangling && stat -c %h ../u/hard"
    a = t.docker("run", "--rm", "-v", f"{d}:/w", "-w", "/w", ALPINE, "sh", "-c", sh)
    code = "import ctypes; open('A','w').write('a'); open('B','w').write('b'); "
    code += "rc = ctypes.CDLL(None).renameat2(-100, b'A', -100, b'B', 2); "
    code += "print(rc, open('A').read(), open('B').read())"
    b = t.docker("run", "--rm", "-v", f"{d}:/w", "-w", "/w", PY_GLIBC, "python", "-c", code)
    ok = a.stdout.split() == ["../nowhere", "2"] and b.stdout.split() == ["0", "b", "a"]
    detail = f"tar of a dangling symlink and a hard link: {trim(out(a), 80)}; "
    return ok, detail + f"RENAME_EXCHANGE: {trim(out(b), 80)}"


@case("F12", "Names that differ only in case", "bug")
def f12(t: Lab):
    d = WORK / "f12"
    shutil.rmtree(d, ignore_errors=True)
    d.mkdir()
    sh = "echo 1 > Readme; echo 2 > readme; echo exit=$?; ls; cat Readme"
    a = t.docker("run", "--rm", "-v", f"{d}:/w", "-w", "/w", ALPINE, "sh", "-c", sh)
    git = "apk add -q git && git config --global user.email x@y && "
    git += "git config --global user.name x && git init -q /tmp/r && cd /tmp/r && "
    git += "echo a > Makefile && echo b > makefile && git add -A && "
    git += "git commit -qm c && git clone -q /tmp/r /w/clone; echo clone=$?; ls /w/clone"
    b = t.docker("run", "--rm", "-v", f"{d}:/w", ALPINE, "sh", "-c", git, timeout=120)
    # Docker Desktop: one file, the last write wins; Linux: two files. Never an error.
    ok = "exit=0" in a.stdout and "clone=0" in b.stdout
    detail = f"echo > readme beside Readme: {trim(out(a), 100)}; "
    return ok, detail + f"a clone with Makefile and makefile: {trim(out(b), 120)}"


@case("F13", "SQLite from four containers at once", "guard")
def f13(t: Lab):
    d = WORK / "f13"
    shutil.rmtree(d, ignore_errors=True)
    d.mkdir()
    sh = "apk add -q sqlite && for j in $(seq 200); do sqlite3 -cmd '.timeout 10000' /w/t.db "
    sh += "'create table if not exists t(x); insert into t values(1);' || echo FAIL; done"
    for i in range(4):
        t.d("run", "-d", "--name", f"lc-f13-{i}", "-v", f"{d}:/w", ALPINE, "sh", "-c", sh)

    running = lambda: t.docker("ps", "-q", "--filter", "name=^lc-f13-").stdout.strip()  # noqa: E731
    until(lambda: not running(), 300, 2)
    fails = sum(t.docker("logs", f"lc-f13-{i}").stdout.count("FAIL") for i in range(4))
    sh = "apk add -q sqlite && sqlite3 /w/t.db 'select count(*) from t; pragma integrity_check;'"
    r = t.docker("run", "--rm", "-v", f"{d}:/w", ALPINE, "sh", "-c", sh)
    got = r.stdout.split()
    return got == ["800", "ok"] and not fails, f"rows and integrity: {got}; failed inserts: {fails}"


@case("F14", "A volume nested in a bind mount (node_modules)", "guard")
def f14(t: Lab):
    d = WORK / "f14"
    shutil.rmtree(d, ignore_errors=True)
    d.mkdir()
    (d / "package.json").write_text("{}\n")
    r = t.docker("run", "--rm", "-v", f"{d}:/app", "-v", "/app/node_modules", ALPINE, "sh", "-c",
                 "touch /app/node_modules/x && ls /app")  # fmt: skip
    nm = d / "node_modules"
    mac = sorted(os.listdir(nm)) if nm.is_dir() else None
    ok = r.stdout.split() == ["node_modules", "package.json"] and mac == []
    return ok, f"in the container: {trim(out(r), 80)}; node_modules on the Mac: {mac}"


@case("F15", "30 000 files open at once in a bind mount", "guard")
def f15(t: Lab):
    d = WORK / "f15"
    shutil.rmtree(d, ignore_errors=True)
    d.mkdir()
    for i in range(30000):
        (d / str(i)).touch()

    code = "import os\nfs=[]\ntry:\n for n in os.listdir('/w'): fs.append(open('/w/'+n))\n"
    code += "except OSError as e: print(len(fs), e.strerror)\nelse: print(len(fs))"
    r = t.docker("run", "--rm", "-v", f"{d}:/w", PY, "python", "-c", code, timeout=300)
    shutil.rmtree(d)
    got = out(r)
    clean = got == "30000" or re.fullmatch(r"\d+ Too many open files", got) is not None
    return clean, f"{trim(got, 120)} (30000, or a clean EMFILE; never a hang)"


@case("F17", "A shared exFAT volume", "guard")
def f17(t: Lab):
    vol = t.volumes["shared"]
    (vol / "x").mkdir(exist_ok=True)
    a = t.docker("run", "--rm", "-v", f"{vol}/x:/x", ALPINE, "sh", "-c", "echo hi > /x/t; cat /x/t")
    (vol / "x" / "t").write_text("v2\n")
    time.sleep(1)
    b = t.docker("run", "--rm", "-v", f"{vol}/x:/x", ALPINE, "cat", "/x/t")
    return (
        a.stdout.strip() == "hi" and b.stdout.strip() == "v2",
        f"write and read: {trim(out(a), 60)}; after a Mac edit: {trim(out(b), 60)}",
    )


@case("F18", "Files made through docker exec, world-writable", "bug")
def f18(t: Lab):
    d = WORK / "f18"
    shutil.rmtree(d, ignore_errors=True)
    d.mkdir()
    t.d("run", "-d", "--name", "lc-f18", "-v", f"{d}:/w", "-v", "lc-f18:/v", ALPINE, "sleep", "300")
    sh = "umask; for x in /w /v; do touch $x/f && mkdir $x/d && stat -c %a $x/f $x/d; done"
    r = t.docker("exec", "lc-f18", "sh", "-c", sh)
    ran = t.docker("run", "--rm", ALPINE, "sh", "-c", "umask").stdout.strip()
    mac = [f"{(d / x).stat().st_mode & 0o777:o}" for x in ("f", "d") if (d / x).exists()]
    t.docker("rm", "-f", "lc-f18", timeout=60)
    t.d("volume", "rm", "lc-f18")
    got = r.stdout.split()
    detail = f"exec: umask, a file and a folder in a Mac folder and a volume: {' '.join(got)}; "
    detail += f"on the Mac: {' '.join(mac)}; run: umask {ran}"
    return got == ["0022", "644", "755", "644", "755"] and mac == ["644", "755"], detail


def reloads(names: list[str], kinds: list[str]):
    """Dev servers in containers, their code in a Mac folder, through SAVES edits of each kind made
    on the Mac (scripts/livereload.py): whether each served every edit, and each kind's last one
    still a second later."""
    root, ok, detail = WORK / "reload", True, []
    try:
        livereload.prepare(root)
        livereload.images()
        for name in names:
            found = livereload.follow(root, name, kinds, SAVES, say=lambda _: None)
            stale = found.pop("stale")
            lost = {k: v.count(None) for k, v in found.items() if None in v}
            got = [x for v in found.values() for x in v if x is not None]
            text = f"{name}: {sum(lost.values())} of {sum(map(len, found.values()))} saves missed"
            text += f" ({', '.join(f'{k} {v}' for k, v in lost.items())})" if lost else ""
            text += f", median {median(got):.0f} ms, worst {max(got):.0f} ms" if got else ""
            text += f", the last save not served after {', '.join(stale)}" if stale else ""
            detail.append(text)
            ok = ok and not lost and not stale
    except (RuntimeError, subprocess.TimeoutExpired) as e:
        raise Broken(trim(e)) from None

    return ok, "; ".join(detail)


SAVED = [x for x in livereload.KINDS if x != "checkout"]


@case("F19", "FastAPI under uvicorn --reload follows saves made on the Mac", "guard")
def f19(t: Lab):
    """200 saves of each kind: in place, by rename, truncated, a file made and removed, nine
    folders down, five in a row."""
    return reloads(["uvicorn"], SAVED)


@case("F20", "vite follows saves made on the Mac", "guard")
def f20(t: Lab):
    return reloads(["vite"], SAVED)


@case("F21", "inotifywait hears saves made on the Mac", "guard")
def f21(t: Lab):
    return reloads(["inotifywait"], SAVED)


@case("F22", "Dev servers follow git checkout on the Mac", "guard")
def f22(t: Lab):
    """200 checkouts between two tags of FastAPI, 216 files apart."""
    return reloads(list(livereload.SERVERS), ["checkout"])


@case("F23", "Dev servers follow a save after a minute idle", "guard")
def f23(t: Lab):
    """Three saves, each after a minute with no save and no request."""
    try:
        livereload.prepare(WORK / "reload")
        livereload.images()
        found = livereload.idle(WORK / "reload", list(livereload.SERVERS), 60, 3)
    except (RuntimeError, subprocess.TimeoutExpired) as e:
        raise Broken(trim(e)) from None

    detail = "; ".join(f"{k}: {livereload.stats(v)}" for k, v in found.items())
    return all(None not in v for v in found.values()), f"each after 60 s idle: {detail}"


# MARK: Socket and CLI


@case("S1", "Tools that expect /var/run/docker.sock", "design")
def s1(t: Lab):
    p = Path("/var/run/docker.sock")
    to = os.path.realpath(p) if p.exists() or p.is_symlink() else None
    who = "lodka's" if to == str(t.sock.resolve()) else "not lodka's" if to else "none"
    detail = f"/var/run/docker.sock → {to or 'nothing'} ({who}); no root: DOCKER_HOST instead"
    return who == "lodka's", detail


@case("S2", "The context's socket mounted into a container (Testcontainers' Ryuk)", "bug")
def s2(t: Lab):
    fmt = "{{.Server.Version}}"
    a = t.docker("run", "--rm", "-v", f"{t.sock}:/var/run/docker.sock", DOCKER_CLI, "docker",
                 "version", "--format", fmt)  # fmt: skip
    b = t.docker("run", "--rm", "-v", "/var/run/docker.sock:/var/run/docker.sock", DOCKER_CLI,
                 "docker", "version", "--format", fmt)  # fmt: skip
    detail = f"-v {t.sock} → exit {a.returncode} {trim(out(a), 120)}; "
    detail += f"-v /var/run/docker.sock (the VM's) → {trim(out(b), 40)}"
    return a.returncode == 0, detail


@case("S3", "The VM's socket in a container, as root and as a user", "feature")
def s3(t: Lab):
    m = ["-v", "/var/run/docker.sock:/var/run/docker.sock", DOCKER_CLI, "docker", "ps", "-q"]
    a = t.docker("run", "--rm", *m)
    b = t.docker("run", "--rm", "-u", "1000", *m)
    gid = t.guest("stat -c %g /var/run/docker.sock").stdout.strip()
    c = t.docker("run", "--rm", "-u", "1000", "--group-add", gid, *m)
    detail = f"root → exit {a.returncode}; -u 1000 → exit {b.returncode} {trim(b.stderr, 100)}; "
    detail += f"-u 1000 --group-add {gid} (the socket's group) → exit {c.returncode}"
    return a.returncode == 0 and b.returncode == 0, detail


@case("S4", "stdin EOF and long streams through the socket", "guard")
def s4(t: Lab):
    a = t.docker("run", "-i", "--rm", ALPINE, "cat", input="hello\n", timeout=60)
    blob = t.root / "blob"
    blob.write_bytes(os.urandom(100_000_000))
    t.d("run", "-d", "--name", "lc-s4", ALPINE, "sleep", "600")
    with blob.open("rb") as f:
        b = run("docker", "exec", "-i", "lc-s4", "wc", "-c", stdin=f, timeout=120)

    c = t.docker("cp", str(blob), "lc-s4:/blob", timeout=120)
    back = t.root / "blob2"
    d = t.docker("cp", "lc-s4:/blob", str(back), timeout=120)
    same = back.exists() and back.read_bytes() == blob.read_bytes()
    blob.unlink()
    back.unlink(missing_ok=True)
    got = [a.stdout.strip(), b.stdout.strip(), same]
    ok = got == ["hello", "100000000", True] and c.returncode == d.returncode == 0
    detail = f"echo | docker run -i → {got[0]!r}; 100 MB into exec -i → {got[1] or trim(out(b))}; "
    return ok, detail + f"docker cp there and back the same: {same}"


@case("S5", "docker compose and buildx with a fresh Docker config", "feature")
def s5(t: Lab):
    where = os.path.realpath(shutil.which("docker") or "docker")
    c = t.docker("compose", "version")
    b = t.docker("buildx", "version")
    df = f"FROM {ALPINE}\nRUN --mount=type=cache,target=/c true\n"
    r = t.docker("build", "-q", "-", input=df, timeout=180)
    got = [x.returncode == 0 for x in (c, b, r)]
    brew = brew_plugins()
    plugins = sorted(x.name for x in brew.iterdir()) if brew else []
    detail = f"docker is {where}, Homebrew's plugins {plugins or 'none'}; "
    detail += f"compose {got[0]}, buildx {got[1]}, a cache mount build {got[2]} "
    return all(got), detail + f"{trim(out(r), 100) if not got[2] else ''}"


@case("S6", "A leftover credsStore: desktop from Docker Desktop", "feature")
def s6(t: Lab):
    cfg = t.root / "docker-s6"
    cfg.mkdir(exist_ok=True)
    (cfg / "config.json").write_text('{"credsStore": "desktop"}\n')
    # PATH without the helper's folders, and docker and lodka, which may be in one of them.
    tools = t.root / "bin-s6"
    tools.mkdir(exist_ok=True)
    for x in ("docker", LODKA):
        found = shutil.which(x)
        if found and not (tools / Path(found).name).exists():
            (tools / Path(found).name).symlink_to(os.path.realpath(found))

    path = [str(tools)] + [
        x
        for x in os.environ["PATH"].split(":")
        if not (Path(x) / "docker-credential-desktop").exists()
    ]
    env = {**os.environ, "DOCKER_CONFIG": str(cfg), "PATH": ":".join(path)}
    if shutil.which("docker-credential-desktop", path=env["PATH"]):
        raise Broken("docker-credential-desktop stayed on the PATH")

    st = t.lodka("start", env=env)
    pull = run("docker", "pull", "-q", HELLO, env=env)
    warned = "credential" in out(st) or "credsStore" in out(st)
    detail = f"docker pull → exit {pull.returncode} {trim(pull.stderr, 120)}; "
    detail += f"lodka start warns: {warned}"
    return pull.returncode == 0 or warned, detail


@case("S8", "The Mac's SSH agent in containers", "feature")
def s8(t: Lab):
    sock = "/run/host-services/ssh-auth.sock"
    g = t.guest(f"ls -l {sock} 2>&1")
    m = ["-v", f"{sock}:{sock}", "-e", f"SSH_AUTH_SOCK={sock}"]
    sh = "apk add -q openssh-client-default && ssh-add -l && su nobody -s /bin/sh -c 'ssh-add -l'"
    r = t.docker("run", "--rm", *m, ALPINE, "sh", "-c", sh, timeout=120)
    keys = r.stdout.count(AGENT_KEY)
    detail = f"in the VM: {trim(out(g), 80)}; ssh-add -l in a container that mounts it, as root "
    detail += f"and as nobody: the lab's key {keys} of 2 {trim(out(r), 80) if keys < 2 else ''}"
    return g.returncode == 0 and keys == 2, detail


@case("S9", "Old Docker API clients", "bug")
def s9(t: Lab):
    got = {}
    for v in ("1.40", "1.32"):
        r = run("curl", "-s", "--unix-socket", str(t.sock), f"http://d/v{v}/version")
        got[v] = "ok" if '"ApiVersion"' in r.stdout else trim(r.stdout, 90)

    detail = ", ".join(f"API {k} → {v}" for k, v in got.items()) + " (OrbStack: 1.40 and up)"
    return got["1.40"] == "ok", detail


@case("S10", "Docker's API and the ports after the guest runs out of PIDs", "bug", "last")
def s10(t: Lab):
    pid_max = t.guest("cat /proc/sys/kernel/pid_max").stdout.strip()
    sh = "i=0; while [ $i -lt 40000 ]; do sleep 120 & i=$((i+1)); done; wait"
    t.d("run", "-d", "--name", "lc-s10", ALPINE, "sh", "-c", sh)
    time.sleep(30)
    during = t.docker("ps", "-q", timeout=30)
    t.docker("rm", "-f", "lc-s10", timeout=180)
    until(lambda: t.docker("run", "--rm", ALPINE, "true", timeout=30).returncode == 0, 180, 5)
    r = t.docker("run", "--rm", ALPINE, "echo", "recovered", timeout=60)
    t.docker("run", "-d", "--name", "lc-s10b", "-p", "18092:80", NGINX, timeout=60)
    code = wait_http("http://127.0.0.1:18092/", 15)
    detail = f"pid_max {pid_max}; docker ps while out of PIDs → exit {during.returncode}; "
    detail += f"after: {trim(out(r), 80)}, a new port → {code}"
    return "recovered" in r.stdout and code == "200", detail


# MARK: Time and disk


@case("T2", "Sub-second skew against file times", "bug")
def t2(t: Lab):
    f = WORK / "t2"
    code = "import os,time; print(round(time.time()-os.stat('/w/t2').st_mtime,3))"
    t.d("run", "-d", "--name", "lc-t2", "-v", f"{WORK}:/w", PY, "sleep", "600")
    ages = []
    for _ in range(10):
        f.touch()
        ages.append(float(t.d("exec", "lc-t2", "python", "-c", code).stdout))

    t0 = time.time()
    off = t.docker("exec", "lc-t2", "python", "-c", "import time; print(time.time())").stdout
    skew = float(off) - (t0 + time.time()) / 2 if off.strip() else float("nan")
    return min(
        ages
    ) >= 0, f"a fresh Mac file's age in the container: {ages} s; the guest's clock {skew:+.2f} s"


@case("K1", "Freed space goes back to the Mac", "guard")
def k1(t: Lab):
    need(2)
    du = lambda: int(run("du", "-k", str(t.disk)).stdout.split()[0]) >> 10  # noqa: E731
    a = du()
    t.d("run", "--rm", "-v", "lc-k1:/v", ALPINE, "dd", "if=/dev/urandom", "of=/v/f", "bs=1M",
        "count=1024", timeout=300)  # fmt: skip
    b = du()
    t.d("volume", "rm", "lc-k1")
    until(lambda: du() < a + 256, 60, 2)
    c = du()
    detail = f"data.img on the Mac: {a} MiB → {b} MiB with 1 GiB written → {c} MiB "
    return c < a + 256, detail + "after the volume's removal"


@case("K2", "The sparse disk and Time Machine", "feature")
def k2(t: Lab):
    x = run("xattr", "-p", "com.apple.metadata:com_apple_backup_excludeItem", str(t.disk))
    return (
        x.returncode == 0,
        f"data.img marked to skip Time Machine (the sticky exclusion): {x.returncode == 0}",
    )


# MARK: Memory and CPU


@case("M1", "Memory goes back to the Mac", "guard")
def m1(t: Lab):
    pid = t.pid()
    a = footprint(pid)
    t.d("run", "--rm", PY, "python3", "-c", "a = [b'x' * (64 << 20) for _ in range(40)]",
        timeout=120)  # fmt: skip
    time.sleep(15)
    b = footprint(pid)
    time.sleep(180)
    c = footprint(pid)

    def mib(x: str) -> float:
        m = re.match(r"([\d.]+)([KMG])", x)
        return float(m[1]) * {"K": 1 / 1024, "M": 1, "G": 1024}[m[2]] if m else float("nan")

    return mib(c) < mib(
        a
    ) + 400, f"lodka _vm's footprint {a} → {b} after 2.5 GB used in a container → {c} 3 min later"


@case("M2", "Out of memory inside the VM", "guard")
def m2(t: Lab):
    grow = "a = []\nwhile True: a.append(b'x' * (64 << 20))"
    r = t.docker("run", "--rm", PY, "python3", "-c", grow, timeout=300)
    ok = t.docker("run", "--rm", ALPINE, "echo", "docker-ok").stdout.strip() == "docker-ok"
    g = t.guest("pidof dockerd; pidof lodka-guest || echo no-guest-pid; cat /proc/swaps | wc -l")
    pids = g.stdout.split()
    detail = f"the container → exit {r.returncode} ({t.killed()}); then docker run ok {ok}; "
    return r.returncode == 137 and ok, detail + f"dockerd {pids[:1]}, swap lines {pids[-1:]}"


@case("M3", "Idle CPU", "guard")
def m3(t: Lab):
    pid = t.pid()

    def pct(secs: int) -> float:
        a = cputime(pid)
        time.sleep(secs)
        return (cputime(pid) - a) / secs * 100

    idle = pct(90)
    t.d("run", "-d", "--name", "lc-m3a", NGINX)
    t.d("run", "-d", "--name", "lc-m3b", "-e", "POSTGRES_PASSWORD=x", POSTGRES)
    time.sleep(20)
    busy = pct(90)
    return (
        idle < 3 and busy < 8,
        f"lodka _vm: {idle:.1f}% of a core idle, {busy:.1f}% with nginx and postgres idle",
    )


# MARK: Lifecycle


@case("L2", "Restart policies across a VM stop", "guard", "restart")
def l2(t: Lab):
    t.d("run", "-d", "--name", "lc-l2a", "--restart", "unless-stopped", NGINX)
    t.d("run", "-d", "--name", "lc-l2b", "--restart", "no", NGINX)
    t.restart()
    time.sleep(3)
    got = t.d(
        "ps", "-a", "--filter", "name=^lc-l2", "--format", "{{.Names}} {{.State}}"
    ).stdout.splitlines()
    return sorted(got) == [
        "lc-l2a running",
        "lc-l2b exited",
    ], f"after lodka stop and start: {sorted(got)}"


@case("L3", "A container's stop timeout when the VM stops", "bug", "restart")
def l3(t: Lab):
    sh = 'trap "sleep 20; echo clean; exit 0" TERM; while :; do sleep 1; done'
    t.d("run", "-d", "--name", "lc-l3", "--stop-timeout", "30", ALPINE, "sh", "-c", sh)
    t0 = time.monotonic()
    t.stop()
    took = time.monotonic() - t0
    t.start()
    last = t.d("logs", "lc-l3").stdout.strip().split("\n")[-1:]
    detail = f"--stop-timeout 30, 20 s of cleanup: lodka stop took {took:.0f} s, "
    return last == ["clean"], detail + f"the container's last words {last}"


@case("L5", "The VM asleep with nothing running, woken on use", "feature", "restart")
def l5(t: Lab):
    """sleep = 5s: a volume across a sleep; docker and lodka ssh wake it; a stopped
    --restart always container keeps it up; lodka stop asleep."""
    t.conf(CONF.format(volume=t.volumes["shared"]).replace("sleep = off", "sleep = 5s"))
    t.restart()
    try:
        asleep = lambda: "asleep" in t.lodka("status").stdout  # noqa: E731
        pid = t.pid()
        t.d("run", "--rm", "-v", "lc-l5:/v", ALPINE, "sh", "-c", "echo kept > /v/f")
        t0 = time.monotonic()
        if not until(asleep, 60, 0.5):
            return False, "not asleep 60 s after the last docker command, with sleep = 5s"

        fell = time.monotonic() - t0
        time.sleep(3)
        mem, same = footprint(pid), t.pid() == pid
        t0 = time.monotonic()
        kept = t.d("run", "--rm", "-v", "lc-l5:/v", ALPINE, "cat", "/v/f").stdout.strip()
        woke = time.monotonic() - t0
        detail = f"asleep {fell:.0f} s after the last command, {mem}, the same process: {same}; "
        detail += f"docker run woke it in {woke:.1f} s, the volume {kept!r}; "

        t.d("run", "-d", "--name", "lc-l5r", "--restart", "always", NGINX)
        t.d("stop", "lc-l5r")
        held = not until(asleep, 20, 1)
        t.d("rm", "lc-l5r")
        if not until(asleep, 60, 0.5):
            return False, detail + "not asleep 60 s after the restart: always container went"

        t0 = time.monotonic()
        ssh = t.guest("true").returncode == 0
        woke_ssh = time.monotonic() - t0
        until(asleep, 60, 0.5)
        t0 = time.monotonic()
        t.stop()
        took = time.monotonic() - t0
        gone = until(lambda: not pgrep("-f", "lodka _vm"), 10)
        detail += f"a stopped --restart always container kept it up: {held}; "
        detail += f"lodka ssh woke it: {ssh}, in {woke_ssh:.1f} s; "
        detail += f"lodka stop asleep took {took:.1f} s, the process gone: {gone}"
        ok = same and kept == "kept" and held and ssh and gone and max(woke, woke_ssh) < 5
        return ok, detail
    finally:
        t.conf(CONF.format(volume=t.volumes["shared"]))
        t.restart()
        t.docker("volume", "rm", "lc-l5", timeout=30)


@case("L6", "A dev server keeps the VM awake and reloads", "guard", "restart")
def l6(t: Lab):
    """sleep = 5s with uvicorn --reload running: the VM awake a minute later, a save served."""
    t.conf(CONF.format(volume=t.volumes["shared"]).replace("sleep = off", "sleep = 5s"))
    t.restart()
    s = livereload.SERVERS["uvicorn"]
    try:
        livereload.prepare(WORK / "reload")
        livereload.images()
        livereload.start(WORK / "reload", s)
        if not livereload.ready(WORK / "reload", s):
            return False, "uvicorn follows no save"

        slept = until(lambda: "asleep" in t.lodka("status").stdout, 60, 1)
        ms = livereload.served(s, "truncate", livereload.save(WORK / "reload", s, "truncate"), 10)
        detail = f"sleep = 5s, uvicorn --reload running: asleep in the next 60 s: {slept}; "
        detail += f"a save after them {'missed' if ms is None else f'served in {ms:.0f} ms'}"
        return not slept and ms is not None, detail
    except (RuntimeError, subprocess.TimeoutExpired) as e:
        raise Broken(trim(e)) from None
    finally:
        livereload.stop(s)
        t.conf(CONF.format(volume=t.volumes["shared"]))
        t.restart()


# MARK: Builds


@case("B1", "amd64 images", "feature")
def b1(t: Lab):
    r = t.docker("run", "--rm", "--platform", "linux/amd64", ALPINE, "uname", "-m", timeout=120)
    return (
        r.stdout.strip() == "x86_64",
        f"--platform linux/amd64 alpine uname -m → {trim(out(r), 120)}",
    )


@case("B2", "Multi-platform builds", "feature")
def b2(t: Lab):
    # Homebrew's buildx, as a user who followed its caveat has it (S5).
    conf = t.root / "docker-b2"
    conf.mkdir(exist_ok=True)
    brew = brew_plugins()
    (conf / "config.json").write_text(json.dumps({"cliPluginsExtraDirs": [str(brew or "")]}))
    env = os.environ | {"DOCKER_CONFIG": str(conf)}
    if t.docker("buildx", "version", env=env).returncode != 0:
        raise Skip("no docker buildx here, Homebrew's included")

    df = t.root / "Dockerfile.b2"
    df.write_text(f"FROM {ALPINE}\nRUN uname -m\n")
    both = "linux/amd64,linux/arm64"
    r = t.docker("buildx", "build", "--platform", both, "-f", str(df), str(t.root), env=env,
                 timeout=300)  # fmt: skip
    detail = f"buildx --platform {both} → exit {r.returncode} {trim(r.stderr[-200:], 120)}"
    return r.returncode == 0, detail


@case("B3", "binfmt registrations after a VM restart", "feature", "restart")
def b3(t: Lab):
    i = t.docker("run", "--privileged", "--rm", BINFMT, "--install", "amd64", timeout=180)
    if i.returncode != 0:
        raise Broken(f"tonistiigi/binfmt: {trim(out(i))}")

    amd64 = ["run", "--rm", "--platform", "linux/amd64", ALPINE, "uname", "-m"]
    a = t.docker(*amd64, timeout=120)
    # Since Linux 6.7 the registrations go with the last binfmt_misc mount: the installer's own,
    # when its container exits, unless the guest keeps one.
    mounted = t.guest("grep -c binfmt_misc /proc/mounts").stdout.strip()
    detail = f"QEMU's amd64 via tonistiigi/binfmt: {trim(out(a), 40)}; "
    detail += f"binfmt_misc mounts in the guest: {mounted}"
    if a.stdout.strip() != "x86_64":
        return Result("fail", detail)

    t.restart()
    b = t.docker(*amd64, timeout=120)
    return (
        b.stdout.strip() == "x86_64",
        detail + f"; after lodka stop and start: {trim(out(b), 80)}",
    )


def rosetta(t: Lab):
    """Skips a case for Rosetta in a VM without it: lodka.conf's `rosetta = false`, or none on
    the Mac."""
    r = t.guest("cat /proc/sys/fs/binfmt_misc/rosetta 2>/dev/null; true")
    if r.returncode != 0:
        raise Broken(f"lodka ssh: {trim(out(r))}")
    if "enabled" not in r.stdout:
        raise Skip("no Rosetta in the VM: lodka status says why")


@case("B4", "Images that need AVX under Rosetta", "feature")
def b4(t: Lab):
    """MongoDB 5 and later is built for AVX: mongod starts and answers a ping."""
    rosetta(t)
    need(3)
    ping = 'mongosh --quiet --eval "db.runCommand({ping: 1}).ok"'
    cmd = f"mongod --fork --logpath /tmp/log > /dev/null && {ping}"
    r = t.docker("run", "--rm", "--platform", "linux/amd64", MONGO, "bash", "-c", cmd, timeout=600)
    t.docker("rmi", MONGO, timeout=120)
    return r.stdout.strip().endswith("1"), f"amd64 mongo:7, mongod's ping → {trim(out(r), 120)}"


@case("B5", "JIT runtimes under Rosetta", "bug")
def b5(t: Lab):
    """Java compiling and running a source file, node a hot loop: the code their JITs make,
    which Rosetta translates as it runs."""
    rosetta(t)
    need(3)
    want = str(sum(i % 7 for i in range(10**8)))
    java = "class T { public static void main(String[] a) { long s = 0; "
    java += "for (int i = 0; i < 100000000; i++) s += i % 7; System.out.println(s); } }"
    node = "let s = 0; for (let i = 0; i < 1e8; i++) s += i % 7; console.log(s)"
    amd64 = ["run", "--rm", "--platform", "linux/amd64"]
    cmd = 'echo "$SRC" > /tmp/T.java && java /tmp/T.java'
    j = t.docker(*amd64, "-e", f"SRC={java}", TEMURIN, "sh", "-c", cmd, timeout=600)
    n = t.docker(*amd64, NODE, "node", "-e", node, timeout=600)
    t.docker("rmi", TEMURIN, NODE, timeout=120)
    return (
        j.stdout.strip() == want and n.stdout.strip() == want,
        f"amd64 java 21 → {trim(out(j), 80)}, node 22 → {trim(out(n), 80)} (want {want})",
    )


# MARK: Guest kernel


@case("G1", "kube-proxy's iptables statistic match (kind, k3d)", "feature")
def g1(t: Lab):
    rule = "-t nat -A OUTPUT -m statistic --mode random --probability 0.5 -j RETURN"
    g = t.guest(f"iptables {rule} && iptables {rule.replace('-A', '-D')} && echo statistic-ok")
    nft = "nft add table ip lc && nft add chain ip lc c && "
    nft += "nft add rule ip lc c numgen random mod 2 vmap '{ 0 : accept, 1 : accept }' && "
    n = t.guest(nft + "echo numgen-ok; nft delete table ip lc")
    ok = "statistic-ok" in g.stdout
    return ok, f"iptables -m statistic: {trim(out(g), 90)}; nft numgen: {trim(out(n), 90)}"


@case("G2", "Swarm's routing mesh", "feature")
def g2(t: Lab):
    addr = t.guest("ip -4 -o addr show eth0").stdout.split()
    t.d("swarm", "init", "--advertise-addr", addr[3].split("/")[0] if len(addr) > 3 else "eth0")
    t.d("service", "create", "-d", "--name", "lc-g2", "-p", "18093:80", NGINX)
    code = wait_http("http://localhost:18093/", 30)
    ipvs = t.guest("test -d /proc/sys/net/ipv4/vs && echo ipvs || echo no-ipvs").stdout.strip()
    return code == "200", f"a swarm service on 18093 → {code}; the guest: {ipvs}"


@case("G3", "WireGuard in containers", "feature")
def g3(t: Lab):
    r = t.docker(
        "run",
        "--rm",
        "--cap-add",
        "NET_ADMIN",
        ALPINE,
        "sh",
        "-c",
        "ip link add wg0 type wireguard && echo wg-ok",
    )
    return "wg-ok" in r.stdout, f"ip link add wg0 type wireguard → {trim(out(r), 100)}"


@case("G4", "NFS and CIFS volumes", "feature")
def g4(t: Lab):
    fs = t.guest("cat /proc/filesystems").stdout.split()
    have = [x for x in ("nfs", "nfs4", "cifs", "smb3") if x in fs]
    return bool(have), f"the guest kernel's file systems: {have or 'no nfs, nfs4, cifs or smb3'}"


@case("G5", "Elasticsearch's vm.max_map_count, inotify limits", "guard")
def g5(t: Lab):
    need(4)
    s = t.docker(
        "run", "--rm", ALPINE, "sysctl", "-n", "vm.max_map_count", "fs.inotify.max_user_instances"
    )
    vals = [int(x) for x in s.stdout.split()] if s.returncode == 0 else [0, 0]
    env = ["discovery.type=single-node", "xpack.security.enabled=false", "ES_JAVA_OPTS=-Xmx512m"]
    env = [y for x in env for y in ("-e", x)]
    t.d("run", "-d", "--name", "lc-g5", *env, "-p", "19200:9200", ELASTIC, timeout=600)
    ok = until(
        lambda: "tagline" in run("curl", "-s", "-m", "3", "http://localhost:19200/").stdout, 120, 3
    )
    t.tidy()
    t.docker("rmi", ELASTIC, timeout=120)
    return (
        vals[0] >= 262144 and vals[1] >= 8192 and ok,
        f"max_map_count {vals[0]}, inotify instances {vals[1]}; Elasticsearch answers: {ok}",
    )


# MARK: Restarts and a disk of its own


@case("P11b", "Load through a forwarded port with share = none", "bug", "restart")
def p11b(t: Lab):
    """The VM process with no shared folder: it doesn't raise its descriptor limit (256)."""
    t.conf("cpus = 4\nmemory = 4\ndisk = 32\nsleep = off\nshare = none\n")
    t.restart()
    try:
        return load(t, 18094)
    finally:
        t.conf(CONF.format(volume=t.volumes["shared"]))
        t.restart()


@case("K4", "Data after the VM is killed", "guard", "restart")
def k4(t: Lab):
    t.d("run", "--rm", "-v", "lc-k4:/v", ALPINE, "sh", "-c", "echo durable > /v/f && sync")
    t.d(
        "run",
        "-d",
        "--name",
        "lc-k4pg",
        "-e",
        "POSTGRES_PASSWORD=x",
        "-v",
        "lc-k4pg:/var/lib/postgresql/data",
        POSTGRES,
    )
    until(lambda: "ready to accept" in out(t.docker("logs", "lc-k4pg")), 60, 1)
    os.kill(t.pid(), signal.SIGKILL)
    until(lambda: not pgrep("-f", "lodka _vm"), 20)
    t.start()
    a = t.d("run", "--rm", "-v", "lc-k4:/v", ALPINE, "cat", "/v/f").stdout.strip()
    since = t.d("info", "-f", "{{.SystemTime}}").stdout.strip()
    t.docker("start", "lc-k4pg")
    ok = until(
        lambda: "ready to accept" in out(t.docker("logs", "--since", since, "lc-k4pg")), 60, 1
    )
    return a == "durable" and ok, f"after kill -9: the synced file {a!r}; Postgres recovers: {ok}"


@case("K3", "A full data disk, then grown", "guard", "fresh")
def k3(t: Lab):
    need(4)
    t.stop()
    t.env("data-k3")
    try:
        t.start("--disk", "3")
        fill = t.docker(
            "run",
            "--rm",
            "-v",
            "lc-k3:/v",
            ALPINE,
            "sh",
            "-c",
            "dd if=/dev/zero of=/v/f bs=1M",
            timeout=600,
        )
        pull = t.docker("pull", "-q", NGINX, timeout=180)
        alive = t.docker("info", timeout=20).returncode == 0
        t.docker("volume", "rm", "lc-k3", timeout=60)
        again = t.docker("pull", "-q", NGINX, timeout=180)
        t.restart("--disk", "4")
        df = t.guest("df -h /var/lib | tail -1").stdout.split()
        ok = (
            "No space left" in out(fill)
            and alive
            and again.returncode == 0
            and len(df) > 1
            and df[1].startswith(("3.", "4"))
        )
        full = [x for x in out(fill).splitlines() if "dd:" in x] or [out(fill)]
        detail = f"dd → {trim(full[0], 60)}; pull while full → exit {pull.returncode}; "
        detail += f"dockerd alive {alive}; pull after freeing → exit {again.returncode}; "
        return ok, detail + f"/var/lib after --disk 4: {df[1] if len(df) > 1 else '?'}"
    finally:
        t.tidy()
        t.stop()
        shutil.rmtree(t.root / "data-k3", ignore_errors=True)
        t.env("data")


# MARK: By hand

manual(
    "N4",
    "Hosts behind a corporate VPN",
    """
A VPN is needed. With it connected, compare the Mac and a container:
curl -s -m 5 -o /dev/null -w '%{http_code}\\n' https://<intranet host>/
docker run --rm alpine wget -qO /dev/null -T 5 https://<intranet host>/ && echo ok
Expected: the same answer; repeat with a full-tunnel and a split-tunnel VPN.""",
)
manual(
    "N6",
    "A VPN with a smaller MTU turned on after lodka start",
    """
Start lodka with the VPN off, then connect a WireGuard or AnyConnect VPN:
docker run --rm alpine wget -qO /dev/null https://speed.cloudflare.com/__down?bytes=50000000
Expected: ok with no stall over a minute.""",
)
manual(
    "D1",
    "Split DNS of a VPN",
    """
A VPN with its own resolver for a domain (/etc/resolver/<domain>) is needed:
dscacheutil -q host -a name <internal name>; docker run --rm alpine nslookup <internal name>
Expected: the same address.""",
)
manual(
    "D2",
    "Names from the Mac's /etc/hosts",
    """
Add `10.9.8.7 lodka-hosts-test.example` to /etc/hosts (sudo), then:
docker run --rm alpine nslookup lodka-hosts-test.example
Expected: 10.9.8.7 (Lima's host resolver gives it; vmnet's DNS may not).""",
)
manual(
    "R2",
    "An HTTP proxy for pulls",
    """
A network where only a proxy reaches the internet is needed. dockerd gets no proxy from lodka
(crates/lodka-guest/src/main.rs, SERVICES): docker pull alpine must go through the proxy.""",
)
manual(
    "T1",
    "The clock after the Mac sleeps",
    """
Sleep the Mac 10 minutes (pmset sleepnow), then at once on wake:
date -u +%s; docker run --rm alpine date -u +%s; lodka ssh -- date -u +%s
Expected: all three within a second (lodka sends the time within 2 s of a wake).""",
)
manual(
    "L1",
    "After sleep and wake",
    """
The Mac must really sleep, its lid closed: scripts/after-sleep.py runs lodka and tells when.
It starts nginx on a published port, then after the wake logs each second when the port from the
Mac, docker ps, docker run, lodka ssh, DNS and HTTPS from a container and the clock (T1) work.
Expected: each works within seconds of the wake and stays so.""",
)
manual(
    "S7",
    "Living beside Docker Desktop, OrbStack or Colima",
    """
Another VM installed and running is needed, which this script won't run lodka beside. Then:
lodka start; docker context show: lodka. Start or restart the other: its context (Docker
Desktop's desktop-linux, orbstack, colima), and lodka status says `context: <it>, not lodka`.
A port the other publishes already: lodka's docker run -p with it fails, the port taken (P6).
lodka stop: the context stays lodka, docker fails until `docker context use <it>`; colima stop
removes its context, and docker goes to /var/run/docker.sock, Docker Desktop's or OrbStack's.""",
)
manual(
    "L4",
    "Starting at login",
    """
lodka has no launchd agent or Homebrew service: after a reboot, lodka status shows it stopped.
Colima offers `brew services start colima`, Docker Desktop its login item.""",
)
manual(
    "F16",
    "Speed of bind mounts",
    """
scripts/bench.py measures it against the other VMs (docs/benchmarks.md).""",
)


# MARK: Main


def chosen(patterns: str | None) -> list[Case]:
    if not patterns:
        return list(CASES.values())

    pats = [x.strip() for x in patterns.split(",") if x.strip()]
    return [c for c in CASES.values() if any(fnmatch.fnmatchcase(c.id, p) for p in pats)]


def show(args):
    for c in chosen(args.cases):
        print(f"{c.id:<5} {c.group:<8} {c.kind:<8} {c.title}")
        if c.group == "manual":
            for x in c.steps.splitlines():
                print(f"{'':>6}{x}")


def line(c: Case, r: Result) -> str:
    return f"{c.id:<5} {r.verdict:<8} {c.title}: {r.detail} ({r.secs:.0f}s)"


def main_run(args):
    found = vms_running()
    if found:
        sys.exit(
            f"a VM runs on this Mac ({', '.join(found)}): stop it first, this runs one of its own"
        )
    if shutil.disk_usage("/private/tmp").free < MIN_FREE * 2**30:
        sys.exit(f"less than {MIN_FREE} GiB free on the Mac")

    cases = chosen(args.cases)
    order = {"vm": 0, "last": 1, "restart": 2, "fresh": 3, "manual": 4}
    cases.sort(key=lambda c: order[c.group])
    shutil.rmtree(ROOT, ignore_errors=True)
    ROOT.mkdir(parents=True)
    WORK.mkdir(exist_ok=True)
    lab = Lab()
    results: list[dict] = []
    started = time.monotonic()
    try:
        lab.attach()
        lab.ssh_agent()
        lab.conf(CONF.format(volume=lab.volumes["shared"]))
        version = run(LODKA, "version").stdout.strip()
        print(f"lodka {version} on macOS {platform.mac_ver()[0]}, {platform.node()}")
        print(trim(lab.start(), 300))
        for img in PULL:
            r = lab.docker("pull", "-q", img, timeout=600)
            if r.returncode != 0:
                print(f"pull {img}: {trim(out(r))}", file=sys.stderr)

        for c in cases:
            r = verdict(c, lab)
            print(line(c, r), flush=True)
            results.append(
                {"id": c.id, "title": c.title, "kind": c.kind, "group": c.group} | asdict(r)
            )
    finally:
        # Each step even when the one before fails: a stop that raises (no lodka binary) left the
        # disk images attached.
        try:
            lab.tidy()
        finally:
            if lab.agent:
                lab.agent.kill()
            if not args.keep:
                try:
                    lab.stop()
                finally:
                    lab.detach()
                    shutil.rmtree(WORK, ignore_errors=True)
                    shutil.rmtree(ROOT, ignore_errors=True)

    counts = {v: sum(r["verdict"] == v for r in results) for v in VERDICTS}
    took = (time.monotonic() - started) / 60
    print(" ".join(f"{k} {v}" for k, v in counts.items() if v) + f"; {took:.0f} min", end="")
    print(f"; lodka start refused {lab.races}x after lodka stop (the disk not yet let go)")
    if args.json:
        Path(args.json).write_text(json.dumps({"results": results, "races": lab.races}, indent=2))


def main():
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    sub = parser.add_subparsers(dest="command", required=True)
    x = sub.add_parser("run")
    x.add_argument("--cases", help="ids or patterns, comma-separated: P1,F*")
    x.add_argument("--keep", action="store_true", help="leave the VM and its folders")
    x.add_argument("--json", help="save the results there")
    x.set_defaults(fn=main_run)

    x = sub.add_parser("list")
    x.add_argument("--cases")
    x.set_defaults(fn=show)

    args = parser.parse_args()
    if sys.platform != "darwin":
        sys.exit("macOS only")
    if args.command == "run" and not shutil.which("docker"):
        sys.exit("no docker on the PATH")

    signal.signal(signal.SIGTERM, signal.default_int_handler)
    try:
        args.fn(args)
    except KeyboardInterrupt:
        sys.exit("\nstopped")
    except Broken as e:
        sys.exit(f"error: {e}")


if __name__ == "__main__":
    main()
