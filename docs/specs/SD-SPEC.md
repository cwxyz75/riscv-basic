# SD: the service directory and namespaces (specification, v1, 2026-11-14)

Version: v1, 2026-11-14, for slice SD (OD78 direction, OD97 this document). Basis: design review D10 (`docs/records/reviews/2026-11-14-design-review.md`).
The owner's decisions (OD78): a **registry service** holds the directory, not `init`; a service publishes a name by
handing the registry a **listener channel**; a client opens `/svc/<name>` with the file protocol's open-with-endpoint,
which the registry forwards to the listener; a dead service's entry goes stale and the client sees `UNAVAILABLE` and
retries (no queueing in the registry); a program is handed a **view** with only the names it may use (that is the grant);
the startup message's closed `Role` enum gives way to generic named entries. **Deliberately undecided** (with Q-OS10):
passing a service connection to another program, and revocation.

## 1. Why

Today every service is wired by hand: `init` builds the startup messages, the closed `Role` enum names each handle
(`ServiceFs`, `ServiceLaunch`, `ServiceBlk`...), and the shell hardcodes who gets what. A new service (the network stack
of S8) would need a new enum value and new plumbing in every program that uses it, and a service that restarts (T15)
cannot be re-found by its clients (T30). A directory makes finding a service a lookup, makes a restart visible
(UNAVAILABLE, then success), and gives the grant a shape: the view.

## 2. The model

* **The registry** is a service on the service runtime (`rt::service`, OD84). It serves the file protocol as a
  *directory* (`/svc`): `Readdir` lists the names in a connection's view, `Open(name)+endpoint` connects to a service.
  It owns the `svc::Directory`.
* **A name** is a path component under `/svc`: 1 to 64 printable ASCII bytes, no `/` and no space (`valid_name`). The
  directory holds at most 256.
* **Publishing.** A directory connection with the new right `PUBLISH` may send `op 16 Publish(name; listener endpoint)`:
  the service hands the registry the *registry's end* of a fresh channel it listens on. A name whose service is alive
  cannot be taken (no hijacking: unpublish first); a **stale** name is replaced. `op 17 Unpublish(name)` removes one.
  `PUBLISH` is a right like any other: it only shrinks, and whoever starts a service gives it a connection that has it
  (the shell or `init`), not the services' clients.
* **Connecting.** `Open(name, flags, rights)+endpoint` on a connection whose **view** allows `name`: the registry
  forwards the request, with the client's endpoint, to the listener as an `Open` message with an empty path; the service
  serves that endpoint on its own port as a new connection (speaking whatever protocol it speaks: blk, launch, file...).
  The registry never sees the conversation. If the forward fails because the listener is closed, the entry becomes
  **stale** and the client gets `UNAVAILABLE` (new protocol status `-109`); the registry queues nothing, the client
  retries. A name that was never published, or that the view does not allow, is `NOT_FOUND`: a hidden name is
  indistinguishable from a missing one (it does not even answer UNAVAILABLE).
* **Views** are the capability attenuation (`svc::View`): a directory connection has a set of names it may use, or all.
  `op 18 View(names...)` is a `Clone` whose new connection allows exactly the listed names, each of which must already be
  allowed (a view cannot grant what its parent could not use: `BAD_REQUEST`). Views only narrow. **Handing a program a
  view is the grant**: the shell gives each program the view for the services that program may use.
* **Budgets** (OD77, OD84): every connection to the registry, listeners included, is charged to its budget; the
  accounts mechanism of slice R bounds a hostile publisher (names, connections) and a hostile client (connections,
  requests in flight) to what the connection it was given allows.
* **Restart** is visible, not hidden: a restarting service republishes (the stale entry is replaced), and `rt::service`'s
  client side retries on UNAVAILABLE with a bounded back-off. Supervision itself (who restarts what) is a later slice.

## 3. The startup message

