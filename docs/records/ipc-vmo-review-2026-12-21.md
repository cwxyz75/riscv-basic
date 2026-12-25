# IPC and VMO design review (2026-12-21)

A record, not a spec. An independent review of `ipc-vmo-audit-2026-12-21.md`, against the code of `epic/streams` at 8c83ae4f and the
planned tickets. Nothing was built or run. "Verified" means I read the code at the lines given; "inferred" means I reasoned from the
audit or a ticket.

Terms. A **VMO** is a memory object, held by handle and mapped or read. A **pager** is a userspace server that supplies a VMO's pages
on demand. **RESERVE** is a VMO charged page by page at commit instead of whole at creation. **FILE**, **TRAP_DIRTY** and
**WRITER_PAYS** are flags of a pager's VMO: its size is unbounded and its content size is its end; a clean page goes dirty only with
the server's **grant**; the job that dirties a page pays for it. A **stream** is a kernel cursor on a VMO. A **hold** is the per-file
append lock a stream write takes. The **maker** is the server's own object on a file VMO, and a **view** is the object it hands to
clients. A **family** is a VMO and all its children, behind one lock. A **stranger** is a process of another job than the VMO's.

## 1. Verdict

The suspicion is half right, and the wrong half matters. The *number* of kinds is not the problem: almost every kind describes a real
difference in the memory (who supplies it, when it is paid for, whether it is physical), the count is close to Zircon's, and STR18
removes the one kind that was gratuitous ("has a content size or not"). Splitting VMOs into several object types would not help. What
is wrong is that the kind is **invisible and cannot be refused**: `object_get_info` reports three of about fifteen discriminators, and
the two properties that matter to anyone handed a VMO (touching it may wait on another process; it may fault or change under you) are
neither reported nor opt-in. Today that is held together by a convention every server happens to follow. A second, smaller problem is a
tail of flag combinations with no user. Both are cheap to fix before the freeze. The rest of IPC is in good shape.

## 2. What is sound and should be left alone

- **One object with flags, not several types.** Zircon does the same: one VMO, with resizable, pager-backed, trap-dirty, unbounded,
  physical and contiguous variants (verified on fuchsia.dev: `zx_pager_create_vmo` takes `ZX_VMO_RESIZABLE`, `ZX_VMO_TRAP_DIRTY`,
  `ZX_VMO_UNBOUNDED`). FILE and TRAP_DIRTY are those options by another name. Only WRITER_PAYS has no counterpart, and it follows from
  the project's own rule that the client pays.
- **STR18** (every VMO has a content size). It is the right fix, done the right way, and its "what stays a kind" list is honest.
- **Blocking file I/O lives on streams.** The object's type says the call may wait, as a POSIX `read` may. The hold is carefully
  built (verified): the first chunk is copied from the caller before any hold is taken (`kernel/src/user/stream.rs:608-622`); under a
  hold a missing page of the caller's buffer ends the call short instead of waiting (`:263-275`, `:736-750`, `:886-900`); a holder is
  never a stop point; STR6 gives up the hold before its wait; STR14 makes donation reach the holder. I looked for a way an untrusted
  appender could pin a shared file's hold through its own pager-backed buffer and did not find one.
- **No deadline on a pager wait; the pager's death ends it.** This fits CONCURRENCY rule 2 and is what Zircon and Linux do. A fault
  that only a kill ends (verified, `kernel/src/user/pagers.rs:397-411`, `:564-574`) matches Linux's killable page-fault waits (from
  memory, not checked on the web). SGN1 is right to keep it. The alternative, restarting a half-finished fault around a signal
  handler, costs far more than it buys.
- **Read requests** (`vmo_read_async`) for servers, and blkd making the ring VMO itself (OD383). These are the right tools; finding 1
  is about making them the default, not replacing them.
- **Channels, sockets, ports, events, futexes.** Their rules are uniform (never block in the data call, wait explicitly, PEER_CLOSED),
  and `ipc-kernel` and `sockets` remove the side channels the audit lists in 4.3. I did not read this code in depth and have no
  finding.
- **The `signals` epic** touches no VMO rule. PAGER becoming SIGBUS is the POSIX answer.
- **libc's futex fallback** (audit 4.3). It is correct, not a wart: memory in a copy-on-write mapping is not shared between processes,
  so a process-shared lock there can only ever work within one process, on any system.

## 3. Findings, most important first

**F1. Whether touching a VMO can wait on another process is hidden and cannot be refused.** *Design objection; failure mode (denial
of service by an untrusted peer); severe if a server ever slips, harmless today.*
A client makes a pager and a VMO of it and sends the VMO to a server. If the server calls `vmo_read`, its thread sleeps until the
client chooses to answer. If it maps the VMO and touches it, the wait cannot even be interrupted; only killing the server ends it. The
server cannot ask first: the VMO topic's flags are RESIZABLE, RESERVE and LARGE only (verified, `ksys/src/info.rs:266-270`), and
`process_map` has no flag about it (verified, `abi/src/lib.rs:566-581`). The stranger check waves pager VMOs through on purpose
(verified, `kcore/src/aspace.rs:9949`, OD234). The defence is a sentence in `rt/src/aread.rs:3-6`. SYSCALLS does mark `vmo_read` as
"blocking(a page a pager owes)", so this is documented, but not enforced or discoverable. Zircon met the same problem and made the
mapper opt in: `zx_vmar_map` answers NOT_SUPPORTED for a VMO that is "resizable, discardable, or backed by a pager" unless
`ZX_VM_ALLOW_FAULTS` is set, and its notes tell services that receive VMOs to use `ZX_VM_REQUIRE_NON_RESIZABLE` (verified on
fuchsia.dev). Its info flags include `ZX_INFO_VMO_PAGER_BACKED`, set for a clone of one too (verified from kernel source in search
results, not from the reference page). The same invisibility covers the maker/view distinction: a write through a view waits for a
grant and one through the maker does not, and no call says which a handle is.

**F2. Flag combinations nobody uses.** *Design objection; uniformity; moderate.*
After STR10 and STR11, the only pager VMO in production is FILE with TRAP_DIRTY and WRITER_PAYS together (audit 4.1; I confirmed that
no daemon or library names the flags today). The kernel will still carry, test and document a pager VMO without FILE, a RESIZABLE one
(OD248), FILE without TRAP_DIRTY, and FILE without WRITER_PAYS; and LARGE has no user at all. Each multiplies special cases:
`futex_lock_pi` is NOT_SUPPORTED on TRAP_DIRTY only; `vmo_decommit` and `vmo_set_size` answer by kind. This is where "proliferation"
is a fair word: the kinds are options that were built generally and are used in one configuration.

**F3. A stream write commits a RESERVE VMO's pages with WRITE alone.** *Real defect against the intent of invariant V3; resource
accounting; low today, wider after STR18.*
Verified at `kcore/src/aspace/file.rs:738-760` (`reserve_ready`). V3 exists so that only a holder of COMMIT can charge the creating
job. For `/tmp` this is intended and bounded by grants. After STR18 a stream works on any VMO, so any holder of WRITE on any RESERVE
VMO can commit it up to its size at the owner's cost. The bound is the VMO's size, so this is not catastrophic, but the right is then
decorative.

**F4. Small disagreements between two ways of doing one thing.** *Real but minor defects; least surprise.*
(a) A PRIVATE child past the end of its FILE: `vmo_write` makes a page, a store through a mapping raises PAGER (audit 5.3, confirmed
there; I did not re-read it). (b) On a FILE, `vmo_read` answers INVALID_ARGS past whole pages and `vmo_read_async` answers OK and short
at the content byte; STR18 keeps this. A call described as "`vmo_read` without the wait" should answer the same. (c) `pager_supply`
from a source page out on swap answers BAD_STATE where the code meant to wait (audit 5.1; I read `supply_side` at
`aspace.rs:6236-6245` and the order in `ksys/src/pager.rs:670-674` and agree with the reading). It makes a call succeed or fail with
memory pressure. If fsd's job is never paged it cannot occur there; I did not check.

**F5. Every stream and VMO transfer goes through a kernel bounce buffer.** *Performance; design objection; moderate, unmeasured.*
Verified: `stream_readv` and `stream_writev` allocate a heap buffer of up to 64 KiB per chunk (`kernel/src/user/stream.rs:621`,
`:1003-1010`), and `vmo_read` one of the call's length (`ksys/src/vmo.rs:921-930`). The heap zeroes a run when it hands it out
(`kernel/src/heap.rs:839`), `resize(len, 0)` zeroes it again, then the bytes are copied in and copied out: four passes over memory for
what the audit's table 4.2 counts as one copy. After STR11 every file byte in the system takes this path. It is not a lock problem:
runs up to 64 KiB come from a per-hart cache (verified, `kcore/src/runcache.rs:16-17`).

**F6. One fsd thread is behind every grant and every page-in; one family lock is behind every child of a file.** *Performance;
inferred, not measured.*
doofs never overwrites in place, so with TRAP_DIRTY every clean-to-dirty transition is a request to fsd (batched to 64 pages or more).
fsd is one thread that waits on blkd, and blkd keeps one request in flight (`daemons/src/bin/blkd.rs` header). A writer's grant
therefore queues behind an unrelated reader's disk read. Separately, a family has one lock (`kcore/src/vmofam.rs:3-6`), so faults on
every process's private mapping of one shared library contend on it. Zircon had the same per-hierarchy lock and later worked to split
it (from memory, unverified). Neither is a reason to change the design now; both should be measured rather than discovered.

