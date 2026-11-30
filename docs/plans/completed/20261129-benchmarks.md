Done: 2026-11-30

# Benchmarks against the other Docker VMs

lodka measured against OrbStack, Colima and Docker Desktop on one Mac, by a script anyone can run on theirs, with the numbers in the readme and in `docs/benchmarks.md`. Done when `scripts/bench.py` makes the data, runs interleaved rounds and idle runs of the four VMs one at a time and keeps the raw numbers in `results/`, the readme shows at a glance how much faster or slower lodka is, and the readme follows the style of the author's other projects.

## Decisions

- One VM runs at a time: the script starts each, measures it and stops it, and the rounds take the VMs in turn, each round starting with the next VM. Each VM has 4 CPUs and 8 GiB, set in its own settings beforehand.
- The data: kubernetes at a fixed commit (32 thousand files) and an npm project of 489 packages with its cache, in a `.noindex` folder that Spotlight skips. Containers mount it at the same path, and each VM keeps its own git index of kubernetes, so that none rewrites another's.
- Every VM runs the same image, node 22 on Alpine with git, built once and loaded into each from a tarball. Times inside a container come from a small node timer; what goes through Docker's socket (a container's start, a build) is timed on the Mac.
- No pull or network speed: they depend on the internet. The build runs offline: `npm ci` from the lock file with the npm cache bind-mounted from the build context, then webpack. Its image and build cache are removed after each round, so the VMs' disks don't grow from round to round; the script stops when the Mac has less than 4 GiB free.
- Idle: the VM's processes on the Mac (the app's, and the Virtualization.framework ones it started), their `phys_footprint`, CPU time and disk writes from `proc_pid_rusage`, 10 s after Docker answers and 5 min later.
- A VM's own running containers (Colima's here) are paused while it is measured, with `--pause`.
- The script is Python with the standard library only, run through `uv run --script` as the author's other benchmark scripts are. It keeps every run in `results/bench-<machine>.json` as it comes, continues where it stopped, starts a VM over when its version changes, and prints the tables from that file.
- The readme's Speed section has one table of the main numbers with a row of lodka against the best of the others; `docs/benchmarks.md` has every measure, the method and the versions.

## Tasks

- [x] 1. `scripts/bench.py`: `setup`, `run`, `idle`, `mac`, `clean`, `table`.
- [x] 2. On the test Mac: lodka from main, OrbStack, Colima and Docker Desktop, 3 rounds and 3 idle runs each.
- [x] 3. The readme in the author's style, with the Speed section; `docs/benchmarks.md`; the raw numbers in `results/`.

## Result

- `docs/benchmarks.md` and the readme's Speed section have the numbers: 3 rounds and 3 idle runs of each VM on the test Mac (M2), lodka from main at afd98ac; the raw numbers are in `results/bench-mac-pro-m2.json`.
- lodka is the fastest on the Mac's folders (`git status` 5.2× faster than OrbStack, the first `git status` after a start 8.1×, `find` 4.3×), in `docker build` (6%) and at stopping (29%); idle it takes the least memory, 536MB against OrbStack's 542MB.
- It is behind OrbStack in `npm ci` (17% in the folder, 19% in a container), the start (33%) and idle CPU (1.0% of a core against 0.3%); behind Docker Desktop and Colima in `docker run --rm` (41%); behind Colima in 1 GiB written with fsync (1.2 s against 0.9 s).
- Against the first run (2026-11-29, main with #12 and #13, the same code): the same within a few percent, but 1 GiB with fsync took 1.2–1.6 s instead of 2.1–2.6 s for lodka, OrbStack and Docker Desktop, and OrbStack's build 7.8 s instead of 9.2 s. The Mac's disk was then nearly full after the first attempt filled it.
- lodka's first idle run after the rounds took 715MB, as the 684 MiB of the first run. The data disk isn't unmounted cleanly at a stop: every start logs `EXT4-fs (vdb): recovery complete`, likely because `/var/lib/docker` is a second mount of it under `/var/lib` and the umount fails. After a round the replay reads about 170MB of journal, which stays as `Buffers` in the guest; the idle trim doesn't take it.
- The bench's setup ran in OrbStack: TLS connections from lodka's VM on the test Mac failed, plain HTTP worked. `mac` needs node and npm on the Mac.
