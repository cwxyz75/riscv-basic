# R: the service runtime (specification draft, v0)

Version: v0, decided 2026-11-14 (OD84; the owner answered section 4: yes to every recommendation). Originally a draft written unattended. Decision
OD77 (a shared service runtime, accounted connections) fixes the direction; this file gives the shape. Basis: design review findings D7, D8, D11, D12 (`docs/records/reviews/2026-11-14-design-review.md`)
and a reading of the five server loops (`memfsd`, `consoled`, `launcher`, `devmgr`, `blkd`).

## 1. What the five loops have in common (read from the code)

* One **port**; each served channel is bound with `READABLE | PEER_CLOSED` and a key (`memfsd::Server::bind`).
* A **connection table** keyed by that key: the channel handle, per-connection state (`memfsd::Conn`: the node
  and rights it serves), and a cap on the number of connections (`MAX_CONNECTIONS` 200).
* A **held reply** when the client's queue is full (`memfsd::Pending`, `PENDING_TIMEOUT`, `PENDING_CAP`): no further
  requests are read from that connection until it drains, and the channel's WRITABLE signal cannot be trusted
  for this (T28), so a timer polls instead.
* **Protocol violations** end the connection (or, for `launcher`, the whole service: T30).
* A refusal to serve a handle that is not a channel end we can read and write, or both ends of one channel
  (`memfsd::add_conn` probes with a zero-sized read).
* A `rt::startup` read of the roles, then `port_wait` with a deadline, and exit when the last client is gone.

They differ in: backpressure (poll, timed wait, drop-oldest in `consoled`, exit in others), the violation policy,
and what a "connection" is (a node in `memfsd`, a tty session in `consoled`, the one client in `launcher`).

## 2. Proposal

`rt::service` (a module of `rt`, `no_std` + `alloc`, `forbid(unsafe_code)` apart from the syscalls it wraps):

```text
trait Service {
    type Conn;                                  // per-connection state
    fn open(&mut self, ctx: &mut Ctx, first: &Handles) -> Result<Self::Conn, Refuse>;
    fn request(&mut self, ctx: &mut Ctx, conn: &mut Self::Conn, req: Request<'_>) -> Action;
    fn closed(&mut self, ctx: &mut Ctx, conn: Self::Conn);
}
enum Action { Reply(Reply), Hold(Reply), Close, Violation }   // one backpressure and violation policy
struct Server<S: Service> { port, table, accounts, limits, ... }
impl Server { fn run(&mut self, deadline policy) -> ExitReason }
```

* **One backpressure policy** (settles T28): a reply the peer's queue cannot take is *held*; the connection is not
  read again until it drains (polled on a timer, not by WRITABLE); held bytes are counted against the account
  (section 3); a hold older than a timeout ends the connection. `consoled`'s drop-oldest output stays a service-
  specific choice (it is a stream, not a request/reply).
