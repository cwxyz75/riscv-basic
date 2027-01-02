# Spec amendments for Files, asked-for waits, `fork` and program loading, 2026-12-21 (approved; appended by each ticket)

**Approved by the owner on 2026-12-21** ("Approve the drafts", on this third version; OD447). The design is OD445 and OD446. The approval covers the text below and no other change to a spec.

**How it reaches the specs.** The pull request of the ticket named in a heading appends that amendment to the end of its spec, word for word, so that a spec changes with the code. It drops "*draft; ...*" from the
heading, writes "**user-approved**" in its place, and puts this paragraph under it:

> **This amendment was made with the project owner's explicit approval, given in conversation on 2026-12-21** ("Approve the drafts"), on the text in `docs/records/spec-drafts-2026-12-21.md` (OD447). The approval
> covers that text and no other. An agent may not amend a spec without it.

The ordinals in the headings are names, kept as they are whatever order the tickets land in. If building a ticket shows that its text is wrong, stop on that part and ask: do not adjust the text.

## KERNEL-V1-SPEC

### Amendment 2026-12-21: a File is an object of its own (OD445) — *draft; STR20*

It adds to sections 3.5, 4.3 and 4.4, and replaces the sentences it names.

1. **A File** is a kernel object: what a file server lets others hold of a file's VMO. `file_create(vmo, rights, job) -> file` makes one from a VMO, never from a File. It never carries
   COMMIT, RESIZE or WAIT.
2. A File can be mapped, a stream can be made from it, a private copy can be made from it, and a read request can read it. **No other call moves its bytes**: every other call that takes a
   VMO answers WRONG_TYPE for a File.
3. **A private copy of a File is a File**, made by `file_copy(file, offset, bytes, job, flags)`. Its writes are its holder's own, and a page nobody has written is still the server's. It is written
   through a mapping only. `vmo_create_child` makes children of ordinary memory only.
4. A read request on a File ends at its content size.
5. **Grants bind what is written through a File.** A stream made from a VMO is on the server's side: it needs no grant and raises the limit, as item 5 of the amendment of 2026-12-20 (streams) says of the
   server's own writes.
6. `object_get_info` reports a File's content size, the time it last changed, its holders, and whether it is a private copy, in a topic of its own. A stream's topic says whether it was made from a File.
7. **What this changes in earlier text:**
   - Section 4.3, PRIVATE child: "Allowed across jobs and on pager-backed parents" becomes "Allowed across jobs. A private copy of a file is made with `file_copy`, and may have a pager's VMO as its
     parent". The rest of that bullet holds for both.
   - The amendment of 2026-12-20 (streams). Item 2: `stream_create` takes a VMO or a File. Item 4: in "while the VMO has children" and "A child keeps the pages it owns", the children are private copies. Item 5:
     "Handles it gives to clients are **views**, made by `vmo_create_view`, and those do" becomes "What it gives to clients are **Files**, made by `file_create`, and writes through those do". Item 7: "view"
     becomes "File".
   - The amendment of 2026-12-19 (the code-creation policy): "PRIVATE child" includes a private copy.

### Amendment 2026-12-21 (second): a wait on another program is asked for (OD445) — *draft; STR21*

It adds to sections 3.5 and 4.4, and to item 5 of the amendment of 2026-12-01 that settled OD234 ("A stranger may map a pager's VMO and a read-only child").

1. `process_map` of a File, or of a VMO a user pager supplies, is refused with NOT_SUPPORTED unless the caller passes **MAY_WAIT**.
2. It is decided at the call. A mapping that was made stays, and its faults ask nothing. The system's own swap is not a user pager.
3. A stranger may map a File over a pager's VMO that is not fully supplied, with MAY_WAIT. A read-only child of ordinary memory is as before.
4. `object_get_info` says what a VMO is: whether a pager supplies it, and each property fixed when it was made that changes how a call on it answers.

### Amendment 2026-12-21 (third): a pager's VMO is a file (OD445) — *draft; STR22*

