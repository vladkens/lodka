#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.12"
# dependencies = []
# ///
"""What works after the Mac sleeps: compat's L1 and T1, which need a person to close the lid.

    scripts/after-sleep.py

Starts lodka in folders of its own under /private/tmp/lodka-after-sleep, deleted at the end, runs
nginx on a published port and an alpine container, and checks each second, each check on its
own: the port from the Mac, `docker ps`, `docker run --rm`, `lodka ssh`, DNS and HTTPS from the
container, the guest's clock against the Mac's. Once all work it says so: close the lid for a
minute or more, then open it. It sees the sleep as the wall clock running ahead of the monotonic
one, which stands still while the Mac sleeps; logs when each check fails and works again, and
ends 90 s after the last wake, or after an hour with no sleep. The VM stops at the end either way.
lodka is `$LODKA`, or `lodka` on the PATH, its guest files `$LODKA_GUEST` or its own.
"""

import argparse
import os
import re
import shutil
import signal
import subprocess
import sys
import threading
import time
from collections.abc import Callable
from dataclasses import dataclass, field
from pathlib import Path

LODKA = os.environ.get("LODKA", "lodka")
MIRROR = "mirror.gcr.io/library"
ALPINE = f"{MIRROR}/alpine:3.22"
NGINX = f"{MIRROR}/nginx:1-alpine"
WEB, PROBE = "after-sleep-web", "after-sleep-probe"
PORT = 18086
CONF = "cpus = 2\nmemory = 2\nsleep = off\nshare = none\n"
AFTER = 90  # seconds of checks after a wake
AWAKE = 3600  # seconds with no sleep before it gives up
SLEPT = 5  # seconds the two clocks part by in a sleep
SKEW = 0.5  # seconds the guest's clock may be off the Mac's
BASE = Path("/private/tmp/lodka-after-sleep")


def log(msg: str):
    try:
        print(f"{time.strftime('%H:%M:%S')} {msg}", flush=True)
    except OSError:
        pass  # the terminal went with its ssh session; the VM still stops


def run(*cmd: str, timeout: float = 5) -> subprocess.CompletedProcess:
    """A command's result, whatever its exit; a timeout is exit -9, no such command 127."""
    try:
        return subprocess.run(
            cmd, capture_output=True, text=True, timeout=timeout, stdin=subprocess.DEVNULL
        )
    except subprocess.TimeoutExpired:
        return subprocess.CompletedProcess(cmd, -9, "", f"timeout after {timeout:.0f}s")
    except FileNotFoundError as e:
        return subprocess.CompletedProcess(cmd, 127, "", str(e))


def why(r: subprocess.CompletedProcess) -> str:
    text = " ".join(f"{r.stdout} {r.stderr}".split())
    return f"exit {r.returncode} {text[:120]}"


# MARK: Checks


def port() -> tuple[bool, str]:
    url = f"http://127.0.0.1:{PORT}/"
    r = run("curl", "-s", "-m", "3", "-o", "/dev/null", "-w", "%{http_code}", url)
    return r.stdout == "200", f"{url} → {r.stdout or why(r)}"


def ps() -> tuple[bool, str]:
    r = run("docker", "ps", "-q", "--filter", f"name=^{WEB}$")
    return r.returncode == 0 and r.stdout.strip() != "", why(r)


def docker_run() -> tuple[bool, str]:
    r = run("docker", "run", "--rm", ALPINE, "true", timeout=10)
    return r.returncode == 0, why(r)


def ssh() -> tuple[bool, str]:
    r = run(LODKA, "ssh", "--", "true")
    return r.returncode == 0, why(r)


def dns() -> tuple[bool, str]:
    r = run("docker", "exec", PROBE, "nslookup", "example.com", timeout=10)
    return r.returncode == 0 and "Name:" in r.stdout, why(r)


def https() -> tuple[bool, str]:
    r = run("docker", "exec", PROBE, "wget", "-q", "-O", "/dev/null", "-T", "5",
            "https://example.com/", timeout=10)  # fmt: skip
    return r.returncode == 0, why(r)


def clock() -> tuple[bool, str]:
    """The guest's clock against the Mac's while lodka ssh ran: busybox's date has no %N,
    adjtimex gives µs."""
    t0 = time.time()
    r = run(LODKA, "ssh", "--", "adjtimex")
    t1 = time.time()
    secs = re.search(r"time.tv_sec:\s*(\d+)", r.stdout)
    us = re.search(r"time.tv_usec:\s*(\d+)", r.stdout)
    if not (secs and us):
        return False, why(r)

    at = int(secs[1]) + int(us[1]) / 1e6
    off = min(at - t0, 0) + max(at - t1, 0)
    return abs(off) <= SKEW, f"off by {off:+.2f} s"


CHECKS: dict[str, Callable[[], tuple[bool, str]]] = {
    "port": port,
    "docker ps": ps,
    "docker run": docker_run,
    "lodka ssh": ssh,
    "dns": dns,
    "https": https,
    "clock": clock,
}


