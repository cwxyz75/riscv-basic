---
id: STR17
kind: slice
title: "The client makes its own stream: OPEN, CLONE and GETVMO answer a duplicate of a File the server keeps per file, so an open costs the server no object and the opener's job pays for its stream"
area: fs
horizon: long
complexity: M
change_risk: M
epic: streams
blocked_by: [STR9, STR12, STR15, STR20]
refs: [STR0, STR7, STR8, STR9, STR10, STR12, STR15, STR20, OD445, DL4, OD394, OD396, OD426, S4-SPEC, KERNEL-V1-SPEC, CONCURRENCY, INVARIANTS, SYSCALLS]
---

> **The approved text governs (2026-12-21, OD447).** The S4-SPEC amendment this ticket appends is the one in `docs/records/spec-drafts-2026-12-21.md`
> ("opening a file hands out a File"), word for word. The proposed S4-SPEC text further down (section 7, "a view of the file") and every
> use of "view" for what the server lends are **superseded** by it and by the paragraph below.

**Changed 2026-12-21 (OD445): the lender is a File.** STR20 gives a view a type of its own, and this ticket is built on it. Where the text below says
"view", read "File", made by `file_create`. The design, the counts, the charges and the owner's answers stand. What differs, and wins over the text below:

- **What the client gets is not a VMO.** `vmo_` calls on it are WRONG_TYPE. So `a_duplicate_has_no_commit_resize_or_wait` expects WRONG_TYPE from `vmo_commit`,
  `vmo_set_size`, `vmo_set_content_size` and `vmo_create_maker`, and its second case (a view that keeps RESIZE) goes: a File never has it.
- **Counts are read from the FILE topic**, not the VMO topic.
- **Item 2, "its callers are unchanged":** STR20 has made libc's `mmap`, the shell, the launcher and `rt::spawn` take a File.
- **Item 7, SYSCALLS and ST5:** no correction is needed. A File is made from a VMO only, so a client makes none and the server does make every one.
- **Boot-image files:** `GETVMO` answers a duplicate of the read lender, a File, in place of the child VMO it answers today.
- **"There is no kernel change"** still holds for this ticket: the kernel's part is STR20.
- **The S4-SPEC text** the owner approved under Q2 says "a view of the file". The text with "File" is in `docs/records/spec-drafts-2026-12-21.md` and
  **is approved** (OD447); it replaces item 7's. This ticket's PR appends it to S4-SPEC, word for word, with its approval paragraph. Item 7's "stop and ask first" is answered.

**The owner's ruling** (2026-12-21): **the client makes its own view and stream**, so what an open makes is charged to the opener's job by
construction, and the server never holds a client's job. The server spends nothing per open beyond a duplicate of a handle. The file's bytes
still count against the file's account. The costs the owner accepted: OPEN's reply changes shape for memfsd, procd, fsd and `fileserver`;
STR9's server-side stream making is undone; `rt` and libc make the stream on every open path; an open takes more kernel calls on the client.

**This ticket builds the ruling in a shape that differs from the sketch in one point, and the owner must confirm it (Q1 below).** The sketch
had the server reply with a handle to the file's VMO "whose rights allow making views and nothing more". That handle does not exist today, and
it would leave three holes. A duplicate of a **view the server keeps per file** has none of them, and needs no kernel change. The facts
follow.

File and line references are to commit 54a14d25 (`epic/streams`, 2026-12-21). If a line has moved, find the named function.

## Today

- **Each open makes two objects in the server's job.** memfsd `Tree::open_data` (`daemons/src/bin/memfsd.rs:504-534`) calls `stream_over`
  (:797-828): `vmo_create_view` then `stream_create`, both with job 0, so both are memfsd's. procd does the same for each `/proc` open
  (`daemons/src/bin/procd.rs:620-624`). `GETVMO` of a `/tmp` file makes one more view (`get_vmo`, memfsd.rs:617-625).
