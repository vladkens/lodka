# Benchmarks

How fast each Docker VM does a developer's everyday work on a Mac: commands in the Mac's folders from a container, big work written into them, live reload of the Mac's edits, containers and builds, the start and the stop, and what it costs idle. Every VM gets the same CPUs and memory, no containers of its own, and runs alone on one Mac, with the same images.

## The Mac's folders in a container

| | `git status` | First `git status` | `find` | `npm ci` | Mac edit, inotify | Mac edit, `stat` |
|---|---:|---:|---:|---:|---:|---:|
| lodka | **47ms** | **0.4s** | **44ms** | 1.34s | 13ms | 13ms |
| OrbStack | 243ms | 3.2s | 239ms | **1.19s** | 13ms | 13ms |
| Colima | 1069ms | 9.0s | 983ms | 2.43s | none | 992ms |
| Docker Desktop | 75ms | 0.5s | 47ms | 1.61s | **12ms** | **11ms** |
| Kiri | 739ms | 8.3s | 1676ms | 2.64s | 14ms | 13ms |
| The Mac itself | 139ms |  | 218ms | 1.00s |  |  |
| lodka against the best other | 1.6× faster | 31% faster | 5% faster | 13% slower | 8% slower | 18% slower |

## Big work in the Mac's folders

| | `git clone`, 195k files | Tarball unpacked, 79k files | `npm ci`, 90k files |
|---|---:|---:|---:|
| lodka | 37.3s | 12.0s | 19.7s |
| OrbStack | **32.9s** | **11.3s** | **17.7s** |
| Colima | 82.1s | 35.0s | 32.4s |
| Docker Desktop | 39.2s | 13.6s | 21.2s |
| Kiri | 77.9s | 33.7s | 34.5s |
| lodka against the best other | 13% slower | 6% slower | 11% slower |

## Live reload

Dev servers in containers, their code in a folder of the Mac and edited there: from a save to the first answer with the new code, median / worst of 200 saves of each kind (5 after sitting idle), and the saves never served.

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

Colima's servers answered and then served none of ten saves, so the test made no more: Colima delivers no inotify events for changes made on the Mac (its `--mount-inotify` is off by default).

The worst after sitting idle is FSEvents' own: macOS tells a watcher that heard nothing for 15 s of the next change late. On this Mac with no VM, a save after 30 s of quiet was told a median 265 ms and at worst 1.5 s after it, and 11 ms after it when saves follow one another. Five such saves are few to rank the VMs by: vite served three of lodka's five within 50 ms, and one of the fifteen in OrbStack, Docker Desktop and Kiri.

## Containers

| | `docker run` | `npm ci` | 1 GiB written, fsync | `docker build` |
|---|---:|---:|---:|---:|
| lodka | 146ms | 1.12s | 0.6s | **7.2s** |
| OrbStack | 217ms | **0.97s** | 0.9s | 7.8s |
| Colima | 138ms | 1.12s | 0.8s | 7.3s |
| Docker Desktop | 130ms | 1.04s | **0.4s** | 7.3s |
| Kiri | **48ms** | 1.10s | 0.7s | 7.3s |
| lodka against the best other | 3.1× slower | 14% slower | 1.6× slower | the same |

## The VM

| | Start | Stop |
|---|---:|---:|
| lodka | 0.7s | 1.6s |
| OrbStack | 0.8s | 2.5s |
| Colima | 9.0s | 2.8s |
| Docker Desktop | 2.0s | 11.4s |
| Kiri | **0.7s** | **0.7s** |
| lodka against the best other | the same | 2.4× slower |

## Idle

| | Memory at 10 s | Memory at 5 min | CPU | Disk writes |
|---|---:|---:|---:|---:|
| lodka | 422MB | **2MB** | **0.3%** | 1.0MB |
| OrbStack | 881MB | 472MB | 0.7% | 0.8MB |
| Colima | 1164MB | 1182MB | 1.2% | 5.6MB |
| Docker Desktop | 1192MB | 1177MB | 1.6% | **0.0MB** |
| Kiri | **366MB** | 14MB | **0.3%** | 0.1MB |
| lodka against the best other | 15% more | 7.0× less | the same | more |

