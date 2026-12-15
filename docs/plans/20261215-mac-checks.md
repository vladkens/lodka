# The Mac's sleep, a VPN, /etc/hosts and the other Docker VMs

Roadmap item 6: checked on the test Mac, and fixed where they break: the network, ports and Docker's socket after the Mac sleeps; lodka beside Docker Desktop, OrbStack and Colima; a VPN and names from the Mac's `/etc/hosts`; compat's Rosetta steps up to date. These are compat's manual cases L1, S7, N4, N6, D1, D2, B4 and B5 (T1, the clock after a sleep, is fixed by #58). Done when each is an automated case that passes, or a manual one with steps a person runs in a minute, and every case the code or M2 shows broken is fixed in a PR of its own.

## Decisions

- B4 and B5 run unattended now that Rosetta works: amd64 mongo:7 (built for AVX) answers a ping, Java 21 compiles and runs a source file, node 22 a hot loop, both JITs' code translated as it runs. They skip in a VM without Rosetta.
- L1 needs the Mac really asleep, which only a closed lid gives on M2 (sudo asks a password there, so no `pmset` wake). `scripts/after-sleep.py` runs lodka with nginx on a published port and, after the wake, logs each second when the port, `docker ps`, `docker run`, `lodka ssh`, DNS, HTTPS and the clock (T1) work again; a person closes the lid.
- D2 fails on main: vmnet's DNS, which the guest asks, answers a name from the Mac's `/etc/hosts` SERVFAIL and a `.local` one NXDOMAIN, while the Mac's resolver (`dscacheutil`, `dns-sd`) has them (M2, macOS 27.2.1). Fixed in #62: the guest asks lodka for A and AAAA, which looks the name up as the Mac's programs do (`getaddrinfo`, one family at a time); D2 becomes an automated case with `broadcasthost`, which every Mac's `/etc/hosts` has. D1, a VPN's own domains, goes the same way. The Mac's loopback stays out of answers: a name for 127.0.0.1 alone (`localhost`, lvh.me) goes to vmnet's DNS as before, the container's own loopback.
- N6 fails by the code: the guest's MTU was the route's at start, and vmnet loses a bigger packet without a word. Fixed in #64: lodka watches the Mac's routes and sets the guest's MTU again.
- N4: vmnet's NAT is macOS's Internet Sharing, which pairs the VM's network with one outside interface (its log on M2: "internal interface already present for external"); Docker's for-mac#5322 and #7266 and Kiri's host egress (#319) show it doesn't NAT into a VPN's `utun`. Fixed in #64 as Kiri does, by its idea, not its code: lodka tells the guest the Mac's routes through a tunnel, iptables redirects containers' TCP to them to lodka-guest, and lodka connects from the Mac. UDP and ping to a VPN stay unreachable.
- S7: none of the other VMs is on M2, and installing them is the person's call. What lodka does beside each, read from the code and theirs, is in S7's steps; Colima's stop removes its context (`teardownContext` in its docker runtime).

## Tasks

- [x] 1. B4 and B5 as automated cases; run on M2.
- [x] 2. `scripts/after-sleep.py` for L1, tried on M2 without a sleep.
- [x] 3. S7's steps from lodka's code and the others' docs and code.
- [x] 4. D1 and D2: names through the Mac's resolver (#62).
- [x] 5. N6: the MTU after a VPN comes up (#64).
- [x] 6. N4: a VPN's routes from containers (#64).
- [ ] 7. L1 on M2 with a closed lid.
- [ ] 8. N4, N6 and D1 with a real VPN, split and full tunnel.

## Checks

- On M2 (macOS 27.2.1), folders under `/private/tmp`, main from CI (984463c): compat's B1, B4 (45 s) and B5 (49 s); `scripts/after-sleep.py` up to its ready line, all seven checks working 15 s after its start, then a TERM as a dropped ssh session sends: the VM stopped, its folders gone.
- #62's build on M2: compat's D2, D3, D4, N1, N2, N3, S5 and B1 pass; names from `/etc/hosts`, `.local`, public, missing and numeric ones as the Mac's `dscacheutil` gives them, a `.local` one from `/etc/hosts` in 1.2 s (the Mac's resolver takes 5 s for its IPv6), the Mac's loopback left out; the guest's unit tests in the VM.
- #64's build on M2, no VPN: no route or MTU change logged through a start, the VPN chains empty, a redirect into lodka-guest for an address outside a VPN closed, the Mac's localhost and a published port, a 50 MB download in 6.0 s, the guest's unit tests in the VM.
