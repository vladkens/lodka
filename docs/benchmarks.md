# Benchmarks

How fast each Docker VM does a developer's everyday work on a Mac: commands in the Mac's folders
from a container, live reload of the Mac's edits, containers and builds, the start and the stop,
and what it costs idle. Every VM gets the same CPUs and memory, no containers of its own, and runs
alone on one Mac, with the same image.

## The Mac's folders in a container

| | `git status` | First `git status` | `find` | `npm ci` | Mac edit, inotify | Mac edit, `stat` |
|---|---:|---:|---:|---:|---:|---:|
| lodka | **47ms** | **0.4s** | **58ms** | 1.44s | **13ms** | 13ms |
| OrbStack | 241ms | 3.2s | 248ms | **1.23s** | 14ms | **11ms** |
| Colima | 1076ms | 9.2s | 1005ms | 2.46s | none | 992ms |
| Docker Desktop | 882ms | 7.3s | 1134ms | 2.92s | 15ms | 12ms |
| The Mac itself | 143ms |  | 221ms | 1.00s |  |  |
| lodka against the best other | 5.2× faster | 8.1× faster | 4.3× faster | 17% slower | 7% faster | 18% slower |

## Live reload

Dev servers in containers, their code in a folder of the Mac and edited there: from a save to the
first answer with the new code, median / worst of 200 saves of each kind (5 after sitting idle),
and the saves never served. lodka on 2026-12-15, the others a day later, with macOS 27.2.1; the
versions are [below](#versions).

### FastAPI under `uvicorn --reload`

| | lodka | OrbStack | Colima | Docker Desktop | Kiri | lodka against the best other |
|---|---:|---:|---:|---:|---:|---|
| Written in place | 778ms / 790ms | **773ms** / 795ms | none | 776ms / 794ms | 781ms / 804ms | the same |
| Saved by rename | 775ms / 798ms | **773ms** / 791ms | none | 775ms / 792ms | 788ms / 807ms | the same |
| Truncated and rewritten | 777ms / 794ms | **771ms** / 795ms | none | 777ms / 794ms | 786ms / 814ms | the same |
| A new file | 775ms / 796ms | 776ms / 794ms | none | **774ms** / 794ms | 784ms / 806ms | the same |
| A file removed | **774ms** / 791ms | 776ms / 794ms | none | 779ms / 800ms | 781ms / 803ms | the same |
| In a folder nine deep | 774ms / 792ms | 772ms / 796ms | none | **771ms** / 799ms | 781ms / 804ms | the same |
| Five saves in a row | 780ms / 792ms | 772ms / 792ms | none | **721ms** / 794ms | 782ms / 807ms | 8% slower |
| `git checkout` of 216 files | **707ms** / 743ms | 1252ms / 1689ms | none | 785ms / 809ms | 830ms / 848ms | 10% faster |
| After sitting idle | **797ms** / 1705ms | 2208ms / 2299ms | none | 1056ms / 1688ms | 1750ms / 2226ms | 25% faster |
| Reloads missed | 0 of 1605 | 0 of 1605 | 1605 of 1605 | 0 of 1605 | 0 of 1605 | the same |

### vite

| | lodka | OrbStack | Colima | Docker Desktop | Kiri | lodka against the best other |
|---|---:|---:|---:|---:|---:|---|
| Written in place | 22ms / 30ms | 23ms / 45ms | none | **20ms** / 32ms | 24ms / 52ms | 8% slower |
| Saved by rename | 21ms / 35ms | 22ms / 30ms | none | **19ms** / 27ms | 24ms / 46ms | 8% slower |
| Truncated and rewritten | 21ms / 34ms | 22ms / 34ms | none | **19ms** / 29ms | 23ms / 37ms | 11% slower |
| A new file | 22ms / 29ms | 23ms / 112ms | none | **20ms** / 27ms | 24ms / 44ms | 10% slower |
| A file removed | 122ms / 127ms | 124ms / 214ms | none | **118ms** / 127ms | 125ms / 145ms | 4% slower |
| In a folder nine deep | 18ms / 36ms | 19ms / 24ms | none | **16ms** / 25ms | 19ms / 28ms | 14% slower |
| Five saves in a row | 19ms / 24ms | 20ms / 24ms | none | **18ms** / 26ms | 21ms / 28ms | 6% slower |
| `git checkout` of 216 files | **47ms** / 70ms | 107ms / 120ms | none | 52ms / 76ms | 55ms / 73ms | 11% faster |
| After sitting idle | **32ms** / 1017ms | 1516ms / 1517ms | none | 382ms / 1017ms | 1016ms / 1520ms | 11.8× faster |
| Reloads missed | 0 of 1605 | 0 of 1605 | 1605 of 1605 | 0 of 1605 | 0 of 1605 | the same |

### `inotifywait`

| | lodka | OrbStack | Colima | Docker Desktop | Kiri | lodka against the best other |
|---|---:|---:|---:|---:|---:|---|
| Written in place | **14ms** / 20ms | 16ms / 19ms | none | 14ms / 22ms | 17ms / 20ms | the same |
| Saved by rename | 14ms / 80ms | 15ms / 106ms | none | **14ms** / 24ms | 17ms / 21ms | 4% slower |
| Truncated and rewritten | 14ms / 70ms | 16ms / 22ms | none | **14ms** / 24ms | 16ms / 25ms | the same |
| A new file | 15ms / 26ms | 16ms / 25ms | none | **14ms** / 24ms | 18ms / 28ms | 3% slower |
| A file removed | 16ms / 19ms | 16ms / 19ms | none | **15ms** / 21ms | 16ms / 20ms | 6% slower |
| In a folder nine deep | 15ms / 25ms | 15ms / 21ms | none | **14ms** / 19ms | 16ms / 20ms | 4% slower |
| Five saves in a row | **12ms** / 22ms | 13ms / 89ms | none | 13ms / 23ms | 15ms / 20ms | the same |
| `git checkout` of 216 files | **1ms** / 1ms | **1ms** / 62ms | none | 1ms / 3ms | **1ms** / 1ms | the same |
| After sitting idle | **19ms** / 1013ms | 1511ms / 1513ms | none | 379ms / 1014ms | 1014ms / 1516ms | 20.3× faster |
| Reloads missed | 0 of 1605 | 0 of 1605 | 1605 of 1605 | 0 of 1605 | 0 of 1605 | the same |

Colima's servers answered and then served none of ten saves, so the test made no more: Colima
delivers no inotify events for changes made on the Mac (its `--mount-inotify` is off by default).

The worst after sitting idle is FSEvents' own: macOS tells a watcher that heard nothing for 15 s
of the next change late. On this Mac with no VM, a save after 30 s of quiet was told a median
265 ms and at worst 1.5 s after it, and 11 ms after it when saves follow one another. Five such
saves are few to rank the VMs by: vite served three of lodka's five within 50 ms, and one of the
fifteen in OrbStack, Docker Desktop and Kiri.

## Containers

| | `docker run` | `npm ci` | 1 GiB written, fsync | `docker build` |
|---|---:|---:|---:|---:|
| lodka | 213ms | 1.17s | 1.2s | **7.4s** |
| OrbStack | 227ms | **0.98s** | 1.6s | 7.8s |
| Colima | **134ms** | 1.16s | **1.1s** | 7.4s |
| Docker Desktop | 150ms | 1.32s | 1.5s | 9.1s |
| lodka against the best other | 1.6× slower | 19% slower | 3% slower | the same |

## The VM

| | Start | Stop |
|---|---:|---:|
| lodka | 1.4s | 1.3s¹ |
| OrbStack | **1.1s** | 1.9s |
| Colima | 10.0s | 2.2s |
| Docker Desktop | 3.1s | 11.3s |
| lodka against the best other | 33% slower | 29% faster¹ |

¹ Not a fair win yet: lodka's stop doesn't unmount Docker's data disk cleanly, so its next start
replays the disk's journal, and part of the stop's work moves into the start.

## Idle

| | Memory at 10 s | Memory at 5 min | CPU | Disk writes |
|---|---:|---:|---:|---:|
| lodka | **530MB** | **526MB** | 1.0% | **0.0MB** |
| OrbStack | 938MB | 544MB | **0.3%** | 0.7MB |
| Colima | 1179MB | 1187MB | 1.2% | 5.3MB |
| Docker Desktop | 1391MB | 1386MB | 1.2% | **0.0MB** |
| lodka against the best other | 1.8× less | 3% less | 3.3× more | the same |

## How it's measured

- Every VM gets 4 CPUs and 8 GiB in its own settings. The script starts each VM, measures it and
  stops it, so one runs at a time; the rounds take the VMs in turn, each round starting with the
  next one. A number is the median of 3 rounds, each the median of its own runs.
- Colima ran in a profile of its own, made for the bench with the default profile's settings
  (`vz`, virtiofs, Rosetta, 4 CPUs, 8 GiB) and no containers: the default one held six, which
  took memory even paused. Its rounds were taken after the others', on their own.
- The folders: kubernetes at a fixed commit (32 thousand files) and an npm project of 489
  packages, in a folder of the Mac that the container mounts at the same path. Each VM keeps its
  own git index of kubernetes, so that none rewrites another's.
- `git status`: 10 runs in kubernetes after a first one. *First `git status`* is that first one,
  the first look at the folder after the VM started.
- `find`: `find . -type f | wc -l` in kubernetes, 10 runs.
- `npm ci`: from the lock file and a local npm cache, offline, 5 runs, `node_modules` removed
  before each; in the Mac's folder, then on the container's own disk.
- Mac edit: a file in the folder changed on the Mac 5 times, and how soon a loop in the container
  sees its new size: by inotify (`fs.watch`), and by `stat` in a busy loop. Colima delivers no
  inotify events for changes made on the Mac (its `--mount-inotify` is off by default); its `stat`
  sees them after about 1 s.
- Live reload: three dev servers, one at a time, each in a container with its project in the
  Mac's folder and its port on the Mac's localhost: FastAPI under `uvicorn --reload` (watchfiles),
  vite, and `inotifywait` feeding a small node server that reads the files only when an event
  comes. The project holds FastAPI's own repository (3 300 files), which the API imports. Each
  kind of edit is made on the Mac 200 times, the next 0.1 s after the one before is served: a file
  written in place at the same size, saved by a temp file renamed over it, truncated and
  rewritten, a file made and then removed, a file nine folders down, five saves in a row, and
  `git checkout` between two tags 216 files apart; then five saves, each after the three servers
  sat a minute with no edit and no request. The time runs from the edit's last call returning on
  the Mac to the first answer with the new code, as median / worst; an edit not served in 10 s
  (30 s for a checkout) is missed. Most of uvicorn's time is its own: it starts Python again,
  which imports FastAPI from source.
- `docker run`: `docker run --rm` of the bench image running `true`, 10 runs, timed on the Mac.
- 1 GiB written: `dd if=/dev/zero bs=1M count=1024 conv=fsync` on the container's disk, 3 runs.
- `docker build`: `--no-cache` of a small TypeScript app, `npm ci` with the npm cache from the
  build context, then webpack, offline; 3 runs, timed on the Mac. The image and the build cache
  are removed after.
- Start: from the VM's start command until `docker info` answers. Stop: the VM's stop command.
- Idle: the VM started with no containers, and its processes on the Mac (the app's and the
  Virtualization.framework ones) read every 5 s from 10 s after Docker answers to 5 min later.
  Memory is their `phys_footprint` at 10 s and at 5 min, what Activity Monitor shows; CPU is the
  CPU time of every process seen over the 5 min, as a share of one core; disk writes are theirs
  over the 5 min. No VM's processes came or went in that time. The median of 3 runs. Right after
  a round's heavy writes, lodka's start takes about 170MB more for the guest's buffer cache: the
  start replays the data disk's journal, and what it reads stays cached.
- Times in a container come from a small node timer (`process.hrtime` around `spawnSync`); what
  goes through Docker's socket is timed on the Mac.
- No pull or network speed: they depend on the internet more than on the VM.

## Versions

| | Version | Docker | Kernel | The Mac's folders |
|---|---|---|---|---|
| lodka | 0.1.0, main at afd98ac | 29.9.3 | 6.18.65 | virtio-fs, lodka's own server |
| [OrbStack](https://orbstack.dev) | 2.2.3 | 29.4.0 | 7.0.14-orbstack | virtiofs |
| [Colima](https://github.com/abiosoft/colima) | 0.10.3, `vz` | 29.5.2 | 6.8.0 (Ubuntu) | virtiofs of Virtualization.framework |
| [Docker Desktop](https://www.docker.com/products/docker-desktop/) | 4.93.0 | 29.8.1 | 7.0.14-linuxkit | VirtioFS of Virtualization.framework |

Measured on a MacBook Pro 13" with an Apple M2 (4 performance and 4 efficiency cores) and 24 GB,
macOS 27.0.1, on 2026-11-30, with the docker 29.8.0 client. The Mac itself ran node 26 and npm 11.

Live reload was measured later on the same Mac, lodka on 2026-12-15 and the others on 2026-12-16,
with macOS 27.2.1 and the docker 29.8.0 client:

| | Version | Docker | Kernel |
|---|---|---|---|
| lodka | 0.4.0, main at ff59b84 | 29.9.3 | 6.18.65 |
| [OrbStack](https://orbstack.dev) | 2.2.5 | 29.8.2 | 7.2.12-orbstack |
| [Colima](https://github.com/abiosoft/colima) | 0.10.3, `vz` | 29.5.2 | 6.8.0 (Ubuntu) |
| [Docker Desktop](https://www.docker.com/products/docker-desktop/) | 4.102.0 | 29.10.1 | 7.0.14-linuxkit |
| [Kiri](https://github.com/libracoder/kiri) | 0.3.2 | 27.5.1 | 6.18-kiri |

Rerun it with `scripts/bench.py setup` once, in lodka or, with `--vm`, in another VM that reaches
the internet (here OrbStack: TLS from lodka's VM failed on this Mac). Then stop every VM and run
`scripts/bench.py run`, `scripts/bench.py idle` and `scripts/bench.py reload`;
`scripts/bench.py table` prints these tables. Kiri, which the script doesn't start, was measured
by its Docker context, `scripts/bench.py reload --docker kiri`, and is `docker:kiri` there. The raw
numbers are in [results/](../results).
