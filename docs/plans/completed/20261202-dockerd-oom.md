Done: 2026-12-03

# dockerd out of memory

When a container ran the VM out of memory, the kernel's OOM killer could take dockerd: `scripts/compat.py` S10, a container that uses up the guest's PIDs, killed dockerd in every run, once leaving Docker's API down for the case's whole 3 minutes, and the containers went with it. dockerd ran at oom_score_adj 0, as every service PID 1 starts (`crates/lodka-guest/src/main.rs`, SERVICES), and the kernel kills the process with the most memory for its score: dockerd, the biggest at 0, or the shims, at containerd's 0 + 1. Docker's own systemd unit gives dockerd -500. Done when the guest's services get the scores Docker's packages give them, and a container that runs the guest out of memory or PIDs is killed while dockerd, containerd, sshd, udhcpc and lodka-guest stay and Docker's API keeps answering.

## Decisions

- The score is the kernel's `oom_score_adj`, from -1000 (never) to 1000; a process's children keep it. The kernel kills the process whose memory plus score × RAM / 1000 is highest: a process at 0 goes before one at -500 unless that one holds half the RAM more; at the same score the bigger goes first. PID 1 it never kills.
- dockerd -500, as Docker's `docker.service` (`OOMScoreAdjust=-500`). dockerd sets no score of its own (not by default since v20.10, the option gone in v25): the process manager does, here PID 1, between fork and exec.
- containerd keeps dockerd's -500. Docker's packages run it as a unit of its own at -999 (`containerd.service`); here dockerd starts it, gives it no score and writes its whole config. Running containerd as a service of its own would move its state and images; not for this. At the same score dockerd, the bigger, goes before it, as in Docker's packages. Shims take containerd's score + 1 (containerd's `AdjustOOMScore`).
- Containers get theirs from dockerd's spec: 0, or `--oom-score-adj`; `docker exec` takes the container's. BuildKit's RUN steps get none in the spec and keep dockerd's -500, as with Docker's packages.
- The cost, the same as with Docker on Linux: a build's RUN steps and docker-proxy share dockerd's -500, so out of memory every process at 0, any container or `lodka ssh` session, goes before them. In an 8 GiB VM with a 300 MB postgres container, a `make -j8` in a build with 900 MB compilers now costs postgres first, where at 0 a compiler, the biggest, went. Giving the steps 0 back would take dockerd's `DOCKER_BUILDKIT_RUNC_COMMAND`, a testing hook moby means to remove.
- docker-proxy keeps dockerd's -500, as with Docker's packages, and P10 stays as it was: 1000 published ports start 2000 proxies, 4.5 MB each (2 MB of it a transparent huge page), about 9 GB, so the 4 GiB VM runs out of memory and the kernel kills dockerd, the biggest at -500, its proxies dying with it. Keeping dockerd alive there was tried and is worse: proxies at 0, killed one at a time, each freed too little while dockerd started the next, and the VM crawled for over 20 minutes; at -100 in one cgroup with `memory.oom.group`, the kernel killed them all at once, but only after 30 s to 4 minutes at 1 MB free, and a bystander container first. dockerd's death frees it all at once, and lodka-guest starts it again in a second; the containers stop with it, as before. Lighter or fewer proxies are P10's fix, a PR of its own.
- udhcpc never (-1000): it is tiny, so killing it frees nothing, and a new one starts by taking eth0's address away (`deconfig`), the containers' network with it.
- sshd stays at 0 from PID 1: OpenSSH on Linux lowers its listener to -1000 itself and gives each session back the score it started with. Started at -1000, `lodka ssh` sessions would never be killed.
- lodka-guest is PID 1, which the kernel never kills; it needs no score.

## Tasks

- [x] 1. The scores in SERVICES, set between fork and exec; how-it-works; P10's proxy count in `scripts/compat.py` (busybox's pgrep has no `-c`).
- [x] 2. On M2: P10, S10 and M2 with v0.1.1, then the branch; each process's score; `docker run`, `lodka ssh`, `lodka stop`.

## Checks

- `make check`, `make test`.
- On M2, v0.1.1 then the branch: `scripts/compat.py run --cases P10,S10,M2`; in the guest, the score of lodka-guest, udhcpc, sshd, a `lodka ssh` session, dockerd, containerd, a shim, a container, a `docker exec`, a docker-proxy and a build step; `docker run`, `lodka ssh`, `lodka stop`.

## Result

On M2 (4 CPUs, 4 GiB), `scripts/compat.py run --cases P10,S10,M2`: with v0.1.1 S10 fails, dockerd died (the last kill a containerd-shim, at containerd's 0 + 1); with the branch S10 passes in 3 runs of 3 (32-33 s) and M2 passes (the container killed with 137, dockerd kept). S10's loop beside an nginx container: one kill, the container's `sh` at 0, its PID 1, which ends it; dockerd kept its pid, nginx kept answering 200, `docker run` worked after. In the guest: udhcpc and sshd's listener -1000; dockerd, containerd and docker-proxy -500; a shim -499; containers, `docker exec` and a `lodka ssh` session 0; `--oom-score-adj 300` 300; a BuildKit step -500. P10 fails as with v0.1.1: dockerd killed and back within 9 s, `docker run` exits 125; 100 published ports took 890 MB for their 200 proxies. `lodka stop` 1.3 s.