The closed `Role` enum (`proto::startup`) names what a kernel-recognised program needs (`Stdin`, `Stdout`, `Stderr`,
`BootImage`, `Serial`, `Tty`, `Job`, `Resource`, the `Blk*` driver authority...). Service connections move out of it:

* The `namespace` list (today only `"."` and `"/"`, at most 4) accepts **arbitrary path prefixes** (validated: absolute,
  components of printable ASCII, no `..`), each naming a directory connection. `/svc` is one of them; `/` and `.` keep
  their meaning.
* `ServiceFs`, `ServiceLaunch`, `ServiceConsole`, `ServiceBlk`, `ServiceDevmgr`, `ServiceInit` stay in the enum for one
  release (so `init` and the existing programs need not change in one step) and are then retired for **clients**; a
  service's *listening* end is still handed in by the process that starts it, as a role.
* A program with no `/svc` entry has no services. There is no ambient directory.

## 4. Invariants (each gets a check)

* **SD1** A view only narrows: for any views `v` and `w = v.restrict(..)`, `w`'s names are a subset of `v`'s
  (`random_walk_against_the_reference`).
* **SD2** A name outside a view is `NOT_FOUND` whatever its state (the same test, and
  `a_hidden_name_is_indistinguishable_from_a_missing_one`).
* **SD3** A live name cannot be taken; a stale one can; every replaced or removed listener is returned to be closed
  (no handle leaks: the QEMU leak checks).
* **SD4** The registry holds no reference to a client's endpoint after forwarding it (the client's and the service's
  connection survive the registry's death; the registry holds only listeners).
* **SD5** Every name and connection is charged to a budget; a hostile publisher or client cannot exceed its own.

## 5. Acceptance (written first)

Publish, open, unpublish; a client sees UNAVAILABLE while a service is down and succeeds after it republishes; a
program whose view lacks a name cannot open it and cannot tell it exists; arbitrary namespace prefixes in the startup
message; the registry tolerates a hostile publisher (many names, a hijack attempt, a listener that never reads) and a
hostile client (floods, malformed frames), with the budgets of OD84; leak checks exact; the existing programs unchanged
(every current test passes).

## 6. Steps

0. This document and OD97. 1. The pure directory logic with model tests. 2. The registry service `registryd` on
`rt::service`: the `PUBLISH` right (bit 16) and ops 16 to 18 in `proto::file` (ops 9 to 15 are the file operations), status `UNAVAILABLE`, a QEMU test with a toy
service. 3. Arbitrary namespace prefixes in the startup message (`proto::startup::valid_prefix`; the launcher validates through the same decoder). 4. The shell grants a
`/svc` view; `memfsd`, `launcher`, `devmgr`, `blkd` publish themselves; clients (`rt::fs`, the shell) reconnect on
UNAVAILABLE. 5. Documents; T15 and T30 narrowed.

## 7. Risks and open points

* Forwarding an `Open` with an endpoint to a listener that is slow or full: the registry must not block on one service
  (a held-reply style bound per listener, with the stale mark on overflow). Settled in step 2 with a hostile-listener test.
* The registry is a single point of finding things (not of conversation): if it dies the connections already made live on.
  Its own restart is `init`'s job in this slice.
* Naming collisions between services started by different principals are the owner's policy to decide when there is more
  than one (who may publish which name); today only the shell and `init` hold `PUBLISH`.

## Amendment 2026-11-29: a request that timed out may still have taken effect (OD189, Q-REVIEWLEFT 5) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-11-29, answering Q-REVIEWLEFT: "5b yes"); an agent may not amend a spec without it.**

Every request of the protocols this document defines follows one rule. A client that stops waiting for a reply (a timeout, a cancelled wait, a closed handle) does not know whether the server acted: the request may or may not have taken effect. Every request that changes state is therefore either idempotent (doing it twice leaves the same state as doing it once) or carries a request id chosen by the client; the server remembers the outcome of a connection's recent request ids, and a retry with an id it remembers returns the first outcome without acting again. Requests that only read are always safe to retry. Each request's description says which of the two it is.

