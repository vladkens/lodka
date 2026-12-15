Done: 2026-12-15

# `docker exec` with Docker's umask

`docker exec` runs with umask 0000 in lodka and `docker run` with 0022, so the files a `docker exec` makes are 0666 and its folders 0777, in the Mac's folders and in volumes. dockerd clears its umask since Docker 29.6 (moby/moby#52892); the containerd it starts keeps it, its shims and runc's exec too, as runc sets 0022 only for a container's first process (moby/moby#53985). Where containerd runs from its own systemd unit, as Docker's packages and Colima set it up, it has 0022. Done when, on the test Mac, `docker exec` and `docker run` both say 0022, a file and a folder made through `docker exec` in a Mac folder and in a volume are 644 and 755, and modes set on purpose (`COPY --chmod=777`, an image's own) stay.

## Tasks

- [x] 1. Where the 0000 comes from: dockerd, containerd and the shims in the guest, against lodka-guest's 0022.
- [x] 2. containerd started with umask 0022 behind a wrapper in the guest's root, dockerd starting it as before.
- [x] 3. On the test Mac, main against the branch: `docker run` and `docker exec` (root and uid 1000), files and folders made through `docker exec` in a Mac folder and in a volume, the daemons' umasks, a fresh image's `/tmp`, `COPY --chmod=777`, `lodka ssh`, `lodka stop`.
- [x] 4. `npm ci` on a share, which bench.py runs through `docker exec`: the modes of its files, its time.
- [x] 5. `make check`, `make test`, pr-gate, Fable's review, PR.

## Result

On M2 (macOS 27.2.1), Docker 29.9.3 and containerd 2.3.8 in the guest, lodka main's binary with main's guest and with the branch's, both from CI. Main: `docker run` 0022, `docker exec` 0000 as root and as uid 1000; a file and a folder made through `docker exec` 666 and 777 in a Mac folder, on the Mac too, and in a volume; dockerd, containerd and the shim 0000. The branch: `docker exec` 0022 as root and as uid 1000; 644 and 755 in the Mac folder, on the Mac and in the volume; dockerd still 0000, containerd and the shim 0022. On both, a freshly pulled busybox's `/tmp` is 1777 and `COPY --chmod=777` gives 777, a RUN step's file 644; `lodka ssh` and `lodka stop` work. compat.py's new F18 fails on main and passes on the branch, with the other folder cases.

`npm ci` in the bench's npm project through `docker exec`, 3 rounds of 5 runs, median of the rounds' medians [all runs]: its 10,356 files and 106 executables were 666 and 777 on the Mac, now 644 and 755. On a share, main 1.36 s [1.33–1.46], the branch 1.38 [1.33–1.47]: main's server sets every new file's mode whatever it is. With vladkens/lodka#63's server, which sets it only where it differs, 1.31 s [1.25–1.38]. In the container 1.13, 1.13 and 1.13 s.

OrbStack had the same (orbstack/orbstack#2759, fixed for its next version on 2026-12-09); Docker's packages on Linux start containerd from its own systemd unit, with 0022 (the table in moby/moby#53985), and so does Colima (its docker.go starts docker.service and containerd.service). Docker Desktop and Kiri: not found in their trackers, unverified.
