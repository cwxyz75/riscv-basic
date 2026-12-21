# The waiting rule and its spec amendments, 2026-12-21 (approved; put in place by STR25 and STR10)

**Approved by the owner on 2026-12-21** ("Approve the drafts", on this second version; OD452). The principle is OD451. The approval covers the text below and no other change to a spec or to `CONCURRENCY.md`.

**How it reaches the documents.** STR25's pull request puts the rule in `CONCURRENCY.md` in place of rule 4, and appends the KERNEL-V1-SPEC and FS-SPEC amendments to the ends of those specs. STR10's appends the S4-SPEC one. Each goes in word for word. An amendment drops "*draft; ...*" from its
heading, has "**user-approved**" in its place, and this paragraph under it:

> **This amendment was made with the project owner's explicit approval, given in conversation on 2026-12-21** ("Approve the drafts"), on the text in `docs/records/spec-drafts-2026-12-21-waits.md` (OD452). The approval covers that text and no other. An agent may not amend a spec without it.

If building a ticket shows that its text is wrong, stop on that part and ask: do not adjust the text.

## CONCURRENCY.md, rule 4 (replaces "A shortage now is a failure now")

> 4. **A call waits only for a thread in the kernel to finish, for what its caller asked it to wait for, or for a page or a leave that one server owes it. It never waits for room, and it holds nothing while it waits for a server.** (OD451)
>    - *Room* is memory, quota, disk space or a server's budget. Refused for it, a call answers at once, or short if it has moved something. Where something could make room, the answer says so, and the program asks for it in a wait of its own.
>    - *Holds nothing:* a call that has done nothing lets go of its holds, waits, and begins again. One that has done something ends short.
>    - *The server's half,* which the kernel cannot enforce: a server never makes a call wait for room. It answers a call's request for a grant at once, with the grant, a part of it or a refusal, and a request for a page as soon as the page is read. Only a fault's request
>      may be left while the server makes room, because a fault has nobody to give an answer to.
>    - *Not met yet:* the waits after a refusal for memory that T354 lists, swap's among them, which the owner decides there; the bounded waits for the IOMMU's hardware, also T354's; and a stream's holds, until STR26 lands (its pull request deletes this clause).

## KERNEL-V1-SPEC

### Amendment 2026-12-21 (eighth): a call never waits for room (OD451) — *draft; STR25, STR26*

It changes the amendment of 2026-12-20 (streams).

1. **Item 6, third bullet**, "A writer whose job, or a job above it, is at its limit waits for dirty pages charged below that limit to be written back, whichever file they belong to; one that has already written something ends short instead. With none, the write fails
   with QUOTA. The wait also ends when the last of them is gone by any path, and when they cannot be written back.", becomes: "A writer whose job, or a job above it, is at its limit is refused with QUOTA at once; one that has already written something ends short. The answer
   says whether pages of files that are not written back yet are charged below that limit, so that the writer can ask for them to be written. The kernel waits for nothing."
2. **Item 5** gains: "A write gets leave for the whole of what it writes before it writes any of it, or for as much as the pager allows at once. A transfer holds nothing while it waits for a pager, for leave or for a page. A request says whether a fault or a call made it. A
   pager never makes a call wait for room: it answers a call's request for leave at once, with all of it, a part from the start or a refusal. It may leave a fault's while it makes room."
3. **Item 2**, "Those that wait are served in order", becomes: "Those that wait for their turn are served in order; a write that has to wait for the file server gives up its turn first". An append that is granted whole is still one piece. One that is granted in part
   ends short, and is one piece as far as it went.

## FS-SPEC

### Amendment 2026-12-21: a writer at its limit asks for its pages to be written (OD451) — *draft; STR25*

In the amendment of 2026-12-20 (F5), "So a program that writes faster than the disk meets its own job's limit, and waits there for its own pages to be written" becomes: "So a program that writes faster than the disk meets its own job's limit. Its write is refused, and
the file library asks `fsd` to write pages back and tries again."

## S4-SPEC

### Amendment 2026-12-21 (second): `MakeRoom` (OD451) — *draft; STR10*

It adds to section 7.

1. **`MakeRoom(offset, length, why)`** on a connection with WRITE asks the server to make a write of that range possible. For an append the offset is "the end", and the server uses the file's end as it is when it allows the range.
   - `why` **BUDGET**: the server's own budget refused the write. It writes back what was waiting when the request arrived, a run at a time, until it can allow bytes of the range from its start or nothing of that is left. It allows them before it answers.
   - `why` **QUOTA**: the writer's job is at its limit. The server writes back everything that was waiting when the request arrived.
   - It serves others meanwhile. These requests, and the requests of faults it has left waiting, are one queue, served in the order they came.
2. The answer says how much was written back, and how many bytes from the start of the range are now allowed. A server with nothing waiting answers at once.
3. A write that the server refuses for its own budget has a status of its own, listed in FILE-STATUS, so that a full disk and a busy one are told apart.
4. The file library makes this request, not the program. It makes it only when the refusal said that it can help.