## Amendment 2026-12-03: Q10 is answered: revocation is by proxy (OD264) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-12-03, answering Q-OBJ with D1 (a), D2 (a), D3 (a) and "Approve all six"); an agent may not amend a spec without it.**

The "deliberately undecided (with Q-OS10)" question of this document's introduction is answered (OD264): capability revocation is by proxy, and passing a service connection on is an ordinary handle transfer; a program that must keep the power to cut a connection off passes a proxy connection, not the service's own. The registry needs no revocation mechanism of its own.

## Amendment 2026-12-15: service names are up to 255 bytes and the directory has no count (OD409) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-12-15: "Take it for granted that the spec changes are approved", for the limits plan); an agent may not amend a spec without it.**

1. **Section 2 (line ~24), "1 to 64 printable ASCII bytes, no `/` and no space (`valid_name`). The directory holds at most 256".**
   - A name is 1 to 255 printable ASCII bytes, no `/` and no space.
   - The directory keeps any number of names. Each published name is charged to the publishing connection's account as held bytes (its
     length plus 64) for as long as it is published. A republish of a stale name moves the charge to the new publisher.
2. **Section 2 (line ~38), views.** A view is charged to the connection that asked for it, as held bytes: the length of its names plus 64 a
   name, for as long as the view's connection lives.
3. **Section 2 (line ~43), "the accounts mechanism of slice R bounds a hostile publisher (names, connections) and a hostile client".** The
   accounts bound a hostile publisher by the bytes its names and views cost, and a hostile client by its account; neither is a count.

## Amendment 2026-12-17: an open of a system service waits in the registry until the service is there; clients do not retry (OD420) — **user-approved**

**This amendment was made with the project owner's explicit approval, given in conversation on 2026-12-17.** The owner chose the Fuchsia-style open ("we go the Fuschia way here ... a "blessed" list of system services can be baked into rt so that it knows what to wait forever for"), and answered "Amend all five" to the request to amend SD-SPEC, NET-SPEC, NET-DESIGN, FS-SPEC and S9-SPEC for it. An agent may not amend a spec without such approval.

1. **An open may ask to wait.** `Open(name)+endpoint` carries a wait option. A client sets it for the names of system services, which `rt` lists (`rt::svc::SYSTEM`), and for a name it knows is configured (a volume named in `/etc/mounts`).
   - When the name is not published yet, or its entry is stale (the service died), the registry answers the open at once with OK and **keeps the client's endpoint**, queued under the name in arrival order.
   - When the service publishes (or republishes), the registry forwards the queued opens to its listener in order, exactly as it forwards an open now.
   - The client meanwhile simply makes its first call on its channel. That call waits for its reply like any call, under the caller's own deadline if it gave one.
   - An open without the wait option is answered as section 2 says: NOT_FOUND or UNAVAILABLE at once.
2. **A view still decides.** A wait is queued only for a name the connection's view allows. A hidden name is NOT_FOUND at once, as before, so waiting reveals nothing.
3. **The queue is charged and bounded.** Each queued open is charged to the opener's account, as its connection is (OD77, OD84). A queued endpoint whose client closed its end is dropped when that is seen. An `Unpublish` of a name closes its queued endpoints, and their clients see PEER_CLOSED.
4. **A full listener is not a dead one.** A forward that the listener's queue refuses (SHOULD_WAIT) is held, and goes when the listener is WRITABLE. It is no longer answered UNAVAILABLE. This settles the first risk of section 7.
5. **Superseded:** "the registry queues nothing, the client retries" (section 2, Connecting) and "`rt::service`'s client side retries on UNAVAILABLE with a bounded back-off" (section 2, Restart). A restart is still visible, because a client's open channel to the dead instance is peer-closed. The client opens again with the wait option, and that open is held until the new instance publishes. No client retries on a timer.

