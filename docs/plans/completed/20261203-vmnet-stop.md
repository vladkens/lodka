Done: 2026-12-03

# vmnet's subnets come back

The 65th `lodka start` within an hour failed with `vmnet network: status 1001`, and each start put the guest on a new subnet. vmnet gives a network one of 64 subnets (192.168.64–127) and keeps the subnet of an interface whose process ended without stopping it for an hour; lodka never stopped its interface, so every start took a new subnet until none was left. Found by the clean-stop checks on M2 (30 rounds of several tests in a row). Done when 70 starts in a row within the hour all start, on one subnet.

## Decisions

- The interface stops, and its network is released, when the VM's devices go at its end (`vmnet_stop_interface`, then `CFRelease`): the net device ends its thread, which holds the interface, as the block device does since the clean stop. A subnet stopped this way is free at once.
- An interface that started but whose start then failed or timed out is stopped too, and a stop that vmnet doesn't confirm in 2 s is logged, as its subnet may stay taken.
- A VM killed with `lodka stop --force` or a crash still leaves its subnet held for the hour: it can't stop anything. It takes 64 of those within the hour to run out.
- Tried first and dropped, measured on M2 with a small program that only makes vmnet networks:
  - Keeping the subnet and asking vmnet for it again (`vmnet_network_configuration_set_ipv4_subnet`, macOS 26): vmnet makes the network, but no interface starts on a subnet that was set (status 1001), on any subnet, so it's no way back.
  - Releasing the guest's DHCP lease at stop (`udhcpc -R`), or no DHCP at all: the subnet stayed held either way. The hold is the interface left running, not the lease.

## Tasks

- [x] 1. The interface stops and the network goes with the net device; the net thread joined.
- [x] 2. On M2: 70 starts in a row, the guest's network, a start after `stop --force`.

## Checks

- `make check`, `make test`.
- On M2 with temporary folders: 70 starts and stops in a row, the subnet of each; the guest reaches the internet and the Mac reaches the guest; `stop --force` and the next start.

## Result

On M2, 70 starts and stops in a row all started, every one on 192.168.64.0/24; main took a new subnet each start and failed from the 65th within the hour. The guest reached 1.1.1.1 and the Mac reached the guest. After `stop --force` the next start took 192.168.65.0, as the killed VM's subnet stays held for the hour; the start after it, following a clean stop, stayed on 192.168.65.0. The guest's address still changes each start: vmnet gives the interface a new MAC each time. An independent review (another model) found the failed and timed-out starts left running, fixed after the M2 run and checked there again (10 starts on 192.168.64.0/24, the network both ways, `stop --force` as before), and a vCPU thread that fails to spawn skips every device's drop, which predates this and is left.
