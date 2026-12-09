# Bugs found in other Docker VMs for Mac

Three bugs reported against other Mac VMs may hit lodka too. arcbox#785 and onexay/msl#42: Hypervisor.framework maps guest memory with a 16 KiB stage-2 granule by default, and a guest with 4 KiB pages, as lodka's, sometimes reads whole pages back as zeros once macOS compresses the VM's memory under pressure (orbstack#2815 has the same symptom); `hv_vm_config_set_ipa_granule` (macOS 26) maps it at 4 KiB. Kiri#1313: Rosetta registered with binfmt_misc without `P` loses a program's argv[0], so `su -` in an amd64 container runs no login shell; lodka registers it with `CF`. Kiri#1305: an `allnoconfig` kernel without `CONFIG_CROSS_MEMORY_ATTACH` answers `process_vm_readv` and `process_vm_writev` with ENOSYS, which py-spy and other debuggers and profilers need; lodka's `guest/kernel.config` doesn't have it. Done when each is tried on M2 against v0.3.0, and those that reproduce are fixed and shown fixed there.

## Tasks

- [ ] 1. IPA granule: a page checker in the guest under memory pressure on the Mac, v0.3.0's granule and 4 KiB.
- [ ] 2. binfmt `P`: argv[0] in amd64 containers with `CF` and with `P`, and what else `P` changes with Rosetta.
- [ ] 3. `CROSS_MEMORY_ATTACH` and what else debuggers need from the kernel.
- [ ] 4. The fixes, a build of the branch from CI, the checks on M2.

## Checks

- `make check`, `make test`; the guest's unit tests in the VM.
- On M2, v0.3.0 and the branch's build: the checks of each bug; `docker run`, `lodka ssh`, `lodka stop` clean.
