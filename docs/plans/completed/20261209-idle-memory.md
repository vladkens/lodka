Done: 2026-12-12

# What an idle VM costs the Mac

An idle lodka with no containers took 500 MiB of the Mac and 0.7% of a core with 47 wakeups a second (M2, 4 CPUs, 8 GiB, 0.3.0), against 0.3% for OrbStack. Cut what pays and breaks nothing, measured, for the VM awake (VM sleep, which stops it with no containers, is another change). Done when the footprint at 10 s, 2 min and 5 min, the idle CPU and wakeups are measured on M2 before and after, with no containers and with postgres, redis and nginx, and the loaded case is no worse.

## Where it goes

`lodka _vm` idle with no containers, 4 CPUs and 8 GiB: 507 MiB, 0.34% of a core and 43 wakeups a second (60 s to 5 min after the start).

- 232 MiB the guest's kernel reserves at boot and writes: `struct page` 128 (16 MiB per GiB of RAM), the DMA bounce buffer 64, the linear map's page tables 16, the dentry and inode hash tables 12, the kernel 10.
- 156 MiB page cache, 91 of it mapped by dockerd and containerd.
- 46 MiB anonymous memory, 24 of it in huge pages; 21 MiB slab; 24 MiB on the per-CPU free lists, which free page reporting doesn't see.
- 17 MiB the VMM's own, 10 of it the kernel image's buffer, freed but kept by malloc.
- Wakeups: the guest's timer fires 48 times a second and its CPUs wake each other 17 times; containerd's threads switch 20 times a second, the guest agent's report once, the kernel's RCU and workqueues about 7.

## Decisions

- The bounce buffer at 1 MiB (`swiotlb=512`): the kernel makes 64 MiB once RAM passes 4 GiB, which lodka's RAM, from 1 GiB, does from a 4 GiB VM up; virtio without `VIRTIO_F_ACCESS_PLATFORM` never bounces. Not `swiotlb=noforce`: 1 MiB less, but kmalloc's caches from 8 to 96 bytes go, every small allocation taking 64.
- The linear map in 2 MiB blocks (`rodata=noalias`): 16 MiB at 8 GiB. The kernel's own code and read-only data stay read-only; what it loses is the read-only linear alias of vmalloc memory made read-only (BPF and seccomp JIT code), and `memfd_secret`.
- The dentry and inode hash tables at 2 and 1 MiB, from 8 and 4 at 8 GiB.
- Transparent huge pages only where a program asks (`madvise`, as Debian and Ubuntu): with `always`, khugepaged fills 2 MiB pages around a few used ones in dockerd's and containerd's heaps; with the stack, 94 of 154 MiB of anonymous memory was in huge pages.
- The VMM reads the kernel image straight into guest RAM: the 10 MiB buffer stayed in its footprint.
- The page cache trim goes down to 128 MiB, not 256, and starts with 32 MiB over that, not a whole step: idle after five `docker run`s, a trim to 128 took 56 MiB, of which 4 came back in five more runs and 3 minutes; the first run after it took 320 ms against 220. A trim to 64 took 121, and 65 came back.
- Not taken: a cap on the per-CPU free lists (`vm.percpu_pagelist_high_fraction=1024`): 20 MiB less on the lists, 6 MiB less footprint (pages taken onto the lists in bulk the Mac never saw), and the kernel's tuning of the lists off.
- Not taken: `struct page`, 16 MiB per GiB of RAM, written at boot whatever the guest uses. Only memory hot-plug (virtio-mem) avoids it, with a policy to grow the guest on demand: a change of its own.
- Not changed: containerd wakes 4 times a second for nothing: its GC scheduler checks every `avg/pause_threshold - avg` = 245 ms whether anything was deleted. dockerd writes containerd's config itself, with no way to set `pause_threshold`; lodka would have to run containerd on its own (`dockerd --containerd`). lodka's own: the agent's report 1 a second, vsock's poll 1, the trim's tick 0.1.

## Tasks

- [x] 1. Measure the baseline on M2: footprint, CPU, wakeups; where the guest's memory and wakeups go.
- [x] 2. Try each candidate on M2 and keep what pays.
- [x] 3. The changes kept, with their tests.
- [x] 4. On M2 with the branch's build: before and after, idle and with a stack; the compat cases the changes touch.

## Checks

- `make check`, `make test`; the guest crate's tests in the guest.
- On M2: `lodka _vm`'s footprint at 10 s, 2 min and 5 min after the start, its CPU and wakeups (`proc_pid_rusage`), with no containers and with postgres, redis and nginx; `docker run`, `lodka ssh`, Rosetta, `lodka stop`; compat M1, M2, M3, B1, B2, K1, F8, F13, F15, S4, P11.

## Result

Checked on M2 (macOS 27.2.1) with the v0.4.0 release PR's build from CI, which has this with #41 and #43–#46, against v0.3.0, 2 CPUs and 4 GiB, sleep off: with no containers `lodka _vm` takes 318, 318 and 319 MB at 10 s, 2 min and 5 min after the start (v0.3.0: 431, 431, 433); with postgres, redis and nginx 550, 548 and 389 MB (667, 660, 663), the trim's floor working from the third minute; after pulling alpine and nginx 337 MB at 5 min (559). Compat M1, M2, M3, B1, B2, K1, F8, F13, F15, S4 and P11 pass in the full run, and the guest crate's tests pass in the guest with a temp folder on its disk.
