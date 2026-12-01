Done: 2026-12-02

# Smaller default sizes

A first `lodka start` gives the VM all the Mac's CPUs and half its memory up to 8 GiB: 10 CPUs and 8 GiB on a 10-core 16 GB Mac. Neither is reserved (a sleeping vCPU is a thread, memory goes back to the Mac), but both are what a runaway container, a build or a leak can take from the Mac, and the numbers read as greedy in `lodka status`. Done when a first start gives 2 CPUs and 4 GiB, and more stays one flag away.

## Decisions

- 2 CPUs and 4 GiB, fixed, not from the Mac's size (Vlad, 2026-12-02): enough for a developer's usual containers, a database and a web app. Every Apple silicon Mac has at least 8 cores and 8 GB, so 4 GiB is never more than half the Mac. The disk stays at 64 GiB: it takes only what the guest writes.
- A VM started before keeps its sizes: they are saved in `lodka.conf` at its first start, and a later start reads them. `lodka start --cpus N --memory N` changes them, as before.
- The readme's example of bigger sizes says they are for big builds: those are what gain from more CPUs.

## Tasks

- [x] 1. The defaults; the sysctl helper only they used goes; a unit test for them.
- [x] 2. The readme.

## Checks

- `make check`, `make test`.
- `lodka status` with empty XDG folders shows 2 CPUs and 4 GiB; with a `lodka.conf` of other sizes, those.

## Result

A fresh `lodka status` shows `cpus 2` and `memory 4 GiB`; a `lodka.conf` with `cpus = 6`, `memory = 8` still gives 6 and 8.