@dataclass
class Check:
    """One check's samples, each `(at, ok)` as it answered, and whether it works now."""

    name: str
    fn: Callable[[], tuple[bool, str]]
    ok: bool | None = None
    samples: list[tuple[float, bool]] = field(default_factory=list)

    def loop(self, wake: Callable[[], float | None], done: threading.Event):
        while not done.is_set():
            t0 = time.monotonic()
            ok, detail = self.fn()
            t = time.time()
            self.samples.append((t, ok))
            if ok != self.ok:
                at = wake()
                since = "" if at is None else f"+{t - at:5.1f}s  "
                log(f"{since}{self.name}: {'works' if ok else 'fails: ' + detail}")
                self.ok = ok

            done.wait(max(0, 1 - (time.monotonic() - t0)))

    def after(self, wake: float) -> str:
        rows = [(t - wake, ok) for t, ok in self.samples if t >= wake]
        first = next((t for t, ok in rows if ok), None)
        if first is None:
            return f"never worked in {len(rows)} samples after the wake"

        bad = sum(not ok for t, ok in rows if t > first)
        return f"works {first:.1f} s after the wake, failed {bad} of {len(rows)} samples after"


# MARK: Main


def env(base: Path):
    os.environ["XDG_CONFIG_HOME"] = str(base / "config")
    os.environ["XDG_DATA_HOME"] = str(base / "data")
    os.environ["XDG_STATE_HOME"] = str(base / "state")
    os.environ["DOCKER_CONFIG"] = str(base / "docker")
    os.environ["DOCKER_HOST"] = f"unix://{base / 'state' / 'lodka' / 'docker.sock'}"
    os.environ.pop("DOCKER_CONTEXT", None)


def start(base: Path):
    run(LODKA, "stop", "--force", timeout=60)  # a VM a killed run left there
    shutil.rmtree(base, ignore_errors=True)
    (base / "config" / "lodka").mkdir(parents=True)
    (base / "config" / "lodka" / "lodka.conf").write_text(CONF)
    r = run(LODKA, "start", timeout=120)
    log(f"lodka start: {why(r)}")
    if r.returncode != 0:
        sys.exit(1)

    for args in [
        ["pull", "-q", ALPINE],
        ["pull", "-q", NGINX],
        ["run", "-d", "--name", WEB, "-p", f"{PORT}:80", NGINX],
        ["run", "-d", "--name", PROBE, ALPINE, "sleep", "infinity"],
    ]:
        r = run("docker", *args, timeout=300)
        if r.returncode != 0:
            log(f"docker {args[0]}: {why(r)}")
            sys.exit(1)


def main():
    argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    ).parse_args()
    for x in (signal.SIGTERM, signal.SIGHUP):  # SIGHUP: an ssh session that dropped
        signal.signal(x, lambda *_: sys.exit(143))
    env(BASE)
    log(f"lodka {run(LODKA, 'version').stdout.strip()}, folders in {BASE}")

    done = threading.Event()
    checks = [Check(name, fn) for name, fn in CHECKS.items()]
    wake: list[float] = []
    try:
        start(BASE)
        for c in checks:
            threading.Thread(target=c.loop, args=(lambda: wake[-1] if wake else None, done),
                             daemon=True).start()  # fmt: skip

        t0 = time.monotonic()
        while not all(c.ok for c in checks) and time.monotonic() - t0 < 120:
            time.sleep(1)
        if not all(c.ok for c in checks):
            log(f"not all work before the sleep: {[c.name for c in checks if not c.ok]}")
            return 1

        log("ready: close the lid for a minute or more, then open it")
        # The window runs from the last wake: a dark wake with the lid closed sleeps again.
        awake0, last, woke = time.monotonic(), (time.time(), time.monotonic()), None
        while woke is None or time.monotonic() - woke < AFTER:
            time.sleep(1)
            now = (time.time(), time.monotonic())
            slept = (now[0] - last[0]) - (now[1] - last[1])
            if slept > SLEPT:
                wake.append(now[0] - (now[1] - last[1]))  # the earliest it can have woken
                woke = now[1]
                log(f"WAKE: the Mac slept {slept:.0f} s")
            elif woke is None and now[1] - awake0 > AWAKE:
                log("no sleep in an hour: ending")
                return 1

            last = now

        done.set()
        for c in checks:
            log(f"RESULT {c.name}: {c.after(wake[-1])}")
        out = run("pmset", "-g", "log", timeout=60).stdout.splitlines()
        for x in [x for x in out if " Sleep " in x or " Wake " in x][-4:]:
            log(f"pmset: {x[:150]}")
        return 0 if all(c.ok for c in checks) else 1
    finally:
        done.set()
        run("docker", "rm", "-f", WEB, PROBE, timeout=60)  # alpine's sleep would wait out a stop
        r = run(LODKA, "stop", timeout=120)
        if r.returncode != 0:
            run(LODKA, "stop", "--force", timeout=60)
        shutil.rmtree(BASE, ignore_errors=True)
        log(f"lodka stop: {why(r)}")


if __name__ == "__main__":
    sys.exit(main())
