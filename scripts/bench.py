#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.12"
# dependencies = []
# ///
"""Docker VMs on this Mac side by side: lodka, OrbStack, Colima, Docker Desktop and Kiri, one at a
time.

    scripts/bench.py setup [--vm lodka]
    scripts/bench.py run [--vms VM,...|all] [--rounds 3] [--pause] [--clean]
    scripts/bench.py idle [--vms VM,...|all] [--runs 3] [--box] [--pause] [--clean]
    scripts/bench.py reload [--vms VM,...|all | --docker CONTEXT] [--clean]
    scripts/bench.py mac
    scripts/bench.py clean [--vms VM,...|all]
    scripts/bench.py table [results/bench-<machine>.json]

Give the VMs the same CPUs and memory first, and stop them all: the script starts each VM,
measures it and stops it, so that one runs at a time, and it refuses to start one while any VM
runs on the Mac. A VM is `lodka`, `orbstack`, `colima`, `desktop` or `kiri`; `all` is those
installed here. lodka is `$LODKA`, or `lodka` on the PATH; Colima's profile is `$COLIMA_PROFILE`,
`default` if unset.

`setup` makes the data in `$BENCH` (`~/lodka-bench.noindex` by default, a name Spotlight skips):
kubernetes at a fixed commit, an npm project of about 490 packages with its npm cache, a small app
for `docker build`, and the bench image (node 22 on Alpine with git), built in `--vm` and saved as
a tarball that the other VMs load; for the big work llvm-project and gutenberg at fixed commits,
boost's tarball, gutenberg's npm cache and node 24's image, as tarballs that each VM loads onto
its own disk; and for `reload`, FastAPI's repository at two tags and the images of its dev
servers, a tarball too. That VM needs the internet.

`run` measures round by round, the VMs taking turns, until each has `--rounds` rounds, and keeps
each round in `results/bench-<machine>.json` as it comes; run it again to continue. A round starts
the VM, timed until Docker answers, and measures in a container of the bench image with `$BENCH`
mounted from the Mac:

- `docker run --rm` of the bench image, timed on the Mac, 10 times;
- `git status` in kubernetes: the first after the start, then 10 more; `find . -type f`, 10 times;
- `npm ci` from the npm cache, 5 times in the mounted folder and 5 times on the container's disk;
- 1 GiB written with `dd conv=fsync`, 3 times;
- `docker build --no-cache` of the app (`npm ci` and webpack, offline), 3 times;
- a file changed on the Mac 5 times: how soon a loop in the container sees each change, by `stat`
  and by inotify;
- big work written to the mounted folder from the VM's own disk, once each: `git clone` of
  llvm-project (195 thousand files), boost's tarball unpacked (79 thousand), `npm ci` of
  gutenberg (90 thousand);
- and the stop.

`idle` starts each VM `--runs` times and reads its processes on the Mac (the app's and the
Virtualization.framework ones) every 5 s from 10 s after Docker answers to 5 min later: memory
(`phys_footprint`) at both ends, and the CPU time and disk writes in between. With `--box` a
container that only sleeps runs meanwhile, so that a VM that sleeps with nothing running stays
up. `mac` measures the folders on the Mac itself, for scale. `clean` takes the bench's images and
volume out of each VM. `table` prints the results as Markdown.

`reload` times live reload, into `results/reload-<machine>.json`: dev servers in containers with
their code in `$BENCH` (FastAPI under `uvicorn --reload`, vite, and `inotifywait`), one at a
time, through `--edits` edits of each kind made on the Mac (scripts/livereload.py says which),
from each edit to the first answer with the new code, then `--pauses` edits, each after the three
sat `--idle` seconds. It takes about 40 minutes a VM, and skips the VMs it has measured through as
many edits and pauses as long. `--docker` measures the Docker that already runs under a context instead, any VM's,
neither started nor stopped, and keeps it as `docker:CONTEXT`.

Times inside the container come from a small node timer. What the bench makes in a VM (its
container, the app's image, build cache) goes when its work there ends, or at the VM's next start
if it was stopped. A VM whose version changed starts over, and everything does when the Mac's
macOS or docker changed; `--clean` starts the chosen VMs over. `--pause` pauses a VM's own running
containers while it is measured.
"""

import argparse
import ctypes
import gzip
import hashlib
import json
import os
import platform
import plistlib
import re
import shutil
import signal
import subprocess
import sys
import time
from collections.abc import Iterator
from contextlib import contextmanager, suppress
from dataclasses import dataclass
from datetime import UTC, datetime
from functools import cache
from pathlib import Path
from statistics import median

import livereload

SELF = Path(__file__).resolve()
REPO = SELF.parents[1]
HOME = Path.home()
BENCH = Path(os.environ.get("BENCH", HOME / "lodka-bench.noindex"))
K8S = BENCH / "k8s"
K8S_COMMIT = "ce9710e510979a14cdbe27f70fd695cf5a703db7"
NPM = BENCH / "npm"
NODE = "mirror.gcr.io/library/node:22-alpine"
IMAGE = "lodka-bench:1"
BIG = BENCH / "big"  # where the big work is written
SRC = BENCH / "big-src"  # what it is made from, as tarballs: each VM unpacks them onto its disk
LLVM = ("https://github.com/llvm/llvm-project", "d7ca806daa83026f2b66cc1ac87da284a3341be9")
GUTENBERG = ("https://github.com/WordPress/gutenberg", "cc1b5f24c1f75a11b236092cc64abf86fd36274b")
BOOST = "https://archives.boost.io/release/1.87.0/source/boost_1_87_0.tar.gz"
BOOST_SHA256 = "f55c340aa49763b1925ccf02b2e83f35fdcf634c9d5164a2acb87540173c741d"
BIG_IMAGE = "mirror.gcr.io/library/node:24-bookworm"
VOLUME = "lodka-bench-src"
APP = "lodka-bench-app"
BOX = "lb"  # the container the measures run in
TIMER = ["node", f"{BENCH}/t.js"]
NPM_CI = ["npm", "ci", "--offline", "--no-audit", "--no-fund"]
LODKA = os.environ.get("LODKA", "lodka")
COLIMA = os.environ.get("COLIMA_PROFILE", "default")
IDLE_S = 300
MIN_FREE = 4 << 30  # the VMs' disks grow by a few GiB at most while they are measured
BIG_FREE = 10 << 30  # a round's big work lies in the Mac's folder all at once