lodka and Kiri put their VM to sleep after a minute with nothing running, and that is their memory at 5 min. The next table keeps one container running, so that every VM stays up.

## Idle with a container

| | Memory at 10 s | Memory at 5 min | CPU | Disk writes |
|---|---:|---:|---:|---:|
| lodka | 442MB | 404MB | 1.0% | 0.3MB |
| OrbStack | 934MB | 599MB | 1.1% | 0.8MB |
| Colima | 1150MB | 1176MB | 1.3% | 6.2MB |
| Docker Desktop | 1224MB | 1206MB | 1.6% | **0.0MB** |
| Kiri | **371MB** | **374MB** | **0.8%** | 0.1MB |
| lodka against the best other | 19% more | 8% more | 32% more | more |

Asleep, lodka is woken by the next `docker` command: the `docker run --rm` that woke it took 0.71 s, 0.71 s and 0.92 s in three tries, and the one after it 0.16 s.

## Spread

A measure's rounds lie within 10% of each other, but for:

- The Mac's folders in a container, lodka, Mac edit, inotify: 15%
- The Mac's folders in a container, lodka, Mac edit, `stat`: 15%
- The Mac's folders in a container, OrbStack, First `git status`: 65%
- The Mac's folders in a container, Docker Desktop, First `git status`: 23%
- The Mac's folders in a container, Kiri, First `git status`: 24%
- The Mac's folders in a container, Kiri, Mac edit, `stat`: 15%
- Big work in the Mac's folders, OrbStack, Tarball unpacked, 79k files: 12%
- Big work in the Mac's folders, Kiri, Tarball unpacked, 79k files: 11%
- Containers, lodka, 1 GiB written, fsync: 93%
- Containers, OrbStack, 1 GiB written, fsync: 45%
- Containers, Colima, 1 GiB written, fsync: 55%
- Containers, Docker Desktop, 1 GiB written, fsync: 26%
- Containers, Kiri, `docker run`: 11%
- Containers, Kiri, 1 GiB written, fsync: 82%
- Containers, Kiri, `docker build`: 18%
- The VM, lodka, Start: 20%
- Idle, lodka, Disk writes: 101%
- Idle, Colima, Disk writes: 81%
- Idle with a container, lodka, Disk writes: 14%
- Idle with a container, OrbStack, Disk writes: 23%
- Idle with a container, Colima, Disk writes: 12%
- Idle with a container, Kiri, Disk writes: 25%

## How it's measured

