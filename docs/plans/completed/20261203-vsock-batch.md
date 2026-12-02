Done: 2026-12-03

# A gone client drops no other connection

The vsock device takes the connections waiting for the guest in one batch, and the first that failed to set up ended the batch: the ones after it were dropped. A client that closed before its turn fails there, as macOS refuses buffer sizes on a socket whose peer is gone (EINVAL), so a connect-and-close on Docker's socket during a burst on a forwarded port dropped the burst's connections behind it: each got nothing, and the log said the guest refused it, though the guest never saw it. Found by an independent review of #28. Done when a gone client in a batch drops only itself.

## Decisions

- A connection that fails to set up is dropped alone and silently: it is a client that left, and the next ones go on.
- The comment on a failed `accept` said the connection waits in the listener's queue; on macOS an `accept` out of files closes the connection it took. The pause stays, so the loop doesn't spin.

## Tasks

- [x] 1. Skip the failed connection; a unit test with a gone client before a live one.

## Checks

- `make check`, `make test`; the new test fails on main with EINVAL.

## Result
