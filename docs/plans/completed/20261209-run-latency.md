Done: 2026-12-12

# Faster docker run and start

`docker run --rm alpine true` took some 240 ms on lodka on M2, and `lodka start` until `docker info` answers some 0.6 s. Find where the time goes, end to end, and cut what is lodka's own: the socket's path, the guest's kernel and settings, the VM's start. Done when bench.py's method (start until `docker info`, then 10 `docker run --rm`), v0.3.0 against the branch interleaved on M2, shows both faster, and Docker, `lodka ssh` and `lodka stop` work as before.

## Decisions

- Where the time went, measured in the guest: the Mac's docker CLI and the socket over vsock add 15–40 ms, the same as for any VM (vsock's round trip is 0.2–0.5 ms). The container's network costs 75 ms of the guest's 200: a veth pair and per-container iptables rules, each change waiting for RCU's grace periods and the kernel's ticks, 250 Hz in lodka's guest.
- The guest's kernel ticks at 1000 Hz, as Ubuntu's generic kernel does since 24.04, and the kernel's command line expedites RCU's grace periods: `docker run` in the guest 215 ms → 155 ms → 140 ms, dockerd's start 0.55 s → 0.26 s.
- The guest gets a MAC address of lodka's own (vmnet's `allocate_mac_address` off), so the VM boots while vmnet starts the interface, 45–170 ms; a failed start stops the VM with vmnet's error.
- `lodka start` asks Docker every 10 ms, not 100; the guest drops a connection that comes before dockerd's socket without a log line.
- Not lodka's own, left: BuildKit's init in dockerd, 0.2 s of its 0.33 s start, makes two exec proxies, each with a new 2048-bit RSA key (41 ms median in the guest, 9–80 ms); containerd, the shim and runc's processes, about 105 ms of a container with no network, of it some 78 disk flushes of 0.4–0.6 ms each (the flush policy stays the owner's choice); `docker context use` after the start, 20–25 ms.
- The 1.4 s start in docs/benchmarks.md is from before the clean stop: the data disk's journal is no longer replayed at start, v0.3.0 starts in some 0.6 s on M2.

## Tasks

- [x] 1. Measure a `docker run` end to end, on the Mac and in the guest; a VM's start by its parts.
- [x] 2. The guest's kernel at 1000 Hz.
- [x] 3. RCU's grace periods expedited.
- [x] 4. vmnet's interface started while the guest boots.
- [x] 5. `lodka start` asks every 10 ms.
- [x] 6. On M2: v0.3.0 against the branch's CI build, interleaved, bench.py's method; idle CPU.

## Checks

- `make check`, `make test`.
- On M2 with temporary folders: v0.3.0 and the branch's CI build, interleaved rounds of `lodka start` until `docker info`, 10 `docker run --rm` and `lodka stop`; `lodka ssh`, a container's internet, `lodka stop` clean; the VM's CPU idle.

## Result

Checked on M2 (macOS 27.2.1) with the v0.4.0 release PR's build from CI, which has this with #42–#46, against v0.3.0, five rounds in turn: `docker run --rm alpine true` 0.19 s → 0.14 s (median of 10 a round), `lodka stop` 1.5 s on both. `lodka start` until Docker answers 0.60 s → 0.63 s: the boot is faster, but #44 has dockerd wait for DHCP's DNS, 0.17–0.20 s after the boot, since dockerd ready before it made a `docker pull` right after the start fail now and then. Idle CPU with no containers 0.42% → 0.57% of a core, with postgres, redis and nginx 1.6% → 1.9%: the price of 1000 Hz, which the VM's sleep (#43) takes away after a minute with nothing running. `docker run`, `lodka ssh`, a container's internet and `lodka stop` work, and the full compat run passes but F5, a race in the case (8 of 8 alone, on v0.3.0 too).
