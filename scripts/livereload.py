"""Dev servers in containers that follow edits made on the Mac: bench.py times them, compat.py
counts the reloads they miss. Not run by itself.

A project in a folder of the Mac, mounted in a container at its own path, is served three ways, one
at a time: by FastAPI under `uvicorn --reload` (watchfiles), by vite, and by `inotifywait` feeding
a small node server, which polls nothing. Each answers over HTTP on the Mac's localhost with the
code as it last loaded it, so its answer changes only once it heard of an edit and read the new
file. The project holds FastAPI's own repository, which the API imports and all three watch.

The edits are made on the Mac the ways editors and git make them, each with a token of its own:

- write: the file written in place, its size the same;
- rename: a temp file written beside it and renamed over it;
- truncate: the file truncated and written again, its size another;
- create and delete: a file made, then removed, in turns;
- deep: a file nine folders down;
- burst: five saves of a file in a row, the last one counted;
- checkout: `git checkout` between two tags of FastAPI, 216 files apart.

An edit's time runs from its last call returning on the Mac to the first answer with the new
code; an edit not served in 10 s (30 s for a checkout) is missed, and so is a delete or a checkout
back right after a missed one, which a stale answer would pass. The next edit comes 0.1 s after
the one before is served.
"""

import http.client
import itertools
import shutil
import subprocess
import time
from collections.abc import Callable
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass, field
from pathlib import Path
from statistics import median

MIRROR = "mirror.gcr.io/library"
REPO = "https://github.com/fastapi/fastapi"
TAGS = ("0.163.0", "0.168.1")
DEEP = "pkg/a/b/c/d/e/f/g/h/deep"
VERSION = "repo/fastapi/__init__.py"
ZERO = "t000000"  # the token the files start with
TOKENS = itertools.count(1)
PY, NODE = "lodka-reload-py:1", "lodka-reload-node:1"
# No bytecode files: Python takes a source saved twice in one second at one size for the first
# save's bytecode, on any file system, which editors don't do and this does.
IMAGES = {
    PY: f"FROM {MIRROR}/python:3.13-slim\nENV PYTHONDONTWRITEBYTECODE=1\n"
    f"RUN pip install --no-cache-dir fastapi=={TAGS[1]} 'uvicorn[standard]==0.57.0'\n",
    NODE: f"FROM {MIRROR}/node:22-alpine\n"
    "RUN apk add --no-cache inotify-tools && npm install -g vite@8.4.3\n",
}
KINDS = ["write", "rename", "truncate", "create", "deep", "burst", "checkout"]
TITLES = {
    "write": "Written in place",
    "rename": "Saved by rename",
    "truncate": "Truncated and rewritten",
    "create": "A new file",
    "delete": "A file removed",
    "deep": "In a folder nine deep",
    "burst": "Five saves in a row",
    "checkout": "`git checkout` of 216 files",
    "idle": "After sitting idle",
}
MISSED = 5  # in a row end a kind: the rest of its edits count as missed
# Seconds from an edit served to the next: chokidar, vite's watcher, drops a file's change that
# comes within 50 ms of its last, on Linux itself too.
GAP = 0.1