* **One violation policy**: a malformed frame, a wrong handle count or an unexpected op closes that connection
  and counts against its account; it never ends the service (retires T30's launcher-exits-on-violation).
* **Request/reply is real**: the typed client side (`rt::service::Client`) does `channel_call` with a transaction
  id, so the call path the kernel can optimise (OD73's hand-off) has callers.
* **Held-handle and endpoint hygiene** (`add_conn`'s probe, both-ends-of-one-channel) lives in the library once.
* **`consoled` is not ported** (decided while building): it is a bridge between two byte streams with its own drop-oldest output policy and a handful of fixed objects on its port; only its control channel is request/reply. The runtime serves request/reply services; a stream bridge keeps its loop.
* **Supervision is not in this slice**: restart strategies come with the registry (slice SD).

## 3. Accounted connections (OD77, finding D11)

Servers cannot tell clients apart (INVARIANTS H5), so every server limit is a pool one client can drain. The
mechanism: a **root connection** is minted for a program by whoever starts it (the shell or launcher) with an
`Account` request (`account = open_account(parent_conn, limits)`); every connection opened or cloned from a
connection inherits its **account**; limits (connection count, held bytes, requests in flight) apply per account,
with a smaller total pool shared by all accounts. No identities exist: an account is only "the set of
connections descended from this root".

Proposed wire change (file protocol, S4-SPEC section 7): a new op `Account(limits)` on a directory connection
(`op 8`) answered with a fresh root connection to the same node; `Open`/`Clone` from an accounted connection are
charged to its account. Rights are unchanged. A server that does not support accounts answers `NOT_SUPPORTED`.

## 4. Open questions for the owner (all answered 2026-11-14: yes to every recommendation)

Decided: (1) a fixed default per account, about 16 connections and 64 KiB held, overridable per program by the launcher, the parent job's limits as the outer cap; (2) accounts nest, a child's limits only shrink and are charged to the parent's; (3) the `Service` trait, with a service free to opt out of the default reply policy (`consoled`); (4) one thread per port until the wake-one baton exists, then a thread pool per port (T60); (5) port `memfsd` first, then `consoled`, `launcher`, `devmgr`, `blkd`; and the `Account(limits)` op (op 8) of section 3 is approved.

1. **Account limits and defaults**: what are the per-account connection and held-byte limits, and who sets them
   (the launcher per program, a fixed default, the parent's job limits)?
2. **Do accounts nest** (an account's holder minting sub-accounts for its own children), as jobs do?
3. **Library or macro**: a `Service` trait with callbacks (above), or a plain event loop the service drives itself
   (closer to today's code, less to learn, less enforced)? I propose the trait.
4. **Multiple threads per service**: one loop per port, or a thread pool sharing a port? That needs the wake-one rule
   (W-SPEC PW) to avoid duplicate wakes; until then one thread per port.
5. **Order of porting**: `memfsd` first (the most complex, the proof), then `consoled`, `launcher`, `devmgr`, `blkd`.

## 5. Acceptance (to write before code)

`memfsd` passes all its existing tests unchanged on the library; a client that opens connections without end
exhausts only its own account (a new QEMU test with two clients); a slow client stalls only itself and is cut off
after the hold timeout, everywhere the same; the same violation behaviour for every ported server (table-driven
test); leak checks exact; a request/reply round-trip benchmark on `channel_call` (the W step-0 ping-pong's
cousin); host tests of the library's pure parts (held-reply queue, account arithmetic, the connection table).

## 6. Steps

0. This spec, once the questions are answered. 1. The library's pure core (connection table, accounts, hold queue)
with host tests. 2. The runtime around it (port loop, held replies, the typed client). 3. `memfsd` on the library;
accounts in the file protocol. 4. The other servers. 5. Documents; T28 and T30 resolved or narrowed.

## Amendment 2026-11-29: a request that timed out may still have taken effect (OD189, Q-REVIEWLEFT 5) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-11-29, answering Q-REVIEWLEFT: "5b yes"); an agent may not amend a spec without it.**

Every request of the protocols this document defines follows one rule. A client that stops waiting for a reply (a timeout, a cancelled wait, a closed handle) does not know whether the server acted: the request may or may not have taken effect. Every request that changes state is therefore either idempotent (doing it twice leaves the same state as doing it once) or carries a request id chosen by the client; the server remembers the outcome of a connection's recent request ids, and a retry with an id it remembers returns the first outcome without acting again. Requests that only read are always safe to retry. Each request's description says which of the two it is.

## Amendment 2026-11-29: Account narrows rights as Clone does (OD194, T299) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-11-29, answering T299: "let's do B"); an agent may not amend a spec without it.**

Section 3, the paragraph "Proposed wire change". The sentence "Rights are unchanged." is withdrawn. `Account(rights, limits)` (op 8) is a `Clone` whose new connection is the root of a new account, as S4-SPEC section 7 defines it: its rights field names the rights of the new root, which must be a subset of the rights of the connection the op is sent on (more is refused, exactly as for `Clone`). Minting an account and narrowing its rights are one step, so whoever mints an account for a program chooses that program's rights at the same moment.

## Amendment 2026-12-15: accounts have no fixed defaults; held bytes pay for everything a server keeps (OD409) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-12-15: "Take it for granted that the spec changes are approved", for the limits plan); an agent may not amend a spec without it.**

1. **Section 4, decision (1), "a fixed default per account, about 16 connections and 64 KiB held, overridable per program by the
   launcher".**
   - An account's default is no limit of its own in every field. A limit of `u32::MAX` in any field means none of its own and is allowed
     under any parent; only a finite limit above the parent's room is `BAD_REQUEST`.
   - A server's root account (its pool) has no limits, except where a figure is the shape of a driver (a block driver's one request at a
     time).
   - A session whose profile sets a quota gives each program's account, on every file server, held bytes of an eighth of the quota and file
     bytes of the quota. Every program gets the same account; none is chosen by its name.
2. **Section 3, "limits (connection count, held bytes, requests in flight) apply per account, with a smaller total pool shared by all
   accounts".**
   - **Held bytes** are every byte a server keeps for an account: replies held for a slow reader, request-id outcomes, the records of its
     sub-accounts (each charged to its parent's chain), and published names, views and queued reads. A chain of accounts is therefore paid
     for by the accounts above it, and there is no count of accounts.
   - A server admits new state for a client (a connection, an account, a held reply, an entry of a table) only when its heap can grow;
     otherwise the request is `NO_MEMORY`, and the server never ends because of a client.
   - A charge walks the account's chain of ancestors. That is work in the server, bounded by the held bytes wherever an account above has a
     limit.

## Amendment 2026-12-16: an account chain is at most 16 deep (OD414) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-12-16: "16 is fine, let's make that call"); an agent may not amend a spec without it.**

1. **Section 4, decision (2), "accounts nest, a child's limits only shrink"**: an account chain is at most 16 accounts deep, the server's root
   account being level 1, as the job tree is (SCHED-SMP-SPEC 3.11). An `Account` request whose new account would be the 17th level is refused
   with `QUOTA` and changes nothing. A charge or a check walks only the accounts of the chain that have a limit of their own, so its cost is
   bounded by the depth, never by the number of accounts.


## Amendment 2026-12-17: local clients do not resend; a timeout still means the outcome is unknown (OD421) — **user-approved**

**This amendment was made with the project owner's explicit approval, given in conversation on 2026-12-17.** Asked "May I add dated amendments to all eight?" (SCHED-SMP-SPEC, W-SPEC, R-SPEC, NET-DESIGN, S4-SPEC, SD-SPEC, OS-ARCHITECTURE, KERNEL-V1-SPEC), the owner answered "Amend all eight". The design is the owner's choice the same day, "Out-of-band reply ids", over keeping OD379's reserved id bit. An agent may not amend a spec without such approval.

**Local clients do not resend, and servers keep no table of request ids.** This replaces the rule of the amendment of 2026-11-29 (OD189, OD193) that a state-changing request be idempotent or carry a client-chosen id, which the server remembers so that a retry gets the first outcome. A `channel_call` now has one outcome or none: the kernel delivers its reply to the caller alone (the reply id, OD421), withdraws a request the server has not read when the call is abandoned, and keeps an interrupted call so that it can be resumed rather than sent again. What stays is the warning: **a call that ends with TIMED_OUT has an unknown outcome**, since the server may have acted. A program that needs to know asks the server about the state. It does not resend the request. The request-id tables (`proto::retry`, `svc::IdTable`, `svc::Standalone`) are deleted, and so is `docs/reference/REQUEST-IDS.md`.

## Amendment 2026-12-17 (second): request and reply by reply id (OD421) — **user-approved**

**This amendment was made with the project owner's explicit approval, given in conversation on 2026-12-17.** Asked "May I add dated amendments to all eight?" (SCHED-SMP-SPEC, W-SPEC, R-SPEC, NET-DESIGN, S4-SPEC, SD-SPEC, OS-ARCHITECTURE, KERNEL-V1-SPEC), the owner answered "Amend all eight". The design is the owner's choice the same day, "Out-of-band reply ids", over keeping OD379's reserved id bit. An agent may not amend a spec without such approval.

**A reply is addressed by a reply id the kernel issues, never matched by the message's bytes** (QNX's `rcvid`; OD421, which revises OD379):
- A request written by `channel_call` is a *call*. A read that takes it also returns a **reply id**: a 64-bit number the kernel issues per channel pair, never reused within it, which names that call. For any other message the reply id is 0.
- The server answers with `channel_reply(channel, reply_id, bytes, handles)`, or with `channel_reply_wait` naming the reply id. The kernel finds the live call and gives the reply to it. **A reply never enters the channel's queue**, so no other reader can take it and none is left behind.
- If the call has already ended (it timed out, was abandoned, or its thread died), the reply is not kept. The server is answered CALLER_GONE, and the handles the reply carried are closed, so state the server granted through them comes back to it as PEER_CLOSED.
- **The kernel never reads a message's bytes to match a call.** There is no transaction id the kernel interprets and no reserved bit. A plain `channel_write` is never a reply. Protocols may keep an id field in their headers for their own use, for example plain-write pipelining (SIO2), and the kernel ignores it. `channel_read_txid` is removed.
- **An interrupted call.** If the server has not read the request, the kernel withdraws it: the request leaves the server's queue, its handles go back to the caller, and the call answers NOT_DELIVERED. If the server has read it, the call answers INTERRUPTED and is kept, together with its reply when one comes. A thread keeps at most four such calls, and a fifth abandons the oldest. The thread resumes one with `channel_call_resume`, which does not send again. Thread exit, or closing the handle the call was made through, abandons them.
- **Two new statuses:** CALLER_GONE (-17) and NOT_DELIVERED (-18). -16 stays retired (OD419).

`rt::service`'s typed client and server follow: the client calls `channel_call` and does not choose an id the kernel looks at. The server replies through the reply id its read returned.

## Amendment 2026-12-20: a call that times out says whether the server had the request (OD431) — **user-approved**

**This amendment was made with the project owner's explicit approval, given in conversation on 2026-12-20.** Told that the `ipc-kernel` epic needs amendments to KERNEL-V1-SPEC (section 2.5, where the queued-bytes row goes; section 4.7, what a socket charges; the call, for timeouts; and the list of calls), the owner answered "i am OK with all the spec changes and your recommendations". The drafted text, which also changes S9-SPEC, NET-DESIGN, NET-SPEC, OS-ARCHITECTURE, S4-SPEC, R-SPEC, SD-SPEC and SCHED-SMP-SPEC and settles the details in OD440, is in `docs/records/spec-drafts-2026-12-20.md`; the owner answered "Approve all drafts". The approval covers these amendments and no other. An agent may not amend a spec without it.

It changes the amendment of 2026-12-17 (OD421). The kernel's rule is KERNEL-V1-SPEC's, as amended the same day.

1. "What stays is the warning: **a call that ends with TIMED_OUT has an unknown outcome**, since the server may have acted." is replaced by this:
   - **A call that ends with TIMED_OUT says whether the server had the request.** Its second result is 1 when the server had not read it: the kernel took it back, the server never sees it, and its handles are back in the caller's table. Nothing happened.
   - Its second result is 0 when the server had read it. Then the outcome is unknown, since the server may have acted.
   - "A program that needs to know asks the server about the state. It does not resend the request." stands, for the second case.
2. "withdraws a request the server has not read when the call is abandoned" also holds for a call whose deadline passes and for a caller that is killed.