## Amendment 2026-12-17 (second): local clients do not resend; a timeout still means the outcome is unknown (OD421) — **user-approved**

**This amendment was made with the project owner's explicit approval, given in conversation on 2026-12-17.** Asked "May I add dated amendments to all eight?" (SCHED-SMP-SPEC, W-SPEC, R-SPEC, NET-DESIGN, S4-SPEC, SD-SPEC, OS-ARCHITECTURE, KERNEL-V1-SPEC), the owner answered "Amend all eight". The design is the owner's choice the same day, "Out-of-band reply ids", over keeping OD379's reserved id bit. An agent may not amend a spec without such approval.

**Local clients do not resend, and servers keep no table of request ids.** This replaces the rule of the amendment of 2026-11-29 (OD189, OD193) that a state-changing request be idempotent or carry a client-chosen id, which the server remembers so that a retry gets the first outcome. A `channel_call` now has one outcome or none: the kernel delivers its reply to the caller alone (the reply id, OD421), withdraws a request the server has not read when the call is abandoned, and keeps an interrupted call so that it can be resumed rather than sent again. What stays is the warning: **a call that ends with TIMED_OUT has an unknown outcome**, since the server may have acted. A program that needs to know asks the server about the state. It does not resend the request. The request-id tables (`proto::retry`, `svc::IdTable`, `svc::Standalone`) are deleted, and so is `docs/reference/REQUEST-IDS.md`.

## Amendment 2026-12-20: a call that times out says whether the server had the request (OD431) — **user-approved**

**This amendment was made with the project owner's explicit approval, given in conversation on 2026-12-20.** Told that the `ipc-kernel` epic needs amendments to KERNEL-V1-SPEC (section 2.5, where the queued-bytes row goes; section 4.7, what a socket charges; the call, for timeouts; and the list of calls), the owner answered "i am OK with all the spec changes and your recommendations". The drafted text, which also changes S9-SPEC, NET-DESIGN, NET-SPEC, OS-ARCHITECTURE, S4-SPEC, R-SPEC, SD-SPEC and SCHED-SMP-SPEC and settles the details in OD440, is in `docs/records/spec-drafts-2026-12-20.md`; the owner answered "Approve all drafts". The approval covers these amendments and no other. An agent may not amend a spec without it.

It changes the amendment of 2026-12-17 (second) (OD421). The kernel's rule is KERNEL-V1-SPEC's, as amended the same day.

1. "What stays is the warning: **a call that ends with TIMED_OUT has an unknown outcome**, since the server may have acted." is replaced by this:
   - **A call that ends with TIMED_OUT says whether the server had the request.** Its second result is 1 when the server had not read it: the kernel took it back, the server never sees it, and its handles are back in the caller's table. Nothing happened.
   - Its second result is 0 when the server had read it. Then the outcome is unknown, since the server may have acted.
   - "A program that needs to know asks the server about the state. It does not resend the request." stands, for the second case.
2. "withdraws a request the server has not read when the call is abandoned" also holds for a call whose deadline passes and for a caller that is killed.

## Amendment 2027-01-02: the stream roles are gone from the `Role` enum (OT6) — **user-approved**

**This amendment was made with the project owner's explicit approval, given in conversation on 2027-01-02:** asked about the spec amendments that were waiting for review, the owner answered "all approved". It was written from the sentence of section 3 found out of date by the one-table work to what the code does, and where it differs from a draft it says what the code does; this final wording was not put to the owner before it was appended. An agent may not amend a spec without the owner's approval.

In section 3, "The closed `Role` enum (`proto::startup`) names what a kernel-recognised program needs (`Stdin`, `Stdout`, `Stderr`, ...)": `Stdin`, `Stdout` and `Stderr` are no longer roles, and their numbers are not used again (S4-SPEC, the amendment of 2026-12-30 (sixth)). A program's standard streams are descriptors 0 to 2 of its bundle.
