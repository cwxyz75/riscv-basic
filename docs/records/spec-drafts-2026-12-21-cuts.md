# Draft spec amendment: a file can always be cut, 2026-12-21 (for the owner's review)

The owner decided the rule on 2026-12-21 (OD449). **This text is not approved and is in no spec.** Once it is approved, STR24's pull request appends it to KERNEL-V1-SPEC, word for word, with its approval paragraph. It is kept apart
from `spec-drafts-2026-12-21.md`, whose text the owner has approved (OD447).

## KERNEL-V1-SPEC

### Amendment 2026-12-21 (seventh): a file can always be cut (OD449) — *draft; STR24*

It adds to sections 3.5 and 4.3, and extends the third bullet of item 4 of the amendment of 2026-12-20 (streams), "A cut is allowed while the VMO has children and mappings", from a pager's file to every file.

1. **A cut of a file's VMO by its content size is allowed whatever maps it through a File and whatever private copies it has.** It is the server's own act as regards V4, whether or not a pager supplies the file. The new length holds from the
   first step. A private copy keeps the pages it owns.
2. **A shrink of plain memory is as before:** it is refused while a process of another job maps the part that would go, or while the VMO has children. That holds for a file's VMO too, against a mapping of the VMO itself and not of a File.
3. **The end of a file is one thing.** A touch, through a mapping of a File or of a private copy of one, at or past the end of the last page that holds content is an exception of kind PAGER, whatever backs the file. A page a private copy owns is
   its own.