STATE = Path(os.environ.get("XDG_STATE_HOME", HOME / ".local" / "state"))
SOCKET = {
    "lodka": STATE / "lodka" / "docker.sock",
    "orbstack": HOME / ".orbstack" / "run" / "docker.sock",
    "colima": HOME / ".colima" / COLIMA / "docker.sock",
    "desktop": HOME / ".docker" / "run" / "docker.sock",
    "kiri": HOME / ".kiri" / "run" / "docker.sock",
}
UP = {
    "lodka": [LODKA, "start"],
    "orbstack": ["orbctl", "start"],
    "colima": ["colima", "start", "-p", COLIMA],
    "desktop": ["docker", "desktop", "start"],
    "kiri": ["kiri", "engine", "start"],
}
DOWN = {
    "lodka": [LODKA, "stop"],
    "orbstack": ["orbctl", "stop"],
    "colima": ["colima", "stop", "-p", COLIMA],
    "desktop": ["docker", "desktop", "stop"],
    "kiri": ["kiri", "engine", "stop"],
}
TOOL = {"lodka": LODKA, "orbstack": "orbctl", "colima": "colima", "desktop": "docker"}
TOOL |= {"kiri": "kiri"}
APPS = {"orbstack": "OrbStack.app", "desktop": "Docker.app"}
# The VM's own processes on the Mac, as pgrep finds them, wherever its app is.
PROCS = {
    "lodka": [["-f", "lodka _vm"]],
    "orbstack": [["-f", "OrbStack.app/Contents/"]],
    "colima": [["-f", "limactl"], ["-x", "colima"]],
    "desktop": [["-f", "Docker.app/Contents/"]],
    "kiri": [["-f", "Kiri.app/Contents/"]],
}
# What runs a VM: Virtualization.framework's processes (Colima's, Docker Desktop's and Kiri's),
# OrbStack's helper (its VM is in it), Docker Desktop's backend, lodka's, Lima's and QEMU's.
VZ = ["-f", "com.apple.Virtualization.VirtualMachine"]
RUNS = [VZ, ["-f", "OrbStack Helper"], ["-f", "com.docker.backend"], ["-f", "lodka _vm"]]
RUNS += [["-f", "limactl hostagent"], ["-f", "qemu-system"]]
VMS = list(SOCKET)

# What `table` shows: title, unit and digits of each measure, lower is better for all.
MEASURES = {
    "git": ("`git status`", "ms", 0),
    "git-cold": ("First `git status`", "s", 1),
    "find": ("`find`", "ms", 0),
    "npm-share": ("`npm ci`", "s", 2),
    "seen-watch": ("Mac edit, inotify", "ms", 0),
    "seen-poll": ("Mac edit, `stat`", "ms", 0),
    "run": ("`docker run`", "ms", 0),
    "npm-box": ("`npm ci`", "s", 2),
    "write-1g": ("1 GiB written, fsync", "s", 1),
    "build": ("`docker build`", "s", 1),
    "big-clone": ("`git clone`, 195k files", "s", 1),
    "big-untar": ("Tarball unpacked, 79k files", "s", 1),
    "big-npm": ("`npm ci`, 90k files", "s", 1),
    "start": ("Start", "s", 1),
    "stop": ("Stop", "s", 1),
}
GROUPS = {
    "The Mac's folders in a container": [
        "git",
        "git-cold",
        "find",
        "npm-share",
        "seen-watch",
        "seen-poll",
    ],
    "Big work in the Mac's folders": ["big-clone", "big-untar", "big-npm"],
    "Containers": ["run", "npm-box", "write-1g", "build"],
    "The VM": ["start", "stop"],
}
IDLE = {
    "memory-10s": ("Memory at 10 s", "MB", 0),
    "memory": ("Memory at 5 min", "MB", 0),
    "cpu": ("CPU", "%", 1),
    "writes": ("Disk writes", "MB", 1),
}
NAMES = {"lodka": "lodka", "orbstack": "OrbStack", "colima": "Colima", "desktop": "Docker Desktop"}
NAMES |= {"kiri": "Kiri"}
RELOAD = BENCH / "reload"  # the project `reload`'s dev servers serve
SERVERS = {
    "uvicorn": "FastAPI under `uvicorn --reload`",
    "vite": "vite",
    "inotifywait": "`inotifywait`",
}

FILES = {
    "npm/package.json": """\
{"name":"bench","version":"1.0.0","private":true,
 "dependencies":{"express":"4.21.2","lodash":"4.17.21"},
 "devDependencies":{"typescript":"5.7.3","webpack":"5.97.1","webpack-cli":"6.0.1",
  "ts-loader":"9.5.2","eslint":"9.18.0","jest":"29.7.0","ts-jest":"29.2.5",
  "@types/jest":"29.5.14","@types/node":"22.10.7"}}
""",
    # node t.js N CMD...: runs CMD N times, its output dropped, and prints the ms of each run.
    "t.js": """\
const { spawnSync } = require("child_process");
const [n, cmd, ...args] = process.argv.slice(2);
const ms = [];
for (let i = 0; i < +n; i++) {
  const t = process.hrtime.bigint();
  const r = spawnSync(cmd, args, { stdio: "ignore" });
  const took = (Number(process.hrtime.bigint() - t) / 1e6).toFixed(1);
  ms.push(r.status === 0 ? took : "fail");
}
console.log(ms.join(" "));
""",
    # node w.js poll|watch FILE SIG: makes SIG/<size> each time FILE's size changes, as stat in a
    # loop or inotify sees it.
    "w.js": """\
const fs = require("fs");
const [how, file, sig] = process.argv.slice(2);
let last = fs.statSync(file).size;
const seen = () => {
  const n = fs.statSync(file).size;
  if (n && n !== last) fs.writeFileSync(`${sig}/${n}`, "");
  last = n;
};
if (how === "watch") fs.watch(file, seen);
else for (;;) seen();
""",
    # The build: the npm project's dependencies from its lock file, then webpack.
    "app/Dockerfile": f"""\
FROM {IMAGE}
WORKDIR /app
COPY npm/package.json npm/package-lock.json ./
RUN --mount=type=bind,source=npm-cache,target=/cache,rw {" ".join(NPM_CI)} --cache /cache
COPY app/tsconfig.json app/webpack.config.js ./
COPY app/src src
RUN npx webpack --mode production
""",
    ".dockerignore": "*\n!npm/package*.json\n!npm-cache\n!app\n",
    "app/tsconfig.json": """\
{"compilerOptions":{"target":"es2022","module":"commonjs","esModuleInterop":true}}
""",
    "app/webpack.config.js": """\
module.exports = {
  entry: "./src/index.ts",
  target: "node",
  module: { rules: [{ test: /\\.ts$/, loader: "ts-loader", options: { transpileOnly: true } }] },
  resolve: { extensions: [".ts", ".js"] },
  output: { filename: "app.js" },
};
""",
    "app/src/index.ts": """\
import express from "express";
import _ from "lodash";

const app = express();
app.get("/", (_req, res) => res.json(_.chunk(_.range(10), 3)));
app.listen(3000);
""",
}


# MARK: Commands on the Mac


def sh(*cmd: str, **kw) -> str:
    return subprocess.run(cmd, check=True, capture_output=True, text=True, **kw).stdout.strip()


def quiet(*cmd: str) -> bool:
    null = subprocess.DEVNULL
    return subprocess.run(cmd, check=False, stdout=null, stderr=null).returncode == 0


def ms(*cmd: str) -> float | None:
    """How long a command takes on the Mac, its output dropped; None if it fails."""
    t = time.perf_counter()
    ok = quiet(*cmd)
    return round((time.perf_counter() - t) * 1e3, 1) if ok else None


def box(*opts: str) -> list[str]:
    """`docker exec` into the bench container."""
    return ["docker", "exec", *opts, BOX]


def timer(n: int, cmd: list[str], where: list[str] | None = None, **kw) -> list[float | None]:
    """The node timer, in the container (`where`) or on the Mac: the ms of each of n runs."""
    out = sh(*(where or []), *TIMER, str(n), *cmd, **kw)
    return [None if x == "fail" else float(x) for x in out.split()]


def pgrep(*args: str) -> set[int]:
    out = subprocess.run(["pgrep", *args], check=False, capture_output=True, text=True).stdout
    return {int(x) for x in out.split()}


def now() -> str:
    return datetime.now(UTC).isoformat(timespec="seconds")