- **The STR9 follow-up charges these holders to the file's account, not the opener's.** `charge_holder` (:675-690) sets
  `Fs::set_hold_cost(node, (outside + 1) * HOLD_COST)` (1 KiB each, `HOLD_COST` :44). INVARIANTS J7 says what follows: a child that opens its
  starter's file charges the starter; a boot-image file is root's, and root has no limit; an account with file-bytes quota 0 reaches root's
  `u32::MAX`. The server cannot charge the opener's job: `vmo_create_view` and `stream_create` charge a job only through a handle with MANAGE,
  and MANAGE also lets the holder make processes in that job.
- **The reply** of `OPEN` and `CLONE` carries the stream (`fileserver::Server::open_node`, `fileserver/src/lib.rs:1679-1715`;
  `Backend::open_data` :284, `by_stream` :294). `rt::fs::Fs::open_stop_with` and `clone_conn` (`rt/src/fs.rs:450-495`) keep it as
  `Fs::stream`; libc's `File` and `stdio_for_child` (`libc/src/fd.rs:2099`) use that.
- **A boot-image file's stream** is over a copy of its bytes, made at its first open and kept (`image_copy`, memfsd.rs:758-794; STR9
  deviation 5): memfsd's memory, charged to no client.

## The facts the design rests on (read in the code)

1. **No right set allows `vmo_create_view` and nothing else.** `create_view_in` (`ksys/src/stream.rs:285-314`) needs DUPLICATE on the source
   handle, and `view_rights` (:344-357) caps the view at the source handle's rights. A client that is to make a READ and WRITE view must hold
   READ and WRITE on its source handle. Today a handle with them can also `vmo_read`, `vmo_write`, map and `stream_create` directly.
2. **Through the maker's own object, that would be a hole.** What is made from the maker's object is **not counted** (ST5: "the maker's own
   object, the streams made from it and mappings through it" are the maker's) and **needs no grant** (ST7; `write_chunk` sets
   `at.set_view(st.view)`, `kernel/src/user/stream.rs:789`; `vmo_rw_view`, `ksys/src/vmo.rs:745`). So a client given READ or WRITE on the
   maker could write past the server's grants and hold the file where the server cannot see it.
3. **A view-only right would be the smallest kernel addition, and it would still leave three holes.** The addition would be two VMO rights,
   "a view made through this handle may have READ" and "... WRITE", which allow nothing else. That is monotone (a handle with READ and
   DUPLICATE can already make such a view) and unforgeable if no default set carries the bits. The holes:
   - **The handle is not a holder.** It is a duplicate, not an object, and `outside` counts objects. Between the reply and the client's
     `vmo_create_view`, `outside` can be 0 and NO_HOLDERS is up. memfsd re-arms its binding at every open (`rearm`, :667), sees the level at
     once, and lets the file go (`no_holders`, :913-932). An unlinked file then loses its node while the client is about to write it.
   - **A client that keeps the handle pins the file's memory where no account sees it.** The handle keeps the VMO object alive after the
     server has let the file go and credited the account. Its pages are memfsd's job's. A client that repeats create, open, unlink and close
     while keeping the handles fills memfsd's job, which is the failure the falloc epic removes.
   - **A writer can slip in before an exec view (DL4, OD426).** S4-SPEC (the amendment of 2026-12-20, sixth) item 3 has the server refuse the
     exec form of `GetVmo` while the kernel counts a writer, "counted from the moment it is made". A writable open answered with a view-only
     handle is not counted until the client makes its view. An exec request served in that window sees `write_out` 0.
4. **A view the server keeps per file closes all three, with today's kernel.** A view is an object, counted in `outside` from the call that
   makes it (ST5), and everything made through it is outside and trapped. A view made with WRITE counts in `write_out`. A **duplicate** of that
   view's handle names the same object, so the client's handle keeps the view alive, and with it the count. What the client makes from the
   duplicate (`stream_create(dup, flags, 0, 0)`) is made from a view: counted, granted, and charged to the job the client names, its own.
   Reading, writing or mapping through the duplicate is what a client could already do through the view `GETVMO` hands out today.
5. **What does not change in the kernel: nothing.** No call, right, flag, lock or ABI number. STR2 (grants), STR4 (the dirty trap), STR5 (the
   writer pays) and STR7 (the counts) attach to the VMO and to views, and the stream the client makes is made from a view. STR15's maker
   (`vmo_create_maker`, the WAIT handle) is the object the lenders are made from (below).

