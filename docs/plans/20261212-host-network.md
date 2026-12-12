# host.docker.internal reaches the Mac

Two compat cases fail on main (`scripts/compat.py`). N1: a server on the Mac's 127.0.0.1 isn't reached from a container or a `docker build` by `host.docker.internal`, which doesn't resolve ("bad address"). N2: `--add-host host.docker.internal:host-gateway` gives 172.17.0.1, the VM's own bridge, so a server on the Mac's 0.0.0.0 refuses. The VM is on vmnet's shared network: the Mac is its gateway, 192.168.64.1 or so, but the Mac's loopback can't be reached by any address. Done when `host.docker.internal` resolves in containers and builds and reaches the Mac's localhost, `host-gateway` is the Mac, and both work after a sleep and a wake.

## Decisions

- `host.docker.internal` is the Mac's own address on the shared network, the guest's gateway, not a made-up one: every program takes a private address, while some refuse OrbStack's 0.250.250.254 (0.0.0.0/8, Ory Kratos), and it shadows no other machine, as Kiri's 198.19.248.254 or Docker Desktop's 192.168.65.254 could one on a VPN or in Docker's own pools. UDP and ping to it reach the Mac itself. dockerd's `--host-gateway-ip` is that address, so `host-gateway` is the Mac too (N2).
- TCP to that address, but for port 53, the Mac's DNS, goes to the Mac's localhost: 127.0.0.1, or ::1 when nothing listens on 127.0.0.1 (Node's and Vite's `localhost`), as Docker Desktop, OrbStack and Kiri do; a server on 0.0.0.0 answers there too. In the guest iptables redirects it to lodka-guest, which dials lodka over vsock with the port; lodka connects on the Mac and says whether it could. Before, a container reached a server on the Mac's 0.0.0.0 at this address through vmnet; now through the loopback, which the Mac's firewall doesn't ask about.
- Every port of the Mac's localhost, with no setting to close it: what a developer runs there for containers to use (a dev server, a database, an API) can't be listed ahead, and every other Docker for Mac forwards all of it, so images and compose files rely on it. A container is code the person chose to run, which by default already writes their home folder; a server on localhost that holds secrets should ask for a password, as with any of them. Kiri has a switch to close it (`KIRI_HOST_LOOPBACK=off`); lodka.conf can get one if asked.
- A port nothing listens on at the Mac resets: the guest's kernel completes the handshake before lodka-guest learns the port, so the client sees `connection reset`, not `refused`, and `nc -z` takes the port for open. Docker Desktop and OrbStack, with TCP stacks of their own, refuse it; holding the handshake would take one, or NFQUEUE in the kernel. lodka-guest closes with SO_LINGER 0 as soon as lodka says the Mac refused.
- The name: lodka-guest answers the DNS queries sent to the Mac's DNS (the gateway, which DHCP names), which iptables redirects to it: from containers on Docker's default bridge and from builds, and from the guest itself, where dockerd asks for the containers of its own networks (compose's: Docker 29's embedded DNS asks from the guest, `ExtServers: [host(…)]`), and `--network host` containers and `lodka ssh` ask. It answers `host.docker.internal` itself, an A record and no other type, and passes the rest on to the Mac's DNS from a socket marked (SO_MARK) so its queries aren't redirected back. The guest's own queries go to its own address, not to REDIRECT's 127.0.0.1: the answer leaves from the address the query came to, which must be where conntrack expects it from. Not resolv.conf naming lodka-guest: it would need port 53 in the guest, which a container publishing 53 (Pi-hole) then fails to take, as on Colima with its dnsmasq. A container with its own DNS server (`--dns`, daemon.json's `dns`) doesn't resolve the name, as on Colima; over TCP neither, which a client uses only after a truncated answer.
- lodka-guest listens for the redirects on port 1 (tcpmux, which no one publishes, and only root takes) of every address, TCP and UDP, and isn't forwarded to the Mac. It forwards only a connection iptables redirected, whose original destination (SO_ORIGINAL_DST) isn't its own address: one made to the port itself, from the Mac's network too, closes.
- Made at each boot, after DHCP gave the gateway and before dockerd starts: the listeners, then the iptables rules in one `iptables-restore`. A wake is a boot, so nothing is kept across a sleep. With no DHCP in 10 s, dockerd starts without them, as it does without DNS, and the guest's log says so.

## Tasks

- [x] 1. N1 and N2 with v0.4.0 on this Mac.
- [x] 2. `HOST_PORT` in lodka-proto; lodka's side, connecting on the Mac's loopback; unit tests.
- [x] 3. lodka-guest: the rules, the TCP redirect, the DNS answer, dockerd's `--host-gateway-ip`; unit tests.
- [ ] 4. The branch's guest: N1 and N2; a compose network; `--network host`; the guest's own shell; a port nothing listens on; a server on ::1 only; other names still resolve; a container publishing 53/udp; after a sleep and a wake; the start's time against main.
- [x] 5. readme, how-it-works.
- [ ] 6. pr-gate's review; the PR.

## Checks

- `make check`, `make test`.
- On this Mac (M2 is off), with my own XDG folders, the user's VM running alongside: N1's and N2's steps by hand with v0.4.0, then the branch; the rest of task 4.
