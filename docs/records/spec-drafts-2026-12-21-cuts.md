# Spec amendment: a file can always be cut, 2026-12-21 (approved; appended by STR24)

**Approved by the owner on 2026-12-21** ("Approve it"; OD450). The rule is OD449. The approval covers the text below and no other change to a spec.

STR24's pull request appends it to the end of KERNEL-V1-SPEC, word for word. It drops "*draft; STR24*" from the heading, writes "**user-approved**" in its place, and puts this paragraph under it:

> **This amendment was made with the project owner's explicit approval, given in conversation on 2026-12-21** ("Approve it"), on the text in `docs/records/spec-drafts-2026-12-21-cuts.md` (OD450). The approval covers that text and no
> other. An agent may not amend a spec without it.

If building the ticket shows that the text is wrong, stop on that part and ask: do not adjust the text.

## KERNEL-V1-SPEC

### Amendment 2026-12-21 (seventh): a file can always be cut (OD449) — *draft; STR24*

It adds to sections 3.5 and 4.3, and extends the third bullet of item 4 of the amendment of 2026-12-20 (streams), "A cut is allowed while the VMO has children and mappings", from a pager's file to every file.

1. **A cut of a file's VMO by its content size is allowed whatever maps it through a File and whatever private copies it has.** It is the server's own act as regards V4, whether or not a pager supplies the file. The new length holds from the
   first step. A private copy keeps the pages it owns.
2. **A shrink of plain memory is as before:** it is refused while a process of another job maps the part that would go, or while the VMO has children. That holds for a file's VMO too, against a mapping of the VMO itself and not of a File.
3. **The end of a file is one thing.** A touch, through a mapping of a File or of a private copy of one, at or past the end of the last page that holds content is an exception of kind PAGER, whatever backs the file. A page a private copy owns is
   its own.
