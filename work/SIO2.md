---
id: SIO2
kind: slice
title: "server-io 2: a pipelined rt client (outstanding requests by transaction id); fsd's and netd's back-end calls use it"
area: ipc
horizon: long
complexity: M
change_risk: M
epic: server-io
blocked_by: [SIO1]
refs: [SIO0, OD280, R4, svc, docs/prompts/sync-scale.md]
---

**What.** OD280 D7: servers stay single-threaded, and their calls to other servers stop blocking them.
- **The client.** An `rt` client keeps up to N outstanding requests on one channel, each with its own transaction id. It hands
  each reply to the waiting continuation (a callback or a state token the server's loop owns).
- **Waiting.** The server's port binds the back-end channel, so a reply is one more event in the loop (`rt::service::run` grows a
  hook for back-end channels).
- **Users.**
  - fsd's calls to the block server (SIO3 builds on this);
  - netd's calls to its back ends (`random`, the driver's control channel, where it calls synchronously today; find them);
  - any other server that waits synchronously inside a request handler. List the ones changed and the ones left, with reasons,
    in the PR.

**Acceptance, written first.**
- A host test with a fake back end over in-memory channels (the `svc` test pattern): 32 outstanding requests answered out of
  order are each delivered to their own continuation; a back end that dies fails every outstanding request with UNAVAILABLE.
- The fs and net suites stay green.

**Review.** Default. **PR.** One PR into `epic/server-io`.
