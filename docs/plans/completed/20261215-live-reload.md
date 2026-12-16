# Live reload of the Mac's edits, tested with real dev servers

Done: 2026-12-15

bench.py times a Mac edit seen by a tiny watcher (inotify and `stat`, 12–13 ms), and compat's F5–F7 take single events from other VMs' bug reports. Neither runs what a person runs: a dev server in a container, its code in a folder of the Mac, edited there by an editor or git, and expected to serve the new code at once, every time. Other Docker VMs lost such events or delivered them late for years. Done when real dev servers on M2 show, for each way an edit is made, how soon the new code answers and how many of 200 edits in a row are missed; the speed is a bench.py command any Docker VM can be put through, the lost events are compat cases, and what lodka misses or serves late is fixed here with numbers before and after.

## Decisions

- Three dev servers, one at a time, each in a container with the project mounted from the Mac at its own path and its port on the Mac's localhost: FastAPI under `uvicorn --reload` (watchfiles), vite, and `inotifywait -m -r` feeding a small node server, which polls nothing and is the baseline. Each answers with the code as it last loaded it (uvicorn what it imported, vite its transformed modules, the baseline the files read at its last event), so an answer changes only once the server heard of the edit and read the new file. vite with its watcher off serves no edit, checked on the Mac.
- The project holds FastAPI's own repository: the API imports it, all three watch its 3 300 files, and `git checkout` between 0.163.0 and 0.168.1 changes 216 of them at once. A stale file among them breaks the import.
- The edits: a file written in place at the same size, saved by a temp file renamed over it, truncated and rewritten at another size, a file made and then removed, a file nine folders down, five saves in a row, the checkout, and five saves, each after the servers sat a minute with no edit and no request. 200 of each but the last, each made 0.1 s after the one before is served.
- An edit's time runs from its last call returning on the Mac to the first answer with the new code, asked for in a loop. One not served in 10 s (30 s for a checkout) is missed; after each kind's last edit the server must still answer with it a second later.
- The same script on Linux itself (Ubuntu 26.04 on x86-64, Docker 29.1.3, the edits made on the machine the containers run on) is the control: what it misses there is the dev server's own. With no pause between edits vite missed two saves of five there, as on lodka: chokidar, its watcher, drops a file's change that comes within 50 ms of its last. Hence the 0.1 s.
- Python writes no bytecode files in the container (`PYTHONDONTWRITEBYTECODE`, as Docker's Python images are often built): Python takes a source saved twice in one second at one size for the first save's bytecode, on any file system. uvicorn on the Mac itself, no VM, missed a third of such saves with bytecode on and none with it off.
- One module, `scripts/livereload.py`, holds the project, the servers and the edits; `bench.py reload` times them in each VM, or with `--docker CONTEXT` in a Docker that already runs, any product's; compat's F19–F23 and L6 count what lodka misses. Results go to `results/reload-<machine>.json`, apart from the rounds': the two are measured at different times.
- A running container keeps lodka's VM awake (`crates/lodka-guest/src/idle.rs`), so a dev server never meets a slept VM: L6 checks that with `sleep = 5s`.

## What the others' users reported

Each link opened and its title read on 2026-12-15.

- No event for a plain edit: Colima [#261](https://github.com/abiosoft/colima/issues/261) (143 comments), [#1341](https://github.com/abiosoft/colima/issues/1341), Lima [#615](https://github.com/lima-vm/lima/issues/615), OrbStack [#58](https://github.com/orbstack/orbstack/issues/58), [#1176](https://github.com/orbstack/orbstack/issues/1176) (`uvicorn --reload`), [#2103](https://github.com/orbstack/orbstack/issues/2103), [#2561](https://github.com/orbstack/orbstack/issues/2561), Kiri [#310](https://github.com/libracoder/kiri/issues/310), Docker Desktop [#681](https://github.com/docker/for-mac/issues/681), [#2216](https://github.com/docker/for-mac/issues/2216); the wrong event, Colima [#1244](https://github.com/abiosoft/colima/issues/1244).
- A save by rename: Kiri [#1073](https://github.com/libracoder/kiri/issues/1073), [#399](https://github.com/libracoder/kiri/issues/399), OrbStack [#2033](https://github.com/orbstack/orbstack/issues/2033), Docker [#15793](https://github.com/moby/moby/issues/15793).
- A file truncated and rewritten, read at its old size: OrbStack [#2823](https://github.com/orbstack/orbstack/issues/2823), Docker Desktop [#7501](https://github.com/docker/for-mac/issues/7501), [#4999](https://github.com/docker/for-mac/issues/4999).
- A file removed: Docker Desktop [#7246](https://github.com/docker/for-mac/issues/7246). A folder's place: Colima [#1666](https://github.com/abiosoft/colima/issues/1666).
- `git checkout`: Docker Desktop [#6219](https://github.com/docker/for-mac/issues/6219).
- Events that stop after a while: Docker Desktop [#2417](https://github.com/docker/for-mac/issues/2417), OrbStack [#1287](https://github.com/orbstack/orbstack/issues/1287), Lima [#4894](https://github.com/lima-vm/lima/issues/4894).
- Late: OrbStack [#1974](https://github.com/orbstack/orbstack/issues/1974), vite on Colima [#14004](https://github.com/vitejs/vite/issues/14004).

## Tasks

- [x] 1. `scripts/livereload.py`: the project, the servers, the edits; tried against uvicorn and vite on the Mac itself.
- [x] 2. `bench.py reload`, `--docker`, its results file and tables.
- [x] 3. compat's F19–F23 and L6.
- [x] 4. On M2 with main's CI build: 200 edits of each kind for each server; the compat cases.
- [x] 5. What lodka misses or serves late: the cause, the fix, before and after.
- [x] 6. docs/benchmarks.md.

## Checks

- `make check`, `make test`; ruff on the scripts.
- On M2, lodka in folders of its own under `/private/tmp`: `bench.py setup` and `bench.py reload --vms lodka`; `compat.py run --cases 'F19,F2?,L6'`.

## Result

- lodka (CI build of main at ff59b84) on M2: none of 1 605 edits missed by any of the three servers, 200 of each kind and 5 after a minute idle, and none of 1 601 in a first run. Medians: uvicorn 774–780 ms (a checkout 707), vite 18–22 ms (a file removed 122, a checkout 47), `inotifywait` 12–16 ms. The numbers are in `docs/benchmarks.md` and `results/reload-mac-pro-m2.json`.
- compat's F19–F23 and L6 pass with 200 saves of each kind, in 37 min. L6: with `sleep = 5s` and uvicorn running the VM stayed awake for the minute watched, and the save after it was served.
- uvicorn's time is its own: the same save made inside the container, the project on its disk, takes 733 ms (10 saves), and `import main` takes 310 ms from the Mac's folder and from the container's disk alike.
- Linux itself (the control) missed none of 200 of each kind: uvicorn 1 114–1 164 ms on that slower machine, vite 5–8 ms (a file removed 106, a checkout 88), `inotifywait` 1–3 ms.
- Nothing of lodka's was found to fix. One thing is slow and is macOS's: FSEvents tells a watcher that heard nothing for 15 s of the next change late. With no VM, a save after 30 s of quiet was told a median 265 ms and at worst 1.5 s after it on M2, against 11 ms for saves in a row; with the whole home watched, as lodka's default share does, 5 of 12 such saves came 0.5–1.5 s late on M2 and none of 12 on a Mac in use, whose home other programs keep writing to. In lodka it shows as the worst after sitting idle (`inotifywait` 19 ms median, 1 013 ms worst). In a probe with no VM on another Mac, a watcher that called `FSEventStreamFlushSync` every 5 s was told in 11 ms after every one of 12 pauses; lodka's code is left as it is.
- `bench.py reload --docker lodka` ran against a started lodka with 3 edits of each kind.
- The other VMs, measured on M2 a day later with the same saves: OrbStack 2.2.5, Docker Desktop 4.102.0 and Kiri 0.3.2 missed none either, and vite serves a save in 20–24 ms in them against lodka's 22; a `git checkout` reaches vite in 47 ms in lodka and in 107 ms in OrbStack. Colima 0.10.3 served none of ten saves and was tried no further: it delivers no inotify events from the Mac by default.
- Not checked: the Mac's own sleep, a checkout of thousands of files.