def stamp(text: str) -> datetime:
    """A time as Docker writes it, `2026-11-30T04:23:01.762500917+02:00` or
    `2026-11-29 22:31:05.12 +0000 UTC`, to the microsecond."""
    x = re.match(
        r"(\d{4}-\d\d-\d\d)[T ](\d\d:\d\d:\d\d)(\.\d+)?\s*(Z|[+-]\d\d:?\d\d)?", text.strip('"')
    )
    day, clock, frac, zone = x.groups()
    zone = "+00:00" if zone in (None, "Z") else f"{zone[:3]}:{zone[-2:]}"
    return datetime.fromisoformat(f"{day}T{clock}{(frac or '')[:7]}{zone}")


def docker_env() -> dict:
    """The environment for the Mac's own Docker context, not the VM's."""
    return {k: v for k, v in os.environ.items() if k not in ("DOCKER_HOST", "DOCKER_CONTEXT")}


def app(name: str) -> Path | None:
    for x in (Path("/Applications"), HOME / "Applications"):
        if (x / APPS[name]).exists():
            return x / APPS[name]

    return None


def installed(name: str) -> bool:
    if name == "desktop" and not app(name):
        return False

    return shutil.which(TOOL[name]) is not None


def vms_running() -> list[str]:
    """The processes that run a VM on this Mac now, as `pid name`."""
    pids = set().union(*(pgrep(*x) for x in RUNS))
    if not pids:
        return []

    pids = ",".join(map(str, sorted(pids)))
    ps = ["ps", "-o", "pid=,comm=", "-p", pids]
    out = subprocess.run(ps, check=False, capture_output=True, text=True)
    return [f"{x.split()[0]} {Path(x.split(maxsplit=1)[1]).name}" for x in out.stdout.splitlines()]


# MARK: VMs


class Vm:
    """One of the VMs, started and stopped; its Docker is at DOCKER_HOST while it runs."""

    def __init__(self, name: str, pause: bool = False):
        self.name, self.pause = name, pause
        self.paused: list[str] = []
        self.containers = 0  # the VM's own, running or paused, when it started
        self.context = ""

    def version(self) -> str:
        if self.name == "desktop":
            with open(app("desktop") / "Contents" / "Info.plist", "rb") as f:
                return plistlib.load(f)["CFBundleShortVersionString"]

        ask = "--version" if self.name == "kiri" else "version"  # `kiri version` is Docker's
        return re.search(r"\d+\.\d+\.\d+", sh(TOOL[self.name], ask))[0]

    def start(self) -> float:
        """Starts the VM: the ms until its Docker answers. A failure stops it again."""
        if shutil.disk_usage(HOME).free < MIN_FREE:
            raise RuntimeError(f"less than {MIN_FREE >> 30} GiB free on the Mac")

        found = vms_running()
        if found:
            raise RuntimeError(
                f"a VM already runs on this Mac ({', '.join(found)}): stop it first, "
                "the bench starts and stops each VM itself, one at a time"
            )

        self.context = sh("docker", "context", "show", env=docker_env())
        os.environ["DOCKER_HOST"] = f"unix://{SOCKET[self.name]}"
        t = time.perf_counter()
        try:
            r = subprocess.run(UP[self.name], check=False, capture_output=True, text=True)
            if r.returncode != 0:
                raise RuntimeError(f"{self.name} did not start: {r.stderr.strip()}")

            for _ in range(1800):
                if quiet("docker", "info"):
                    break

                time.sleep(0.1)
            else:
                raise RuntimeError(f"{self.name}: no Docker 3 min after the start")

            took = round((time.perf_counter() - t) * 1e3)
            self.containers = len(sh("docker", "ps", "-q").split())
            if self.pause:
                self.paused = sh("docker", "ps", "-q", "--filter", "status=running").split()
                if self.paused:
                    sh("docker", "pause", *self.paused)

            tidy(self)
        except BaseException:
            self.halt()
            raise

        return took

    def stop(self) -> float:
        """Stops the VM: the ms its stop command takes. Fails if the VM still runs after it."""
        for x in self.paused:
            quiet("docker", "unpause", x)  # one that is gone by now is fine

        self.paused = []

        t = time.perf_counter()
        r = subprocess.run(DOWN[self.name], check=False, capture_output=True, text=True)
        took = round((time.perf_counter() - t) * 1e3)
        if r.returncode != 0:
            raise RuntimeError(f"{self.name} did not stop: {(r.stderr or r.stdout).strip()}")

        for _ in range(600):
            left = vms_running()
            if not left:
                break

            time.sleep(0.1)
        else:
            raise RuntimeError(f"{self.name} stopped, but its VM still runs: {', '.join(left)}")

        # `colima start` and Docker Desktop switch the Mac's Docker context to theirs.
        env = docker_env()
        if self.context and sh("docker", "context", "show", env=env) != self.context:
            sh("docker", "context", "use", self.context, env=env)

        return took

    def halt(self):
        """Stops the VM after a failure, which stays the error to show."""
        try:
            self.stop()
        except (RuntimeError, OSError, subprocess.SubprocessError) as e:
            print(f"\n{e}: stop it before the next run", file=sys.stderr)

    def pids(self) -> set[int]:
        """The VM's processes on the Mac: the app's, and Virtualization.framework's, which are
        this VM's, since it runs alone."""
        return set().union(*(pgrep(*x) for x in PROCS[self.name])) | pgrep(*VZ)


def mark(vm: Vm) -> Path:
    return BENCH / f"left-{vm.name}"


def tidy(vm: Vm):
    """Takes out of the VM what the bench made there since its mark: the bench container, the
    app's image and the build cache."""
    since = mark(vm)
    if not since.exists():
        return

    quiet("docker", "rm", "-f", BOX)
    for x in livereload.SERVERS.values():
        livereload.stop(x)

    quiet("docker", "rmi", APP)
    uncache(stamp(since.read_text()))
    since.unlink()


@contextmanager
def inside(vm: Vm) -> Iterator[None]:
    """The bench's work in the started VM: what it makes there goes after, and a failure stops
    the VM."""
    try:
        mark(vm).write_text(sh("docker", "info", "--format", "{{json .SystemTime}}"))
        yield
        tidy(vm)
    except BaseException:
        with suppress(RuntimeError, OSError, subprocess.SubprocessError):
            tidy(vm)  # or at the next start

        vm.halt()
        raise


def unmount(text: str) -> str:
    """A path as /proc/mounts writes it: a space is `\\040`."""
    return re.sub(r"\\([0-7]{3})", lambda x: chr(int(x[1], 8)), text)