FILES = {
    "main.py": '''\
"""The API: it answers with what it imported, so with new code only once uvicorn reloaded it."""

import importlib
import sys
from pathlib import Path

HERE = Path(__file__).parent
sys.path.insert(0, str(HERE / "repo"))  # FastAPI's own source, at the tag checked out

import fastapi  # noqa: E402
from pkg.a.b.c.d.e.f.g.h import deep  # noqa: E402

TOKEN = "t000000"
names = sorted(x.stem for x in (HERE / "plugins").glob("*.py"))
plugins = [importlib.import_module(f"plugins.{x}").TOKEN for x in names]
app = fastapi.FastAPI()


@app.get("/")
def state():
    return {"main": TOKEN, "deep": deep.TOKEN, "plugins": plugins, "repo": fastapi.__version__}
''',
    f"{DEEP}.py": 'TOKEN = "t000000"\n',
    "index.html": '<!doctype html>\n<script type="module" src="/main.js"></script>\n',
    # vite serves it anew when it or a file its glob matches changes.
    "main.js": """\
import { TOKEN as deep } from "./pkg/a/b/c/d/e/f/g/h/deep.js";
import init from "./repo/fastapi/__init__.py?raw";

export const TOKEN = "t000000";
const plugins = import.meta.glob("./plugins/*.js", { eager: true, import: "TOKEN" });
const repo = init.match(/__version__ = "(.+)"/)[1];
document.body.textContent = JSON.stringify({ main: TOKEN, deep, plugins, repo });
""",
    f"{DEEP}.js": 'export const TOKEN = "t000000";\n',
    # Its cache off the Mac's folder, and no scan of the repository for dependencies to bundle.
    "vite.config.mjs": """\
export default { cacheDir: "/tmp/vite", clearScreen: false, optimizeDeps: { noDiscovery: true } };
""",
    # node serve.js PORT: answers with the files as it read them at the last inotify event, which
    # inotifywait writes to its stdin.
    "serve.js": f"""\
const fs = require("fs");
const read = (x) => {{
  try {{
    return fs.readFileSync(x, "utf8");
  }} catch {{
    return "";
  }}
}};
let body = "";
const load = () => {{
  const plugins = fs.readdirSync("plugins").map((x) => read(`plugins/${{x}}`));
  body = [read("main.py"), read("{DEEP}.py"), ...plugins, read("{VERSION}")].join("");
}};
load();
process.stdin.on("data", load);
require("http")
  .createServer((_, res) => res.end(body))
  .listen(+process.argv[2]);
""",
}


@dataclass
class Server:
    """A dev server: its image, its port (the Mac's localhost and its own), the extension of the
    files it serves, its shell command, and where each kind of edit shows, `/` if not named."""

    name: str
    image: str
    port: int
    ext: str
    cmd: str
    paths: dict[str, str] = field(default_factory=dict)

    def path(self, kind: str) -> str:
        return self.paths.get(kind, self.paths.get("", "/"))


UVICORN = "exec uvicorn main:app --reload --host 0.0.0.0 --port 18181 --no-access-log"
VITE = "exec vite --host 0.0.0.0 --port 18182 --strictPort"
VITE_PATHS = {"": "/main.js", "deep": f"/{DEEP}.js", "checkout": f"/{VERSION}?import&raw"}
WATCH = r"inotifywait -m -r -e modify,close_write,move,create,delete --exclude '/\.git(/|$)' ."
SERVERS = {
    "uvicorn": Server("uvicorn", PY, 18181, "py", UVICORN),
    "vite": Server("vite", NODE, 18182, "js", VITE, VITE_PATHS),
    "inotifywait": Server("inotifywait", NODE, 18183, "py", f"{WATCH} | node serve.js 18183"),
}


# MARK: Commands on the Mac


def sh(*cmd: str, timeout: float = 120, **kw) -> str:
    try:
        r = subprocess.run(cmd, check=False, capture_output=True, text=True, timeout=timeout, **kw)
    except subprocess.TimeoutExpired:
        raise RuntimeError(f"{' '.join(cmd[:3])}: no answer in {timeout:.0f} s") from None

    if r.returncode != 0:
        raise RuntimeError(f"{' '.join(cmd[:3])}: {r.stderr.strip()[-300:]}")

    return r.stdout.strip()


def quiet(*cmd: str) -> bool:
    null = subprocess.DEVNULL
    try:
        return (
            subprocess.run(cmd, check=False, stdout=null, stderr=null, timeout=60).returncode == 0
        )
    except subprocess.TimeoutExpired:
        return False


def git(root: Path, *args: str, timeout: float = 120) -> str:
    cmd = ["git", "-C", str(root / "repo"), "-c", "advice.detachedHead=false", *args]
    return sh(*cmd, timeout=timeout)


def get(s: Server, kind: str = "") -> str | None:
    """The server's answer where a kind of edit shows; None while it gives none."""
    c = http.client.HTTPConnection("127.0.0.1", s.port, timeout=2)
    try:
        c.request("GET", s.path(kind), headers={"Connection": "close"})
        r = c.getresponse()
        body = r.read().decode(errors="replace")
        return body if r.status == 200 else None
    except (OSError, http.client.HTTPException):
        return None
    finally:
        c.close()


