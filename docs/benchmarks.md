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
and the saves never served. lodka alone so far: 0.4.0, main at ff59b84, on 2026-12-15 with
macOS 27.2.1.

### FastAPI under `uvicorn --reload`

| | lodka |
|---|---:|
| Written in place | 778ms / 790ms |
| Saved by rename | 775ms / 798ms |
| Truncated and rewritten | 777ms / 794ms |
| A new file | 775ms / 796ms |
| A file removed | 774ms / 791ms |
| In a folder nine deep | 774ms / 792ms |
| Five saves in a row | 780ms / 792ms |
| `git checkout` of 216 files | 707ms / 743ms |
| After sitting idle | 797ms / 1705ms |
| Reloads missed | 0 of 1605 |

### vite

| | lodka |
|---|---:|
| Written in place | 22ms / 30ms |
| Saved by rename | 21ms / 35ms |
| Truncated and rewritten | 21ms / 34ms |
| A new file | 22ms / 29ms |
| A file removed | 122ms / 127ms |
| In a folder nine deep | 18ms / 36ms |
| Five saves in a row | 19ms / 24ms |
| `git checkout` of 216 files | 47ms / 70ms |
| After sitting idle | 32ms / 1017ms |
| Reloads missed | 0 of 1605 |

### `inotifywait`

| | lodka |
|---|---:|
| Written in place | 14ms / 20ms |
| Saved by rename | 14ms / 80ms |
| Truncated and rewritten | 14ms / 70ms |
| A new file | 15ms / 26ms |
| A file removed | 16ms / 19ms |
| In a folder nine deep | 15ms / 25ms |
| Five saves in a row | 12ms / 22ms |
| `git checkout` of 216 files | 1ms / 1ms |
| After sitting idle | 19ms / 1013ms |
| Reloads missed | 0 of 1605 |

The worst after sitting idle is FSEvents' own: macOS tells a watcher that heard nothing for 15 s
of the next change late. On this Mac with no VM, a save after 30 s of quiet was told a median
265 ms and at worst 1.5 s after it, and 11 ms after it when saves follow one another.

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

Rerun it with `scripts/bench.py setup` once, in lodka or, with `--vm`, in another VM that reaches
the internet (here OrbStack: TLS from lodka's VM failed on this Mac). Then stop every VM and run
`scripts/bench.py run`, `scripts/bench.py idle` and `scripts/bench.py reload`;
`scripts/bench.py table` prints these tables. The raw numbers are in [results/](../results).