## The change

### 1. The lenders: one view per file and kind, kept while a connection needs it

- A file the server serves by stream has up to two **lenders**: views of its VMO made by the server with `vmo_create_view(maker, rights, 0)`.
  - The **read lender** has READ, MAP, INSPECT, DUPLICATE and TRANSFER.
  - The **write lender** has those and WRITE. It counts in `write_out` (ST5) while it lives.
  - The rights are today's `FILE_VMO_RIGHTS` and `FILE_VMO_RIGHTS_WRITE` (memfsd.rs:30-38) with DUPLICATE kept, so `GETVMO` hands out the
    same rights as now. There is never COMMIT, RESIZE or WAIT.
- **Made at the first open of its kind**, from the maker's handle (STR15: memfsd's `/tmp` maker is the object `vmo_create_maker` made; it
  replaces the `vmo_create` handle in the store). A failure is a plain refusal of that open (QUOTA or NO_MEMORY). The server lives.
- **Kept in the file's own record**, beside its VMO handle (`memfs::PagedFile`, `memfs/src/store.rs:212`): two handles and two counts of the
  connections that hold each. This needs no allocation of its own, so an open never allocates in the server once the file's lender exists.
- **Each `OPEN` or `CLONE` of a file with READ or WRITE** answers `handle_duplicate(lender, rights)`, where the lender is the write lender if
  the connection has WRITE, else the read lender. The rights are the lender's narrowed to the connection's.
- **The connection records its lender, through `fileserver`.** `open_data` runs before `add_conn` (`fileserver/src/lib.rs:1682-1698`), so:
  - `Backend::open_data` returns the handle and a `Lent` value (none, read or write).
  - `fileserver::Conn` stores the `Lent`.
  - A failed `add_conn` or truncate calls a new `Backend::unlend(node, lent)` beside its `close_handle`.
  - `conn_closed` receives the connection with its `Lent`.
  - ACCOUNT roots (`with_stream` false, :1581) and a connection with neither READ nor WRITE hold none.
  - The count goes up with the connection and down at `conn_closed` or `unlend`.
- **`GETVMO`** answers a duplicate of the connection's own lender. A connection that holds none answers as today for its kind: BAD_REQUEST
  for a directory, ACCESS_DENIED for a file connection without READ.
- **When a count falls to 0** the server closes its handle to that lender. A client that still holds a duplicate keeps the view alive, so the
  file stays held, and its writer stays counted, until the client lets go.
- **Each lender the server makes is charged to the file's account, 1 KiB, until the file's next NO_HOLDERS.**
  - It is charged through `memfs::Fs::set_hold_cost`, which stays for this one use.
  - Without the charge, memfsd's job could be filled by a loop the server cannot see. A client opens, keeps the duplicate (or never reads the
    reply), and closes the connection. The count falls to 0 and the server closes its handle. The next open makes a new lender. The kernel
    counts objects, not handles, so `outside` shows one holder whatever the number of old lenders.
  - The charge bounds that loop by the file's account. Ordinary use holds at most two charges per file at a time.
  - NO_HOLDERS is the only event that proves every old lender gone. That is why the charge clears there and not when a count falls.
  - This charge is the file's account's, not the opener's (Q3).
- **A file of the boot image** has only a read lender, made from the file's read-only VMO that streams are made over (see 6).

### 2. The client makes its stream, in `rt::fs`

- `Fs::open_stop_with` and `Fs::clone_conn` (`rt/src/fs.rs:450-495`), on a reply with status 0 and a handle `h`, in this order:
  1. `s = stream_create(h, flags, 0, 0)`. `flags` is READ if the open asked for READ, WRITE if it asked for WRITE, and APPEND if the open's
     flags had APPEND. Job 0 is the client's own, so the stream is the opener's.
  2. `handle_close(h)`, whatever step 1 answered. `rt` keeps no duplicate (`GETVMO` asks again).
  3. If step 1 failed: `handle_close(mine)` (the connection), then the open fails with step 1's status. libc says ENOMEM for QUOTA and
     NO_MEMORY.