- Every VM gets 4 CPUs and 8 GiB in its own settings. The script starts each VM, measures it and stops it, so one runs at a time; the rounds take the VMs in turn, each round starting with the next one. A number is the median of 3 rounds, each the median of its own runs. *Spread* is the gap between a measure's highest and lowest round, as a share of its median.
- OrbStack, Colima, Docker Desktop and Kiri are the versions Homebrew had on 2026-12-15, on their defaults but for the CPUs and memory: Colima on `vz` with virtiofs, Rosetta and `--mount-inotify` off; Docker Desktop on Docker VMM, chosen in its settings, with VirtioFS; Kiri's engine without `kiri setup`, reached at its socket. Docker Desktop found an update during the run and unpacked it at each start, so its third round and its idle runs were taken with its download of updates off; its live reload run was not. OrbStack's app, which `orbctl stop` leaves running, was quit before each idle run: after a day of running it took 7% of a core by itself.
- The folders: kubernetes at a fixed commit (32 thousand files) and an npm project of 489 packages, in a folder of the Mac that the container mounts at the same path. Each VM keeps its own git index of kubernetes, so that none rewrites another's.
- `git status`: 10 runs in kubernetes after a first one. *First `git status`* is that first one, the first look at the folder after the VM started.
- `find`: `find . -type f | wc -l` in kubernetes, 10 runs.
- `npm ci`: from the lock file and a local npm cache, offline, 5 runs, `node_modules` removed before each; in the Mac's folder, then on the container's own disk.
- Mac edit: a file in the folder changed on the Mac 5 times, and how soon a loop in the container sees its new size: by inotify (`fs.watch`), and by `stat` in a busy loop. Colima delivers no inotify events for changes made on the Mac (its `--mount-inotify` is off by default); its `stat` sees them after about 1 s.
- Big work: written into the Mac's folder from a Docker volume on the VM's own disk, in node 24's Debian image, once a round each: `git clone` of llvm-project at a fixed commit from a bare repository (195 thousand files, 3.3 GB), boost 1.87's tarball unpacked (79 thousand files, 1.0 GB), and `npm ci` of gutenberg at a fixed commit from its npm cache, offline, with no install scripts (90 thousand files in `node_modules`).
- Live reload: three dev servers, one at a time, each in a container with its project in the Mac's folder and its port on the Mac's localhost: FastAPI under `uvicorn --reload` (watchfiles), vite, and `inotifywait` feeding a small node server that reads the files only when an event comes. The project holds FastAPI's own repository (3 300 files), which the API imports. Each kind of edit is made on the Mac 200 times, the next 0.1 s after the one before is served: a file written in place at the same size, saved by a temp file renamed over it, truncated and rewritten, a file made and then removed, a file nine folders down, five saves in a row, and `git checkout` between two tags 216 files apart; then five saves, each after the three servers sat a minute with no edit and no request. The time runs from the edit's last call returning on the Mac to the first answer with the new code, as median / worst; an edit not served in 10 s (30 s for a checkout) is missed. Most of uvicorn's time is its own: it starts Python again, which imports FastAPI from source.
- `docker run`: `docker run --rm` of the bench image running `true`, 10 runs, timed on the Mac.
- 1 GiB written: `dd if=/dev/zero bs=1M count=1024 conv=fsync` on the container's disk, 3 runs.
- `docker build`: `--no-cache` of a small TypeScript app, `npm ci` with the npm cache from the build context, then webpack; 3 runs, timed on the Mac. The image and the build cache are removed after.
- Start: from the VM's start command until `docker info` answers. Stop: the VM's stop command.
- Idle: the VM started with no containers, and its processes on the Mac (the app's and the Virtualization.framework ones) read every 5 s from 10 s after Docker answers to 5 min later. Memory is their `phys_footprint` at 10 s and at 5 min, what Activity Monitor shows; CPU is the CPU time of every process seen over the 5 min, as a share of one core; disk writes are theirs over the 5 min. The median of 3 runs. *Idle with a container* is the same with one container of the bench image that only sleeps.
- Times in a container come from a small node timer (`process.hrtime` around `spawnSync`); what goes through Docker's socket is timed on the Mac.
- No pull or network speed: they depend on the internet more than on the VM.

## Versions

| | Version | Docker | Kernel | The Mac's folders |
|---|---|---|---|---|
| lodka | 0.4.0, main at ff59b84 | 29.9.3 | 6.18.65 | virtio-fs, lodka's own server |
| [OrbStack](https://orbstack.dev) | 2.2.5 | 29.8.2 | 7.2.12-orbstack | virtiofs |
| [Colima](https://github.com/abiosoft/colima) | 0.10.3, `vz`, Lima 2.3.1 | 29.5.2 | 6.8.0 (Ubuntu) | virtiofs of Virtualization.framework |
| [Docker Desktop](https://www.docker.com/products/docker-desktop/) | 4.102.0, Docker VMM | 29.10.1 | 7.0.14-linuxkit | VirtioFS |
| [Kiri](https://github.com/libracoder/kiri) | 0.3.2 | 27.5.1, as its own engine says | 6.18-kiri | virtiofs |

Measured on a MacBook Pro 13" with an Apple M2 (4 performance and 4 efficiency cores) and 24 GB, macOS 27.2.1, on 2026-12-15 and 16, with the docker 29.8.0 client. The Mac itself ran node 26 and npm 11.

Rerun it with `scripts/bench.py setup` once, in a VM that reaches the internet. Then stop every VM and run `scripts/bench.py run`, `scripts/bench.py idle`, `scripts/bench.py idle --box` and `scripts/bench.py reload`; `scripts/bench.py table` prints these tables. The raw numbers are in [results/](../results).
