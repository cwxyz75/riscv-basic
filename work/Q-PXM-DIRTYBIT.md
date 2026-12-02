---
id: Q-PXM-DIRTYBIT
kind: decision
title: Pager dirty tracking write-protects clean pages (the W bit) instead of clearing D; KERNEL-V1-SPEC's amendment text names the D bit. Amend the text, or change the mechanism?
area: kernel
horizon: long
epic: posix-memory
refs: [T317, OD249, OD239, KERNEL-V1-SPEC, INVARIANTS]
---

**Found by T317 (2026-12-02), building the kernel PR.** The 2026-12-02 amendment of KERNEL-V1-SPEC section 4.4 says a page "is clean when it is
supplied; a store through a mapping (the fault the hardware's Svade rule raises for a leaf with D clear) or a `vmo_write` makes it dirty". T317's text
says the same ("a writable mapping maps it with D clear, so the first store takes the Svade fault ... the state is taken from the entry"). The observable
behaviour the amendment asks for (clean at supply, a store or a `vmo_write` dirties, a begin makes the next store fault, one downgrade shootdown) is built.
The mechanism is not: the kernel maps a **clean page read-only** (W clear in the leaf) and a store takes the ordinary store page fault, which marks the
page dirty and maps it writable. D is never read.

**Why (the weighing, OD239: Zircon, NT, Linux).** (1) **Kernel copies** (`copy_to_user`, `vmo_write`, the IPC and futex paths, everything that goes
through `usercopy::resolve`) write through the direct map, which sets no D bit; the kernel already decides whether a user page may be written by the
translation's W bit (that is how COW and SNAPSHOT write-protection are honoured), so W-clear tracking covers them with no new rule, and D-clear would
need a separate hook on each copy path. (2) **Svadu** (hardware D updating) may be enabled by firmware; with it the hart sets D on a store with no fault
and a clean page whose entry has D clear would be silently dirtied: the text's "taken from the entry" works, but then a begin must clear D and shoot
down the entry, as for W, and a store racing the clear can set D after the pager has read. (3) **Zircon** (`zx_pager_query_dirty_ranges`, writeback
begin/end) and **Linux** (page_mkwrite on a write-protected PTE; clear_page_dirty_for_io write-protects before it writes) both track dirty by write
protection, not by the hardware bit; **NT** keeps the dirty bit in the PTE, but its modified-page writer takes the PTEs' dirty bits under the PFN lock
and the file system's own writes mark the page by hand, which is the same two sources this design has. The cost of W-clear is one extra (cheap)
store fault per page per clean-to-dirty transition; D-clear has the same one.

**Options.** (1) Amend the amendment's parenthesis to "(the store page fault on a leaf with W clear)", and T317's text likewise. (2) Rework the kernel to
map clean pages writable with D clear and track D (a larger change, with the kernel-copy hook and the Svadu race above). **Recommendation:** option 1.
Nothing is blocked on this; the host and shuttle tests pin the observable states, not the bit.
