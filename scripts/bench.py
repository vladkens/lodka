#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.12"
# dependencies = []
# ///
"""Docker VMs on this Mac side by side: lodka, OrbStack, Colima and Docker Desktop, one at a time.

    scripts/bench.py setup [--vm lodka]
    scripts/bench.py run [--vms lodka,orbstack,colima,desktop|all] [--rounds 3] [--pause] [--clean]
    scripts/bench.py idle [--vms lodka,orbstack,colima,desktop|all] [--runs 3] [--pause] [--clean]
    scripts/bench.py mac
    scripts/bench.py clean [--vms lodka,orbstack,colima,desktop|all]
    scripts/bench.py table [results/bench-<machine>.json]

Give the VMs the same CPUs and memory first: the script starts each VM, measures it and stops it,
so that one runs at a time. lodka is `$LODKA`, or `lodka` on the PATH.

`setup` makes the data in `$BENCH` (`~/lodka-bench.noindex` by default, a name Spotlight skips):
kubernetes at a fixed commit, an npm project of 488 packages with its npm cache, a small app for
`docker build`, and the bench image (node 22 on Alpine with git), built in `--vm` and saved as a
tarball that the other VMs load.

`run` measures round by round, the VMs taking turns, until each has `--rounds` rounds, and keeps
each round in `results/bench-<machine>.json` as it comes; run it again to continue. A round starts
the VM, timed until Docker answers, and measures in a container of the bench image with `$BENCH`
mounted from the Mac:

- `docker run --rm` of the bench image, timed on the Mac, 10 times;
- `git status` in kubernetes: the first after the start, then 10 more; `find . -type f`, 10 times;
- `npm ci` from the npm cache, 5 times in the mounted folder and 5 times on the container's disk;
- 1 GiB written with `dd conv=fsync`, 3 times;
- `docker build --no-cache` of the app (`npm ci` and webpack, offline), 3 times; its image and
  build cache are removed after;
- a file changed on the Mac 5 times: how soon a loop in the container sees each change, by `stat`
  and by inotify;
- and the stop.

`idle` starts each VM `--runs` times with no containers and reads its processes on the Mac (the
app's and the Virtualization.framework ones it started) 10 s after Docker answers and 5 min later:
memory (`phys_footprint`), CPU time and disk writes. `mac` measures the folders on the Mac itself,
for scale. `clean` takes the bench's images and container out of each VM. `table` prints the
results as Markdown.

Times inside the container come from a small node timer. A VM whose version changed starts over;
`--clean` starts the chosen VMs over. `--pause` pauses a VM's own running containers while it is
measured.
"""

import argparse
import ctypes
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
from dataclasses import dataclass
from datetime import UTC, datetime
from functools import cache
from pathlib import Path
from statistics import median

SELF = Path(__file__).resolve()
REPO = SELF.parents[1]
HOME = Path.home()
BENCH = Path(os.environ.get("BENCH", HOME / "lodka-bench.noindex"))
K8S = BENCH / "k8s"
K8S_COMMIT = "ce9710e510979a14cdbe27f70fd695cf5a703db7"
NPM = BENCH / "npm"
NODE = "mirror.gcr.io/library/node:22-alpine"
IMAGE = "lodka-bench:1"
APP = "lodka-bench-app"
BOX = "lb"  # the container the measures run in
TIMER = ["node", f"{BENCH}/t.js"]
NPM_CI = ["npm", "ci", "--offline", "--no-audit", "--no-fund"]
LODKA = os.environ.get("LODKA", "lodka")
IDLE_S = 300
MIN_FREE = 4 << 30  # the VMs' disks grow by a few GiB at most while they are measured

STATE = Path(os.environ.get("XDG_STATE_HOME", HOME / ".local" / "state"))
SOCKET = {
    "lodka": STATE / "lodka" / "docker.sock",
    "orbstack": HOME / ".orbstack" / "run" / "docker.sock",
    "colima": HOME / ".colima" / "default" / "docker.sock",
    "desktop": HOME / ".docker" / "run" / "docker.sock",
}
UP = {
    "lodka": [LODKA, "start"],
    "orbstack": ["orbctl", "start"],
    "colima": ["colima", "start"],
    "desktop": ["docker", "desktop", "start"],
}
DOWN = {
    "lodka": [LODKA, "stop"],
    "orbstack": ["orbctl", "stop"],
    "colima": ["colima", "stop"],
    "desktop": ["docker", "desktop", "stop"],
}
# The VM's own processes on the Mac, as pgrep finds them; those of Virtualization.framework that
# it starts are the ones that appear while it starts.
PROCS = {
    "lodka": [["-f", "lodka _vm"]],
    "orbstack": [["-f", "/Applications/OrbStack.app/"]],
    "colima": [["-f", "limactl"], ["-x", "colima"]],
    "desktop": [["-f", "Docker.app/Contents"]],
}
VZ = ["-f", "com.apple.Virtualization.VirtualMachine"]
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
    return subprocess.run(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL).returncode == 0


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
    out = subprocess.run(["pgrep", *args], capture_output=True, text=True).stdout
    return {int(x) for x in out.split()}


