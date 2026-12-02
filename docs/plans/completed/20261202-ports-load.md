Done: 2026-12-03

# Ports under load

A forwarded port loses connections under load, and nothing says so: `ab -n 20000 -c 200` against nginx through a published port gets 15 510 empty replies (`scripts/compat.py` P11), while up to 128 connections at once all pass and a server on the Mac itself takes 200. With `share = none` it is worse (P11b): `lodka _vm` keeps the shell's 256 open files, as only a shared folder raises the limit. Done when 200 connections at once through a forwarded port (and 500 where the Mac's side allows it) all get their answers, with or without shared folders, and a connection that can't be served is closed with an error in a log, not dropped.

## Decisions

- The guest's vsock listener queued 128 connections not accepted yet, and the guest's kernel refuses a request past that with a reset (`virtio_transport_recv_listen`, `sk_acceptq_is_full`), answering the others at once, before `accept`. lodka sends a burst's requests together, so past 128 at once some were refused, and as a refused connection ended at once and its client opened the next, most of ab's were (15 210 of 20 000). The VMM dropped the refused stream without a word, and the Mac's side closed with nothing read. Now the queue is 4096, net.core.somaxconn's value, which the guest already sets and which caps it.
- PID 1 holds four files for each forwarded connection (the vsock stream, the TCP one, a clone of each) and started with the kernel's 1024: some 250 connections. Now it has 1 << 20, as dockerd; the services it starts get the kernel's limit back, unless they have their own, so sshd's sessions see no change.
- `lodka _vm` raises its open files as it starts, not only when it shares a folder: five for each forwarded connection (the Mac's TCP stream and its clone, the Unix stream and its clone, the vsock device's end), so 256 held about 50.
- A connection that can't be served is closed and logged. The VMM's `Connector::dial` waits until the guest takes the connection, and fails if the guest refuses it, so ports.rs logs `port 127.0.0.1:8080: the guest refused it`; Docker's socket keeps `connect`, which waits for nothing, as `lodka start` dials it while the guest boots. One the Mac's listener can't take (out of files) is logged and the listener waits 100 ms rather than spin; a thread that can't be made, on the Mac or in the guest, closes its connection with a line in the log, instead of a panic that ended the guest's listener for good.
- The Mac's listener takes each connection on its thread and hands it to another, which makes the connection's thread: macOS queues at most 128 connections a listener hasn't taken (kern.ipc.somaxconn) and resets some past that, and a burst comes faster than threads are made. On M5 with a fake guest, 500 at once got 2250 and 2878 resets of 20 000 when the listener made the threads itself, none in three runs after.
- The VMM doesn't retry a refused connection, as TCP does a dropped SYN: a refusal is also how the guest says nothing listens, and with the larger queue a burst doesn't reach it.
- Not changed: the Mac's listener queue, 128 by kern.ipc.somaxconn; a burst of 1000 connections at once gets some resets from macOS against any server on the Mac, lodka's or not.

## Tasks

- [x] 1. On M2: the limits on the path under load, with main and v0.1.1's guest.
- [x] 2. The fixes; unit tests.
- [x] 3. On M2: P11 and P11b with main, then the branch; more load, with and without shares.

## Checks

- `make check`, `make test` (500 connections at once forwarded end to end on the Mac).
- On M2: `scripts/compat.py run --cases P11,P11b` with main and v0.1.1's guest (fails), then the branch with its guest (passes); 200, 500 and 1000 connections at once, with shares and with `share = none` and `rosetta = false`, started from a shell of 256 files; the branch's binary with v0.1.1's guest, for the log; an asyncio server on the Mac under the same load; `docker run`, `lodka ssh`, `lodka stop`.

## Result

On M2, main with v0.1.1's guest: P11 fails (ab gives up after 17 494 requests on connect errors), P11b fails (15 515 of 20 000, empty replies). There, the branch's VMM saw the guest refuse 15 210 connections for ab's 15 209 failures, with PID 1 at no more than 202 files; at 500 at once PID 1 also logged 43 times `No file descriptors available`. On main, Rosetta's shared folder raises the VM's limit on a Mac that has Rosetta, so P11b now fails by the guest's queue; the compat run before Rosetta saw `lodka _vm` stop at 259 files.

The branch with its guest: P11 and P11b pass (20 000 done, 0 failed). With shares, and with `share = none` and `rosetta = false`: ab at 200 three times 50 000 of 50 000; 500 at once 50 000 of 50 000; 1000 at once 50 000 and 49 998 (two connects failed on the Mac with EINVAL); nothing refused in `lodka.log`, nothing in `console.log`; PID 1 at most 1778 files, `lodka _vm` 5203 files and 2152 threads, 66 files after. An asyncio server on M2 itself answers 500 at once five times of five, and gets 212 resets in one of two runs at 1000. The branch's binary with v0.1.1's guest logs `port 127.0.0.1:18088: the guest refused it` 6675 times for the client's 6565 resets and 110 empty replies. `docker run`, `lodka ssh` (sshd keeps 1024 files, PID 1 has 1048576) and `lodka stop` work.
