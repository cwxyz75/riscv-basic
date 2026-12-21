# Draft spec amendments for Files and asked-for waits, 2026-12-21 (for the owner's review)

The owner decided the design on 2026-12-21 (OD445). **None of this is in any spec yet, and the approval of the design is not taken as approval of this text.** Once the
owner approves it, each amendment is appended to the end of its spec with its approval paragraph, by the pull request of the ticket named. STR17, STR20, STR21 and STR22
wait for that.

## KERNEL-V1-SPEC

### Amendment 2026-12-21: a File is an object of its own (OD445) — *draft; STR20*

It adds to sections 3.5 and 4.4, and replaces the sentences it names in the amendment of 2026-12-20 (streams).

1. **A File** is a kernel object: what a server lets others hold of a VMO it runs. `file_create(vmo, rights, job) -> file` makes one from a VMO, never from a File. It never carries
   COMMIT, RESIZE or WAIT.
2. A File can be mapped, a stream can be made from it, a private copy can be made from it, and a read request can read it. **No other call moves its bytes**: every other call that takes a
   VMO answers WRONG_TYPE for a File, `seal` of a private copy excepted.
3. **A private copy of a File is a File**, made by `file_copy(file, offset, bytes, job, flags)`: its writes are its holder's own, and a page nobody has written is still the server's. It is written through a
   mapping only. `vmo_create_child` makes children of ordinary memory only, so no VMO has a pager above it. This replaces, for a pager's VMO, what section 4.4 says of its private children.
   `vmo_seal` is renamed `seal`, and takes such a copy or the VMOs it takes today.
4. A read request on a File ends at its content size.
5. In item 2 of the amendment of 2026-12-20, `stream_create` takes a VMO or a File. In item 5, "Handles it gives to clients are **views**, made by `vmo_create_view`, and those do"
   becomes "What it gives to clients are **Files**, made by `file_create`, and writes through those do". In item 7, "view" becomes "File".
6. `object_get_info` reports a File's content size, the time it last changed, and its holders, in a topic of its own.

### Amendment 2026-12-21 (second): a wait on another program is asked for (OD445) — *draft; STR21*

It adds to sections 3.5 and 4.4, and changes what the amendments that settled OD234 let a stranger do with a pager's VMO.

1. `process_map` of a File, or of a VMO a user pager supplies, is refused with NOT_SUPPORTED unless the caller passes **MAY_WAIT**.
2. It is decided at the call. A mapping that was made stays, and its faults ask nothing. The system's own swap is not a user pager.
3. A stranger may still map a pager's VMO that is not fully supplied, with MAY_WAIT.
4. `object_get_info` says what a VMO is: whether a pager supplies it, and each property that changes how a call on it answers.

### Amendment 2026-12-21 (third): a pager's VMO is a file (OD445) — *draft; STR22*

It replaces, in item 4 of the amendment of 2026-12-20 (streams), "takes the flag **FILE**" and "The RESIZABLE flag of the amendment of 2026-12-02 stays for other pagers", and in item 5,
"made with the flag **TRAP_DIRTY**".

1. Every VMO `pager_create_vmo` makes is a file VMO: the largest size, a content size, and pages that need a grant to become dirty. The flags FILE, TRAP_DIRTY and RESIZABLE go.
2. Whether the writer pays stays the pager's choice, with a flag.
3. The handle `pager_create_vmo` returns has no TRANSFER. So **a VMO that one program sends another never waits on a program**: what may is a File, a stream or a read request.

## S4-SPEC

### Amendment 2026-12-21: opening a file hands out a File (OD445) — *draft; STR17*

This takes the place of the text the owner approved for STR17 on 2026-12-21, which said "a view of the file". The change is the word and what follows from it.

1. The reply to an `Open` of a regular file carries one handle: a **File** (KERNEL-V1-SPEC, the amendment of 2026-12-21) with READ if the connection has READ and WRITE if it has WRITE. The client
   makes its stream from it, in its own job. A file of the boot image has a File with READ only.
2. `GetVmo` answers a File too, with the rights the amendment of 2026-12-01 gives. Its name stays.
3. In the sixth amendment of 2026-12-20, "a view" becomes "a File", and item 3's "The server keeps no count of its own, since it hears of a closed connection later and a stream may outlive its
   connection" becomes "The server counts its writable connections through the write File it keeps for them".
