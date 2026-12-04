Done: 2026-12-04

# Ports published by Docker, told before the container starts

Three compat cases fail on main (`scripts/compat.py`), all from how a published port reaches the Mac. The guest finds its ports by reading its listeners once a second (`crates/lodka-guest/src/agent.rs`), so a port answers on the Mac 0.8 s after `docker run -d` returns (P3), and nothing can tell `docker run` that the Mac's port is taken: it exits 0, 127.0.0.1 stays the Mac's server while ::1 goes to the container, and only `lodka.log` says so (P6, `crates/lodka/src/ports.rs`). And `-p 20000-20999` starts 2000 docker-proxy, Go programs of about 4.5 MB each, and the VM's OOM killer takes dockerd (P10). Done when a published port takes connections on the Mac as `docker run -d` returns, a port taken on the Mac fails `docker run` with the reason, as on Docker Desktop, and a range of 1000 ports runs in the default 4 GiB VM.

## Decisions

- lodka-guest is dockerd's userland proxy (`--userland-proxy-path`), as Docker Desktop has its own: dockerd starts one per published port and address family, and waits for it before it starts the container. It asks lodka on the Mac to listen on the port, then tells dockerd it is ready, or fails with the Mac's reason, which fails `docker run`. This fixes P3 and P6 at their cause, the order: the Mac learns of the port before the container runs, not after.
- The proxy forwards the guest's connections to the container as docker-proxy does, from the socket dockerd bound (`-use-listen-fd`, Docker 29), so the guest's localhost, the bridge's gateway and the Mac's forwarding keep working. Idle, it is one thread in `accept`; a range of 1000 ports is 2000 of them. UDP and SCTP go to Docker's docker-proxy, unchanged: lodka forwards no UDP to the Mac (P4).
- The proxy moves bytes with splice(2) through a 1 MiB pipe, as Go's io.Copy does in docker-proxy: copied through the proxy's memory, 1 GiB through a forwarded port went at 3227 MiB/s against main's 3460.
- Not Docker's events: they come after the container started, so they can't fail `docker run` (P6) and come late (P3). Not `--userland-proxy=false`: a port published on ::1 only can't reach an IPv4 container without the proxy, and the guest's ::1 then stalls on dockerd's socket, which drops every connection.
- The listener scan stays: it finds the ports of `--network host` containers (P12) and of what runs in the guest, and closes a port on the Mac once nothing listens on it in the guest. The proxy's ports are found by it too: dockerd's socket listens before the proxy starts. The scan is taken under the link's lock, and the proxy's request goes over the same link: a `ports` line sent after the request lists the port, so the scan can't close it behind the request. After a request the next scan is told even unchanged: a container removed before any scan saw its port left the Mac's listener open until the 10 s re-tell.
- A port listens on the Mac on 127.0.0.1 and ::1 both or on neither: one address taken leaves the other closed, for a scanned port too, so localhost never splits between the Mac's server and the container. A Mac without IPv6 has 127.0.0.1 only, as before.
- The proxy goes on without the Mac's answer when lodka isn't connected or doesn't answer in 5 s: the scan then forwards the port, as before. Only a refusal fails the container's start.
- Closing a port on the Mac returns once its listener is closed: a container replaced on its port has its proxy ask for the port at once, and the old listener, still closing, failed the new container with "Address already in use" (found by review; a unit test hit it within 100 rounds). The wait ends after 1 s: the wake-up connection can reach another listener on the port, as a root server's on 127.0.0.1 below 1024, where lodka listens on every address, and `accept` then never wakes.
- Flags the proxy doesn't know go to docker-proxy when dockerd started it: a newer docker-engine with a new flag would otherwise fail every published port. Run by hand, they are an error.
- The scan asks sock_diag(7) for listening sockets alone instead of reading /proc/net/tcp and tcp6, which list every connection too. After P11b's 20 000 requests the guest holds about 11 200 sockets in TIME_WAIT for a minute; read every second, they kept lodka-guest at 31-35 ms a second, 3.5% of a CPU, on main and the branch alike, back to 0.7% once they expired. P11b's "CPU after" printed 4-5% on main and 5-6% on the branch against its limit of 5%: the branch's share of the same minute came a little earlier, in the window P11b measures. With the LISTEN state alone the kernel doesn't walk the connections. A family that doesn't answer is skipped, as an unreadable file was.

## Tasks

- [x] 1. On M2: P3, P6, P10 with main; the memory of docker-proxy.
- [x] 2. The `bind` and `bound` control lines; the Mac's listeners all or none; unit tests.
- [x] 3. lodka-guest as dockerd's userland proxy; unit tests.
- [x] 4. On M2: the cases with the branch; the proxy's memory; a whole compat run.
- [x] 5. The scan from sock_diag; unit tests; on M2: P11 and P11b with main and the branch in turns.
- [x] 6. The review's findings: a closed port's listener gone before the next bind; a newer dockerd's flags to docker-proxy; unit tests.

## Checks

- `make check`, `make test`; the guest's unit tests in the VM (they need Linux).
- On M2: `scripts/compat.py run --cases P3,P6,P10,P1,P11,P11b` with main, then the branch (P12 too); P11 and P11b with main and the branch in turns, and the load taken apart (the VM process's CPU in windows after it, the guest's processes); a whole `compat.py run` with the branch, then main on the cases it didn't pass; the memory of 200 proxies, docker-proxy's and the branch's; `docker run`, `lodka ssh`, `lodka stop`.

## Result

On M2, main (v0.2.0) against the branch. P3: a port answered 0.82 s after `docker run -d` on main, at once on the branch (0.00 s over 10). P6: `docker run` exited 0 on main with ::1 going to nginx; on the branch 125, "the Mac's 127.0.0.1:18085: Address already in use", and nothing on ::1. P10: dockerd was OOM-killed on main; on the branch `docker run` took 7.6 s, the 1000 ports came up on the Mac and went at `docker rm`. 100 published ports took 895 MiB of the VM's memory on main, 44-67 MiB on the branch; 1 GiB through a forwarded port went at 3372-3551 MiB/s on main, 3409-3624 on the branch.

P11b's "CPU after" (limit 5%), main and the branch in turns, three rounds each: before the scan from sock_diag main 5, 5, 5 (all just under) and the branch 6, 6, 5; after it main 4, 6, 5 and the branch 2, 3, 3, and 3 in two runs more. Taken apart 5-15 s after the load, with about 11 200 sockets in TIME_WAIT: the VM process used 3.3-3.7% on main and 0.5-0.9% on the branch, lodka-guest 30-34 ms a second on main and 1 ms on the branch; on main it fell to 0.4-0.7% once they expired. The 2-3% P11b still shows is the fresh VM it restarts just before: 20 s after start a VM idles at 2.1-2.3% on both, and P11, in a VM up longer, shows 1%.

The whole compat run on the final build: pass 39, fail 7, missing 17, design 2, skip 1, manual 12, P11b among the passes at 3%. Every case it didn't pass has the same verdict on main, run on those cases the same day: the fails are folders (F1, F4, F5, F7, F12), the Mac's Docker socket in a container (S2) and a stop timeout (L3). `docker run`, `lodka ssh`, `lodka stop` (1.4 s, nothing killed in the console) and the guest's 13 unit tests in the VM. All of this on M2 ran before the review's two fixes, which have unit tests on the Mac; the guest's `picks_the_proxy` hasn't run in a VM.
