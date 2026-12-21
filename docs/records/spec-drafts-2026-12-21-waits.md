# The waiting rule and its spec amendments, 2026-12-21 (draft, for the owner's review)

The owner decided the principle on 2026-12-21 (OD451): a kernel call may wait for contention, and never in the hope that resources will become available. **None of this text is approved, and none of it is in force.** Once it is: STR25's pull request puts
the rule in `CONCURRENCY.md` and appends the KERNEL-V1-SPEC and FS-SPEC amendments; STR10's appends the S4-SPEC one. Each goes in word for word, with its approval paragraph.

## CONCURRENCY.md, rule 4 (replaces "A shortage now is a failure now")

> 4. **A call never sleeps for room.** Refused for memory, quota, disk space or a server's budget, it answers at once, or short if it has moved something. It does not wait in case some turns up, whoever might make it. Where something could make room, the answer says so,
>    and the program asks for it and waits there, in a wait it made itself. (Memory a program has already been charged for is not room: it was promised, and a call may wait for the frame behind it.)
>
>    **A call sleeps for three things only:**
>    - a thread inside the kernel to finish with something (a lock, a hold, a walk);
>    - what its caller asked to wait for (`object_wait`, `port_wait`, a futex, `channel_call`, a sleep);
>    - something that exists and is being fetched, or leave that one named server gives or refuses: a page it must touch, a grant for the write it is making.
>
>    **Nothing is held across a wait for another program.** A call that has done nothing lets go of its holds, waits, and begins again. One that has done something ends short.
>
>    **A server answers a call's request at once**, with the page, the grant or a refusal. Only a fault's request may be left while the server makes room, because a fault has nobody to give an answer to. The kernel cannot enforce this, so it is a rule for whoever writes a server.

## KERNEL-V1-SPEC

### Amendment 2026-12-21 (eighth): a call never waits for room (OD451) — *draft; STR25, STR26*

It changes the amendment of 2026-12-20 (streams).

1. **Item 6, third bullet**, "A writer whose job, or a job above it, is at its limit waits for dirty pages …", becomes: "A writer whose job, or a job above it, is at its limit is refused with QUOTA at once; one that has already written something ends short. The answer
   says whether pages of files that are not written back yet are charged below that limit, so that the writer can ask for them to be written. The kernel waits for nothing."
2. **Item 5** gains: "A write gets leave for the whole of what it writes before it writes any of it, and holds nothing while it waits for that leave. A request says whether a fault or a call made it. A pager answers a call's request at once; it may leave a fault's while it
   makes room."
3. **Item 2**, "Those that wait are served in order", becomes: "Those that wait for their turn are served in order; a write that has to wait for the file server gives up its turn first". An append that is granted whole is still one piece. One that is granted in part
   ends short, and is one piece as far as it went.

## FS-SPEC

### Amendment 2026-12-21: a writer at its limit asks for its pages to be written (OD451) — *draft; STR25*

In the amendment of 2026-12-20 (F5), "So a program that writes faster than the disk meets its own job's limit, and waits there for its own pages to be written" becomes: "So a program that writes faster than the disk meets its own job's limit. Its write is refused, and
the file library asks `fsd` to write pages back and tries again."

## S4-SPEC

### Amendment 2026-12-21 (second): `MakeRoom` (OD451) — *draft; STR10*

It adds to section 7.

1. **`MakeRoom(offset, length)`** on a connection with WRITE asks the server to make a write of that range possible. The server writes back what was waiting to be written when the request arrived, a run at a time, until it can allow the range or nothing is left. It
   allows the range before it answers. It serves others meanwhile, and takes such requests in the order they came.
2. The answer says how much was written back, and whether the range is now allowed. A server with nothing waiting answers at once.
3. A write that the server refuses for its own budget has a status of its own, listed in FILE-STATUS, so that a full disk and a busy one are told apart.
4. The file library makes this request, not the program. It makes it only when the refusal said that it can help.