It withdraws the amendment of 2026-12-02 "a pager's VMO may be RESIZABLE" (OD248). In the amendment of 2026-12-20 (streams) it replaces, in item 4, "takes the flag **FILE**" and "The RESIZABLE flag of the
amendment of 2026-12-02 stays for other pagers", and in item 5, "made with the flag **TRAP_DIRTY**".

1. Every VMO `pager_create_vmo` makes is a file VMO: the largest size, a content size, and pages that need a grant to become dirty. The flags FILE, TRAP_DIRTY and RESIZABLE go.
2. Whether the writer pays stays the pager's choice, with a flag.
3. **No handle to a pager's VMO can be sent in a message:** the one `pager_create_vmo` returns has no TRANSFER, and a duplicate cannot add it. So no `vmo_` call on a VMO that arrived in a message, and no touch of
   a mapping of it, waits for another program to act. A File, a stream and a read request may.

### Amendment 2026-12-21 (fourth): what `vmo_seal` does (OD445, OD446) — *draft; DSC4*

1. In the amendment of 2026-12-17 (third), "**A private child can be sealed**" and its three bullets are withdrawn. In that of 2026-12-20 (second), so are `SEAL_PRIVATE`, the replacement sentence that brings it in, and
   item 4's last sentence. A child made from a handle without WRITE is read-only as before; after a VMO is made, only the seal `WRITE` stops its bytes from changing.
2. `vmo_seal(vmo, seals)` sets Linux's four seals, SHRINK, GROW, WRITE and SEAL, as the amendment of 2026-12-20 (second) says. A File, a private copy included, answers WRONG_TYPE.
3. `WRITE` on a PRIVATE child is refused with BAD_STATE while its parent is not itself sealed against writes. Otherwise a page the child has not written would change after the seal, and item 6 of that amendment
   would be false.

### Amendment 2026-12-21 (fifth): a snapshot of a private copy of a file (OD446) — *draft; STR23*

It adds to section 4.3's SNAPSHOT child.

1. A SNAPSHOT of a private copy of a file fixes the pages the copy has written. A page neither has written is still the file's, and follows it, for both. This holds whether or not a pager supplies the file.
2. It is made by `process_clone_region` only, for `fork`. A SNAPSHOT of a pager's own VMO is refused, as before.

### Amendment 2026-12-21 (sixth): how a program's image is loaded (OD446) — *draft; DL4*

It replaces, in the amendment of 2026-12-17 (third), "Its relocated and writable segments are private children, charged to the process's job as they are made, and exactly once sealed."

1. "Its relocated and writable segments are copied into ordinary VMOs of the process's job, charged whole as they are made. A relocated segment that ends read-only is mapped without write, and no handle that could write
   it is kept."
2. Whoever loads a program for another reads the program's file with read requests, and never touches a mapping of it: a client's file cannot stop the loader.

## S4-SPEC

### Amendment 2026-12-21: opening a file hands out a File (OD445) — *draft; STR17*

This takes the place of the text the owner approved for STR17 on 2026-12-21, which said "a view of the file". The change is the word and what follows from it.

1. The reply to an `Open` of a regular file carries one handle: a **File** (KERNEL-V1-SPEC, the amendment of 2026-12-21) with READ if the connection has READ and WRITE if it has WRITE. The client
   makes its stream from it, in its own job. A file of the boot image has a File with READ only.
2. In the amendment of 2026-12-01, `GetVmo` answers "with a handle to **the file's own VMO**": that becomes "with a **File** over the file's own VMO". Its rights are as that amendment gives them. The operation
   keeps its name.
3. In the sixth amendment of 2026-12-20, "a view" becomes "a File", and item 3's "The server keeps no count of its own, since it hears of a closed connection later and a stream may outlive its
   connection" becomes "The server counts its writable connections through the write File it keeps for them".

**Applied 2027-01-02.** The fourth amendment (`vmo_seal`), not appended by its ticket, was appended word for word. The sixth (program loading) was appended to KERNEL-V1-SPEC as "Amendment 2027-01-02: how a program's image is loaded", rewritten to what the code does: the text above differs from it (who reads with read requests, when a segment is copied, a File's bytes on the server's word, a File without EXECUTE, the dynamic loader). The owner answered "all approved" to the waiting amendments that day.