def now() -> str:
    return datetime.now(UTC).isoformat(timespec="seconds")


# MARK: VMs


class Vm:
    """One of the VMs, started and stopped; its Docker is at DOCKER_HOST while it runs."""

    def __init__(self, name: str, pause: bool = False):
        self.name, self.pause = name, pause
        self.paused: list[str] = []
        self.vz: set[int] = set()

    def version(self) -> str:
        if self.name == "desktop":
            with open("/Applications/Docker.app/Contents/Info.plist", "rb") as f:
                return plistlib.load(f)["CFBundleShortVersionString"]

        cmd = {"lodka": [LODKA], "orbstack": ["orbctl"], "colima": ["colima"]}[self.name]
        return re.search(r"\d+\.\d+\.\d+", sh(*cmd, "version"))[0]

    def start(self) -> float:
        """Starts the VM: the ms until its Docker answers."""
        if shutil.disk_usage(HOME).free < MIN_FREE:
            raise RuntimeError(f"less than {MIN_FREE >> 30} GiB free on the Mac")

        os.environ["DOCKER_HOST"] = f"unix://{SOCKET[self.name]}"
        self.vz = pgrep(*VZ)
        t = time.perf_counter()
        r = subprocess.run(UP[self.name], capture_output=True, text=True)
        if r.returncode != 0:
            raise RuntimeError(f"{self.name} did not start: {r.stderr.strip()}")

        for _ in range(1800):
            if quiet("docker", "info"):
                break

            time.sleep(0.1)
        else:
            raise RuntimeError(f"{self.name}: no Docker 3 min after the start")

        took = round((time.perf_counter() - t) * 1e3)
        if self.pause:
            self.paused = sh("docker", "ps", "-q").split()
            if self.paused:
                sh("docker", "pause", *self.paused)

        return took

    def stop(self) -> float:
        """Stops the VM: the ms it takes."""
        if self.paused:
            sh("docker", "unpause", *self.paused)
            self.paused = []

        t = time.perf_counter()
        quiet(*DOWN[self.name])
        return round((time.perf_counter() - t) * 1e3)

    def pids(self) -> set[int]:
        """The VM's processes on the Mac: the app's, and the Virtualization.framework ones it
        started."""
        own = set().union(*(pgrep(*x) for x in PROCS[self.name]))
        return own | (pgrep(*VZ) - self.vz)


def about(vm: Vm) -> dict:
    """What the VM is, with the image and its own git index of kubernetes made once: the index
    is made before a round, so that a round's first `git status` comes after a fresh start."""
    vm.start()
    try:
        if not quiet("docker", "image", "inspect", IMAGE):
            sh("docker", "load", "-q", "-i", str(BENCH / "image.tar"))

        index = K8S / ".git" / f"index-{vm.name}"
        if not index.exists():
            shutil.copy(K8S / ".git" / "index", index)
            open_box(vm.name)
            sh(*box(), "git", "status")
            sh("docker", "rm", "-f", BOX)

        info = sh("docker", "info", "--format", "{{.KernelVersion}}|{{.NCPU}}|{{.MemTotal}}")
        kernel, cpus, memory = info.split("|")
        mounts = sh("docker", "run", "--rm", "-v", f"{BENCH}:{BENCH}", IMAGE, "cat", "/proc/mounts")
        folders = next(x.split()[2] for x in mounts.splitlines() if x.split()[1] == str(BENCH))
        docker = sh("docker", "version", "--format", "{{.Server.Version}}")
    finally:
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


def caches() -> set[str]:
    out = subprocess.run(["docker", "buildx", "du", "--verbose"], capture_output=True, text=True)
    return set(re.findall(r"^ID:\s+(\S+)", out.stdout, re.M))


