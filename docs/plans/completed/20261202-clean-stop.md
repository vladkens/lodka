Done: 2026-12-02

# A clean stop

`lodka stop` left the data disk's ext4 open: every start replayed its journal (`EXT4-fs (vdb): recovery complete`). And it returned before the VM let go of the disk: `lodka stop && lodka start` failed now and then with `data.img: another VM uses it`, and `lodka delete --force` on a running VM with `a VM uses the disk`, about one round in six. Done when the next start after `lodka stop` replays no journal, `stop && start` and `delete --force` on a running VM never meet the disk's lock (30 rounds each), and what a container wrote right before `lodka stop` is there after the next start.

## Decisions

- The data disk is `/var/lib`, and Docker mounts parts of it again (its root bound onto itself, `/root`), so unmounting `/var/lib` alone failed as busy and left the journal open. Now PID 1 unmounts every mount of the disk below `/var/lib`, in rounds until one unmounts nothing, as a mount on top hides the ones below it; then makes `/var/lib` read-only, which closes the journal even if a mount stays, and unmounts it.
- The disk's lock is a flock, which lasts as long as its file is open. The block device's queue threads hold the file and ran as long as the process, while the VM's lock on the pid file went as `serve()` returned, earlier. Now a stopped machine drops its devices before `run` returns, and the block device ends and joins its threads then: the disk is closed, and its flock gone, before the VM's lock. `stop`, `start` and `delete` wait for nothing new and retry nothing.
- PID 1 waits for the processes it killed to end, not only to lose their command line: one that is ending may still hold files open on the disk.

## Tasks

- [x] 1. The guest: wait for the killed processes, unmount the disk everywhere, read-only as the fallback; unit tests.
- [x] 2. The VMM: the block device's threads end with the machine; a unit test that a dropped device frees its disk.
- [x] 3. On M2: v0.1.1 against the branch, the checks below.

## Checks

- `make check`, `make test`; the guest's unit tests in a container in the VM (they need Linux).
- On M2 with temporary folders, v0.1.1 and then the branch, 30 rounds each: stops after Docker work and the next start's kernel log; `stop && start`; `start` then `delete --force`; `stop --force && start`; 200 MB written in a container right before `stop`, read back after the next start.

## Result

On M2, the branch: no start after 30 stops following Docker work replayed the journal (v0.1.1: 6 of 6 did); `stop && start` failed 0 times of 30; `start` then `delete --force` 0 of 30 (v0.1.1 0 of 12 this time); `stop --force && start` 0 of 20; 200 MB written right before `stop` read back the same 24 times of 24, with no recovery. The last two ran fewer than 30 rounds: vmnet gives each start a new subnet and holds it for an hour, and the 65th start within it fails (`vmnet network: status 1001`), a bug of its own. The guest's unit tests pass in the VM.
