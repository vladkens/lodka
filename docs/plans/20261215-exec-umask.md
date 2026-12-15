# `docker exec` with Docker's umask

`docker exec` runs with umask 0000 in lodka and `docker run` with 0022, so the files a `docker exec` makes are 0666 and its folders 0777, in the Mac's folders and in volumes. dockerd clears its umask since Docker 29.6 (moby/moby#52892); the containerd it starts keeps it, its shims and runc's exec too, as runc sets 0022 only for a container's first process (moby/moby#53985). Where containerd runs from its own systemd unit, as Docker's packages and Colima set it up, it has 0022. Done when, on the test Mac, `docker exec` and `docker run` both say 0022, a file and a folder made through `docker exec` in a Mac folder and in a volume are 644 and 755, and modes set on purpose (`COPY --chmod=777`, an image's own) stay.

## Tasks

- [x] 1. Where the 0000 comes from: dockerd, containerd and the shims in the guest, against lodka-guest's 0022.
- [x] 2. containerd started with umask 0022 behind a wrapper in the guest's root, dockerd starting it as before.
- [ ] 3. On the test Mac, main against the branch: `docker run` and `docker exec` (root and uid 1000), files and folders made through `docker exec` in a Mac folder and in a volume, the daemons' umasks, a fresh image's `/tmp`, `COPY --chmod=777`, `lodka ssh`, `lodka stop`.
- [ ] 4. `npm ci` on a share, which bench.py runs through `docker exec`: the modes of its files, its time.
- [ ] 5. `make check`, `make test`, pr-gate, Fable's review, PR.