def uncache(before: set[str]):
    """Removes the build cache made since `before`. A record its children keep goes in a later
    pass. buildx makes `id=` a regular expression: an id matches only itself."""
    for _ in range(8):
        new = caches() - before
        if not new:
            return

        for x in new:
            quiet("docker", "buildx", "prune", "-af", "--filter", f"id={x}")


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
    r = {"date": now(), "start": [vm.start()]}
    try:
        r["run"] = [ms("docker", "run", "--rm", IMAGE, "true") for _ in range(10)]
        open_box(vm.name)
        r["git-cold"] = timer(1, ["git", "status"], box())
        r["git"] = timer(10, ["git", "status"], box())
        r["find"] = timer(10, ["sh", "-c", "find . -type f | wc -l"], box())
        r["npm-share"] = npm(NPM, BENCH / "npm-cache")
        copy = f"mkdir -p /root/npm && cp {NPM}/package*.json /root/npm"
        sh(*box(), "sh", "-c", f"{copy} && cp -R {BENCH}/npm-cache /root/c")
        r["npm-box"] = npm("/root/npm", "/root/c")
        r["write-1g"] = []
        dd = ["dd", "if=/dev/zero", "of=/root/w", "bs=1048576", "count=1024", "conv=fsync"]
        for _ in range(3):
            r["write-1g"] += timer(1, dd, box())
            sh(*box(), "rm", "/root/w")

        before = caches()
        r["build"] = []
        build = ["docker", "build", "--no-cache", "-f", f"{BENCH}/app/Dockerfile", "-t", APP]
        for _ in range(3):
            r["build"].append(ms(*build, str(BENCH)))
            quiet("docker", "rmi", APP)

        uncache(before)
        r["seen-poll"] = seen("poll")
        r["seen-watch"] = seen("watch")
        sh("docker", "rm", "-f", BOX)
    except BaseException:
        vm.stop()
        raise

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
    """What processes took so far."""

    memory: int  # phys_footprint, bytes
    cpu: float  # user and system time, s
    writes: int  # to disk, bytes


def usage(pids: set[int]) -> Usage:
    libc = ctypes.CDLL("/usr/lib/libSystem.B.dylib")
    tb = Timebase()
    libc.mach_timebase_info(ctypes.byref(tb))
    found = Usage(0, 0.0, 0)
    for pid in pids:
        x = Rusage()
        if libc.proc_pid_rusage(pid, 4, ctypes.byref(x)) != 0:
            continue

        found.memory += x.phys_footprint
        found.cpu += (x.user_time + x.system_time) * tb.numer / tb.denom / 1e9  # Mach ticks
        found.writes += x.diskio_byteswritten

    return found


def idle_of(vm: Vm) -> dict:
    vm.start()
    try:
        time.sleep(10)
        pids = vm.pids()
        a = usage(pids)
        time.sleep(IDLE_S)
        b = usage(pids)
    finally:
        vm.stop()

    r = {"date": now(), "memory-10s": round(a.memory / 1e6), "memory": round(b.memory / 1e6)}
    r["cpu"] = round((b.cpu - a.cpu) / IDLE_S * 100, 2)  # of one core
    r["writes"] = round((b.writes - a.writes) / 1e6, 2)
    return r


# MARK: Results


@cache
def machine() -> str:
    """What a results file is named after: `mac-pro-m2`, `mac-air-m4`."""
    info = sh("system_profiler", "SPHardwareDataType")
    model, chip = re.search(r"Model Name: (.+)", info)[1], re.search(r"Chip: (.+)", info)[1]
    name = f"{model} {chip}".replace("MacBook", "Mac").replace("Apple ", "")
    return re.sub(r"[^a-z0-9]+", "-", name.lower()).strip("-")


def results_file() -> Path:
    return REPO / "results" / f"bench-{machine()}.json"


def load() -> dict:
    """This Mac's results so far, under what this Mac is now."""
    out = results_file()
    saved = json.loads(out.read_text()) if out.exists() else {}
    client = re.search(r"version ([^,]+)", sh("docker", "--version"))[1]
    res = {"machine": machine(), "chip": sh("sysctl", "-n", "machdep.cpu.brand_string")}
    res |= {"memory_gb": int(sh("sysctl", "-n", "hw.memsize")) >> 30}
    res |= {"macos": platform.mac_ver()[0], "docker": client}
    return res | {"vms": saved.get("vms", {}), "mac": saved.get("mac", {})}


def save(res: dict):
    out = results_file()
    out.parent.mkdir(exist_ok=True)
    out.write_text(json.dumps(res, indent=2) + "\n")


