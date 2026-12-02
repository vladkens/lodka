Done: 2026-12-02

# Compatibility checks from other VMs' bug reports

A port published as `-p 127.0.0.1:5432:5432` never reached the Mac (#18): a bug at the seam between the Mac and the VM, which no unit test sees and which Docker VMs before lodka had too. Their issue trackers hold years of such reports. Done when the reports that can apply to lodka are a script that starts lodka in folders of its own, runs each as a case and prints a verdict per case, and a run on the test Mac says which are lodka's bugs, which features it lacks and which pass.

## Decisions

- The cases are what users of Colima, Lima, OrbStack, Docker for Mac, Podman and Rancher Desktop reported most, at the seam: ports, the network, DNS, the engine's settings, folders, Docker's socket, time, the disk, memory, the VM's life, builds and the guest's kernel. Docker's own flags aren't fuzzed: dockerd in the guest is Docker's, unchanged.
- A verdict per case: pass, fail (lodka's bug), missing (a feature the other VMs have), design (lodka's own choice, unlike Docker Desktop), error (the case couldn't run), skip (not on this Mac), manual (needs a person or hardware: a VPN, sleep, a proxy, a second VM). A case says which of fail, missing or design its failure means.
- `scripts/compat.py`, in `scripts/bench.py`'s manner: one VM at a time, lodka's and Docker's folders under `/private/tmp`, images from mirror.gcr.io, Mac-side files in `~/lodka-compat.noindex`, everything removed at the end. `lodka start` gets a Terminal's 256 descriptors, so a VM process that doesn't raise its own shows it. A start refused because the stopped VM still holds its disk is retried and counted.
- The cases that stop the VM (settings that should survive, restart policies, stop timeouts, binfmt, `share = none`, a killed VM) run after the others, and the full disk in a VM with a disk of its own, last.
- A case during which dockerd died fails, whatever it checked, and one that met Docker's API not answering is an error: the first run lost 20 cases to one OOM kill, some of them as false passes.
- Load goes 200 connections at a time, not 500: ab at 500 fails against any server on macOS, whose listen queue is 128 (`kern.ipc.somaxconn`); at 200 a server on the Mac answers all 20 000.
- The cases that write gigabytes ask for room on the Mac first and skip without it: the VM's disk is a file there.
- No fixes here: the bugs found are their own PRs.

## Tasks

- [x] 1. The script: the cases, the verdicts, `run` and `list`.
- [x] 2. A run on M2 against main; the verdicts with their evidence.

## Checks

- `make check`, `make test`; ruff on the script.
- `scripts/compat.py list`; `scripts/compat.py run --json …` on M2.

## Result

78 cases. On M2 (macOS 27.0.1, lodka 0.1.1 from main 2cd8427), a whole run took 20 minutes and 10 VM starts: 28 pass, 16 fail, 19 missing, 2 design, 1 skip (no global IPv6), 12 manual. `lodka start` never found the disk still held after a `lodka stop`, in about 40 stops over five runs. Lines below are on 2cd8427.

Bugs:

- P10: `-p 20000-20999` starts 2000 docker-proxy, and a 4 GiB VM (the default) runs out of memory. The OOM killer takes dockerd, whose `oom_score_adj` stays 0 (`crates/lodka-guest/src/main.rs:252`; Docker's own systemd unit gives it -500). Docker's API says EOF until lodka-guest restarts dockerd. Ports are found from the guest's listeners (`sys.rs:219`), so docker-proxy can't go.
- S10: the same when a container runs the guest out of PIDs: dockerd is killed, and in one run Docker's API stayed down for the case's 3 minutes.
- P11: at 200 connections at once, 15 510 of 20 000 requests through a forwarded port get nothing back. At 128 or fewer, all go through. A server on the Mac answers 200 at once. The guest's vsock listener queues 128 (`crates/lodka-guest/src/sys.rs:162`), and neither side logs anything.
- P11b: with `share = none`, `lodka _vm` keeps the shell's 256 descriptors: peak 259, 33 462 requests failed. `raise_nofile` runs only in `Fs::new` (`crates/lodka-vmm/src/fs/mod.rs:137`).
- P1: a port below 1024 never reaches localhost. macOS refuses a user's bind on 127.0.0.1:80 and ::1:80, and the error goes only to lodka.log (`crates/lodka/src/ports.rs:24`, `:43-55`).
- P6: when a port is taken on the Mac, `docker run` still exits 0: 127.0.0.1 stays the Mac's server, ::1 goes to the container, and only lodka.log says so (`ports.rs:43-55`).
- P3: a port answers 0.8 s after `docker run -d` returns, because the guest reports ports once a second (`crates/lodka-guest/src/agent.rs:107-111`).
- F17: nothing on a shared exFAT volume works: every name gives ENOTSUP. `fsgetpath` isn't supported on exFAT (`crates/lodka-vmm/src/fs/mac.rs:381-392`, called at `server.rs:856`); `getattrlistbulk` works there.
- F7: a single-file mount gives "Stale file handle" for good after an atomic save on the Mac, because nodes are the Mac's inodes (`server.rs:3-4`, `:856-859`).
- B3: tonistiigi/binfmt's registration is gone as soon as its container exits, so amd64 never runs. Since Linux 6.7, registrations go away with the last binfmt_misc mount, and the guest mounts none (`main.rs:65-75`). With binfmt_misc mounted by hand, amd64 alpine prints x86_64.
- F1: a `$TMPDIR` folder mounts silently empty (`crates/lodka/src/share.rs:59-61`; the guest's /var is a tmpfs, `main.rs:123`).
- F4: the guest has no /etc/localtime or /etc/timezone (no tzdata, `scripts/build-guest.sh:61-62`). With the usual mounts, containers run in UTC, and one that mounts /etc/timezone fails to start.
- F5: a rename on the Mac arrives as DELETE plus CREATE, never MOVED_FROM/MOVED_TO, because notifications only say made or removed (`guest/patches/0002-virtiofs-notifications.patch:6`). Other events, and events after a restart, arrive.
- F12: another spelling of an existing name gives EEXIST (`server.rs:1331`, `:1626-1631`), so a clone with both Makefile and makefile fails. The code does this on purpose; Linux and Docker Desktop behave differently.
- S2: the context's socket can't be mounted into a container (Testcontainers' Ryuk). It lives under `$XDG_STATE_HOME`, by default `~/.local/state` (`crates/lodka/src/dirs.rs:27`, `:135`), a hidden dot folder.
- L3: `lodka stop` gives containers 12 s whatever their `--stop-timeout` (`main.rs:28`, `:357-374`).
- T2: in 2 of 6 runs, files the Mac had just written looked up to 0.38 s in the future to containers. The guest sets its clock every 30 s, and only when it is 0.5 s off (`crates/lodka/src/vm.rs:37`, `crates/lodka-guest/src/sys.rs:51`).

Missing: UDP ports (P4); publishing on the Mac's addresses (P9); `host.docker.internal` (N1); `host-gateway` to the Mac (N2); container IPs from the Mac (N7); `/var/run/docker.sock` on the Mac (S1); the socket for a non-root user (S3, `--group-add 102` works); compose and buildx (S5). For S5, Homebrew's plugins are installed, but the CLI never looks in `/opt/homebrew/lib/docker/cli-plugins` without `cliPluginsExtraDirs`. Also missing: a warning on `credsStore: desktop` (S6), the SSH agent (S8), a CA (R1) and daemon.json (R3) that survive a stop, the Time Machine exclusion (K2), amd64 (B1), multi-platform builds (B2), kube-proxy's statistic match (G1), IPVS (G2), WireGuard (G3), and NFS or CIFS (G4).

Design: no ports on the LAN address (P5); dot folders hidden (F2). For F2, Docker's error names a failed mkdir, not lodka.conf's `share`.