# MARK: The project and the servers


def prepare(root: Path):
    """The project in a folder of the Mac, its files as new, with FastAPI's repository at the
    first tag: fetched once, which needs the internet."""
    for x in ("plugins", "pkg"):
        shutil.rmtree(root / x, ignore_errors=True)

    for name, text in FILES.items():
        (root / name).parent.mkdir(parents=True, exist_ok=True)
        (root / name).write_text(text)

    (root / "plugins").mkdir()
    refs = [f"refs/tags/{x}" for x in TAGS]
    if not all(
        quiet("git", "-C", str(root / "repo"), "rev-parse", "-q", "--verify", x) for x in refs
    ):
        shutil.rmtree(root / "repo", ignore_errors=True)  # what a stopped fetch left
        sh("git", "init", "-q", str(root / "repo"))
        git(root, "fetch", "-q", "--depth", "1", REPO, *(f"{x}:{x}" for x in refs), timeout=600)

    git(root, "checkout", "-q", "-f", TAGS[0])


def images(tar: Path | None = None):
    """The servers' images in the Docker at hand: there already, loaded from `tar`, or built, which
    needs the internet; and `tar` made of them if it isn't there."""
    there = all(quiet("docker", "image", "inspect", x) for x in IMAGES)
    if not there and tar and tar.exists():
        sh("docker", "load", "-q", "-i", str(tar), timeout=600)
        return

    if not there:
        for name, text in IMAGES.items():
            sh("docker", "build", "-q", "-t", name, "-", input=text, timeout=900)

    if tar and not tar.exists():
        part = tar.with_name(f"{tar.name}.part")  # a stopped save leaves no tar
        sh("docker", "save", "-o", str(part), *IMAGES, timeout=600)
        part.replace(tar)


def start(root: Path, s: Server):
    """The server in a container: the project at its own path, its port on the Mac's localhost."""
    stop(s)
    opts = ["-d", "--name", f"lr-{s.name}", "-p", f"127.0.0.1:{s.port}:{s.port}"]
    sh("docker", "run", *opts, "-v", f"{root}:{root}", "-w", str(root), s.image, "sh", "-c", s.cmd)


def stop(s: Server):
    quiet("docker", "rm", "-f", f"lr-{s.name}")


def logs(s: Server) -> str:
    """The last lines the server wrote, or why Docker gave none."""
    cmd = ["docker", "logs", "--tail", "5", f"lr-{s.name}"]
    try:
        r = subprocess.run(cmd, check=False, capture_output=True, text=True, timeout=30)
    except subprocess.TimeoutExpired:
        return "docker logs: no answer in 30 s"

    return (r.stderr or r.stdout).strip()


# MARK: Edits


def save(root: Path, s: Server, kind: str, last: str = "") -> str:
    """Makes one edit of a kind on the Mac: the token the server's answer must hold after it, or
    for a delete, of the file `last` made, must not; for a checkout, the tag's version."""
    if kind == "delete":
        (root / "plugins" / f"{last}.{s.ext}").unlink()
        return last

    if kind == "checkout":
        tag = TAGS[0] if TAGS[1] in (root / VERSION).read_text() else TAGS[1]
        git(root, "checkout", "-q", tag)
        return tag

    token = f"t{next(TOKENS):06}"
    main, deep = root / f"main.{s.ext}", f"{DEEP}.{s.ext}"
    text, small = FILES[main.name].replace(ZERO, token), FILES[deep].replace(ZERO, token)
    if kind == "write":
        with main.open("r+") as f:
            f.write(text)
            f.truncate()
    elif kind == "rename":
        tmp = main.with_name(f".{main.name}.tmp")
        tmp.write_text(text)
        tmp.replace(main)
    elif kind == "truncate":
        note = "#" if s.ext == "py" else "//"
        main.write_text(f"{text}{note} {'x' * (int(token[1:]) % 40)}\n")
    elif kind == "burst":
        for _ in range(4):
            main.write_text(text.replace(token, ZERO))

        main.write_text(text)
    elif kind == "create":
        (root / "plugins" / f"{token}.{s.ext}").write_text(small)
    elif kind == "deep":
        (root / deep).write_text(small)

    return token