def entry(res: dict, vm: Vm) -> dict:
    """The VM's saved results, started over when its version changed."""
    version = vm.version()
    x = res["vms"].setdefault(vm.name, {"version": version, "rounds": [], "idle": []})
    if x["version"] != version:
        x |= {"version": version, "rounds": [], "idle": []}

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
        cells = [x["version"], x.get("docker"), x.get("kernel"), x.get("cpus")]
        cells += [f"{x.get('memory_gb')} GiB", x.get("folders"), len(x["rounds"]), len(x["idle"])]
        print(f"| {NAMES[name]} | " + " | ".join(str(y) for y in cells) + " |")

    for title, keys in GROUPS.items():
        measures = {k: MEASURES[k] for k in keys}
        rows = {x: {k: value([r[k] for r in res["vms"][x]["rounds"]]) for k in keys} for x in vms}
        mac = {k: value([res["mac"][k]]) for k in keys if k in res["mac"]}
        if mac:
            rows["The Mac itself"] = mac

        print(f"\n### {title}\n")
        print("\n".join(grid(rows, measures, "faster", "slower")))

    rows = {}
    for name in vms:
        runs = res["vms"][name]["idle"]
        rows[name] = {k: median(r[k] for r in runs) for k in IDLE if runs}

    print("\n### Idle\n")
    print("\n".join(grid(rows, IDLE, "less", "more")))


def line(r: dict) -> str:
    """A round or an idle run in one line: each measure's median."""
    out = []
    for k, x in r.items():
        if k == "date":
            continue

        unit, digits = (MEASURES.get(k) or IDLE[k])[1:]
        out.append(f"{k} {cell(value([x]) if isinstance(x, list) else x, unit, digits)}")

    return ", ".join(out)


# MARK: Commands


def chosen(names: str) -> list[str]:
    names = VMS if names == "all" else names.split(",")
    bad = [x for x in names if x not in VMS]
    if bad:
        sys.exit(f"unknown VM {', '.join(bad)}: {', '.join(VMS)} or all")

    return names


def setup(args):
    for name, text in FILES.items():
        (BENCH / name).parent.mkdir(parents=True, exist_ok=True)
        (BENCH / name).write_text(text)

    if not (K8S / ".git").exists():
        sh("git", "init", "-q", str(K8S))
        url = "https://github.com/kubernetes/kubernetes"
        sh("git", "-C", str(K8S), "fetch", "-q", "--depth", "1", url, K8S_COMMIT)
        sh("git", "-C", str(K8S), "checkout", "-q", "FETCH_HEAD")

    if (BENCH / "image.tar").exists() and (NPM / "package-lock.json").exists():
        return

    vm = Vm(chosen(args.vm)[0])
    vm.start()
    try:
        if not (NPM / "package-lock.json").exists():
            install = ["npm", "install", "--no-audit", "--no-fund", "--cache", f"{BENCH}/npm-cache"]
            sh("docker", "run", "--rm", "-v", f"{BENCH}:{BENCH}", "-w", str(NPM), NODE, *install)
            shutil.rmtree(NPM / "node_modules")

        dockerfile = f"FROM {NODE}\nRUN apk add --no-cache git\n"
        sh("docker", "build", "-t", IMAGE, "-", input=dockerfile)
        sh("docker", "save", "-o", str(BENCH / "image.tar"), IMAGE)
    finally:
        vm.stop()


def run(args):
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
    res = load()
    vms = [Vm(x, args.pause) for x in chosen(args.vms)]
    for vm in vms:
        x = entry(res, vm)
        if args.clean:
            x["idle"] = []

    for k, vm in turns(vms, args.runs):
        runs = res["vms"][vm.name]["idle"]
        if len(runs) > k:
            continue

        print(f"idle {k + 1} {vm.name:<8} ", end="", flush=True)
        runs.append(idle_of(vm))
        save(res)
        print(line(runs[-1]))

    table(res)


def mac(args):
    """The folders measured on the Mac itself, with its own git index of kubernetes."""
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


def show(args):
    out = Path(args.file) if args.file else results_file()
    if not out.exists():
        sys.exit(f"no {out}: run `run` and `idle` first, or name a results file")

    table(json.loads(out.read_text()))


def clean(args):
    for name in chosen(args.vms):
        vm = Vm(name)
        vm.start()
        quiet("docker", "rm", "-f", BOX)
        quiet("docker", "rmi", "-f", APP, IMAGE)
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
    x.add_argument("--pause", action="store_true", help="pause the VM's own containers")
    x.add_argument("--clean", action="store_true", help="start these VMs' idle runs over")
    x.set_defaults(fn=idle)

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

    # A kill stops the VM that runs, as Ctrl-C does.
    signal.signal(signal.SIGTERM, signal.default_int_handler)
    try:
        args.fn(args)
    except KeyboardInterrupt:
        sys.exit("\nstopped: run it again to continue")
    except (RuntimeError, subprocess.CalledProcessError) as e:
        detail = e.stderr.strip() if isinstance(e, subprocess.CalledProcessError) else ""
        sys.exit(f"error: {e}" + (f"\n{detail}" if detail else ""))


if __name__ == "__main__":
    main()