def about(vm: Vm) -> dict:
    """What the VM is, with the images, the big work's sources on its disk and its own git index
    of kubernetes made once: the index is made before a round, so that a round's first
    `git status` comes after a fresh start."""
    vm.start()
    with inside(vm):
        for image, tar in ((IMAGE, "image.tar"), (BIG_IMAGE, "image-big.tar")):
            if not quiet("docker", "image", "inspect", image):
                sh("docker", "load", "-q", "-i", str(BENCH / tar))

        # Unpacked as root's own: git refuses to clone a repository that another user owns.
        fill = 'tar --no-same-owner -xf "$1/llvm.tar" && tar --no-same-owner -xf "$1/npm-cache.tar"'
        fill = f'cd /src && test -f done || {{ {fill} && cp "$1/boost.tar" . && touch done; }}'
        sh("docker", "run", "--rm", *big_opts(), BIG_IMAGE, "sh", "-c", fill, "sh", str(SRC))

        index = K8S / ".git" / f"index-{vm.name}"
        if not index.exists():
            shutil.copy(K8S / ".git" / "index", index)
            open_box(vm.name)
            sh(*box(), "git", "status")

        info = sh("docker", "info", "--format", "{{.KernelVersion}}|{{.NCPU}}|{{.MemTotal}}")
        kernel, cpus, memory = info.split("|")
        mounts = sh("docker", "run", "--rm", "-v", f"{BENCH}:{BENCH}", IMAGE, "cat", "/proc/mounts")
        found = (x.split() for x in mounts.splitlines())
        folders = next((x[2] for x in found if unmount(x[1]) == str(BENCH)), "unknown")
        docker = sh("docker", "version", "--format", "{{.Server.Version}}")

    vm.stop()
    return {
        "docker": docker,
        "kernel": kernel,
        "cpus": int(cpus),
        "memory_gb": round(int(memory) / 2**30, 1),
        "folders": folders,
    }


# MARK: Measures


def open_box(vm: str):
    """The bench container: the image, `$BENCH` at its own path, the VM's own git index."""
    quiet("docker", "rm", "-f", BOX)
    env = [f"GIT_INDEX_FILE={K8S}/.git/index-{vm}", "GIT_CONFIG_COUNT=1"]
    env += ["GIT_CONFIG_KEY_0=safe.directory", "GIT_CONFIG_VALUE_0=*"]
    opts = ["-v", f"{BENCH}:{BENCH}", "-w", str(K8S), *(y for x in env for y in ("-e", x))]
    sh("docker", "run", "-d", "--name", BOX, *opts, IMAGE, "sleep", "infinity")


def npm(where: Path | str, cache: Path | str) -> list[float | None]:
    found = []
    for _ in range(5):
        sh(*box(), "rm", "-rf", f"{where}/node_modules")
        found += timer(1, [*NPM_CI, "--cache", str(cache)], box("-w", str(where)))

    sh(*box(), "rm", "-rf", f"{where}/node_modules")
    return found


def caches(since: datetime) -> set[str]:
    """The build cache records made since `since`, by the VM's clock."""
    out = sh("docker", "buildx", "du", "--verbose")
    found, record = set(), None
    for x in out.splitlines():
        x = x.strip()
        if x.startswith("ID:"):
            record = x.split()[1]
        elif x.startswith("Created at:") and stamp(x.split(":", 1)[1].strip()) >= since:
            found.add(record)

    return found


def uncache(since: datetime):
    """Removes the build cache made since `since`. A record its children keep goes in a later
    pass. buildx makes `id=` a regular expression: an id matches only itself."""
    for _ in range(8):
        new = caches(since)
        if not new:
            return

        for x in new:
            quiet("docker", "buildx", "prune", "-af", "--filter", f"id={x}")


def big_opts() -> list[str]:
    """`docker run`'s mounts for the big work: `$BENCH` at its own path, the sources at /src."""
    return ["-v", f"{BENCH}:{BENCH}", "-v", f"{VOLUME}:/src"]


def wipe():
    """Takes the big work out of the Mac's folder, all but gutenberg's own files."""
    shutil.rmtree(BIG / "llvm", ignore_errors=True)
    shutil.rmtree(BIG / "boost", ignore_errors=True)
    sh("find", str(BIG / "gb"), "-name", "node_modules", "-prune", "-exec", "rm", "-rf", "{}", "+")


def big() -> dict:
    """Big work written to the Mac's folder from the VM's own disk, in node 24's container: a
    clone of llvm-project, boost's tarball unpacked, `npm ci` of gutenberg from its npm cache."""
    wipe()
    (BIG / "boost").mkdir()
    sh("docker", "run", "-d", "--name", BOX, *big_opts(), BIG_IMAGE, "sleep", "infinity")
    clone = ["git", "clone", "-q", "--no-hardlinks", "/src/llvm.git", f"{BIG}/llvm"]
    npm = [*NPM_CI, "--ignore-scripts", "--loglevel=error", "--cache", "/src/c"]
    r = {"big-clone": timer(1, clone, box())}
    r["big-untar"] = timer(1, ["tar", "-xf", "/src/boost.tar", "-C", f"{BIG}/boost"], box())
    r["big-npm"] = timer(1, npm, box("-w", f"{BIG}/gb"))
    sh("docker", "rm", "-f", BOX)
    wipe()
    return r


def seen(how: str) -> list[float | None]:
    """A file changed on the Mac 5 times: the ms until a loop in the container sees each change,
    by stat (`poll`) or inotify (`watch`); None when not seen in 3 s."""
    sig, edit = BENCH / "sig", BENCH / "edit"
    shutil.rmtree(sig, ignore_errors=True)
    sig.mkdir()
    edit.write_text("")
    sh("docker", "exec", "-d", BOX, "node", f"{BENCH}/w.js", how, str(edit), str(sig))
    time.sleep(1)
    found = []
    for k in range(1, 6):
        edit.write_text("x" * k)
        t = time.perf_counter()
        while not (sig / str(k)).exists() and time.perf_counter() - t < 3:
            time.sleep(0.0002)

        took = round((time.perf_counter() - t) * 1e3)
        found.append(took if (sig / str(k)).exists() else None)
        time.sleep(1)

    quiet(*box(), "pkill", "-f", "w.js")
    return found


def round_of(vm: Vm) -> dict:
    if shutil.disk_usage(BENCH).free < BIG_FREE:
        raise RuntimeError(f"less than {BIG_FREE >> 30} GiB free on the Mac for a round")

    r = {"date": now(), "start": [vm.start()], "containers": vm.containers}
    with inside(vm):
        r["run"] = [ms("docker", "run", "--rm", IMAGE, "true") for _ in range(10)]
        open_box(vm.name)
        r["git-cold"] = timer(1, ["git", "status"], box())
        r["git"] = timer(10, ["git", "status"], box())
        r["find"] = timer(10, ["sh", "-c", "find . -type f | wc -l"], box())
        r["npm-share"] = npm(NPM, BENCH / "npm-cache")
        sh(*box(), "mkdir", "-p", "/root/npm")
        sh(*box(), "cp", f"{NPM}/package.json", f"{NPM}/package-lock.json", "/root/npm")
        sh(*box(), "cp", "-R", f"{BENCH}/npm-cache", "/root/c")
        r["npm-box"] = npm("/root/npm", "/root/c")
        r["write-1g"] = []
        dd = ["dd", "if=/dev/zero", "of=/root/w", "bs=1048576", "count=1024", "conv=fsync"]
        for _ in range(3):
            r["write-1g"] += timer(1, dd, box())
            sh(*box(), "rm", "/root/w")

        r["build"] = []
        build = ["docker", "build", "--no-cache", "-f", f"{BENCH}/app/Dockerfile", "-t", APP]
        for _ in range(3):
            r["build"].append(ms(*build, str(BENCH)))
            quiet("docker", "rmi", APP)

        uncache(stamp(mark(vm).read_text()))
        r["seen-poll"] = seen("poll")
        r["seen-watch"] = seen("watch")
        sh("docker", "rm", "-f", BOX)
        r |= big()

    r["stop"] = [vm.stop()]
    return r


