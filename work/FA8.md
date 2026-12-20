---
id: FA8
kind: slice
title: "The request-path daemons on falloc: consoled (proto::tty's buffers become fixed rings), launcher, devmgr, authd (auth's own ROMix replaces the scrypt crate), registryd, procd, memd, devd, clockd, rngd and blkd"
area: ipc
horizon: long
complexity: M
change_risk: M
epic: falloc
blocked_by: [FA5, SKT0]
refs: [FA0, FA1, FA4, FA5, OD422, T379, D20, RFC7914]
---

**The owner's ruling (2026-12-17, OD422):** auth gets its own ROMix. The `scrypt` crate links `alloc` unconditionally (its lib.rs:53)
and does three `vec!`s per call (:108-112), the largest N·r·128 bytes, about 16 MiB at our parameters. It does this on every password
check and set (`auth/src/lib.rs:79-82`).

## Today, and the change, per daemon (research of 2026-12-17)

1. **consoled** (`init/src/bin/consoled.rs`; its buffers are in `proto::tty`):
   - **Today:**
     - `out: VecDeque<u8>` grows a byte at a time (`tty.rs:139`), capped at `OUT_CAP` = 16 KiB;
     - `take_out` does `format!` for its "dropped" notice and `drain(..n).collect()` (:279-288);
     - there is an `echo` `Vec` (:248) and pushes in `input.deliver` (:232-260);
     - in consoled: `serial_buf.clone()` (:136), `scroll.clone()` on attach (:195), and `extend_from_slice` on `scroll` and `deliver`
       (:113, :245, :309).
   - **Change:**
     - fixed rings, allocated at startup, for out (16 KiB), scroll (8 KiB), deliver (4 KiB) and the canonical line (`CANON_MAX`
       4095);
     - `take_out(&mut [u8]) -> usize` into a 512-byte stack buffer;
     - the notice formatted on the stack;
     - an attach copies the scroll ring into the reply buffer, with no clone.
   - Nothing on the request path allocates after startup.
2. **launcher** (`init/src/bin/launcher.rs`):
   - `spawn_for` already reserves (:170-178).
   - `tick()` collects a `gone` `Vec` (:117-122). Replace it with a removal loop (`first_key_value` and `remove`, or FMap's
     `retain`-style removal that allocates nothing).
   - The offload task's allocations are FA5's.
   - In the request thread, `hs[1..].to_vec()` (:261) and `Startup::decode_head` become reserved `FVec`s and FA4's decoders, answering
     NO_MEMORY.
3. **devmgr** (`init/src/bin/devmgr.rs`):
   - **Connect:** `bound.push` (:853) runs **after** `try_add_conn` succeeds. Reserve `bound` first.
   - **LIST_PCI** (:943-954): encode straight from the iterator into one reserved reply (FA4's `encode_*_into`), with no collect.
   - **The claim path** (the `give` pushes, `dma_pages.to_vec`, irq collect, `format!` in error prints, :1202-1271) and `start_blkd`
     (:1336-1377): reserve from the handle counts.
   - **Startup** (`read_dtb`, `pci_enumerate`, `rtcs`) uses `or_abort`.
   - The FDT and IOMMU calls use FA3's crate.
4. **authd and auth:**
   - **ROMix.** Write scrypt's core in `auth/src/romix.rs`: Salsa20/8 BlockMix and ROMix (RFC 7914 sections 3-5), about 60 lines. It
     works over a working buffer that **authd reserves once at startup**: `128·r·N + 256·r` bytes for our parameters, with `or_abort`.
     - Keep `pbkdf2`, `hmac`, `sha2` and `salsa20` from crates, all alloc-free with default features off. Add them to FA2's whitelist,
       with versions and "no alloc".
     - **Remove `scrypt`** from auth's dependencies, keeping it only as a dev-dependency, for the differential test below.
     - The working buffer is used by one request at a time. authd is single-threaded on `rt::service`, so there is no lock. Write that
       into a comment.
   - **Replies:** the per-request `String` replies (`auth/src/service.rs:61-131`) and `Store::set`'s `String::from` and push
     (`auth/src/lib.rs:237`) move to `FString` and `try_format!`, answering NO_MEMORY.
   - **Startup** (the image copy, `Store::parse`) uses `or_abort`.
5. **registryd:** replace `Rc::new(view)` (:300) by storing views in an `FMap<ViewId, View>` that connections refer to by id, counted
   per connection. A view's last reference goes with its connection. The pending-opens queue NR11 adds is built on falloc from the
   start; whichever ticket lands second adapts.
6. **procd, memd, devd, rngd and blkd:** their request paths are already mostly fallible through probes (`tree_ask`, `try_copy`,
   `try_box`). Move each probe-then-allocate onto falloc's real `try_*`, and `try_box` onto `FBox`. `blkd`'s bring-up uses `or_abort`.
7. **clockd:** no allocation of its own. It just moves to `daemons/`, and confirms it is clean.

## Acceptance

- **Host:**
  - `auth/tests/romix.rs` runs RFC 7914 section 12's test vectors.
  - A differential test against the `scrypt` crate (dev-dependency) over random passwords and salts at small N.
  - `failalloc` sweeps for `proto::tty`'s operations and auth's `Store::set`.
- **Suite:** each daemon in this ticket gets an out-of-memory case in `a_server_out_of_memory_refuses_and_lives` (or a sibling): in a
  capped job it refuses with NO_MEMORY and then serves again. For authd that means a password check under pressure answers NO_MEMORY
  or the right result, and never aborts.
- These daemons and their crates (`auth`, the `proto::tty` part) leave the not-yet list. scrypt leaves the daemons' closure (check:
  whitelist updated).
- **Default review.** The ROMix code gets the differential test above as its independent oracle.

**2026-12-20 (OD433).** Runs after `sockets`. `procd` gets its process server half in SGN6, as a new daemon built on `falloc`; convert the `/proc` renderer only.
