## v0.5.0 – 2026-12-18

### Features

- Added a terminal UI: `lodka` with no command opens your containers with their logs, environment and processes, compose projects to start, stop or delete whole, images with their layers, volumes, and what fills the VM's disk (#68, #70, #71, #72, #73)
- Added `host.docker.internal` in containers and builds: it reaches servers on the Mac's localhost, as on Docker Desktop (#51)
- Added UDP ports: a UDP port a container publishes answers on the Mac's localhost (#52)
- Added the Mac's SSH agent in containers, where Docker Desktop puts it, so private git clones and devcontainers work without copying keys (#53)
- Added Swarm services, WireGuard in containers, and NFS and SMB volumes (#66)
- Added the Mac's system proxy, with its bypass list, for Docker's pulls, pushes and builds (#67)

### Fixes

- Fixed registry mirrors, insecure registries and the Mac's root certificates being lost after a stop or a sleep (#50)
- Fixed ports on the Mac's own network address, and Docker's socket for non-root users in containers (#56)
- Fixed pulls failing after moving from Docker Desktop, whose sign-in helper is gone, and compose and buildx from Homebrew not being found (#55)
- Fixed containers' clocks lagging up to 30 s behind after the Mac wakes, and a VM asleep through `brew upgrade` failing to wake (#58)
- Fixed `docker exec` making world-writable files and folders since Docker 29.6 (#65)

### Improvements

- Improved writes of many files into the Mac's folders: a big tarball unpacks 12% faster, a big git clone 7% (#63)
- The VM's disk is kept out of Time Machine, as Docker Desktop's is (#56)

**Full Changelog**: https://github.com/vladkens/lodka/compare/v0.4.0...v0.5.0

---

## v0.4.0 – 2026-12-12

### Features

- Added the VM's sleep: after a minute with nothing running it takes a few MB on the Mac, and the next `docker` command, `lodka ssh` or `lodka start` wakes it in about a second; `sleep = 5m` or `sleep = off` in `lodka.conf` sets it, and `lodka status` shows it asleep (#43)

### Fixes

- Fixed space Docker freed just before `lodka stop` staying in the VM's disk image on the Mac (#45)
- Fixed `su -`, `runuser -l` and programs run by another name, such as busybox's, in amd64 containers under Rosetta (#46)
- Fixed `process_vm_readv` and `process_vm_writev` failing in containers, which py-spy and other profilers and debuggers use (#46)

### Improvements

- Improved `docker run`: a container starts about a quarter faster (#41)
- Improved the idle VM's memory on the Mac: a quarter to two fifths less after a few minutes (#42)
- Docker commands sent while the VM starts or wakes wait for Docker instead of failing (#43)

**Full Changelog**: https://github.com/vladkens/lodka/compare/v0.3.0...v0.4.0

---

## v0.3.0 – 2026-12-04

### Breaking Changes

- `docker run -p` fails when the Mac already uses the port, such as AirPlay Receiver on 5000 or a server of your own, and says so, as on Docker Desktop; before, the container took one of localhost's addresses beside it (#34)
- The Mac's `/tmp` and your `$TMPDIR` are shared read-write by default, as on Docker Desktop, also when `lodka.conf` was written by lodka 0.1 or 0.2; `share` lines still set exactly what is shared (#36, #37)

### Features

- `lodka ssh` opens in your current folder when the VM shares it, as `colima ssh` does, and the shell has `ll`, `la` and `l` (#35)

### Improvements

- `lodka.conf` keeps only what you set, by hand or with `lodka start --cpus/--memory/--disk`, so new defaults reach you; `lodka delete` also resets the sizes and says what the next start gets (#37)

### Fixes

- Fixed a published port answering about a second after `docker run -d` returned (#34)
- Fixed publishing a range of 1000 ports running the VM out of memory and killing dockerd (#34)
- Fixed `lodka stop` killing containers after 12 s whatever their stop timeout: dockerd gets up to 90 s, and only `lodka stop --force` cuts it short (#35)
- Fixed the VM running in UTC: it has the Mac's time zone (#35)
- Fixed mounting Docker's socket from the context's path into a container, as Testcontainers' Ryuk does (#35)
- Fixed `docker run -v` with a Mac path outside the shared folders mounting an empty folder: it fails and names `lodka.conf`'s `share` (#36)
- Fixed file watchers in containers missing a file the Mac's editor saves by renaming a new one over it, and a single-file mount going stale after such a save (#36)
- Fixed names that differ only in case, such as `echo > readme` beside `Readme` and a clone with both `Makefile` and `makefile` (#36)
- Fixed the VM's clock running up to half a second off the Mac's, which made `make` see files from the future (#38)

**Full Changelog**: https://github.com/vladkens/lodka/compare/v0.2.0...v0.3.0

---

## v0.2.0 – 2026-12-03

### Features

- Added amd64 images through the Mac's Rosetta: `docker run --platform linux/amd64` and multi-platform builds work, and `rosetta = false` in `lodka.conf` turns it off (#26)

### Improvements

- A new VM gets 2 CPUs and 4 GiB by default instead of all the Mac's CPUs and half its memory; a VM made before keeps its sizes (#20)
- `lodka help` is shorter: the commands a line each and the readme's link (#21)

### Fixes

- Fixed ports below 1024, such as `-p 80:80`, not reaching the Mac's localhost; they stay closed to the network (#25)
- Fixed forwarded ports dropping connections under load, such as 200 at once, and with `share = none` (#28, #30)
- Fixed shared folders on exFAT and FAT32 volumes, such as USB sticks, failing with "Not supported", and names with accents (`é`) made in a container on HFS+ (#29)
- Fixed a container running the VM out of memory or processes killing dockerd, and the other containers with it (#31)
- Fixed `lodka stop && lodka start` failing now and then with "another VM uses it", and the disk's journal replayed at each start (#24)
- Fixed `lodka start` failing after 64 starts within an hour (#32)
- Fixed amd64 emulators registered by `tonistiigi/binfmt` going away as soon as its container exits (#26)

**Full Changelog**: https://github.com/vladkens/lodka/compare/v0.1.1...v0.2.0

---

## v0.1.1 – 2026-11-30

### Improvements

- `lodka start` makes `lodka` Docker's current context, so `docker` talks to the VM right after the start in every shell, and warns when `DOCKER_HOST` or `DOCKER_CONTEXT` in the shell points elsewhere (#17)
- Colored output in a terminal (plain in a pipe or with `NO_COLOR`), `lodka status` as aligned fields with the uptime and the Docker context, and the help grouped by topic (#17)
- Docker's commands tried as lodka's, such as `lodka ps`, say to run them with `docker` (#17)

### Fixes

- Fixed ports published on 127.0.0.1 or ::1, such as `-p 127.0.0.1:5432:5432`, not reaching the Mac's localhost (#18)
- Fixed `lodka delete` saying the VM was deleted when there was none (#17)

**Full Changelog**: https://github.com/vladkens/lodka/compare/v0.1.0...v0.1.1

---

## v0.1.0 – 2026-11-30

### Features

- Added a Docker VM for Apple silicon Macs on its own VMM over Hypervisor.framework, with a small Linux guest: Docker answers within 1.5 s of `lodka start` (#2, #3)
- Added Docker's socket on the Mac and containers' ports on `localhost`, IPv4 and IPv6 (#4)
- Added the VM's network through macOS's shared network, with the MTU of the Mac's route, so pulls work behind a VPN too (#4, #15)
- Added `lodka start`, `stop`, `status`, `ssh` and `delete`, with the VM's CPUs, memory and disk size kept between starts (#5)
- Added your home in the VM at the same path, so `docker run -v "$PWD:/app"` works from any folder, with `~/Library` and the dot names in `~` hidden (#6, #11)
- Added `share` lines in `~/.config/lodka/lodka.conf` to share other folders, read-only ones (`:ro`) or nothing (`share = none`) (#11)
- Added fast Mac folders: edits on the Mac reach containers' inotify, and `git status` in a large repository is 5× faster than in OrbStack (#6, #13)
- Added Docker's data on a sparse disk that gives freed space back to the Mac (#3, #12)
- Added memory returning to the Mac: what the VM frees goes back at once, and its file cache once it is idle (#7)
- Added a `lodka` Docker context, so `docker context use lodka` works without `DOCKER_HOST` (#8)
- Added installation with Homebrew: `brew install vladkens/tap/lodka` (#9)

### Docs

- Added benchmarks against OrbStack, Colima and Docker Desktop: speed in the Mac's folders, builds, starts and idle memory (#14)

**Full Changelog**: https://github.com/vladkens/lodka/commits/v0.1.0
