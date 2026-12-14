Done: 2026-12-15

# The clock after the Mac sleeps, and the VM after an upgrade

Two bugs found before v0.5.0. The guest's clock stands still while the Mac sleeps and lodka sends the time every 30 s, so for up to 30 s after a wake containers live in the time before the sleep (apt's "Release file is not valid yet", S3's "RequestTimeTooSkewed"). And `brew upgrade` removes the binary a sleeping VM runs again from at its wake: the wake fails, `docker` can't connect, and only `lodka start` brings the VM back. Done when the time goes to the guest within 2 s of a wake, and a VM that sleeps or wakes after an upgrade does so as the new version.

## Tasks

- [x] 1. The time thread looks every 2 s for the Mac's clock moving apart from `Instant`, which stands still in sleep as the guest's clock does, and sends the time at once; every 30 s as before.
- [x] 2. `lodka start` runs `lodka _vm` by the path it was run by, not the binary's real one, so the next `lodka _vm` in the process is whatever that path is then: Homebrew's link, after an upgrade the new version.
- [x] 3. Before that exec, a binary other than the one running is signed with the entitlements, as `lodka start` signs itself.
- [x] 4. Docs: how-it-works (the time, the upgrade), compat's T1 steps.
- [x] 5. On the test Mac: a Homebrew-like install upgraded under a sleeping VM and under an awake one; `docker run`, `lodka ssh`, `lodka stop`; then the full `compat.py run`.

## Checks

- `make check`, `make test`; a unit test for the clock's jump.
- On the test Mac: the upgrade cases above; the wake itself with the test Mac's lid closed, main beside the fix.

## Result

M2 asleep with its lid closed for 9 s: the guest's clock was right at the first look after the wake, where main's stayed 6.5 s behind for 21 s. A Homebrew-like install upgraded under the VM, asleep or awake, slept and woke as the new version, signed first. The full compat run went on the person's Mac, the one with no other VM then: 58 pass, no fail or error.
