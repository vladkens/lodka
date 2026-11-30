# Benchmarks

How fast each Docker VM does a developer's everyday work on a Mac: commands in the Mac's folders
from a container, containers and builds, the start and the stop, and what it costs idle. Every VM
gets the same CPUs and memory and runs alone on one Mac, with the same image.

## The Mac's folders in a container

| | `git status` | First `git status` | `find` | `npm ci` | Mac edit, inotify | Mac edit, `stat` |
|---|---:|---:|---:|---:|---:|---:|
| lodka | **47ms** | **0.4s** | **58ms** | 1.44s | **13ms** | 13ms |
| OrbStack | 241ms | 3.2s | 248ms | **1.23s** | 14ms | **11ms** |
| Colima | 1098ms | 8.9s | 1025ms | 2.49s | none | 996ms |
| Docker Desktop | 882ms | 7.3s | 1134ms | 2.92s | 15ms | 12ms |
| The Mac itself | 143ms |  | 221ms | 1.00s |  |  |
| lodka against the best other | 5.2× faster | 8.1× faster | 4.3× faster | 17% slower | 7% faster | 18% slower |

## Containers

| | `docker run` | `npm ci` | 1 GiB written, fsync | `docker build` |
|---|---:|---:|---:|---:|
| lodka | 213ms | 1.17s | 1.2s | **7.4s** |
| OrbStack | 227ms | **0.98s** | 1.6s | 7.8s |
| Colima | 155ms | 1.18s | **0.9s** | 8.0s |
| Docker Desktop | **150ms** | 1.32s | 1.5s | 9.1s |
| lodka against the best other | 41% slower | 19% slower | 32% slower | 6% faster |

## The VM

| | Start | Stop |
|---|---:|---:|
| lodka | 1.4s | **1.3s** |
| OrbStack | **1.1s** | 1.9s |
| Colima | 13.0s | 12.6s |
| Docker Desktop | 3.1s | 11.3s |
| lodka against the best other | 33% slower | 29% faster |

## Idle

| | Memory at 10 s | Memory at 5 min | CPU | Disk writes |
|---|---:|---:|---:|---:|
| lodka | **534MB** | **536MB** | 1.0% | **0.0MB** |
| OrbStack | 940MB | 542MB | **0.3%** | 0.7MB |
| Colima | 1759MB | 1763MB | 1.4% | 7.1MB |
| Docker Desktop | 1395MB | 1391MB | 1.2% | **0.0MB** |
| lodka against the best other | 1.8× less | the same | 3.1× more | the same |

## How it's measured

- Every VM gets 4 CPUs and 8 GiB in its own settings. The script starts each VM, measures it and
  stops it, so one runs at a time; the rounds take the VMs in turn, each round starting with the
  next one. A number is the median of 3 rounds, each the median of its own runs.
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
  inotify events for changes made on the Mac; its `stat` sees them after about 1 s.
- `docker run`: `docker run --rm` of the bench image running `true`, 10 runs, timed on the Mac.
- 1 GiB written: `dd if=/dev/zero bs=1M count=1024 conv=fsync` on the container's disk, 3 runs.
- `docker build`: `--no-cache` of a small TypeScript app, `npm ci` with the npm cache from the
  build context, then webpack, offline; 3 runs, timed on the Mac. The image and the build cache
  are removed after.
- Start: from the VM's start command until `docker info` answers. Stop: the VM's stop command.
- Idle: the VM started with no containers (Colima's own six paused), and its processes on the Mac
  read 10 s after Docker answers and 5 min later. Memory is their `phys_footprint`, what Activity
  Monitor shows; CPU is their CPU time over the 5 min, as a share of one core; disk writes are
  theirs over the 5 min. The median of 3 runs. lodka's first run, its first start after the
  rounds, took 715MB: the start replays the data disk's journal, and the 170MB it reads stay
  cached.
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

Rerun it with `scripts/bench.py setup` once, then `scripts/bench.py run` and
`scripts/bench.py idle`; `scripts/bench.py table` prints these tables. The raw numbers are in
[results/](../results).