RUSAGE = ["user_time", "system_time", "pkg_idle_wkups", "interrupt_wkups", "pageins"]
RUSAGE += ["wired_size", "resident_size", "phys_footprint", "proc_start_abstime"]
RUSAGE += ["proc_exit_abstime", "child_user_time", "child_system_time", "child_pkg_idle_wkups"]
RUSAGE += ["child_interrupt_wkups", "child_pageins", "child_elapsed_abstime"]
RUSAGE += ["diskio_bytesread", "diskio_byteswritten"]


class Rusage(ctypes.Structure):
    """rusage_info_v4 from <sys/resource.h>: its fields up to the disk writes, then room for the
    rest."""

    _fields_ = [("uuid", ctypes.c_uint8 * 16), *((x, ctypes.c_uint64) for x in RUSAGE)]
    _fields_ += [("rest", ctypes.c_uint64 * 32)]


class Timebase(ctypes.Structure):
    _fields_ = [("numer", ctypes.c_uint32), ("denom", ctypes.c_uint32)]


@dataclass
class Usage:
    """What a process took so far."""

    memory: int  # phys_footprint, bytes
    cpu: float  # user and system time, s
    writes: int  # to disk, bytes


@cache
def libc() -> tuple[ctypes.CDLL, float]:
    """libSystem, and the seconds of a Mach tick."""
    lib = ctypes.CDLL("/usr/lib/libSystem.B.dylib")
    tb = Timebase()
    lib.mach_timebase_info(ctypes.byref(tb))
    return lib, tb.numer / tb.denom / 1e9


def usage(pids: set[int]) -> dict[int, Usage]:
    """What each of the processes took so far; those gone are left out."""
    lib, tick = libc()
    found = {}
    for pid in pids:
        x = Rusage()
        if lib.proc_pid_rusage(pid, 4, ctypes.byref(x)) != 0:
            continue

        cpu = (x.user_time + x.system_time) * tick
        found[pid] = Usage(x.phys_footprint, cpu, x.diskio_byteswritten)

    return found


def idle_of(vm: Vm, box: bool) -> dict:
    """The VM idle: its processes read every 5 s as they come and go. CPU time and disk writes
    are what each took since the first read, or since it started if it came later. With `box`
    a container that only sleeps runs meanwhile."""
    vm.start()
    try:
        if box:
            if not quiet("docker", "image", "inspect", IMAGE):
                sh("docker", "load", "-q", "-i", str(BENCH / "image.tar"))

            # The mark: a stopped run's container goes at the VM's next start.
            mark(vm).write_text(sh("docker", "info", "--format", "{{json .SystemTime}}"))
            sh("docker", "run", "-d", "--name", BOX, IMAGE, "sleep", "infinity")

        time.sleep(10)
        first = last = usage(vm.pids())
        if not first:
            raise RuntimeError(f"found no processes of {vm.name} on the Mac")

        seen = dict(first)
        end = time.monotonic() + IDLE_S
        while (left := end - time.monotonic()) > 0:
            time.sleep(min(5, left))
            last = usage(vm.pids())
            seen |= last

        tidy(vm)
    except BaseException:
        vm.halt()
        raise

    vm.stop()
    zero = Usage(0, 0.0, 0)
    cpu = sum(x.cpu - first.get(pid, zero).cpu for pid, x in seen.items())
    writes = sum(x.writes - first.get(pid, zero).writes for pid, x in seen.items())
    r = {"date": now(), "containers": vm.containers}
    r["memory-10s"] = round(sum(x.memory for x in first.values()) / 1e6)
    r["memory"] = round(sum(x.memory for x in last.values()) / 1e6)
    r["cpu"] = round(cpu / IDLE_S * 100, 2)  # of one core
    r["writes"] = round(writes / 1e6, 2)
    r["procs"] = [len(first), len(last), len(seen)]  # at 10 s, at 5 min, all seen
    return r


def live(edits: int, wait: float, pauses: int) -> dict:
    """Live reload in the Docker at hand: each dev server through the edits, by kind the ms of
    each, None for a missed one; then the edits after all three sat idle."""
    livereload.prepare(RELOAD)
    livereload.images(BENCH / "reload.tar")
    info = sh("docker", "info", "--format", "{{.ServerVersion}}|{{.KernelVersion}}")
    docker, kernel = info.split("|")
    r = {"date": now(), "docker": docker, "kernel": kernel, "idle_s": wait, "servers": {}}
    for name in SERVERS:
        r["servers"][name] = livereload.follow(RELOAD, name, livereload.KINDS, edits, say)

    for name, ms in livereload.idle(RELOAD, list(SERVERS), wait, pauses).items():
        r["servers"][name]["idle"] = ms
        say(f"{name} idle: {livereload.stats(ms)}")

    return r


def say(text: str):
    print(f"  {text}", flush=True)


# MARK: Results


@cache
def machine() -> str:
    """What a results file is named after: `mac-pro-m2`, `mac-air-m4`."""
    info = sh("system_profiler", "SPHardwareDataType")
    model, chip = re.search(r"Model Name: (.+)", info)[1], re.search(r"Chip: (.+)", info)[1]
    name = f"{model} {chip}".replace("MacBook", "Mac").replace("Apple ", "")
    return re.sub(r"[^a-z0-9]+", "-", name.lower()).strip("-")


def results_file(kind: str = "bench") -> Path:
    return REPO / "results" / f"{kind}-{machine()}.json"


def load(kind: str = "bench") -> dict:
    """This Mac's results so far, `run`'s and `idle`'s or `reload`'s; they start over when the Mac
    changed."""
    mac = {"machine": machine(), "chip": sh("sysctl", "-n", "machdep.cpu.brand_string")}
    mac |= {"memory_gb": int(sh("sysctl", "-n", "hw.memsize")) >> 30}
    mac |= {"macos": platform.mac_ver()[0]}
    mac |= {"docker": re.search(r"version ([^,]+)", sh("docker", "--version"))[1]}
    out = results_file(kind)
    saved = json.loads(out.read_text()) if out.exists() else {}
    changed = [f"{k} {saved[k]} → {v}" for k, v in mac.items() if saved and saved.get(k) != v]
    if changed:
        print(f"the Mac changed ({', '.join(changed)}): its results start over")
        saved = {}

    return mac | {"vms": saved.get("vms", {}), "mac": saved.get("mac", {})}


def save(res: dict, kind: str = "bench"):
    out = results_file(kind)
    out.parent.mkdir(exist_ok=True)
    out.write_text(json.dumps(res, indent=2) + "\n")


def entry(res: dict, vm: Vm) -> dict:
    """The VM's saved results, started over when its version changed."""
    version = vm.version()
    new = {"version": version, "rounds": [], "idle": [], "idle-box": []}
    x = res["vms"].setdefault(vm.name, new)
    if x["version"] != version:
        x |= new

    return x


def turns(vms: list[Vm], n: int):
    """n passes over the VMs, each pass starting with the next VM."""
    for k in range(n):
        for vm in vms[k % len(vms) :] + vms[: k % len(vms)]:
            yield k, vm


def value(runs: list[list[float | None]]) -> float | None:
    """A measure's number: the median of each round's median, failed runs left out."""
    runs = [[y for y in x if y is not None] for x in runs]
    runs = [median(x) for x in runs if x]
    return median(runs) if runs else None


def spread(runs: list[list[float | None]]) -> float:
    """How far apart a measure's rounds lie: the range of their medians, as a share of the
    number shown."""
    runs = [[y for y in x if y is not None] for x in runs]
    runs = [median(x) for x in runs if x]
    return (max(runs) - min(runs)) / median(runs) if runs and median(runs) else 0