**F7. Two opposite answers to "may the owner change memory under a stranger's mapping?"** *Matter of taste, with a complexity cost.*
For an ordinary or RESERVE VMO the owner's shrink is refused (BAD_STATE), which needs the resumable "strangers look" over a family's
mappings (some forty sites in `aspace.rs` between lines 2325 and 4241). For a pager's VMO or a FILE the owner proceeds and the mapper
takes an exception. The receiver cannot tell which it has, and a receiver can make the owner's calls fail. The eight meanings of
BAD_STATE (audit 5.6) I rate lower than the audit implies: most are "state that can change", which is what the status is for.

## 4. Recommendations

**R1. Make waiting on a user pager opt-in, and report every kind. This is the one I would do if only one were done.**
The rule: *a VMO that a user pager supplies, itself or through an ancestor, says so in its info, and `process_map`, `vmo_read` and
`vmo_write` refuse it with NOT_SUPPORTED unless the caller passes MAY_WAIT.* Swap is the system's and is exempt. The info half: the VMO
topic's flags gain pager-backed, FILE, TRAP_DIRTY, WRITER_PAYS, grant-limited, read-only, child, physical and DMA, and whether this
handle is a view or the maker.
- *Buys:* a server that forgets the convention gets a loud error at the call instead of a hang; the convention becomes the default;
  the hidden kind becomes a visible one. It turns F1 from "nobody has slipped yet" into "nobody can slip silently".
- *Costs:* one flag bit on three calls (all three have a free register or free bits), a line in libc's `mmap` and in `rt`'s file
  paths, and tests. The info bits are additive.
- *Tickets:* fold the info bits into STR18, which already changes the topic. The flag changes the meaning of existing calls, so it
  belongs in the same major bump as STR15 and STR18 (ABI 28.0), and before STR10, which rewrites the client paths that would pass it.
  DSC4 already plans to report seals in the same word; it should also say what a seal means for a child with a pager above it.
- *Spec:* KERNEL-V1-SPEC 4.4 describes mapping a pager's VMO; this needs the owner's approval as an amendment. INVARIANTS V1's text
  changes with the code.
- *Strongest argument against:* the convention holds today with no violator, libc will pass the flag blindly on every file `mmap`, and
  the same protection could be a wrapper in `rt` at no ABI cost. My answer: a capability kernel should be safe by default against an
  untrusted handle, every server here is written by agents that read a rule only if something enforces it, and Zircon reached the same
  conclusion in the kernel.

