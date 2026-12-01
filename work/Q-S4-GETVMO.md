---
id: Q-S4-GETVMO
kind: decision
title: S4-SPEC section 3 still describes GetVmo as a handle to the whole boot image (T307 A built one VMO per file)
area: security
horizon: long
refs: [T307, T29, OD213, OD221]
---

Found while building T307 A (2026-11-30). `docs/specs/S4-SPEC.md` (the file-protocol paragraph, `15 GetVmo`) says the reply
carries "a read-only handle to the *whole* boot image VMO, `a` = the file's offset". T29 (T263, moved to T307) was the fix
the owner planned for that leak: memfsd now hands out the file's own VMO, a read-only PRIVATE child of the image over the
file's pages, with `a` = 0 (OD221). The spec text was not changed (agents may not edit specs). The same paragraph's "16-byte
aligned data" (section 3, the image layout) still holds: the image is now page aligned, which is also 16-byte aligned.

Options: (a) amend S4-SPEC's GetVmo sentence to "a read-only handle to a VMO holding the file's bytes at offset `a` (memfsd:
the file's own pages, offset 0) and the payload its length", and optionally the layout sentence to "page-aligned data,
zero-padded"; (b) leave the spec as written (the wire shape is unchanged; only what the handle shows narrowed).
Recommendation: (a), so the spec matches the authority the system gives out.