def cell(x: float | None, unit: str, digits: int, bold: bool = False) -> str:
    if x is None:
        return "none"

    x = x / 1000 if unit == "s" else x
    text = f"{x:.{digits}f}{unit}"
    return f"**{text}**" if bold else text


def versus(mine: float | None, best: float | None, better: str, worse: str) -> str:
    """lodka against the best of the others: a ratio from 1.5×, otherwise a percentage."""
    if mine is None or best is None:
        return "–"
    if min(mine, best) == 0:
        return "the same" if mine == best else better if mine < best else worse

    if mine <= best / 1.5:
        return f"{best / mine:.1f}× {better}"
    if mine >= best * 1.5:
        return f"{mine / best:.1f}× {worse}"

    pct = round((mine - best) / best * 100)
    return "the same" if abs(pct) < 3 else f"{abs(pct)}% {worse if pct > 0 else better}"


def grid(rows: dict[str, dict], measures: dict, better: str, worse: str) -> list[str]:
    """A Markdown table: a row for each VM, a column for each measure, the best in bold, then
    lodka against the best of the others."""
    head = "| | " + " | ".join(measures[k][0] for k in measures) + " |"
    lines = [head, "|---|" + "---:|" * len(measures)]
    vms = [x for x in rows if x in VMS]
    for name, found in rows.items():
        cells = []
        for k, (_, unit, digits) in measures.items():
            known = [rows[x][k] for x in vms if rows[x].get(k) is not None]
            best = found.get(k) is not None and name in vms and found[k] == min(known)
            cells.append(cell(found.get(k), unit, digits, best) if k in found else "")

        lines.append(f"| {NAMES.get(name, name)} | " + " | ".join(cells) + " |")

    if "lodka" in rows and len(vms) > 1:
        cells = []
        for k in measures:
            known = [rows[x][k] for x in vms if x != "lodka" and rows[x].get(k) is not None]
            cells.append(versus(rows["lodka"].get(k), min(known, default=None), better, worse))

        lines.append("| lodka against the best other | " + " | ".join(cells) + " |")

    return lines


def table(res: dict):
    vms = [x for x in VMS if x in res["vms"]]
    print(f"{res['chip']}, {res['memory_gb']} GB, macOS {res['macos']}, docker {res['docker']}\n")
    print("| | Version | Docker | Kernel | CPUs | Memory | Folders | Rounds | Idle runs |")
    print("|---|---|---|---|---:|---:|---|---:|---:|")
    for name in vms:
        x = res["vms"][name]
        idle = f"{len(x['idle'])}, {len(x.get('idle-box', []))} with a container"
        cells = [x["version"], x.get("docker"), x.get("kernel"), x.get("cpus")]
        cells += [f"{x.get('memory_gb')} GiB", x.get("folders"), len(x["rounds"]), idle]
        print(f"| {NAMES[name]} | " + " | ".join(str(y) for y in cells) + " |")

    wide = []  # the measures whose rounds lie more than 10% apart
    for title, keys in GROUPS.items():
        measures = {k: MEASURES[k] for k in keys}
        rounds = {x: res["vms"][x]["rounds"] for x in vms}
        runs = {x: {k: [r[k] for r in rounds[x] if k in r] for k in keys} for x in vms}
        rows = {x: {k: value(runs[x][k]) for k in keys} for x in vms}
        mac = {k: value([res["mac"][k]]) for k in keys if k in res["mac"]}
        if mac:
            rows["The Mac itself"] = mac

        print(f"\n### {title}\n")
        print("\n".join(grid(rows, measures, "faster", "slower")))
        wide += [(title, x, MEASURES[k][0], spread(runs[x][k])) for x in vms for k in keys]

    for key, title in (("idle", "Idle"), ("idle-box", "Idle with a container")):
        rows = {}
        for name in vms:
            runs = res["vms"][name].get(key, [])
            rows[name] = {k: median(r[k] for r in runs) for k in IDLE if runs}
            wide += [(title, name, IDLE[k][0], spread([[r[k]] for r in runs])) for k in IDLE]

        print(f"\n### {title}\n")
        print("\n".join(grid(rows, IDLE, "less", "more")))

    print("\n### Spread\n")
    print("A measure's rounds lie within 10% of each other, but for:\n")
    for title, name, measure, x in wide:
        if x > 0.1:
            print(f"- {title}, {NAMES[name]}, {measure}: {x:.0%}")


def reload_table(res: dict):
    """Live reload as Markdown: a table for each dev server, a row for each kind of edit with the
    median and the worst of its edits, a column for each VM, then lodka against the best other."""
    vms = list(res["vms"])
    others = [x for x in vms if x not in ("lodka", "docker:lodka")] if "lodka" in vms else []
    print(f"{res['chip']}, {res['memory_gb']} GB, macOS {res['macos']}, docker {res['docker']}\n")
    print("| | Version | Docker | Kernel | Date |")
    print("|---|---|---|---|---|")
    for name in vms:
        x = res["vms"][name]
        cells = [x["version"] or "–", x["docker"], x["kernel"], x["date"][:10]]
        print(f"| {NAMES.get(name, name)} | " + " | ".join(cells) + " |")

    for server, title in SERVERS.items():
        runs = {x: res["vms"][x]["servers"][server] for x in vms}
        rows = []
        for kind, text in livereload.TITLES.items():
            got = {x: [y for y in runs[x][kind] if y is not None] for x in vms}
            mid = {x: median(got[x]) if got[x] else None for x in vms}
            best = min((x for x in mid.values() if x is not None), default=None)
            cells = []
            for x in vms:
                worst = f" / {max(got[x]):.0f}ms" if len(got[x]) > 1 else ""
                cells.append(cell(mid[x], "ms", 0, len(vms) > 1 and mid[x] == best) + worst)

            fastest = min((mid[x] for x in others if mid[x] is not None), default=None)
            rows.append([text, *cells, versus(mid.get("lodka"), fastest, "faster", "slower")])

        lost = {x: sum(y is None for k in livereload.TITLES for y in runs[x][k]) for x in vms}
        cells = [f"{lost[x]} of {sum(len(runs[x][k]) for k in livereload.TITLES)}" for x in vms]
        fewest = min((lost[x] for x in others), default=None)
        rows.append(["Reloads missed", *cells, versus(lost.get("lodka"), fewest, "fewer", "more")])
        if any(runs[x]["stale"] for x in vms):
            cells = [", ".join(runs[x]["stale"]) or "–" for x in vms]
            rows.append(["The last save never served after", *cells, ""])

        head = [NAMES.get(x, x) for x in vms] + ["lodka against the best other"] * bool(others)
        print(f"\n### Live reload: {title}\n")
        print("| | " + " | ".join(head) + " |")
        print("|---|" + "---:|" * len(vms) + "---|" * bool(others))
        for x in rows:
            print("| " + " | ".join(x if others else x[:-1]) + " |")


def line(r: dict) -> str:
    """A round or an idle run in one line: each measure's median."""
    out = []
    for k, x in r.items():
        if k not in MEASURES and k not in IDLE:
            continue

        unit, digits = (MEASURES.get(k) or IDLE[k])[1:]
        out.append(f"{k} {cell(value([x]) if isinstance(x, list) else x, unit, digits)}")

    return ", ".join(out)