**R2. At STR11, give every unused pager configuration a named user or delete it.**
The candidate rule: *a pager's VMO is a file* (unbounded, dirty-trapped, writer-pays), with no flags to combine.
- *Buys:* three flags and a RESIZABLE pager variant leave the test matrix, the errors-by-kind tables and SYSCALLS.
- *Costs:* tests that use plain pager VMOs move to FILE; a future read-only filesystem gets flags that are inert for it.
- *Tickets:* STR11, or a new ticket after STR10 proves the combination. Before the freeze, not before STR10.
- *Spec:* probably (S4-SPEC and KERNEL-V1-SPEC describe pager VMOs and OD248's resize); needs approval.
- *Strongest argument against:* Zircon keeps the options independent, independent flags are easier to reason about than a bundle, and
  the code exists and is tested. If the owner expects a second pager server with different needs, keep them. LARGE is the same
  question and is put to the owner below.

**R3. In STR18, a stream with WRITE over a RESERVE VMO requires COMMIT on the VMO handle it is made from.**
One sentence, one check at `stream_create`, and V3 becomes true again. memfsd holds COMMIT on its own files. The alternative is to
amend V3 to say that WRITE commits through a stream; that is a decision for the owner, not a default. No spec change for the check
itself; INVARIANTS changes with the code.

**R4. Settle F4 in STR18** while the rules are open: one answer for a PRIVATE child past its FILE's end (I would take the mapping's:
no page past the parent's end); `vmo_read` and `vmo_read_async` agreeing on a FILE's end; and a work item for the supply-from-swap
order. None needs a spec change that I can see.

**R5. Add two measurements to STR10's acceptance, and change nothing until they are read:** bytes per second of a large cached
stream read against a plain memory copy (F5), and a writer's grant latency while another process reads uncached data (F6). If F5
shows what I expect, the cheap step is to stop zeroing twice and the proper one is to copy page by page between the caller and the
VMO's frames. Argument against: the project's stated position is that speed comes later; agreed, which is why this is a measurement.

**Not recommended:** splitting VMOs into several object types; deadlines on pager waits; making faults interruptible; any change to
channels, sockets, ports or the `signals` plan.

## 5. Questions only the owner can answer

1. Is "a server never touches a client's VMO directly" meant to stay a convention, or should the kernel enforce it (R1)?
2. Does any planned work need a pager VMO that is not FILE with both flags, or need LARGE? If not, may they go (R2)?
3. Should WRITE be enough to commit a RESERVE VMO through a stream (amend V3), or should the stream need COMMIT (R3)?
4. F7: with R1 in place, would you accept one rule, "the owner's shrink always succeeds and a mapper who did not opt in was refused
   at map time", which would retire the strangers look and invariant V4's refusals? I have not costed this and do not recommend it
   yet; it changes INVARIANTS and likely the spec.
5. Should `vmo_read` on a FILE end at the content byte, as a read request does?

## 6. What I did not check, and where the audit is wrong

Not checked: anything by running it; channel, socket, port and futex code; `hold.rs` and the donation graph; PR #1373 (STR6); swap;
fsd and memfsd beyond the lines cited; the tests. Audit claims I relied on without re-reading: 3.3's table, 5.3, 5.4 and the user
survey in 4.1 beyond a grep for the flags. Comparisons with NT sections, Mach external pagers, seL4 and Linux are from memory and were
not verified on the web; the Zircon claims are verified except where marked.

Audit errors and overstatements:
- **Table 4.2 undercounts copies.** A stream or `vmo_read` transfer is two copies and two zeroing passes, not one copy (F5).
- **4.3 on the shared futex** presents libc's fallback as a silent failure. It is the correct behaviour.
- **Section 1's "a call that moves data never blocks"** is true of the queues but not of the caller's own buffers: a `channel_read`
  into a mapped file page waits for that page, or for a grant under TRAP_DIRTY (SYSCALLS line 1077 says so). That is inherent to
  demand paging and not a defect, but the rule as stated is too strong.
- **5.2** says V3's text "does not mention" stream writes. More exactly, V3 is literally about `vmo_commit` and so is not violated to
  the letter; its purpose is (F3).
Everything else I checked in the audit (the info flags, the pager exemption at `A:9949`, the uninterruptible fault wait, the blkd and
`rt::aread` convention, `reserve_ready`) is accurate.

## Note by the session that asked for this review (not the reviewer's text)

I checked F1, F3, F5's read path and the order in F4(c) in the code, and they hold. Two recommendations have
consequences the review does not mention. Neither is ruled out by them: the owner has said that approved work may be changed or dropped.

- **R3 needs `/tmp` to change, or a narrower rule.** Clients' write streams are made from a view with WRITE and no COMMIT: today by memfsd
  (`daemons/src/bin/memfsd.rs:797-828`, rights at `:30-38`), and by the client itself after STR17, which says "There is never COMMIT". Giving
  clients COMMIT would let them go past the grants with `vmo_commit`. A narrower rule that leaves
  `/tmp` and STR17 as they are: *a stream write commits a RESERVE
  VMO's pages only inside a pager's grant, or if the stream was made from a handle with COMMIT.*
- **R1's "same major bump as STR15 and STR18"** would reopen the owner's answer on STR18, that each ticket that changes a
  meaning takes its own major.

R1 can be decided once, when the VMO is mapped or read: `pager` is set at creation, and `pager_above` never changes after the child is attached
(`struct Vmo`, `kcore/src/aspace.rs`).
R1 does not stop an ordinary VMO from changing or shrinking under a reader. That is what DSC4's seals are for.

## 7. Second pass: approved work reconsidered

Written by the reviewer after the owner said that approved, merged or ruled work may be changed or dropped. Same limits: read only,
nothing run. I did not read the code of STR5, STR6 (PR #1373) or STR16; those judgements are of the designs in the tickets.

### 7.1 Did I hold anything back?

Little, and in two places.

- **R2 was phrased as "name a user or delete".** On the merits I would say it plainly: at STR11 delete the pager VMO without FILE and the
  RESIZABLE pager VMO (OD248), and fold TRAP_DIRTY into FILE. A server that does not care about dirtying grants the whole file ahead in
  one call. WRITER_PAYS may stay a flag: it is a policy about who pays, and a read-only file server has no use for it. LARGE I still
  leave to the owner, because I do not know what it was built for.
- **F7 was left as a question because it touches invariant V4.** I still have not costed it, so it stays a question. That is not
  deference; I do not know enough.

Nothing else was shaped by approval. The findings and R1, R3 to R5 are what I think on the merits, with the corrections below.

### 7.2 The streams design, piece by piece

| Piece | Verdict | Reason |
|---|---|---|
| STR1 content size, stream, append hold | Keep | It is Zircon's stream, and the hold is the most carefully built part of the epic (section 2). |
| STR2 grants on ordinary VMOs | Keep | `/tmp` needs a server-side bound on growth, and the grant gate runs before anything is charged (verified, `kcore/src/aspace/file.rs:560-600`). |
| STR3 FILE | Keep | Zircon's `ZX_VMO_UNBOUNDED`. A file that grows by its content size alone removes the resize races. |
| STR4 TRAP_DIRTY | Keep, and fold into FILE at STR11 | A copy-on-write filesystem must reserve a block before any page goes dirty. Linux (`page_mkwrite` with delayed allocation, from memory) and Zircon do the same. |
| STR5 WRITER_PAYS | Keep | It is the most novel piece and the costliest. The alternative, dirty pages charged to fsd and bounded only by its budget, lets one job fill the budget and stall every other writer. This is what Linux's cgroup writeback does (from memory). |
| STR6 the writer's wait | Keep | It follows from STR5: without it a small-quota job copying a large file fails with QUOTA while its own pages are being written out. The wait names its event and gives up the hold first. If the owner wants one thing cut for simplicity, STR5 and STR6 go together, at the cost above. |
| STR7 views, maker, NO_HOLDERS | Keep, and report it (R1) | The server and its clients need different capabilities on one VMO. Zircon does this with reference children and a zero-children signal (from memory, unverified). |
| STR15 explicit maker claim | Keep | It replaces "whoever sets a size first", which was a convention. |
| STR16 gap watermark | Keep | It fixes three real failures (stale bytes after a cut, a request per hole page, a server waiting on itself) with one number. |
| STR17 client-made stream from a lender view | Keep | It needs no kernel change and makes the opener pay by construction. Its cost is three more client calls per open. The alternative, a kernel rule that charges a transferred object to its receiver, is a larger change for the same result. |
| STR18, STR19 | Keep | As section 2. |
| DSC4 seals | Keep, with two additions | Say what a seal means for a child with a pager above it, and report the seals in the same info word as R1's bits. |

**Is there a materially simpler design with the same guarantees? I do not see one.** The complexity comes from three guarantees the
owner chose: a disk-full error arrives at the write and not at writeback, the writer pays for dirty memory, and the server spends
nothing per open. Each piece above exists for one of them. Dropping a guarantee is the only way to drop its piece.

**Do `/tmp` and fsd need two models? Yes, and the difference is real.** A `/tmp` page has no backing store: it must stay anonymous
memory that swap can take, and it never becomes clean. A disk file's page is written back and becomes clean, which is what the dirty
trap, the payer transfer and reclaim all hang on. STR0's research note says the same, and I agree with it. What the two share is
already shared: the stream, the hold, the grant wait and its index, the maker and views. After STR18 gives `pager_grant` one meaning,
the remaining difference is two sentences: `/tmp` grants bound growth and the file's account pays; a disk file's grants also cover
dirtying and the writer pays. That is a defensible pair, not a proliferation.

### 7.3 R3, corrected

The coordinator's note is right and R3 as written was wrong. I missed that clients' write streams are made from views with WRITE and
no COMMIT (verified, `daemons/src/bin/memfsd.rs:30-38`, `:797-828`). R3 would have refused every `/tmp` write. I withdraw it in that
form.

The narrower rule: **a stream write commits a RESERVE VMO's pages if the file has a granter, or if the stream was made from a handle
with COMMIT.** With a granter the commit is inside the grant by construction, because the gate that checks the limit runs before
anything is charged (verified, `file.rs:560-600`; with no granter the limit reads as unbounded, `:568`). With none, the stream carries
a bit taken from its source handle at `stream_create`, and a write over an uncommitted page without it answers BAD_STATE, as
`vmo_write` does today. `/tmp`, memfsd and STR17 are unchanged. Clients must not get COMMIT. This belongs in STR18, the ticket that
makes streams work on every VMO, and V3's text gains the sentence.

### 7.4 R1, restated

Lifting the constraint changes its grouping and one detail of its form, not its substance.

- **Grouping.** The owner has ruled that each ticket that changes a meaning takes its own major, so my "same major bump as STR15 and
  STR18" is withdrawn. R1's flag is its own ticket and its own major. The info bits are additive and can ride any minor: STR18's or
  DSC4's.
- **Timing.** Before the freeze is the requirement. Before STR10 is no longer a requirement: adopting the flag in libc's `mmap` and
  `rt` is a line each, whenever it lands. After STR18 is the natural place, since that is when streams reach every VMO.
- **Form.** The check is made once, when the VMO is mapped or read, as the note says: `pager` is fixed at creation and `pager_above`
  is set only when a child is attached (verified, `kcore/src/aspace.rs:7636-7644`; the other sites initialise it to false). One
  stricter variant is worth the owner's eye: after STR11 deletes `rt::direct`, nothing in the plan needs a blocking `vmo_read` or
  `vmo_write` of a client-held pager VMO, so those two calls could simply refuse one, with the flag on `process_map` alone. The rule
  becomes "pager memory is touched through a stream, a read request, or a mapping that asked for it". I did not check how fsd reads
  its own cache, so I offer this as an option, not the recommendation.
- **Scope.** I agree with the note: R1 does nothing about an ordinary VMO changing or shrinking under a reader. That is DSC4's job,
  and the two together cover a receiver: R1 for "may this wait on someone", seals for "may this change".

### 7.5 The ranking now

Unchanged at the top: R1 is still the one to do if only one is done. R3 in its narrow form is a small addition to STR18. R2 is
stated more firmly. The approved plan for the streams epic is right as a design; my changes to it are R3's sentence in STR18, the
flag folding at STR11, and DSC4's two additions.

## Second note by the requesting session (not the reviewer's text)

Checked in the code: the grant gate runs before the commit, and `pager_above` is set only at a child's attach. The stricter variant in 7.4
needs an exemption for the server's own handle: fsd reads and writes its own cache pages with `vmo_read` and `vmo_write`
(`daemons/src/bin/fsd.rs:323`, `:332`).

## 8. Third pass: should a VMO be divided?

Written by the reviewer. Read only, nothing run. The three guarantees are taken as fixed.

### 8.1 Answer

**Divide once, by role, and not by kind of memory. Do R1 as well; no split replaces it.**

My earlier sentence, "splitting VMOs into several object types would not help", holds for a split by kind of memory and was too
broad for a split by role. A **view** (STR7) is already a second kind of object in everything but name. It is a separate object on
the same memory (`KObj::Vmo(ref, flags)` with the VIEW bit, `kcore/src/ipc.rs:1085-1096`), it is counted as a holder, it can never be
the maker, and writes through it need grants that the maker's do not (`ksys/src/vmo.rs:657`, `:744-844`, verified). It answers to
`vmo_*` calls only because it wears the VMO's type. That is the owner's smell in its purest form, and it is the one place where a
type would say something true. I recommend giving it one.

I do not recommend making the stream encompass the file (8.4), and I do not recommend any type for RESERVE, LARGE, device or DMA
memory (8.5).

### 8.2 Why a split cannot replace R1

The requesting session's sketch says "VMO: never waits on another program". No split I can construct delivers that sentence, for two
reasons found in the code and the plans.

- **Private copies must stay handles.** DL4 has the spawner make a PRIVATE child of a file's VMO, map it into *itself*, apply
  relocations, seal it, and then map it into the new process (`work/DL4.md:47-49`). That needs a handle. libc's `mmap` also makes
  PRIVATE children as handles (`libc/src/compat.rs:919-960`, verified), though that one could become a mapping flag. A private child
  of a disk file is plain-looking memory with a pager above it.
- **The server's own handle is a VMO.** An untrusted program can make a pager, make a VMO of it, and send that handle to a server.

So in every split, some object of type VMO can wait on its sender, unless all pager-descended memory becomes a different type with
its own copies of `read`, `write`, `map`, `create_child`, `seal` and the info topic. That is a split by kind of memory, it doubles the
call surface, and it buys exactly what R1's one check at three calls buys. R1 stays the first recommendation, unchanged. Zircon agrees
in practice: it has VMOs (with `ZX_VM_ALLOW_FAULTS` at the map) and streams, and no third type. Its file servers hand clients a
stream at open and a VMO only when asked for one to map (verified on fuchsia.dev: `fuchsia.io` `FileInfo.stream` and
`GetBackingMemory`).

### 8.3 The split I recommend, as rules

1. **A VMO is memory: its holder reads, writes, maps and resizes it with `vmo_*` calls, as its rights allow.** With R1 it also says
   whether a user pager supplies it.
2. **A File is what a server lets others hold of a VMO it runs: it can be mapped, streams and private copies can be made from it, a
   read request can read it, and no other call moves its bytes.** `vmo_*` calls on it are WRONG_TYPE. It is today's view with a type.
3. **A Stream is one open description: a position and an append flag over a File or a VMO.** Unchanged.
4. **The server keeps the VMO; clients never receive it.** The maker (STR15) is the VMO handle, as planned.

What this removes, beyond a name: the third way to dirty a file page. Today a client can write a file through a stream, through a
mapping, or through `vmo_write` on a view, and the last has its own grant wait and payer logic (`vmo_rw_view`, verified). Under rule 2
that path and the blocking `vmo_read` through a view are deleted, and "bytes of a file move by stream or by mapping" becomes true.
The page-rounded `vmo_read` against the byte-exact stream (F4b) stops being visible to clients.

**Each kind, mapped:**

| Today | Becomes |
|---|---|
| Ordinary, RESERVE, LARGE VMO | VMO. Flags as today, reported in info. |
| Device, DMA VMO | VMO. See 8.5. |
| Pager's VMO, FILE (with R2: the only pager VMO) | VMO, held by the server only. |
| `/tmp` file's RESERVE VMO with a granter | VMO, held by memfsd only. |
| View, and STR17's lender | **File.** |
| PRIVATE child of a File | VMO, with "pager above" reported when it is so; R1's flag guards it. |
| Read-only child, SNAPSHOT member, sealed child | VMO. |
| memfd (DSC5) | VMO plus a stream made from it; seals as DSC4. Not a File: no server runs it. |

**Each user, mapped:**

- **fsd, memfsd, procd:** keep the VMO and the maker; reply to OPEN with a duplicate of a per-file File (STR17's lender). GETVMO
  answers a File.
- **libc:** a descriptor is a stream made from the File. `mmap` MAP_SHARED maps the File; MAP_PRIVATE makes a PRIVATE child of it, as
  today. Fork is unchanged: handles are cloned, and SNAPSHOT stays refused under a pager.
- **launcher and spawn:** read an image through a read request on the File, as the launcher does today. `rt/src/spawn.rs:52` uses a
  plain `vmo_read` on its image source; if that source is ever a server's file it must change, and DL4 rewrites this path anyway.
- **blkd and drivers:** unchanged. The ring is a VMO blkd makes; device and DMA memory are VMOs.
- **Boot-image files and `/proc` snapshots:** Files over ordinary memory. A File promises "a server runs this", not "this waits".

### 8.4 The owner's variant: a stream that encompasses the file

Could a client hold only a stream and map through it, as a Unix descriptor does? It can be made to work, and it is how Fuchsia's
clients mostly live. I advise against it for three reasons.

- **Who pays.** A stream the server makes is charged to the server, which breaks the third guarantee. So the client must still be
  handed something cursorless to make its own stream from. That something is the File. A "lender stream" would be a stream whose
  position nobody may use: a File with a misleading type.
- **Sharing.** A duplicated or forked stream handle shares its offset, which is right for a descriptor. A mapping, a private copy, an
  image handed to the launcher and a read request want the file with no offset at all. Routing them through a stream ties them to one
  open description for no gain.
- **One way to do each thing.** If both File and Stream can be mapped, there are two. If only the Stream can, the launcher and DL4
  hold cursors they never use.

The cost of keeping both is one extra handle per open in the client. Under STR17 the client already has it.

### 8.5 RESERVE, LARGE, device, DMA

Nothing: creation-time properties, reported in info under R1. A type or a right for any of them would be a split by kind of memory.
Device and DMA memory are the nearest case, since most `vmo_*` calls refuse them, but only drivers hold them, they made them through
devmgr, and Zircon keeps physical VMOs as VMOs for the same reason.

### 8.6 Costs, honestly

- **The ABI:** one new object type, `vmo_create_view` renamed, and `vmo_read` and `vmo_write` through a view removed. A major of its
  own under the owner's rule.
- **Code:** every match on a view (map, `stream_create`, child creation, read requests, info, the holder counts) gains a type arm
  where it has a flag test today. That is mechanical. `vmo_rw_view` and its tests go. No extra lookup on a hot path: a File holds
  the same reference a view does.
- **Does complexity fall or move?** Mostly it moves, and I will not claim otherwise. `struct Vmo`, its fifteen discriminators and
  the engine are untouched. What falls is one write path and the client-visible half of the by-kind tables. What is gained is that
  the type of a handle tells a client which rules apply, which today nothing does.

### 8.7 The strongest case against

R1 plus one info bit ("this handle is a view") plus a rule ("`vmo_read` and `vmo_write` refuse a view") delivers perhaps four fifths
of this with no new type, no renamed call and no second pass over client code. Zircon, the closest comparable, has no File type and
is not known to suffer for it. The split lands in the week STR10, STR15, STR17 and STR18 are being built, on the epic's riskiest
tickets. And a new type invites twins (`file_read`, `file_info`) that would rebuild the surface it was meant to shrink; rule 2 must
be held to.

My answer: the cheaper version leaves a handle of type VMO on which `vmo_read` is refused for a reason only the info topic reveals,
which is the complaint that started this review. If the owner finds the churn too high now, the cheaper version is a sound fallback
and the type can follow before the freeze; the two do not conflict.

### 8.8 Tickets, timing, specs

- **Decide before STR17 is built.** STR17 defines what OPEN hands a client and rewrites `rt`, libc, memfsd and procd to use it. Built
  once as a File, that work is not repeated. STR10 follows STR17's shape and inherits the answer.
- **STR15** is unaffected in substance: the maker is the VMO. Only the name of the view-making call is shared.
- **STR18** proceeds: `stream_create` accepts a VMO or a File, and the info bits of R1 ride with it.
- **STR11** deletes `vmo_rw_view` along with the old paths.
- **DSC4, DSC5** are unaffected. **DL4** maps a File for text and seals a PRIVATE child of one, as it plans to with a view.
- **R1** is its own ticket and major, as section 7.4 says. With the split, a File's type already says "may wait", so R1's flag is
  needed only for VMO-typed pager memory: the server's own handle and private children.
- **Specs:** the KERNEL-V1-SPEC amendments of 2026-12-20 describe views and streams, and S4-SPEC describes GETVMO. Both would need
  amendments, which need the owner's approval. SYSCALLS and INVARIANTS (ST5, ST7) change with the code.

### 8.9 For the owner to decide

1. A File type now (before STR17), the cheaper rule-only version now with the type later, or neither.
2. Whether clients may still `vmo_read` and `vmo_write` a file at all. I say no in either version.
3. Whether MAP_PRIVATE should become a mapping flag so that libc holds no child handles. I would leave it: DL4 needs child handles
   regardless, and one mechanism is better than two.

Not verified in this pass: that nothing but `rt::direct` and `spawn` relies on `vmo_read` or `vmo_write` through a view (I grepped
`rt`, the launcher and procd, not every program); how a child made from a view is counted; the 2026-12-20 amendments' exact wording;
the unread last third of the `fuchsia.io` page.

## Third note by the requesting session (not the reviewer's text)

Checked at 8c83ae4f, closing the first item section 8 left unverified:

- **Production callers of GETVMO:** libc's `mmap` (`libc/src/fd.rs:2586`) and the shell's program start (`init/src/bin/sh.rs:2019`, whose
  image the launcher reads with read requests). No other was found in the daemons, `rt`, `libc`, `svc` or the shell.
- **Clients that call `vmo_read` or `vmo_write` on a server's file:** only `rt::direct` (`rt/src/direct.rs:92`, `:117`), which STR11
  deletes. It uses fsd's VMO, not a view. The blocking reads in `init`, `sessiond`, `authd` and `memfsd` are of the boot image's own VMO.
- **Tests:** the suite calls `get_vmo` on some 32 lines, and those that read or write the result by handle would change.
- **The view flag** (`vmo_obj::VIEW`) is named on 10 lines in the kernel crates.
- **DL4** does plan the private child as 8.2 says: mapped into the spawner, relocated, sealed, then mapped into the new process.

The sketch's rule "a VMO never waits on another program" was the requesting session's, and 8.2 is right that it cannot hold.

**Added after the owner's decision (OD445).** The owner asked why a private copy of a File should not be a File. It should. Section 8.2 says that needs a second set of `vmo_` calls; the code shows it does
not: libc only maps its private copies, and DL4 only maps and seals them. With `pager_create_vmo`'s handle not transferable (STR22), the sketch's rule holds in this form: a VMO somebody sent you never
waits on another program. The reviewer has not seen this change.

## 9. Fourth pass: the tickets and the spec text

Written by the reviewer. Read only, nothing run, on `plan/str-file-type` (code at 25ff7c0c). Each finding is marked **[spec]** (blocks
approval of the draft text), **[build]** (blocks building a ticket as written) or **[minor]**.

**The short answer.** The two changes made after my third pass hold in the code, with one hole each. The plan is right and worth
doing. The drafts should not be approved as they stand: three sentences are stronger than what will be built, and several spec
sentences they make false are not named. The fixes are wording, plus one small rule.

### 9.1 Do the two changes hold?

**A private copy of a File is a File: yes.** I withdraw the argument of 8.2. DL4 needs handles to copies, but not `vmo_` calls on
them. Verified: libc makes its copies at `libc/src/compat.rs:919`, `:951` and `:1176` and then only maps them; its `vmo_commit` and
`vmo_decommit` (`:608-626`, `:806`, `:1305`) are on anonymous pieces; `fork` clones regions and makes SNAPSHOT children only of
anonymous VMOs (`libc/src/fork.rs:405-417`). `process_clone_region` exposes no handle, so the hidden nodes it makes do not break "no
handle of type VMO names memory with a pager above it".

**A pager's VMO that cannot be sent: yes, by message.** I looked for another road and found none: spawn and bootstrap pass handles
in messages; `handle_duplicate` cannot add a right; swap and devmgr take no pager VMO; the debug calls read no memory;
`process_clone_handles` stays inside one job, as STR22 says. Only fsd calls `pager_create_vmo` in production
(`daemons/src/bin/fsd.rs:169`).

**F9.1 [spec] A VMO somebody sent you can still make you wait: through a stream you make over it.** A client makes an ordinary
RESIZABLE VMO, attaches its own pager for grants (`pager_attach_grants`), and sends the VMO, which keeps TRANSFER. The server makes a
stream over it, as DSC5's memfd pattern invites, and writes past the limit. The limit gate applies to every stream, from a File or
not (verified, `kcore/src/aspace/file.rs:564-580`: only the dirty trap looks at `at.view`), so the server waits for the client's
pager. The draft's sentence lists "a stream" among what may wait, so it is literally true, and still a squirrel: a stream over plain
memory that waits on its sender. Fix, in STR20: **grants bind Files, not VMOs.** A stream made from a VMO handle asks no grant and
raises the limit, as `vmo_write` and `vmo_set_content_size` on that handle already do (STR2 item 6). It is one condition at
`file.rs:568`, it makes the limit and the trap follow one rule, and memfsd is unaffected because its clients hold Files.

**F9.2 [minor, but DL4 must know] `fork` differs between two Files.** A writable private copy is cloned with SNAPSHOT
(`fork.rs:414`, `by_ceiling`), and a SNAPSHOT of anything under a pager is refused (verified, `kcore/src/aspace.rs:7455-7459`). So a
process with a writable private mapping of a `/tmp` file forks, and one with the same mapping of a disk file does not. This is true
today and STR20 does not change it. But STR20 item 8 lists only one difference between Files, and after DL4 every program loaded from
disk has such a mapping (its data segment). Add it to item 8, and to DL4's open problems beside the launcher one.

### 9.2 Are the tickets buildable?

The order has no cycle: STR15, STR18, STR20, then STR17 and STR21, STR10, STR11, STR22.

**F9.3 [build] STR20 breaks fsd's files between STR20 and STR10.** STR20 item 7 has fsd's GETVMO answer a File at once, and item 5
ends a read request on a File at its content size. Until STR10, fsd's VMOs are pager VMOs without FILE, grown with `vmo_set_size`
(verified, `daemons/src/bin/fsd.rs:169-184`). Under STR18, `vmo_set_size` does not raise the content size (item 4) and
`vmo_set_content_size` refuses a pager VMO without FILE (item 3). So such a File's content size stays at the length the VMO was made
with. A file that grows afterwards is then read short by the launcher and mapped short by libc, whose window is bounded by the
helper of item 6 (`libc/src/compat.rs:882-889`). Fix in STR20: for a File over a pager VMO made without FILE, the end is the VMO's
size, as today. STR22 deletes the case.

**F9.4 [build] STR20 does not list the tests that make children of a pager's VMO.** `vmo_create_child` refuses one from this ticket
on. The suite, `init/src/bin/hello.rs` and `ksys/tests/pager_calls.rs` make them. STR22 item 6 has the right form of words; STR20
needs the same.

**F9.5 [minor] STR21's rule for servers is too strong for DL4.** "No server passes it for a handle a client sent" forbids the
launcher from mapping a client's program File into the new process, which DL4 requires and which is safe: the launcher never
touches that mapping. Say instead: no server passes MAY_WAIT for a mapping into its own address space of a handle a client sent.

**F9.6 [minor] Work done twice.** STR18 item 12 changes `vmo_write` and `vmo_commit` on a PRIVATE child past its FILE's end; one
ticket later no `vmo_` call can reach such a child. Keep the comment fix and the mapped-store rule, and drop the rest. STR21 adds the
info bits FILE and TRAP_DIRTY and STR22 removes them: do not add them.

STR22, T389, D24 and D25 are fine as written. STR22 item 5 is right that I understated the cost of folding the trap into FILE.

### 9.3 The draft spec text

**F9.7 [spec] Third amendment, item 3 is stronger than what is built.** Replace it with: "No handle to a pager's VMO can be sent in
a message. So a `vmo_` call on a VMO that arrived in a message, a mapping of it, and a stream made from it never wait on another
program; a File, a stream made from a File, and a read request may." The stream clause needs F9.1's rule; without that rule, drop
"and a stream made from it".

**F9.8 [spec] Second amendment, item 4 promises more than STR21 lists.** "Each property that changes how a call on it answers" would
include having children, being mapped by a stranger, and the written and executing marks of the code policy. Replace with: "whether a
pager supplies it, and each property fixed when it was made that changes how a call on it answers."

**F9.9 [spec] Second amendment, item 3 is out of date once the third lands.** A stranger can no longer hold a pager's VMO. Replace
with: "A stranger may map a File over a pager's VMO that is not fully supplied, with MAY_WAIT."

**F9.10 [spec] Sentences the drafts make false and do not name** (KERNEL-V1-SPEC unless marked):
- The amendment of 2026-12-02 (OD248), items 1 and 2 (lines 708-709): a pager's VMO may be RESIZABLE and resized. The third draft
  replaces only the later sentence that kept it. Add: "The amendment of 2026-12-02 (a pager's VMO may be RESIZABLE) is withdrawn."
- The amendment of 2026-12-17 (third), lines 1065 and 1071, and the amendment of 2026-12-20 (second), item 1: they name `vmo_seal`
  and call a program's relocated segments "private children". Add: "`vmo_seal` there reads `seal`, and 'private children' reads
  'private children or private copies'."
- The amendment of 2026-12-20, item 4, third bullet: "while the VMO has children" and "A child keeps the pages it owns". Add: "child
  there reads private copy."
- The amendment of 2026-12-20 (second), item 1: the four seals "may be set on any ordinary VMO". DSC4's new item 6 refuses WRITE on
  a private child whose parent is not sealed, and refuses all four on a File. **No draft covers this.** Either draft it or take the
  first refusal out of DSC4; the second follows from "a pager's ... VMO is refused" only by analogy and should be stated.
- S4-SPEC, the amendment of 2026-12-01 (line 435): "a handle to the file's own VMO". The S4 draft's item 2 implies the change; name
  the sentence.
Not new, but still open: item 1 of the 2026-12-20 amendment, "A VMO without one behaves as before", is STR18's question 2.

**F9.11 [minor] The definition of a File is too wide.** "What a server lets others hold of a VMO it runs" also describes clockd's
page and blkd's ring, which are and should stay VMOs. Replace with: "what a file server lets others hold of a file's VMO".

The rest of the drafts I find right: the S4 text, items 1 to 6 of the first amendment, and the MAY_WAIT rule.

### 9.4 Squirrels left

1. **A copy inside File.** A File with COPY refuses a WRITE stream, accepts `seal`, and has holder counts that mean nothing. It is
   a smaller animal than the one removed, and it shares the property that matters (its unwritten pages are the server's). I accept
   it. State it as one rule in SYSCALLS, and show COPY wherever the kind is shown.
2. **A stream made from the maker's VMO.** It needs no grant and is not counted (`StreamObj.view`, `kcore/src/ipc.rs`); one made
   from a File does and is. No topic says which. With F9.1's rule this becomes "a stream is on the VMO's side or the File's". Report
   the bit in STR21's list.
3. **The grant-limited VMO** (F9.1) and **`fork` over a disk file's copy** (F9.2).
4. **The word "view" survives** for a different thing: the kernel's shared read-only objects (`vmo_view_object`,
   `ksys/src/vmo.rs:68-74`) and the specs' "a read-only view of `clockd`'s page". Those are VMOs. Harmless, but the docs check that
   STR22 proposes for removed names should not be extended to this word.

### 9.5 Is anything not worth doing?

No. I would build all of it. The reversal of 8.2 was the right call and makes STR21 simpler than the R1 I proposed.

Not verified: USER-VIEW-SPEC, FS-SPEC and OS-ARCHITECTURE beyond a spot check of the lines that name GetVmo; sections 3.1 and 3.5
of KERNEL-V1-SPEC for a sentence about TRANSFER on created handles; how a copy is counted in its file's holders; whether a `/tmp`
mapping can touch an uncommitted page; STR6's merged code.

## Fourth note by the requesting session (not the reviewer's text)

Section 9's findings were checked and taken into the tickets and the drafts, with three differences:

- **F9.7.** The replacement text says a stream made from a VMO never waits on another program once grants bind Files only. It can: a write that grows the VMO takes the append hold whichever side its stream is on
  (`write_appending`, `kernel/src/user/stream.rs`), and another writer keeps that hold while it waits for a grant. The drafts promise nothing for streams. F9.1's rule is taken all the same, since the
  spec already states it for the server's own writes.
- **F9.1 and STR18's item 11 meet.** Once a VMO's own stream passes the grant gate, "the file has a granter" no longer bounds what it commits. STR20 narrows that rule to streams made from a File.
- **F9.10** missed two sentences, now named: section 4.3's "on pager-backed parents", and the policy amendment of 2026-12-19.

## 10. Fifth pass: fork and program loading

Written by the reviewer. Read only, nothing run, on `origin/epic/streams` at 4d1910e2.

**I rated F9.2 too low.** After DL4 as it was planned, no program loaded from a disk could fork. That is not minor.

**On the fourth note:** I agree. A growing write takes the append hold whichever side its stream is on, and the holder may be in a
grant wait. The drafts are right to promise nothing for streams.

### 10.1 Answer

**Do both. A now, as DL4's design. B as its own kernel ticket after STR20. They solve different problems, and A alone leaves a
squirrel.** A third thing turned up on the way and should be done first: a holder-count defect that exists today (10.4).

### 10.2 Fix A: share the code, copy the data

It is sound, and it is the better design whatever happens to B.

- **The launcher never waits.** It already reads images by read request. Mapping the text File into the new process touches no
  page. RELRO and data are written into ordinary VMOs. Headers, the dynamic section and the relocation tables are read the same way.
- **DL1, with the loader inside the process:** the same steps work there. Map the ordinary VMO read-write, relocate, unmap, map it
  again from a duplicate narrowed to READ and MAP, and close the writable handle. The mapping's ceiling then has no write and no
  handle can raise it, which is what a seal gave. This is as strong as the seal against the process itself.
- **Fork works as today:** the segments are ordinary private memory.
- **The code policy (T384, DL3)** is untouched: text is mapped from the File and never written; nothing copied is executable.
- **bss** gets simpler: one ordinary VMO of the segment's memory size, with the file bytes read into its start.
- **The charge** is the whole of RELRO and data to the process's job. A writable private copy was charged whole too, so only RELRO
  changes: it loses the refund a sealed child got for pages it never wrote. At the measured sizes (20 to 28 KiB writable in all)
  that is nothing.
- **Large `.data`** is the real cost: it is read and charged at every start instead of on first touch. I would accept it and say
  so in DL4. A threshold that falls back to a private copy would bring both paths back.

**The claim about the seal holds.** Nothing would seal a File copy, so STR20's exception goes and a File takes no `vmo_` call at
all. It goes further than the proposal says: **SEAL_PRIVATE then has no user anywhere** (DL1 item 7 and DL4's RELRO
step were the only planned ones, `work/DL1.md:48`, `work/DL4.md:49`; today only `rt`'s wrapper and the suite call it). By the rule already applied to the pager variants it should go, which
leaves `vmo_seal` with DSC4's four seals only and no reason to rename it. That is the owner's call; I recommend it.

### 10.3 Fix B: a SNAPSHOT of a private copy under a pager

**The reading is confirmed.** `fork` clones a writable private file mapping with SNAPSHOT (`libc/src/fork.rs:414`); `child_check`
refuses it when a pager is in the chain (`kcore/src/aspace.rs:7455-7459`); NotCopyable is NOT_SUPPORTED (`ksys/src/proc.rs:3513`);
`mem_errno` makes that ENOMEM (`mapcore/src/fork.rs:111`).

**The design is sound.** The comment's reason is true of the pager's own VMO only. For a copy, `snapshot_hidden` already builds the
right shape: the hidden node takes the copy's pages and its seat under the file, and the copy and the child hang under it
(`aspace.rs:7740-7765`, `hang_under`). A climb notes the pager on its way up whatever nodes it passes (`need_of`,
`found_past_end`, `:5590-5632`), a cut is judged at the climb and walks no children, and a merge is generic (`:7871-8070`).
**A `/tmp` copy already behaves exactly this way**: its parent is ordinary, the SNAPSHOT is allowed, and its unwritten pages still
follow the file. So B adds no new meaning; it removes a difference between two Files. Zircon has the same thing:
`ZX_VMO_CHILD_SNAPSHOT_MODIFIED` "behaves as though an eager copy was performed on any pages in the parent not backed by a pager",
and "pager-backed pages will have at least copy-on-write semantics" (verified on fuchsia.dev). Zircon allows it only on a direct
child of the pager's VMO; we need not.

**What the ticket must say.**

1. *The change.* `child_check` refuses a SNAPSHOT only when the source itself has a pager. The hidden node and the new child get
   `pager_above` when the source has it (`place_hidden` builds with false, and `child_attach` sets it for PRIVATE only,
   `:7681-7689`). The field's comment and INVARIANTS change: it is still set once, when the link is made.
2. *Region only.* `process_clone_region` is the one way in. `file_copy` gets no SNAPSHOT flag and `vmo_create_child` takes no File,
   so STR20's "no handle of type VMO names memory with a pager above it" stands.
3. *Trap: the holder count* (10.4). The new child must count as a holder of the file, with the source's EXECUTE bit, or the server
   lets the file go while the forked child still depends on its pager.
4. *Trap: the shallow plan.* `copy_window` excludes `pager_above` "because the SNAPSHOT is refused anyway" (`:6979-6996`). Lift it,
   or every fork after the first adds a layer and the promise of the 2026-12-17 amendment (a few own pages do not deepen the
   chain) fails for these.
5. *Trap: walks from the file down.* Reclaim, a cut and a supply remove the file's frames from every mapping below. A hidden node
   in between has no mappings and may shadow a page. Chains of PRIVATE copies already exercise this; hidden nodes under a pager
   never have. The reverse-map model must cover it.
6. *Trap: swap and the pressure drop.* A hidden node's page that leaves memory must keep an entry, or the climb passes it and asks
   the pager for a page the file never held. I did not check this.
7. *Unchanged, say so:* the job rule (the child's job is the source's), the charge (the child whole, the hidden node for its
   frames), the code marks, the dirty trap (the copy's own pages are never the pager's), pager death (a PAGER exception).

*Acceptance.* **Host:** the family model with a pager at the root and SNAPSHOTs of copies, under random writes, supplies, reclaim,
cuts and releases in every order: each member reads its own writes as of the snapshot and the file's current page elsewhere; the
ledger audits; the file's `outside` equals a recount. Mutation checks: leave the child uncounted; leave the bit off the hidden
node. **Suite, on a disk file and on `/tmp` alike:** a C program that maps privately, writes, forks; neither sees the other's
later writes; an unwritten page read after a reclaim comes from the pager; the parent exits first and the child still reads; when
both are gone the server hears NO_HOLDERS once. A cut of the file under the pair. A hundred forks in a row do not deepen the chain.

*Size.* My estimate: under two hundred lines of kernel, most of it the count; the models and tests are the bulk. Complexity M,
change risk H (the copy-on-write engine). Fable review.

**Is a cheaper answer good enough?** libc copying the mapping at fork costs memory and reads in proportion to the mapping, inside a
call that must not allocate between its first clone and its last. A documented limit leaves ENOMEM on the disk and success on
`/tmp` for the same program, which is the smell this whole review was about. B is the only answer that removes the difference,
and most of it is deleting a refusal.

### 10.4 A defect that exists today (found while attacking B)

**A file's holder count leaks when a private copy of it is snapshotted.** A copy made from a view is counted in its file's
`outside`, and its release drops the count at `v.parent` (`file_released`, `aspace.rs:8598-8612`). A SNAPSHOT re-parents the copy
under a hidden node (`hang_under`), which has no file record, so `file_out_drop` returns without doing anything
(`kcore/src/aspace/file.rs:1179-1186`). Scenario, reachable now on `/tmp`: map a file MAP_PRIVATE and writable, fork, and let the
parent exit first. The count never returns to zero, memfsd never hears NO_HOLDERS, and an unlinked file's memory stays until
memfsd ends. No test covers it. Read, not run: **reproduce first.** File it as a tidy item in `streams` ahead of B; B's item 3
needs its fix (the copy must remember its file by id, not find it through its parent).

### 10.5 The spec drafts

**Can be approved now regardless:** the second amendment (MAY_WAIT), the third (a pager's VMO is a file), the S4 text, and the
first amendment apart from its seal clauses.

**If A is taken,** in the first amendment: item 2 loses ", `seal` of a private copy excepted"; the sentences that rename `vmo_seal`
and apply SEAL_PRIVATE to a copy go; and the line on the amendment of 2026-12-17 (third) becomes: "'Its relocated and writable
segments are private children, charged to the process's job as they are made, and exactly once sealed' becomes 'Its relocated and
writable segments are copied into ordinary VMOs of the process's job, charged whole as they are made; a relocated read-only
segment is mapped without write, from a handle that cannot write.'" Whether "A private child can be sealed" stays is the owner's
decision on SEAL_PRIVATE.

**If B is taken,** add to section 4.3's SNAPSHOT: "A SNAPSHOT of a private copy of a file fixes the pages the copy has written. A
page neither has written is still the file's and follows it, for both. A SNAPSHOT of a pager's own VMO is refused." The same
sentence describes ordinary files' copies today, so it is one rule for every File.

Not verified: swap and the pressure drop on hidden nodes; the reverse-map walks through a hidden node below a pager; DL3's code; that `process_map` of a File makes no touch of its pages.

## Fifth note by the requesting session (not the reviewer's text)

Section 10 was checked and taken into the tickets and drafts (OD446). The leak of 10.4 was read again at the lines given and holds; it is T390. On the item the reviewer left open, swap: a page that goes out keeps its slot in the hidden node's
index (`PageMap::swap_out`, `kcore/src/pagemap.rs`), and the sweep takes hidden nodes' pages (`Vmos::swappable`), so a climb stops there; STR23 pins it with a test. The reviewer has not read the third version of the drafts.

## 11. Sixth pass: what the kernel may wait for

Written by the reviewer. Read only, nothing run, on `origin/epic/streams` at d57e30f7. STR6 is judged as if the last fix proposed
for #1388 were in: as a correct implementation of its design.

### 11.1 The rule

The owner's principle is CONCURRENCY rule 4 ("a shortage now is a failure now") with its escape taken out. STR0 added "unless a
named event will end it", and STR6 is what came through. The coordinator's wording ("not for the outside world") is too wide: a
page read from a disk is the outside world, and no kernel with demand paging can refuse to wait for it. The line that holds is
between **contents and room**. A page that exists and must be fetched is owed by one party to this request, as a call's reply is.
Room depends on what other programs do next, and can be absent for ever with every party healthy.

Proposed text for CONCURRENCY.md, replacing rule 4:

> **4. A call never sleeps for room.** A call refused for memory, quota, disk space or a server's budget answers at once
> (NO_MEMORY, QUOTA, NO_SPACE), or short if it has moved something. Where something could make room, the answer says so, and the
> program asks for it and waits there, in a wait it made itself.
>
> **4a. A call sleeps for three things only:** a thread inside the kernel to finish with something (a lock, a hold, a walk); what
> its caller asked to wait for (`object_wait`, `port_wait`, a futex, `channel_call`, a sleep); and a page it must touch, as a fault
> on that page would. A fault may also wait for a grant: it has nobody to answer.
>
> **4b. Nothing is held across a wait for another program.** A call that must wait for a page or a grant lets go of its holds
> first if it has done nothing, and ends short if it has.
>
> **4c. A pager answers a call's request at once**, with the page, a grant or a refusal. It may leave only a fault's request
> unanswered while it makes room.

It is still a rule after the exception, because the exception is a category (a fetch, which a fault makes anyway) and the
forbidden thing is a category (room). 4c is a rule for servers that the kernel cannot enforce; the request must say whether it
came from a fault.

### 11.2 A. STR6's wait: remove it

**Verdict: remove the wait, keep the accounting, and let the library wait in a call to the file's server.** The proposal is right
in substance. Three corrections.

1. **The kernel must tell the writer whether asking can help.** Without that, a library cannot tell "my job has dirty pages" from
   "my job is simply full", and under other programs' writes it would loop: every round the server writes back someone's pages.
   The count already exists (`Level::count`, the job's `dirty_paid`, `kcore/src/dirty.rs:144-170`). `stream_writev` answers QUOTA
   with that count in a second register. It is a fact, not "call again", so rule 1 stands.
2. **One round, not a loop.** Count 0: fail. Otherwise the library makes one `channel_call`, "make room": the server writes back
   what was dirty when the request arrived, parks the reply meanwhile, and answers. The library tries the write once more. A second
   QUOTA is the answer. A job at its limit cannot dirty more, so one round cleans every page of that job the server holds; what is
   left is another server's, or a sibling took the room. The server needs to know nothing about payers. The round is bounded by
   the dirty budget, because past it fsd refuses grants.
3. **Appends are safe.** QUOTA comes only when nothing moved, so the second try is a whole append of its own. A short count is
   returned as today. Two processes on one stream each make their own call.

*What is lost, plainly.* First come, first served among writers of one job: a sibling can take the room and the first writer
fails. The case of dirty pages under a second file server, which STR6 handles and has a test for. And a program that holds a
stream but no connection gets QUOTA with no way to ask. I accept all three: each is a shortage reported as one.

*Compared with (i), keeping STR6:* it is correct and more capable, and it is a wait for room, in real time, with no deadline,
inside a call that is otherwise one copy. It costs 889 lines in three files plus hooks in the write path, the section end, the
memory worker and the pager's flush, and call 19. Mapped stores at the same limit do not get it. *Compared with (ii), a smaller
kernel wait on the file's own pager:* cheaper than (i) and it could serve mapped stores, but it is the same forbidden wait with a
shorter queue. If the owner's rule is the rule, (ii) fails it too.

*Strongest argument against removal:* STR6 is merged, modelled under loom, and reviewed; removing it puts risk back into the write
path to buy a principle, and gives programs a worse answer in three cases. My reply: the principle is what keeps the next such
wait out, and the three cases are honest failures.

*What goes:* `kernel/src/user/dirtywait.rs`; in `kcore/src/dirty.rs` everything but the count (`DirtyWaiter`, `arrive`, `leave`,
`credited`'s wake half, `wake`, `OWED`, `WbEnd`, `NoPick`); in `job/dirty_acct.rs` `dirty_pick`, `dirty_with`, `dirty_wake_pop`,
`dirty_pass_on` and the per-VMO entries that only the pick reads; `pager_wait_writeback` in `pagers.rs`; `Wrote::Full`, the
refusal note on the hart and `writer_waits` in the write path; the memory worker's DIRTY_WORK; the WRITEBACK request a waiter
sends (`ksys/src/pager.rs:1739`; the T317 dirty notice stays); and `pager_fail_writeback`. *What stays:* all of STR5, and
`dirty_add`, `dirty_sub*` and `dirty_paid`, which STR16's payer tests read (verified in `origin/str16`'s diff). Size M, change
risk M: the hooks sit on hot paths. PR #1388 is closed unmerged.

### 11.3 B. The grant wait: leave it in the kernel, and change two things around it

**Verdict: do not move it out.** A grant is the server's answer to a request the write made for it: in substance a call to one
known program, ended by its answer or its death. It must exist for mapped stores in any case. Moving it out would make every
growing write a refusal, a message and a second write, and end "one system call whatever the offset". memfsd answers every grant
request at once, in the handler (verified, `daemons/src/bin/memfsd.rs:867-895`), so for `/tmp` this wait is already the length of
a call.

What breaks the rule is not the wait but two things near it.

1. **STR10 item 5 turns the grant into a wait for room.** fsd would hold grants while writebacks complete, so a write sleeps on
   disk progress. Change it (rule 4c): past its budget fsd refuses a call's grant request at once with a status of its own; the
   write ends short or with that status; the library makes the same "make room" call as in A and tries once more. fsd holds only
   a fault's request. One mechanism then serves both shortages.
2. **The append hold is kept through the grant wait** (verified: `write_appending` takes it, and `granted` sleeps inside
   `chunk_rounds`, `kernel/src/user/stream.rs:861-968`). So is the wait for an absent tail page. Other appenders then wait on
   another program. Apply rule 4b, as `read_call` and STR6 already do: with nothing written, let go, wait, begin again; with
   something written, end short. The request already asks for the whole write, so an append normally stays one piece; it splits
   only when the server grants less than was asked, which is the server's choice near a full disk.

*Strongest argument against:* the kernel still sleeps, with no deadline, on a user program's goodwill, and 4c is a promise the
kernel cannot check. A stuck fsd stops every growing write. True; it also stops every page-in, and a program's file server is
the one program it cannot avoid trusting. And after item 2 an appender can be overtaken by later ones while it waits, so the
order of 2026-12-20 item 2 ("served in order") weakens to "no append is interleaved".

### 11.4 C. The sweep

| Sleep | Where | Verdict |
|---|---|---|
| `object_wait`, `port_wait*`, futex, `channel_call`, `channel_reply_wait`, sleeps | `waits.rs:138`, `:349`, `:576`, `:1518`, `hot.rs` | Passes: asked for |
| Append and seek holds | `stream.rs:92` | Contention, **but breaks 4b today**: the holder may be asleep on a pager (B item 2) |
| Fence, walk, REPLACE, a supply's hold on its source | `fence.rs:85-88`, `spaceop.rs:174` | Passes: contention |
| A page of a pager's VMO, in a fault | `pagers.rs:410` | Allowed: nobody to answer |
| The same in a call (`stream_readv`, `stream_writev`'s old tail, `vmo_read`, `vmo_write`, a copy to the caller's buffer) | `pagers.rs:410`, `stream.rs:234-275` | Allowed by 4a: a fetch |
| A page out on the system's swap, in a fault or a call; `pager_supply`'s source page (T389) | same path | Allowed by 4a |
| A grant, in a fault | `pagers.rs:499` | Allowed |
| A grant, in a stream write | `stream.rs:939-968` | Allowed as a call to the server, **on conditions 1 and 2 of B** |
| A writer at its limit, for write-back (STR6) | `dirtywait.rs`, `pagers.rs:526-605` | **Breaks it: room.** Remove |
| A full pager channel | unsent list, `pagers.rs` `flush_marked` | Passes: nothing sleeps |
| A pager object that is going | `pagers.rs:682` | Passes: contention with the destroyer |
| Teardown, suspension, exit | `lifecycle.rs:258`, `:1191`, `:1301` | Passes as far as read (comments only) |
| The IOMMU's command completion, with a time bound | `iommu.rs:791-801`, `deferred.rs:351-379` | The machine's own hardware; a deadline as backstop is against rule 2. Not read closely; pre-existing |
| Kernel workers idling; test hooks | `collector.rs`, `deferred.rs:482`, `calls.rs:2045` | Not calls |
| Reclaim on a refused allocation | not read | T354 already says some refusals for room are retried; check it against rule 4 |

**Should `vmo_read` of a pager's page stay?** After STR20 and STR22 only the server can make that call on its own VMO, where it
waits for itself. I would have `vmo_read` and `vmo_write` answer a refusal for an absent page of a pager's VMO, in STR22. Uncached
stream reads stay: a fetch, and taking it out would cost the shared offset its atomicity for no gain.

### 11.5 Tickets, order, spec text

1. Merge #1391 (STR16) first; it reads the counts and never the wait. Close #1388.
2. **New ticket, the removal** (after #1391, before STR10): 11.2's list; QUOTA carries the count; SYSCALLS, INVARIANTS, ABI major.
   The suite tests that assert the wait (`a_writer_at_its_limit_continues_when_its_pages_are_written`, `a_failed_disk_ends_the_wait`
   and their kin) become tests of the count and of the library's one round.
3. **New ticket, 4b in the stream write** (B item 2): small, in `stream.rs`; its test is an appender that is not held up by one
   whose grant is pending.
4. **STR10** changes: item 4 loses "ends payers' waits (STR6)"; item 5 as B item 1; it gains the "make room" request in
   `fileserver` and `rt`'s file library, and the grant request's "from a fault" flag (kernel, one bit, with ticket 3).
5. **STR22**: the refusal for an absent page of the server's own VMO, if the owner agrees.

Spec text, all needing the owner's approval:
- KERNEL-V1-SPEC, amendment of 2026-12-20, item 6, third bullet becomes: "A writer whose job, or a job above it, is at its limit
  is refused with QUOTA at once, or ends short if it has written something. The answer says how many dirty file pages are charged
  below that limit, so that the writer can ask their server to write them back. Nothing waits."
- The same amendment, item 5, gains: "A writer that has written nothing lets go of the append hold before it waits for a grant.
  A request says whether a fault or a call made it; a pager answers a call's at once."
- Item 2, "Those that wait are served in order" becomes "Those that wait for the hold are served in order".
- S4-SPEC gains the "make room" request on a file's connection.

### 11.6 For the owner to decide

1. The rule's wording, and above all whether a fetch (4a's third case) is allowed in a call. I say yes.
2. A: removal as in 11.2, the smaller kernel wait, or STR6 as it is. Removal loses first-come order, the second-server case and
   stream-only holders.
3. B: whether fsd may hold a fault's grant (the alternative is a fault that fails), and whether a weaker append order is
   acceptable.
4. Whether a server's `vmo_read` of its own absent page should refuse.

Not verified: #1388's code; what STR13 relies on; reclaim, the IOMMU waits and the lifecycle waits beyond their comments; that
`dirty_attach`'s entries have no reader but the pick; that mapped stores at the limit fault today (taken from the audit).

## Sixth note by the requesting session (not the reviewer's text)

Section 11 was checked in the code and taken into STR25, STR26, STR10 and the drafts (OD451), with four differences:

- **11.3, item 2, does not keep a large append whole.** It says the request asks for the whole write, so an append normally stays one piece. The request does, but it is made only when a **chunk** meets a page it has no leave for (`grant_gate` and `trap_gate` see one chunk of 64 KiB). A
  larger append may have written its first chunks by then, and ending short there lets another append in. STR26 looks at the whole write before the first byte.
- **One round is not enough for the server's budget.** Another program's writes could take the room each time, and an ordinary copy would fail for no fault of its own. `MakeRoom` allows the range before it answers, and serves requests in order. At a job's own limit it is one round, as 11.2 says.
- **A bit and not a count** in QUOTA's second result: a count would tell a program about jobs beside it.
- **The wait for a free frame** (`swap_make_room`, `kernel/src/user/calls.rs`), which the sweep left unread, is a wait for room in form. It is allowed by name: the memory was charged and promised.

The reviewer has not read STR25, STR26 or the drafts.

## 12. Seventh pass: the waiting plan

Written by the reviewer. Read only, nothing run, on `origin/epic/streams` at d9388f20. Findings are **[approval]** (blocks
approving the draft text), **[build: ticket]** or **[minor]**.

**The short answer.** The plan is right and STR6 should not stay. The four departures from section 11 are all improvements, and
the sixth note is right that my 11.3 would have split a large append. The text should not be approved as it stands: one sentence
of the rule is false, the rule is not yet true of reads, and `MakeRoom` as drafted fails in the two cases it exists for.

### 12.1 STR26: leave for the whole write first

**The reading is right.** `grant_gate` and `trap_gate` judge `off + len` of one chunk (`kcore/src/aspace/file.rs:659`, `:1555`);
`more` only widens the request. A large append writes chunks and then meets the limit.

**"An append is one piece" holds in every case I tried.** Pages past the content size can be touched only by a write that takes
the append hold (`write_appending`, `kernel/src/user/stream.rs:704`), and a mapped touch there is a fault, so between the look and
the last byte only the server can take leave away: a revoke or a cut. Item 4 then ends the write short, which is one piece as
far as it went. A grant used by another writer is found by the next look, with the hold. A partial grant followed by a refusal
writes the part and ends short through the existing `denied` path, provided "begin again" keeps that state: say so in the ticket.
Bad buffers end it short. Two threads on one offset: the second simply goes first. Letting go of the seek hold is right, or the
stream's sharers wait on the server.

**F12.1 [build: STR26] The rule it implements is not made true of reads.** A read at the stream's offset takes the seek hold
(`stream.rs:1038`) and waits for the file's own absent page with it held (`read_chunk` with `holding`, `page_wait`, `:284`); it
lets go only for the caller's buffer (`ReadEnd::Blocked`, `:1063`). A write inside the file that must fetch a partly overwritten
page does the same. STR26 covers grants and the old tail only. Extend it: any wait for a page with a hold held is "let go, wait,
begin again" before the first byte and "end short" after. The read path already has the shape.

**F12.2 [minor] Starvation.** A large append among steady small ones can go round without end; each round is a server round
trip, and the call stays killable. "Stop and ask" is enough for now. The absent tail page can likewise be reclaimed again between
the wait and the retake. Both are rare and neither is a hang.

**F12.3 [minor] Order.** STR26's `blocked_by` omits STR18 and STR20, which change the same gates (STR18 item 11; STR20's "grants
bind Files"). The whole-range look must apply both. Build it after them.

**Cost.** One comparison for a limit. For a trapped file the bits of the write's own pages, whose leaves the write touches
anyway. Fine.

### 12.2 STR10's `MakeRoom`

**F12.4 [approval] At a job's own limit it does nothing.** The draft and STR10 item 11 stop the write-back when the server "can
allow the range". At a job's limit the range is already allowed: the grant was never the problem, the quota is. So fsd answers at
once, writes nothing back, and the second write is QUOTA. The request needs to say why it is made. Replacement for S4 item 1:
"`MakeRoom(offset, length, why)` on a connection with WRITE. With `why` BUDGET the server writes back what was waiting when the
request arrived, a run at a time, until it can allow bytes of the range from its start or nothing is left, and allows them before
it answers. With `why` QUOTA it writes back all that was waiting when the request arrived. It serves others meanwhile, and takes
such requests in the order they came."

**F12.5 [approval] A write larger than the budget fails for ever.** STR26 asks leave for the whole range; STR10 item 5 refuses
"at once" past the budget; `MakeRoom` answers whether "the range" is allowed. A single write of more than twice a tenth of RAM
can never be allowed whole, so it gets the budget status every time, where it should proceed in parts. Both the grant request and
`MakeRoom` must allow the **prefix that fits** and refuse the rest; the kernel then writes the part and ends short. Replacement
for S4 item 2: "The answer says how much was written back, and how many bytes from `offset` are now allowed." STR10 item 5: "a
stream write's request is granted as far as the budget lets it, and the rest refused at once". The library stops when nothing
was written back and nothing is allowed.

**F12.6 [build: STR10] An append has no offset to ask for.** The library does not know the content size the retry will start
at. Give `MakeRoom` an append form in which the server uses its own end.

**F12.7 [minor] Two queues.** Held fault grants are served "oldest first" and `MakeRoom` "in the order they came", with no order
between the two. Make it one queue.

*Sound as written:* a client that asks and never writes pins nothing, because item 4 takes spare grants back before any refusal;
a dead disk answers with its error; many clients queue; termination holds once F12.5's stop condition is in. A client can force
write-back by asking repeatedly, as it can with `fsync` today.

**F12.8 [owner] A short append reaches the program.** STR26 item 6 returns a short append as it is. After this plan any append
larger than what the server grants at once is short, where today it completes. Many programs do not loop on a short write to a
file. I would have libc's `write` go on after a short append too: the kernel still keeps each piece whole, and the alternative is
silent truncation in programs that never check.

### 12.3 STR25: one bit

**Fine as written.** One bit is all the library uses. It still tells a program that some job under the refusing ancestor has
unwritten file pages; that is one bit, the refusing level is the useful place to read it, and timing shows as much. It meets rule
1: it states a fact, and the library's one further try is bounded. The deletion list is complete as far as I can check, and the
acceptance test fails today because the first case sleeps.

### 12.4 The rule's text

**F12.9 [approval] "A server answers a call's request at once, with the page, the grant or a refusal" is false.** A page read
from a disk is not at once, and the rule's own third bullet allows that wait. The same words are in the KERNEL-V1-SPEC draft,
item 2. Replace both with: "A server never makes a call wait for room: it answers a call's request for a grant at once, with the
grant or a refusal, and a request for a page as soon as the page is read. Only a fault's request may be left while the server
makes room."

**F12.10 [approval] "Three things only" forbids waits that will remain.** After STR25 and STR26 these are outside the three
bullets and the parenthesis: the IOMMU's bounded wait for a command to complete (`kernel/src/arch/riscv64/iommu.rs:791-801`),
which is the machine's hardware and has a deadline as backstop; the refusals T354 lists as retried or waited on; and, until
F12.1 is built, "nothing is held" is false of the seek hold. Either name them ("the kernel does not meet this yet: T354, the
IOMMU") as the page's opening paragraph already does for other rules, or add "the machine's own hardware" as a fourth thing.

**A tighter version**, for the owner who wants one sentence:

> **4. A call waits only for a thread in the kernel to finish, for what its caller asked it to wait for, or for a page or a
> leave that one server owes it. It never waits for room, and it holds nothing while it waits for a server.**

The three paragraphs of the draft then become its notes: what room is (memory, quota, disk space, a budget; not memory already
charged), what "holds nothing" means in practice, and the server's half. That is short enough to be used and precise enough to
judge by: for a new wait, ask which of the three it is, and what is held.

### 12.5 The other spec text

- KERNEL-V1-SPEC draft, item 1, replaces the bullet at line 1132; quote the whole bullet, since its last sentence ("The wait also
  ends when …") goes too. Item 2 needs F12.9's wording. Item 3 is right.
- FS-SPEC draft: right (line 317).
- I found no other sentence made false in KERNEL-V1-SPEC, S4-SPEC or FS-SPEC by searching for the waits; S9-SPEC's "rule 4" is its
  own; NET-SPEC does not lean on it.
- `work/STR0.md:35` and `:65` still say a write "sleeps until the server grants"; true, but add "holding nothing".

### 12.6 Order, and whether anything is not worth doing

STR25 first is right: it only removes. Then STR18, STR20, STR26, in that order (F12.3). STR10 after all of them. Nothing here is
not worth doing, and I see no simpler whole: the pieces are one rule, one removal, one change to the write's shape, and one
request.

Not verified: `trap_gate`'s body beyond its signature and the note's description; `swap_make_room` beyond its header; that
`dirty_attach`'s entries have no other reader (STR25 says to check); fsd's parking of replies; whether libc's `write` loops on
short counts today; USER-VIEW-SPEC and OS-ARCHITECTURE.

## Seventh note by the requesting session (not the reviewer's text)

Section 12 was checked and taken in: the seek hold (F12.1) in STR26, `why`, the part that fits and the append form (F12.4 to F12.6) and the one queue (F12.7) in STR10 and the S4-SPEC draft, the order (F12.3), and the rule in the reviewer's one sentence with its notes. On F12.8 the
tickets follow the reviewer: libc's `write` goes on after a short append. libc does not do that today for any short write (`File::stream_write`). One error the review did not catch, the requesting session's own: the first draft allowed a wait for "memory a program has already been charged
for". T354 records the owner's ruling against waiting for a write-out to swap, and leaves exceptions to the owner. The clause is gone from the rule, and the question, with a recommendation, is in T354. The sixth note's last point is withdrawn with it. The reviewer has not read the second version.
