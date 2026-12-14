---
id: Q-LETGO
kind: decision
title: "A file's VMO or state page that fsd let go stays charged to fsd while a client holds a handle: bound it how?"
area: fs
horizon: long
refs: [OD383, SIO4]
---
`fsd` lets a file's data VMO and state page go when the last connection that asked for them closes (OD383). A client may keep the handles it was
given (or a mapping of the state page). Each such round of open, `DATA_VMO`, close leaves one VMO object, and for the state page one committed
page, charged to `fsd`'s job. Nothing bounds the rounds but the client's own handle table and job limits, which count the handles and not what
they pin. Dirty pages are not part of this: a VMO that keeps one, or has a child, is not let go and holds one of the 1024 places.

Two more things hang on the same gap. A holder that kept its READ handle past the let-go and reads a page (or makes a child of it then, and maps
that) asks a pager that no longer has a handle to answer with: the thread waits until it is killed, and so does a process the handle was passed to.
And a VMO with a child keeps one of the 1024 places, which all clients share: a client that opens many files and keeps a child of each leaves none
for the others (`GetVmo` alone could already do that before SIO4, since a mapped VMO is kept for good).

The kernel gives `fsd` no way to learn that another handle exists, to take a pager's VMO back, or to charge its holder. Which?

1. A kernel call that says whether a VMO has handles or mappings besides the caller's, or a signal when it has none: `fsd` keeps what is still
   held, and the 1024 places bound it (an ABI addition).
2. A budget in `fsd` per account for the VMOs it has made: honest clients that open many files reach it too.
3. Accept it: the client's job limits bound it, at the cost of memory in `fsd`'s job.
