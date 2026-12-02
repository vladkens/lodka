Done: 2026-12-03

# A gone client drops no other connection

The vsock device takes the connections waiting for the guest in one batch, and the first that failed to set up ended the batch: the ones after it were dropped. A client that closed before its turn fails there, as macOS refuses buffer sizes on a socket whose peer is gone (EINVAL), so a connect-and-close on Docker's socket during a burst on a forwarded port dropped the burst's connections behind it: each got nothing, and the log said the guest refused it, though the guest never saw it. Found by an independent review of #28. Done when a gone client in a batch drops nothing, its own request included.

## Decisions

- A client gone before its turn that left a request still goes to the guest, with the default buffer sizes: it may have written one before it closed (`docker kill` that doesn't wait for the answer), and the guest gets it and then the end. A gone client that left nothing is dropped: passed on, a storm of connect-and-close on Docker's socket (9000 a second on M2) became a guest connection and a thread each, and the guest fell a minute behind. A stream that can't be made non-blocking is dropped alone, logged.
- On macOS an `accept` out of files closes the connection it took, so the comment that it waits in the listener's queue was wrong. The pause stays, so the loop doesn't spin, and Docker's socket gets the same pause; it had none.

## Tasks

- [x] 1. Keep the gone client, skip only a stream that fails to set up; a unit test with a gone client that left a request before a live one.
- [x] 2. The pause on Docker's socket after a failed `accept`.
- [ ] 3. On M2: a burst on a forwarded port while clients connect to Docker's socket and close at once, #28's build against the branch.

## Checks

- `make check`, `make test`; the new test fails on main with EINVAL.
- On M2: ab at 200 on a forwarded port, three rounds, with a connect-and-close loop on Docker's socket; refusals in `lodka.log` and ab's failures, main against the branch.

## Result