def served(s: Server, kind: str, needle: str, secs: float) -> float | None:
    """The ms from now until the server's answer holds the needle (for a delete, no longer holds
    it); None when it doesn't in `secs`."""
    t = time.perf_counter()
    while time.perf_counter() - t < secs:
        body = get(s, kind)
        if body is not None and (needle in body) != (kind == "delete"):
            return round((time.perf_counter() - t) * 1e3, 1)

        time.sleep(0.001)

    return None


def ready(root: Path, s: Server) -> bool:
    """Whether the server follows edits at all: it answers within 2 min, then serves one of ten
    edits, each waited 3 s (a watcher may start after its server answers)."""
    end = time.monotonic() + 120
    while get(s) is None:
        if time.monotonic() > end:
            raise RuntimeError(f"{s.name} never answered: {logs(s)[-300:]}")

        time.sleep(0.2)

    return any(served(s, "truncate", save(root, s, "truncate"), 3) is not None for _ in range(10))


def follow(root: Path, name: str, kinds: list[str], n: int, say: Callable = print) -> dict:
    """A server through n edits of each kind, one after another: the ms of each, None for a
    missed one, and under `stale` the kinds after whose last edit it didn't answer with it."""
    s = SERVERS[name]
    steps = [["create", "delete"] if x == "create" else [x] for x in kinds]
    found: dict = {x: [] for kind in steps for x in kind} | {"stale": []}
    try:
        start(root, s)
        if not ready(root, s):
            say(f"{name}: follows no edit")
            return {k: [None] * n for k in found if k != "stale"} | {"stale": []}

        for kind in steps:
            needle, synced = "", True
            secs = 30 if kind == ["checkout"] else 10
            for _ in range(n):
                for x in kind:
                    # After a missed edit, a delete or a checkout back only asks for what the
                    # server still answers: missed too.
                    told = synced or x not in ("delete", "checkout")
                    time.sleep(GAP)
                    needle = save(root, s, x, needle)
                    ms = served(s, x, needle, secs)
                    synced = ms is not None
                    found[x].append(ms if told else None)

                if all(found[x][-MISSED:] == [None] * MISSED for x in kind):
                    break

            time.sleep(1)
            if served(s, kind[-1], needle, secs) is None:
                found["stale"].append(kind[-1])

            for x in kind:
                found[x] += [None] * (n - len(found[x]))
                say(f"{name} {x}: {stats(found[x])}")
    finally:
        stop(s)

    return found


def idle(root: Path, names: list[str], secs: float, n: int = 1) -> dict:
    """n saves, each after the servers sat `secs` with no edit and no request, a file's saved once
    for the servers of it: the ms until each serves each, None for a missed one."""
    servers = [SERVERS[x] for x in names]
    found: dict = {s.name: [] for s in servers}
    try:
        for s in servers:
            start(root, s)

        awake = [s for s in servers if ready(root, s)]
        for _ in range(n):
            time.sleep(secs)
            saved: dict = {}
            for s in awake:
                saved[s.ext] = saved.get(s.ext) or save(root, s, "truncate")

            with ThreadPoolExecutor() as pool:
                asks = [pool.submit(served, s, "truncate", saved[s.ext], 10) for s in awake]
                for s, x in zip(awake, asks, strict=True):
                    found[s.name].append(x.result())
    finally:
        for s in servers:
            stop(s)

    return {k: v or [None] * n for k, v in found.items()}


def stats(ms: list[float | None]) -> str:
    """A kind's edits in a line: the median and the worst of those served, and the missed."""
    got = [x for x in ms if x is not None]
    lost = f"missed {len(ms) - len(got)} of {len(ms)}"
    return f"median {median(got):.0f} ms, worst {max(got):.0f} ms, {lost}" if got else lost