# MARK: Commands


def chosen(names: str) -> list[str]:
    """The VMs asked for: all those installed, or those named, which must be."""
    if names == "all":
        names = [x for x in VMS if installed(x)]
        left = [x for x in VMS if x not in names]
        if left:
            print(f"not installed, left out: {', '.join(left)}")
        if not names:
            sys.exit(f"none of {', '.join(VMS)} is installed")

        return names

    names = names.split(",")
    bad = [x for x in names if x not in VMS]
    if bad:
        sys.exit(f"unknown VM {', '.join(bad)}: {', '.join(VMS)} or all")

    missing = [x for x in names if not installed(x)]
    if missing:
        sys.exit(f"not installed: {', '.join(missing)}")

    return names


def k8s_ready() -> bool:
    if not (K8S / ".git" / "index").exists():
        return False

    head = ["git", "-C", str(K8S), "rev-parse", "HEAD"]
    out = subprocess.run(head, check=False, capture_output=True, text=True)
    return out.stdout.strip() == K8S_COMMIT


def need_setup(big: bool = False):
    """Exits unless `setup` made the bench's data; with `big`, the big work's too, which only
    `run` reads."""
    data = [NPM / "package-lock.json", BENCH / "image.tar", BENCH / "reload.tar", RELOAD / "repo"]
    if big:
        data += [BENCH / "image-big.tar", SRC / "llvm.tar", SRC / "boost.tar"]
        data += [SRC / "npm-cache.tar", BIG / "gb" / "package.json"]

    if not k8s_ready() or not all(x.exists() for x in data):
        sys.exit(f"no bench data in {BENCH}: run setup first")


def bare(repo: tuple[str, str], to: Path):
    """A bare repository of one commit."""
    url, commit = repo
    shutil.rmtree(to, ignore_errors=True)  # what a stopped setup left
    sh("git", "init", "-q", "--bare", str(to))
    sh("git", "-C", str(to), "fetch", "-q", "--depth", "1", url, commit)
    sh("git", "-C", str(to), "update-ref", "HEAD", "FETCH_HEAD")


def big_sources():
    """What the big work is made from, as tarballs in SRC, and gutenberg's own files in BIG. A
    stopped setup leaves a `part`, never a tarball."""
    SRC.mkdir(exist_ok=True)
    part = SRC / "part"
    if not (SRC / "llvm.tar").exists():
        bare(LLVM, SRC / "llvm.git")
        sh("tar", "-cf", str(part), "-C", str(SRC), "llvm.git")
        part.replace(SRC / "llvm.tar")
        shutil.rmtree(SRC / "llvm.git")

    if not (SRC / "boost.tar").exists():
        sh("curl", "-fsSL", "-o", str(part), BOOST)
        if hashlib.sha256(part.read_bytes()).hexdigest() != BOOST_SHA256:
            raise RuntimeError(f"{BOOST} is not the tarball it was")

        with gzip.open(part) as f, open(SRC / "part2", "wb") as out:
            shutil.copyfileobj(f, out)

        (SRC / "part2").replace(SRC / "boost.tar")
        part.unlink()

    if not (SRC / "gb.tar").exists():
        bare(GUTENBERG, SRC / "gb.git")
        sh("git", "-C", str(SRC / "gb.git"), "archive", "--format=tar", "-o", str(part), "HEAD")
        part.replace(SRC / "gb.tar")
        shutil.rmtree(SRC / "gb.git")

    if not (BIG / "gb" / "package.json").exists():
        shutil.rmtree(BIG / "gb", ignore_errors=True)
        (BIG / "tmp").mkdir(parents=True, exist_ok=True)
        sh("tar", "-xf", str(SRC / "gb.tar"), "-C", str(BIG / "tmp"))
        (BIG / "tmp").replace(BIG / "gb")


def keep(image: str, tar: str):
    """Saves an image as a tarball in `$BENCH`; a stopped save leaves none."""
    part = BENCH / "image.tar.part"
    sh("docker", "save", "-o", str(part), image)
    part.replace(BENCH / tar)


def setup(args):
    for name, text in FILES.items():
        (BENCH / name).parent.mkdir(parents=True, exist_ok=True)
        (BENCH / name).write_text(text)

    if not k8s_ready():
        shutil.rmtree(K8S, ignore_errors=True)  # what a stopped setup left
        sh("git", "init", "-q", str(K8S))
        url = "https://github.com/kubernetes/kubernetes"
        sh("git", "-C", str(K8S), "fetch", "-q", "--depth", "1", url, K8S_COMMIT)
        sh("git", "-C", str(K8S), "checkout", "-q", "FETCH_HEAD")

    livereload.prepare(RELOAD)
    big_sources()
    made = (BENCH / "image.tar").exists() and (NPM / "package-lock.json").exists()
    big = (BENCH / "image-big.tar").exists() and (SRC / "npm-cache.tar").exists()
    if made and big and (BENCH / "reload.tar").exists():
        return

    vm = Vm(chosen(args.vm)[0])
    vm.start()
    with inside(vm):
        try:
            if not made:
                sh("docker", "pull", "-q", NODE, timeout=300)
                if not (NPM / "package-lock.json").exists():
                    opts = ["--rm", "--name", BOX, "-v", f"{BENCH}:{BENCH}", "-w", str(NPM)]
                    cache = f"{BENCH}/npm-cache"
                    install = ["npm", "install", "--no-audit", "--no-fund", "--cache", cache]
                    sh("docker", "run", *opts, NODE, *install, timeout=600)
                    shutil.rmtree(NPM / "node_modules")

                dockerfile = f"FROM {NODE}\nRUN apk add --no-cache git\n"
                sh("docker", "build", "-t", IMAGE, "-", input=dockerfile, timeout=300)
                keep(IMAGE, "image.tar")

            if not big:
                sh("docker", "pull", "-q", BIG_IMAGE, timeout=600)
                if not (SRC / "npm-cache.tar").exists():
                    # gutenberg's npm cache, filled online on the container's own disk.
                    npm = "npm ci --ignore-scripts --no-audit --no-fund --loglevel=error --cache /c"
                    fill = f'mkdir /p && tar -xf "$1/gb.tar" -C /p && cd /p && {npm}'
                    fill += ' && tar -cf "$1/part" -C / c'
                    run = ["docker", "run", "--rm", "--name", BOX, "-v", f"{BENCH}:{BENCH}"]
                    sh(*run, BIG_IMAGE, "sh", "-c", fill, "sh", str(SRC), timeout=1800)
                    (SRC / "part").replace(SRC / "npm-cache.tar")

                keep(BIG_IMAGE, "image-big.tar")

            livereload.images(BENCH / "reload.tar")
        except (subprocess.CalledProcessError, subprocess.TimeoutExpired, RuntimeError) as e:
            if isinstance(e, subprocess.TimeoutExpired):
                why = f"no answer in {e.timeout:.0f} s"
            else:
                why = getattr(e, "stderr", str(e)).strip()[-300:]

            others = ", ".join(x for x in VMS if x != vm.name)
            raise RuntimeError(
                f"{vm.name} could not fetch the images or the npm packages: {why}\n"
                f"setup needs a VM with the internet: run it with --vm {others}"
            ) from None

    vm.stop()


