Done: 2026-12-15

# lodka delete deletes lodka.conf

`lodka delete` deletes the VM's disk and drops only the sizes from `lodka.conf` (#37), where the person said on 2026-12-04 to delete the config too: «наверное лучше удалять конфиг тоже». #37's agent kept the shares, Rosetta and sleep lines as being about the Mac, not the VM, which was the agent's choice against his word. Done when `lodka delete` deletes `lodka.conf` whole, keeping its lock and confirmation, and the readme, `lodka help`, the question and the tests say so.

## Decisions

- The person (2026-12-04): `lodka delete` deletes lodka.conf, not only its sizes.
- Kept from #37: the confirmation (a question on a terminal, `--force` otherwise), the VM stopped first, the disk's lock taken before anything goes, lodka.conf gone while the disk is there so a VM that starts now finds the disk locked, and lodka.conf put back, byte for byte, when the key or the disk can't be removed. `lodka delete` with no VM deletes lodka.conf too, and then says what the next start gets.
- daemon.json stays (agent's choice): it is dockerd's settings in Docker's own format, often copied from Docker Desktop, Colima or OrbStack, about the person's network (mirrors, registries, proxies, DNS), not about the VM, as `~/.docker/config.json` and `~/.docker/certs.d` are, which `lodka delete` never touched. `lodka delete` says it kept it, with its path, so `rm` is one step away.
- The config folder stays, as the data folder does: it may hold daemon.json or the person's own files.

## Tasks

- [x] 1. `lodka delete`: lodka.conf deleted under the disk's lock, put back if the disk stays; daemon.json kept and named; unit test.
- [x] 2. The question, `lodka help`, the readme, how-it-works.
- [x] 3. On M2: the checks below.

## Checks

- `make check`, `make test`.
- On M2 with folders under `/private/tmp`: a lodka.conf with sizes, a share and `sleep`, and a daemon.json; `lodka start`, `lodka delete` without a terminal (refused), `lodka delete` answered `n` (nothing deleted), `lodka delete --force` while the VM runs (stopped, disk, key and lodka.conf gone, daemon.json kept and named); the next start's sizes; `lodka delete --force` with no VM and no lodka.conf.

## Result

On M2 (macOS 27.2.1), this branch's lodka with main's guest (984463c), folders under `/private/tmp/lodka-delete-config`: a lodka.conf with `cpus = 3`, `memory = 3`, `sleep = 5m`, `share = ~` and a comment, and a daemon.json with an insecure registry. The VM ran with 3 CPUs (`nproc` in a container and in `lodka ssh`) and the registry in `docker info`. `lodka delete` with no terminal refused with its `--force` hint; on a terminal (expect) answered `n` it said `Nothing deleted` and left every file. `lodka delete --force` and the question answered `y`, each with the VM running: stopped it in 1.3–1.4 s, said `Deleted the VM's disk`, `Deleted …/lodka.conf`, `Kept dockerd's settings, …/daemon.json` and `The next start: 2 CPUs, 4 GiB memory, 64 GiB disk`, and left only daemon.json, byte for byte. The next start ran with 2 CPUs and 4 GiB, and the registry from daemon.json still in `docker info`. With no disk and no lodka.conf, `lodka delete --force` said `No VM to delete` and made no lodka.conf. The unit test puts lodka.conf back as it was when the disk can't be removed.