- **The server stays balanced** in every order. The client's handles go in its own calls (or in its teardown, if it is killed in between). The
  connection's close reaches `conn_closed`, which lowers the lender's count. If that was the last connection of its kind, the server closes the
  lender, and NO_HOLDERS follows when nothing else holds the file. A file `O_CREAT` made, or `O_TRUNC` cut, stays made or cut: the server
  did its part before it answered, as when a client is killed after the reply.
- **Who decides the rights.** The server: the duplicate carries WRITE only for a connection with WRITE, and `stream_create` asks for
  WRITE on the VMO handle for a WRITE stream (ACCESS_DENIED otherwise). APPEND is the stream's flag and any holder of the stream may set it
  (`stream_set_flags`), as today. The server's rule that APPEND needs WRITE stays (`open_node`, `fileserver/src/lib.rs:1676`).
- **Nothing else in `rt` or libc changes.** `Fs { ch, stream }` is as before. dup, fork, exec and `proto::spawn`'s standard streams pass
  the stream, which every holder shares, as STR9 built it. The shell's `>>` is an open with APPEND. The C ABI that the test programs see does
  not change.
- `Fs::get_vmo` (`rt/src/fs.rs:1055`) gets a duplicate of a lender where it got a view. The rights are the same, so its callers are unchanged.

### 3. memfsd

- `open_data` answers the duplicate (item 1). Delete `stream_over`, `charge_holder` and the per-holder charge (`outside + 1` holders at
  `HOLD_COST`). `set_hold_cost` stays only for the lenders' charge (item 1).
- `get_vmo` of a `/tmp` file answers a duplicate of the connection's lender, not a new view, so `GETVMO` too costs no object.
- **Holding.** The node is held (`hold`, :692) from the first lender's making, as it is today from the first stream's. While any lender is
  alive `outside` is at least 1, so NO_HOLDERS cannot rise. When a count falls to 0 and the lender is closed, the node goes on `closing`
  (`conn_closed`, :338). `no_holders` and `reap_closing` stay as they are, and `no_holders` clears the lenders' charge. The open no longer re-arms the binding,
  since it makes nothing that could lower the level. The lender's making re-arms it, as `stream_over` does now.
