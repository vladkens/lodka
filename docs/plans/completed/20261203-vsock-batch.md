Done: 2026-12-03

# A gone client drops no other connection

The vsock device takes the connections waiting for the guest in one batch, and the first that failed to set up ended the batch: the ones after it were dropped. A client that closed before its turn fails there, as macOS refuses buffer sizes on a socket whose peer is gone (EINVAL), so a connect-and-close on Docker's socket during a burst on a forwarded port dropped the burst's connections behind it: each got nothing, and the log said the guest refused it, though the guest never saw it. Found by an independent review of #28. Done when a gone client in a batch drops nothing, its own request included.

## Decisions

- A client gone before its turn that left a request still goes to the guest, with the default buffer sizes: it may have written one before it closed (`docker kill` that doesn't wait for the answer), and the guest gets it and then the end. A gone client that left nothing is dropped: passed on, a storm of connect-and-close on Docker's socket (9000 a second on M2) became a guest connection and a thread each, and the guest fell a minute behind. A stream that can't be made non-blocking is dropped alone, logged.
- On macOS an `accept` out of files closes the connection it took, so the comment that it waits in the listener's queue was wrong. The pause stays, so the loop doesn't spin, and Docker's socket gets the same pause; it had none.

## Tasks

- [x] 1. Keep the gone client, skip only a stream that fails to set up; a unit test with a gone client that left a request before a live one.
- [x] 2. The pause on Docker's socket after a failed `accept`.
- [x] 3. On M2: a burst on a forwarded port while clients connect to Docker's socket and close at once, #28's build against the branch.

## Checks

- `make check`, `make test`; the new test fails on main with EINVAL.
- On M2, #28's build against the branch: ab at 200 on a forwarded port (20 000 requests) alone, then beside 50 connect-and-close a second on Docker's socket, then alone after 10 s of them as fast as they go; ab's failures, refusals in `lodka.log`, open files of `lodka _vm`.

## Result

On M2, #28's build: ab alone 0 failed; beside 50 connect-and-close a second 250 of 20 000 failed, logged as refused by the guest; after the storm, alone again, 325 failed, and the log had 377 241 lines of `vsock: Invalid argument`. The branch: 0 failed in all three, nothing logged, `lodka _vm` at 66 open files throughout. Passing on the gone clients that left nothing, as the branch first did, took `lodka _vm` to 92 000 open files in the storm and ab failed for a minute after it. Reviewed by a separate model (Fable 5.2): its finding that a gone client's request was lost is the first decision.
