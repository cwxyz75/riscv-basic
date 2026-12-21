---
id: DSC4
kind: slice
title: "Kernel: vmo_seal takes Linux four seals (no shrink, no grow, no write, no more seals) on any ordinary VMO, so a receiver can trust a memfd"
area: kernel
horizon: long
complexity: M
change_risk: H
epic: descriptors
blocked_by: [STR0, STR1, STR3]
refs: [DSC0, OD423, T384, INVARIANTS, SYSCALLS]
---

## Today

`vmo_seal(vmo)` (DL3) makes a PRIVATE child read-only for good. Linux's memfd seals protect a receiver from the sender, so only the kernel can hold them: a sender with a WRITE handle goes past anything libc does.
The VMO already counts its writable mappings in O(1) (`write_maps`, T384).

## The change

1. `vmo_seal(vmo, seals)`. **Today's meaning goes** (OD446): sealing a PRIVATE child read-only (DL3) was for DL4's and DL1's RELRO, which no longer need it, and nothing else uses it. Delete `Vmos::seal`, its charge
   conversion, `AddressSpace::seal_vmo` if nothing else calls it, `rt`'s wrapper and DL3's seal tests. `read_only` stays for children made without WRITE. The bits, for an ordinary VMO that is not a pager's, device's or DMA's:
   `SHRINK`, `GROW`, `WRITE`, `SEAL`. They add up and never come off. A bit past those known is INVALID_ARGS. With `SEAL` set, any further call is ACCESS_DENIED.
2. A new right is not needed: sealing needs WRITE, as on Linux.
3. `WRITE` is refused with BAD_STATE while `write_maps > 0` (O(1)), as Linux's EBUSY. A write, a range call or a supply that holds the VMO when the seal is asked for is not a refusal (that would be a "call again"): the seal waits for that hold to end, as `vmo_seal` already waits for a walk, lending the caller's priority, and a hold that starts later sees the seal (OD439).
   **Use a word of its own, not `read_only`:** that flag means "a child charged only for its frames", stops swap-out and changes how faults find pages. Check the seal at each way in, and test each:
   - `write_range`, `vmo_commit`, `range_check` for a decommit (a resize is `SHRINK`'s and `GROW`'s, as on Linux, where `F_SEAL_WRITE` does not stop `ftruncate`), the stream's write;
   - **`supply_hold`**: a VMO used as the *source* of a `pager_supply` has its pages taken, which turns sealed bytes into zeros (`aspace.rs:6229-6262` checks nothing today);
   - `map_policy` and `process_clone_region` for a new writable mapping, and **`process_protect`**: a read-only mapping made before the seal may have a ceiling that allows W, and must not be raised.
   A writable PRIVATE child is still allowed: it changes nothing the receiver sees.
4. `SHRINK` and `GROW` are checked in `vmo_set_size`, `vmo_set_content_size` and the stream's growth. `vmo_decommit` counts as a write.
5. The VMO topic reports the seals, **in the flags word STR21 extends** (OD445): what a VMO is and what is promised about it are read together.
6. **These four seals are for VMOs. A File, a private copy included, refuses them** (WRONG_TYPE, as every `vmo_` call on a File): a page of a copy that nobody has written is still the server's and changes with the file, so
   `WRITE` on it would promise what it cannot keep. A **private child of an ordinary VMO** has the same
   weakness while its parent can be written: `WRITE` on it is refused, BAD_STATE, while its parent is not itself sealed against writes. Without that,
   the approved invariant ("no byte of the VMO seen through any handle or mapping changes") is false for such a child. **The spec text is approved** (OD447): this ticket's PR appends the amendment
   "what `vmo_seal` does" from `docs/records/spec-drafts-2026-12-21.md`, word for word, with its approval paragraph.

## Acceptance

- **Host:** `kcore/tests/vmo_ops_model.rs` with random seals: no byte visible through another handle changes after `WRITE`, and the size moves only as the seals allow.
- **Loom:** a seal racing a writable map: exactly one of "refused" or "sealed with no writable map". Negative control: check the count before the hold.
- **Suite:** `a_write_seal_is_refused_while_a_writable_mapping_lives`, `a_sealed_vmo_refuses_a_stream_write_and_a_decommit`, `seals_never_come_off`, `a_sealed_vmo_is_refused_as_the_source_of_a_supply`, `an_old_read_only_mapping_cannot_be_raised_after_the_seal`.
- DL3's other tests (the code-creation policy) pass unchanged. ABI: a major, since a call loses its meaning. Census boot only if a lock take moves. **Fable review.**