- **Writers and exec (OD426, DL4).** The write lender counts in `write_out` from the first writable open until the last writable connection
  has closed and every duplicate of it has gone. So DL4's check "anything holds the file with WRITE" sees a writer from the moment the server
  answered the open. No window is left between the reply and the client's stream. DL4 builds on this. It needs no kernel exclusion.
  - **The cost: the server now keeps a count of its own.** `write_out` stays at 1 or more until memfsd has taken the PEER_CLOSED of the
    last writable connection. S4-SPEC (the amendment of 2026-12-20, sixth) item 3 says "the server keeps no count of its own, since it hears
    of a closed connection later". So `cc -o p; ./p` could meet a spurious TEXT_BUSY if the exec request were served before the close.
  - DL4 must take every port event already queued before it answers TEXT_BUSY, and check again. The close is queued before the client's
    next request is sent. DL4 adds a close-then-exec test.
  - The spec sentence is part of Q2.
  - The exec form of `GETVMO` still makes a view with EXECUTE per request (DL4's), since no lender has EXECUTE.

### 4. procd

procd renders each file at open into a VMO of its own (STR12), and the rendering is per open by nature. Its open path keeps the VMO, its
charge to the opener's account (`held_bytes`) and the NO_HOLDERS binding, made last. It replies with **the view itself**, READ, INSPECT and
TRANSFER, made at open, in place of the stream it makes from that view today (`procd.rs:620-628`). The client makes the stream as in item 2.
The view is counted from its making, so the level is down before the reply and a reader can never meet a freed snapshot. Add the view's
object to the bytes `held_bytes` charges for a rendering.
- **An accepted exception, not the owner's rule.** procd's VMO and view stay procd's job's, per open. The opener's account pays for them
  through `held_bytes`, as STR12 built it. Only the stream is the opener's job's.
- **STR15 breaks procd as it is written.** procd binds NO_HOLDERS on a `vmo_create` handle (`procd.rs:574`). STR15 takes WAIT from that
  handle and the claim from `vmo_set_content_size`. procd must claim its snapshot with `vmo_create_maker` and bind on the maker.
  STR15's table of callers now lists procd (added with this ticket). Whichever of STR15 and this ticket lands second keeps procd working. The STR12 follow-up engineer names the functions that change. They are procd's open,
clone and reply paths, and the suite's `/proc` helpers.

### 5. The protocol: a flag day inside the tree

- **What the reply carries.** The reply to `OPEN` and `CLONE` of a regular file whose server stores its data carries one handle: a **view of
  the file** with READ, WRITE as the connection allows, MAP, INSPECT, DUPLICATE and TRANSFER. The client makes its stream from it. Update
  the reply's documentation in `proto/src/file.rs` and the `fileserver` crate's: `Backend::open_data`'s doc says it answers the handle the
  client makes its stream from. Its signature changes to return the `Lent` too (item 1).
- **There is no version constant to bump** (STR9 deviation 1). Every program is in one image, so this is a flag day: producers and consumers
  change in one PR.
  - Producers: memfsd, procd, and `fileserver`'s test backend (`fileserver/tests/common/mod.rs`). fsd is STR10's, and it builds this shape
    directly.
  - Consumers: `rt::fs` (`open_stop_with`, `clone_conn`, `get_vmo`), and the suite tests that send `OPEN` or `CLONE` themselves and read the
    reply's handle as a stream (`grep -n 'op::OPEN\|op::CLONE\|pop::OPEN\|pop::CLONE' init/src`). The implementer lists each one in the PR.
- devd and the other servers that send no handle are unchanged.

### 6. The boot image (separable: the copy stays in this ticket)

- An image file's streams are made today over a copy of its bytes, because the image's children cannot take a content size (STR9 deviation 5).
  In this ticket the read lender of an image file is a view of that same copy, made at the first open and kept as the copy is.
  - Nothing new is copied.
  - What a client makes from it is the client's.
  - The copy itself stays memfsd's.
- **Removing the copy is not designed here.** The owner has asked whether a content size should become a property of every VMO (a child's
  being the exact length its creator asked for). The answer lands in the records as `vmo-content-size-uniform-2026-12-21`. A right or a
  creation flag of the child's own is ruled out. The copy's removal is written as its own ticket from that ruling. Nothing else in this
  ticket depends on it.

### 7. Documents, in the implementing PR

- INVARIANTS **J7**. Delete the paragraph on holders charged to the file's account, and its parenthesis. Write in its place:
  - The objects an open makes are made by the client, in its own job.
  - The server keeps at most two lenders a file, counted in `outside` while any connection or client handle holds them.
  - An open costs the server a handle duplicate.
  - Keep the image copy's sentence until its ticket.
  - The tests column loses `the_holders_of_a_file_are_charged_to_its_account` and gains this ticket's tests.
- FILE-STATUS and `proto` docs say what the reply carries (item 5).
- SYSCALLS.md `vmo_create_view` says a maker "makes every view itself, from one thread", and ST5 says the same. That is already false
  for a client that holds a view with DUPLICATE (today's `GETVMO` view), and it is plainly false here. Correct both: a client that holds a
  view may make more, and the maker's recheck is the count in the VMO topic, not its own record of views.
- **The spec (stop and ask first).** S4-SPEC, the amendment of 2026-12-20, item 1, says the reply to an `Open` "carries one handle: a
  **stream**", and that "a file of the boot image has a stream with READ only". This ticket changes both to "a view of the file, from which
  the client makes its stream". The permission of 2026-12-20 does not cover that (STR0: "no further change"). **The S4-SPEC part may not
  be built until the owner approves an amendment** (Q2). Proposed text: "The reply to an `Open` of a regular file carries one handle: a view
  of the file (KERNEL-V1-SPEC, the amendment of 2026-12-20) with READ if the connection has READ and WRITE if it has WRITE. The client makes
  its stream from it, in its own job. A file of the boot image has a view with READ only." KERNEL-V1-SPEC item 5 ("Handles it gives to
  clients are views, made by `vmo_create_view`") stays true as written. The same amendment is asked to replace the sixth
  amendment's "the server keeps no count of its own" (item 3, see 3) with "the server counts its writable connections through the write
  lender it keeps for them".

## Cost per open, and the antipatterns

- **Per open, in the server:**
  - One `handle_duplicate`. Its slot leaves the server's table with the reply.
  - No object, no heap allocation and no job charge, once the file's lender exists.
  - At the first open of a kind for a file, or after its count fell to 0: one view object in memfsd's job. It is charged 1 KiB to the file's
    account until the file's NO_HOLDERS, so the number of lenders is bounded by the account, not by opens.
- **Memory the server no longer spends.** Per open: a view object, a stream object and the stream's record, and 1 KiB charged to the
  file's account. Per `GETVMO` of a `/tmp` file: a view object.
- **Per open, on the client:**
  - `stream_create` (one object and its record, charged to its job) and two `handle_close` calls.
  - Today it made no call: the reply carried the stream. That is one creation and two closes more.
  - The owner's sketch had two creations. The lender saves the client's own view.
- **The owner's list** (NR0, 2026-12-15), each met:
  - "no scan of a whole class of objects ..., and no scan of an unbounded list on a per-call path": the lender is found in the file's own
    record, and the counts are two words there. `closing` and `reap_closing` are unchanged (one look per close).
  - "no global atomic written on a per-call or per-event path" and "no single-instance lock on a per-call path": no kernel change. The
    client's `stream_create` takes the VMO family's section as it does in the server today. memfsd is one thread with no lock of its own.
  - "no sleep, poll, timeout or backoff as the end of a wait": nothing waits. The client's failure is a plain status. The server's let-go is
    the NO_HOLDERS event, as now.
  - "no wake-all" and "no work under a lock that grows with a caller-chosen size": nothing new wakes. No new work happens under a lock.
  - The STR0 summary adds "no recursion over a structure a user shapes": there is none.

## Rejected alternatives

- **Keep STR9's shape.** The server's job makes and holds every client's objects, and the charge lands on the file's account. That is the
  problem.
- **A narrow CHARGE job right.** The server would hold a right over the client's job, and every server would need to know which job to
  charge.
- **A per-opener ledger in the server.** A second accounting of kernel objects in user space, which the kernel's own charge already is.
- **The sketch's view-only handle.** It needs a new kernel right, and it leaves the three holes of fact 3. Closing the first two would need
  the kernel to count handles, not objects. Closing the third would need a kernel exclusion of writers and executors. The lender gets all
  three from STR7's counts as built.
- **A slot the client makes and the server binds** (an unbound view object made in the client's job, sent with `OPEN`, bound by the server).
  It is exact and client-paid, but it needs a new object state, two handles in `OPEN`'s request and new calls.

## Owner's answers (2026-12-21)

- **Q1: yes.** A duplicate of the per-file view is the handle `OPEN` answers. No view-only right.
- **Q2: yes, and the owner gives permission for the S4-SPEC amendment** of section 7 (item 7, as drafted in this ticket, covering the reply's
  handle and the sixth amendment's "no count of its own"). It is appended as a dated amendment at the end of S4-SPEC, never as a rewrite of the
  body, by the implementing PR. This permission covers that text and nothing else under `docs/specs/`.
- **Q3: yes.** Each lender is charged 1 KiB to the file's account until NO_HOLDERS.

Nothing is open for the engineer on these.

## Acceptance

Each test is written first and watched failing on the STR9 shape.

- **Suite: the opener's job pays.**
  - `an_open_is_charged_to_the_openers_job`: a child opens a file its starter made, and a client opens a root-owned boot-image file. In
    both cases the opener's job's objects and kernel bytes rise by one stream (the JOB topic before and after), and the file's account and
    the starter's job do not change. Today the starter's account is charged, which J7 says.
  - `a_client_at_its_job_limit_cannot_make_a_server_spend_by_opening`: memfsd runs in a job of the test's own (`start_memfsd_in(job)`).
    A client opens one file 1,000 times, keeping each stream and **closing each connection** (so memfsd's connection limit is never
    reached), until its job refuses. memfsd's job's objects and kernel bytes are the same before and after, within the one lender (the JOB
    topic of memfsd's job). The failure is the client's `QUOTA` from `stream_create`. Mutation check: make the stream in the server again, and
    the test fails. This replaces `a_client_at_its_limit_cannot_make_memfsd_spend_for_it`.
- **Suite: the server out of memory still answers.** `a_server_out_of_memory_still_answers_open`: memfsd's job at its limit. An `OPEN` of a
  file whose lender exists succeeds. An `OPEN` that needs a new lender answers NO_MEMORY or QUOTA plainly. memfsd answers the next request.
  - `a_client_that_keeps_duplicates_meets_the_files_account`: a raw client loops OPEN, keep the duplicate, close the connection. Each
    turn makes a lender. The loop ends at the file account's `QUOTA` (Q3), and memfsd's job stays below a bound the test computes from the
    account's limit. Then the client closes its duplicates, and after NO_HOLDERS the account is back where it was.
  - Host: a failalloc sweep over `fileserver`'s open path with the test backend refuses each allocation in turn. Every refusal is a plain
    status, and the connection and lender counts are balanced afterwards.
- **Suite: the counts.**
  - `a_writable_open_counts_a_writer_before_the_client_makes_its_stream`: after the reply and before `stream_create`, the VMO topic of the
    file shows `write_out` of at least 1 and `outside` of at least 1, read through the duplicate (it has INSPECT), against memfsd.
  - `an_unlinked_file_opened_and_not_yet_streamed_keeps_its_data`: write a file, open it, unlink it, **close the connection** (only the
    duplicate holds the file), and wait until memfsd has taken the close: `memfsd_quotas_and_connection_limit`'s probe shows the count
    fall. The lender is alive, so `outside` never reached 0 and there is no note to wait for. Then `stream_create` reads back the bytes.
  - `a_kept_handle_keeps_an_unlinked_file_held_and_charged`: a client writes a file, unlinks it, closes its stream and its connection, and
    keeps the duplicate. The file's bytes stay on its account until the duplicate closes, then go. The file is unlinked, so the test fails
    if the server let it go early.
- **Suite: the client's failure order.** `an_open_whose_stream_is_refused_leaves_the_server_balanced`: the client makes its channel and
  sends a raw OPEN. It then fills its job to the object limit, so that `stream_create` is the call refused. It undoes as item 2 says. Then:
  - memfsd's connection count for the account is back where it was (`memfsd_quotas_and_connection_limit`'s probe);
  - `write_out`, read through a second duplicate taken before, falls back once memfsd has taken the close.
  - The same open through `rt` fails with QUOTA, and through libc with ENOMEM.
- **Suite: no stream through the wrong door.** `a_read_only_open_cannot_make_a_write_stream`: `stream_create` with WRITE on the duplicate
  that a read-only open answered is ACCESS_DENIED. `a_duplicate_has_no_commit_resize_or_wait`: `vmo_commit`, `vmo_set_size`,
  `vmo_set_content_size` and `port_bind` of NO_HOLDERS on the duplicate are each refused (one check each), and `vmo_create_maker` (STR15)
  is refused. A second case, on a duplicate that keeps RESIZE through a test server's own view, shows that the refusal is for the view and not
  only for the missing RESIZE.
- **Host:** `fileserver`'s protocol tests with the test backend: the reply's handle for READ, WRITE, CLONE and a directory (none); the
  lender's count over random opens, clones and closes equals a recount, and the lender is closed exactly when its count reaches 0.
  `memfs`'s tests lose `the_holders_of_a_file_are_charged_to_its_account`.
- **Still passing in the new shape:** STR9's and STR12's suite tests (`memfsd_*`, `a_write_to_tmp_is_one_system_call_at_any_offset`,
  `a_tmp_file_stops_at_its_accounts_bytes`, `a_c_program_uses_the_streams_of_its_standard_files`, `two_shells_append_to_one_log`,
  `cat_of_an_image_file_sends_no_read_message`, `fork_shares_file_offsets`, `a_server_out_of_memory_refuses_and_lives`, the `/proc` tests),
  STR13's lock tests, and the C transcripts (`c_transcript_matches_the_host`, `libc/tests/c/files.c`).
- **Documents:** J7, FILE-STATUS and `proto` docs rewritten as item 7 says, in the PR. No SYSCALLS.md, ABI, `create_calls`,
  `syscall-tests.tsv`, kfuzz-gen, `libsys/symbols-v1.txt` or lock-census change, since there is no kernel change. If the implementer finds one
  is needed, they stop and say so.
- **Tests run by the implementer:**
  - The host tests of `fileserver`, `memfs` and `proto`, once.
  - One narrowed 1-hart kernel-only boot after the last change, with the tests above and the STR9 list.
  - The slice-aware 4-hart boot.
  - No smoke, no soak.
- **Review:** Opus, since there is no kernel or rights change. If the lender's count or the close-and-hold order gains new wait logic, an
  Opus re-review of that fix diff.

## Implementation notes (engineer, 2026-12-21)

- **Where the lender state lives:** `memfs::Lenders<H>` in each `PagedFile` (counts, handles, the number made since the last NO_HOLDERS); `fileserver::Lent` marks the lender a connection is counted at (`Conn.lent`), and `Backend::open_data` returns it, `Backend::unlend` gives it back (on the connection's close, and when an open is refused after the connection was counted). memfsd closes a lender at a count of 0.
- **Deviation from the test list:** `memfs/tests/owners.rs::the_holders_of_a_file_are_charged_to_its_account` is not lost. `set_hold_cost` stays for the lenders' 1 KiB charge, so the test was renamed `the_lenders_of_a_file_are_charged_to_its_account` and now counts lenders.
- **Boot-image files:** one read lender over the `image_copy`, made at the first open and kept for good, with no count and no charge (their connections are `Lent::None`; the lenders are bounded by the image's files). `GETVMO` of an image file answers a duplicate of it; the old `file_vmo` child is gone.
- **procd:** the reply is the File itself (READ|INSPECT|TRANSFER, made at the open) and the client makes the stream. `held_bytes` adds the File's 1 KiB object (`FILE_OBJECT_BYTES`), so `many_open_proc_files_meet_the_openers_account` now gives its account 3 x (4096 + 1024) and `memfsd_gives_each_file_its_own_vmo` counts no object for a `GETVMO` (the lender is made at the open).
- **Client:** `rt::fs::stream_from_reply(h, rights, append)` makes the stream and closes `h` whatever happens; a refusal is the kernel's `Quota`/`NoMemory` (libc: ENOMEM through `errno_of`), after which `open_stop_with` closes the connection. The server's created or truncated file stays so (as when a client dies after the reply).
- **Not built, by the ticket's own order:** exec / TEXT_BUSY through the write lender is DL4's. STR19 item 5 (memfsd `file_vmo` page rounding) is STR19's.
- **Docs:** INVARIANTS J7 rewritten for the lenders; FILE-STATUS has the plain-failure entry; `proto/src/file.rs` documents the reply; the S4-SPEC amendment of 2026-12-21 (OD445) is appended word for word from the approved draft.
- **Review fixes (Fable, 2026-12-22):** `an_open_whose_stream_is_refused_leaves_the_server_balanced` now refuses the stream (limit +2: a channel is two objects), reads writers through a READ duplicate, and proves the server saw the open (a TRUNCATE open cuts the file); the fileserver sweep gained `Model::add_refusal` and `MemBackend::set_size_refusal` (`an_open_refused_after_its_lender_was_counted_gives_the_count_back`); the job tests wait for the figures the server's close of a connection settles; `rt::fs::Fs::clone_conn_bare` (no stream) is used by libc's three clone-and-close calls; J7 states that the lender charge bounds the keep-the-duplicate loop only for an account with a file-bytes limit. Not built: a libc ctest for ENOMEM on a refused stream (the suite has no way to put a C program at its object limit; the mapping is `errno_of`).
