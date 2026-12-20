---
id: STR2
kind: slice
title: "Kernel: grants. A stream write past what the file server has allowed sends it a request and sleeps until it grants a range or fails it, so quotas hold with no message per write"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: streams
blocked_by: [STR1]
refs: [STR0, STR1, OD394, OD410, OD417, OD419, INVARIANTS, SYSCALLS]
---

## Today

- memfsd checks four things on growth: the largest file, half of RAM in all, the client account's bytes (in 16 KiB chunks), and the commit
  (`memfs/src/lib.rs`, `resize_for`, `held_of` :376). A write that goes straight to the VMO skips them all.
- A pager object already has what a request needs: a channel, waiters indexed by `(VMO uid, page)`, an unsent list written when the channel
  has room, and an end for kill, pager death and the VMO going (`ksys/src/pager.rs:976`, `:1634`, `:2002`; `kernel/src/user/pagers.rs:311`).
- The index sends one request per key, so two kinds of wait **cannot share a key**: the second would never be sent, and the first's answer would end it.

## The change

1. **Attach.** `pager_attach_grants(pager, vmo, key)`: an ordinary resizable VMO gets `limit = content` rounded up to a page, and `FileRec.granter = (pager, key)`. **Do not set `Vmo::pager`**: reclaim, swap, dirty marks and supply all read it. The note that tells a pager its VMO went reads `FileRec.granter` too, with its room made at the attach.
   It stays an ordinary VMO, reclaimed and swapped as before. MANAGE on the pager, RESIZE on the VMO.
2. **A second wait index** in the pager object, for grants, keyed `(uid, page)`, using the same node, unsent list and end-of-life code. Give
   `flush_step` the kind (`ksys/src/pager.rs:1634` hard-codes READ, and clamps the length to the VMO's pages, which must not happen to a GRANT). `begin_look` asks "is the page there" for a READ; for a GRANT it asks "is `limit` still short of what this writer needs". The new request kind is `GRANT = 3`: key, offset, length, 3, flags.
3. **Asking.** A stream write whose chunk ends past `limit` posts one request for `[limit, end of the whole write)` and sleeps on the
   grant index, holding the append hold and no lock. The wait ends by a grant, a failure, a kill, an interrupt, the pager's death (PEER_CLOSED) or the VMO going.
4. **Answering.** `pager_grant(pager, vmo, offset, length)` raises `limit` and wakes the waiters the new limit covers, found by key range.
   `pager_fail` takes the kind and gives the status to the waiters of that range. A grant may exceed what was asked: the server grants ahead. Limits are whole pages. An `offset` above the current `limit` is BAD_STATE, so a grant never covers a gap the server took back; the call returns the new limit, which the server accounts by.
5. **Taking back.** `pager_revoke(pager, vmo, offset) -> new limit` lowers `limit` to no less than `content`, so unused grant returns to its
   account. It never waits for a writer. A request already sent names the old limit: the server answers it from the limit `pager_revoke` returned.
6. The server's own writes through `vmo_write` and `vmo_set_content_size` never ask: they raise `limit` with them.

## Acceptance

- **Host** (`ksys/tests/grant_calls.rs`, `kcore/tests/pager_index.rs` extended): a write inside the limit sends nothing; a write past it sends
  exactly one request; a partial grant gives a short wait and a second request only for the rest; `pager_fail` with NO_SPACE ends the write
  with the bytes already granted, or the status if none.
- **Loom:** a grant racing the waiter's link, and the pager's death racing both: no lost wake. Negative control: link after the check.
- **Suite:** `a_write_past_the_grant_waits_for_the_server`, `a_server_that_dies_fails_the_waiting_write`,
  `an_interrupt_ends_a_wait_for_a_grant`, `a_revoke_then_a_grant_leaves_no_gap`, `a_thousand_small_appends_inside_one_grant_send_one_request`.
- **Mutation check:** share the READ index, and the "never requested" case hangs the model's liveness check.
- INVARIANTS: `content <= limit`. Census boot. **Fable review.**