def run(args):
    need_setup(big=True)
    res = load()
    vms = [Vm(x, args.pause) for x in chosen(args.vms)]
    for vm in vms:
        x = entry(res, vm)
        if args.clean:
            x["rounds"] = []

    for vm in vms:
        x = res["vms"][vm.name]
        if len(x["rounds"]) < args.rounds:
            x |= about(vm)
            save(res)

    for k, vm in turns(vms, args.rounds):
        rounds = res["vms"][vm.name]["rounds"]
        if len(rounds) > k:
            continue

        print(f"round {k + 1} {vm.name:<8} ", end="", flush=True)
        rounds.append(round_of(vm))
        save(res)
        print(line(rounds[-1]))

    table(res)
    print(results_file())


def idle(args):
    if args.box:
        need_setup()

    res = load()
    key = "idle-box" if args.box else "idle"
    vms = [Vm(x, args.pause) for x in chosen(args.vms)]
    for vm in vms:
        x = entry(res, vm)
        if args.clean:
            x[key] = []

    for k, vm in turns(vms, args.runs):
        runs = res["vms"][vm.name].setdefault(key, [])
        if len(runs) > k:
            continue

        print(f"{key} {k + 1} {vm.name:<8} ", end="", flush=True)
        runs.append(idle_of(vm, args.box))
        save(res)
        print(line(runs[-1]))

    table(res)


def mac(args):
    """The folders measured on the Mac itself, with its own git index of kubernetes."""
    need_setup()
    if not shutil.which("node") or not shutil.which("npm"):
        sys.exit("no node or npm on the PATH: `mac` times them on the Mac")

    res = load()
    env = os.environ | {"GIT_INDEX_FILE": f"{K8S}/.git/index-mac"}
    if not (K8S / ".git" / "index-mac").exists():
        shutil.copy(K8S / ".git" / "index", K8S / ".git" / "index-mac")
        sh("git", "status", cwd=K8S, env=env)

    found = {"git": timer(10, ["git", "status"], cwd=K8S, env=env)}
    found["find"] = timer(10, ["sh", "-c", "find . -type f | wc -l"], cwd=K8S)
    found["npm-share"] = []
    for _ in range(5):
        shutil.rmtree(NPM / "node_modules", ignore_errors=True)
        found["npm-share"] += timer(1, [*NPM_CI, "--cache", f"{BENCH}/npm-cache"], cwd=NPM)

    shutil.rmtree(NPM / "node_modules", ignore_errors=True)
    res["mac"] = found
    save(res)
    print(line(found))


def measured(saved: dict | None, version: str, edits: int, pauses: int, wait: float) -> bool:
    """Whether a VM's saved live reload is of this version and made as this one is asked for."""
    if not saved or saved["version"] != version or saved["idle_s"] != wait:
        return False

    runs = saved["servers"].values()
    return all(len(x["write"]) == edits and len(x["idle"]) == pauses for x in runs)


def reload(args):
    need_setup()
    res = load("reload")
    asked = (args.edits, args.pauses, args.idle)
    for name in [args.docker] if args.docker else chosen(args.vms):
        vm = None if args.docker else Vm(name)
        # A context is kept apart from the VM of its name, and measured each time it is asked for.
        key = name if vm else f"docker:{name}"
        version = vm.version() if vm else ""
        if vm and not args.clean and measured(res["vms"].get(key), version, *asked):
            continue

        print(f"reload {name}", flush=True)
        if vm:
            vm.start()
            with inside(vm):
                found = live(args.edits, args.idle, args.pauses)

            vm.stop()
        else:
            os.environ.pop("DOCKER_HOST", None)
            os.environ["DOCKER_CONTEXT"] = name
            found = live(args.edits, args.idle, args.pauses)

        res["vms"][key] = {"version": version} | found
        save(res, "reload")

    reload_table(res)
    print(results_file("reload"))


def show(args):
    """A results file's tables, and those of `reload`'s file beside it."""
    out = Path(args.file) if args.file else results_file()
    found = [out, out.with_name(out.name.replace("bench-", "reload-", 1))]
    found = [x for x in dict.fromkeys(found) if x.exists()]
    if not found:
        sys.exit(f"no {out}: run `run`, `idle` or `reload` first, or name a results file")

    for x in found:
        res = json.loads(x.read_text())
        reload_table(res) if x.name.startswith("reload-") else table(res)
        print()


def clean(args):
    """The bench's images and volume out of each VM; what else it made goes at the start."""
    for name in chosen(args.vms):
        vm = Vm(name)
        vm.start()
        with inside(vm):
            quiet("docker", "rm", "-f", BOX)
            quiet("docker", "rmi", APP, IMAGE, NODE, BIG_IMAGE, *livereload.IMAGES)
            quiet("docker", "volume", "rm", VOLUME)

        vm.stop()


def main():
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    sub = parser.add_subparsers(dest="command", required=True)
    every = ",".join(VMS)
    x = sub.add_parser("setup")
    x.add_argument("--vm", default="lodka", help=f"where the bench image is built: {every}")
    x.set_defaults(fn=setup)

    x = sub.add_parser("run")
    x.add_argument("--vms", default="all", help=f"{every}, or all")
    x.add_argument("--rounds", type=int, default=3)
    x.add_argument("--pause", action="store_true", help="pause the VM's own containers")
    x.add_argument("--clean", action="store_true", help="start these VMs' rounds over")
    x.set_defaults(fn=run)

    x = sub.add_parser("idle")
    x.add_argument("--vms", default="all", help=f"{every}, or all")
    x.add_argument("--runs", type=int, default=3)
    x.add_argument("--box", action="store_true", help="with a container that only sleeps")
    x.add_argument("--pause", action="store_true", help="pause the VM's own containers")
    x.add_argument("--clean", action="store_true", help="start these VMs' idle runs over")
    x.set_defaults(fn=idle)

    x = sub.add_parser("reload")
    x.add_argument("--vms", default="all", help=f"{every}, or all")
    x.add_argument("--docker", help="a Docker context that runs already, measured as it is")
    x.add_argument("--edits", type=int, default=200, help="of each kind, for each dev server")
    x.add_argument("--pauses", type=int, default=5, help="saves made after sitting idle")
    x.add_argument("--idle", type=float, default=60, help="seconds idle before each of them")
    x.add_argument("--clean", action="store_true", help="measure these VMs again")
    x.set_defaults(fn=reload)

    x = sub.add_parser("mac")
    x.set_defaults(fn=mac)

    x = sub.add_parser("clean")
    x.add_argument("--vms", default="all", help=f"{every}, or all")
    x.set_defaults(fn=clean)

    x = sub.add_parser("table")
    x.add_argument("file", nargs="?", help="a results file; this Mac's by default")
    x.set_defaults(fn=show)

    args = parser.parse_args()
    if sys.platform != "darwin":
        sys.exit("macOS only: the VMs compared here are Apple silicon's")
    if args.command != "table" and not shutil.which("docker"):
        sys.exit("no docker on the PATH: the bench talks to each VM's Docker with it")

    # A kill stops the VM that runs, as Ctrl-C does.
    signal.signal(signal.SIGTERM, signal.default_int_handler)
    try:
        args.fn(args)
    except KeyboardInterrupt:
        sys.exit("\nstopped: run it again to continue")
    except (RuntimeError, OSError, subprocess.CalledProcessError) as e:
        detail = e.stderr.strip() if isinstance(e, subprocess.CalledProcessError) else ""
        sys.exit(f"error: {e}" + (f"\n{detail}" if detail else ""))


if __name__ == "__main__":
    main()
