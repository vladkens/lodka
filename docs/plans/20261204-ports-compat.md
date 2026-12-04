# Ports published by Docker, told before the container starts

Three compat cases fail on main (`scripts/compat.py`), all from how a published port reaches the Mac. The guest finds its ports by reading its listeners once a second (`crates/lodka-guest/src/agent.rs`), so a port answers on the Mac 0.8 s after `docker run -d` returns (P3), and nothing can tell `docker run` that the Mac's port is taken: it exits 0, 127.0.0.1 stays the Mac's server while ::1 goes to the container, and only `lodka.log` says so (P6, `crates/lodka/src/ports.rs`). And `-p 20000-20999` starts 2000 docker-proxy, Go programs of about 4.5 MB each, and the VM's OOM killer takes dockerd (P10). Done when a published port takes connections on the Mac as `docker run -d` returns, a port taken on the Mac fails `docker run` with the reason, as on Docker Desktop, and a range of 1000 ports runs in the default 4 GiB VM.

## Decisions

- lodka-guest is dockerd's userland proxy (`--userland-proxy-path`), as Docker Desktop has its own: dockerd starts one per published port and address family, and waits for it before it starts the container. It asks lodka on the Mac to listen on the port, then tells dockerd it is ready, or fails with the Mac's reason, which fails `docker run`. This fixes P3 and P6 at their cause, the order: the Mac learns of the port before the container runs, not after.
- The proxy forwards the guest's connections to the container as docker-proxy does, from the socket dockerd bound (`-use-listen-fd`, Docker 29), so the guest's localhost, the bridge's gateway and the Mac's forwarding keep working. Idle, it is one thread in `accept`; a range of 1000 ports is 2000 of them. UDP and SCTP go to Docker's docker-proxy, unchanged: lodka forwards no UDP to the Mac (P4).
- The proxy moves bytes with splice(2) through a 1 MiB pipe, as Go's io.Copy does in docker-proxy: copied through the proxy's memory, 1 GiB through a forwarded port went at 3.23 GiB/s against main's 3.46.
- Not Docker's events: they come after the container started, so they can't fail `docker run` (P6) and come late (P3). Not `--userland-proxy=false`: a port published on ::1 only can't reach an IPv4 container without the proxy, and the guest's ::1 then stalls on dockerd's socket, which drops every connection.
- The listener scan stays: it finds the ports of `--network host` containers (P12) and of what runs in the guest, and closes a port on the Mac once nothing listens on it in the guest. The proxy's ports are found by it too: dockerd's socket listens before the proxy starts. The scan is taken under the link's lock, and the proxy's request goes over the same link: a `ports` line sent after the request lists the port, so the scan can't close it behind the request. After a request the next scan is told even unchanged: a container removed before any scan saw its port left the Mac's listener open until the 10 s re-tell.
- A port listens on the Mac on 127.0.0.1 and ::1 both or on neither: one address taken leaves the other closed, for a scanned port too, so localhost never splits between the Mac's server and the container. A Mac without IPv6 has 127.0.0.1 only, as before.
- The proxy goes on without the Mac's answer when lodka isn't connected or doesn't answer in 5 s: the scan then forwards the port, as before. Only a refusal fails the container's start.
- The scan asks sock_diag(7) for listening sockets alone instead of reading /proc/net/tcp and tcp6, which list every connection too. After P11b's 20 000 requests the guest holds about 11 200 sockets in TIME_WAIT for a minute; read every second, they kept lodka-guest at 31-35 ms a second, 3.5% of a CPU, on main and the branch alike, back to 0.7% once they expired. P11b's "CPU after" printed 4-5% on main and 5-6% on the branch against its limit of 5%: the branch's share of the same minute came a little earlier, in the window P11b measures. With the LISTEN state alone the kernel doesn't walk the connections. A family that doesn't answer is skipped, as an unreadable file was.

## Tasks

- [ ] 1. On M2: P3, P6, P10 with main; the memory of docker-proxy.
- [ ] 2. The `bind` and `bound` control lines; the Mac's listeners all or none; unit tests.
- [ ] 3. lodka-guest as dockerd's userland proxy; unit tests.
- [ ] 4. On M2: the cases with the branch; the proxy's memory; a whole compat run.
- [ ] 5. The scan from sock_diag; unit tests; on M2: P11 and P11b with main and the branch in turns.

## Checks

- `make check`, `make test`; the guest's unit tests in the VM (they need Linux).
- On M2: `scripts/compat.py run --cases P3,P6,P10,P1,P11,P11b` with main, then the branch; a whole `compat.py run` with the branch; the memory of 200 proxies, docker-proxy's and the branch's; `docker run`, `lodka ssh`, `lodka stop`.
