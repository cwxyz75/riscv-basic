# Draft for the owner's approval: a call that makes nothing is never refused for memory (Q-FA9)

Not approved. No spec file is edited until the owner approves this text; then it goes into KERNEL-V1-SPEC and CONCURRENCY.md word
for word, in WN5's PR (items 1 to 3) and WN6's (item 4), and the decision is recorded in docs/records/decisions.md.

## Amendment 2026-12-29: a call that makes nothing is never refused for memory; a thread is made with what it needs to wait (Q-FA9)

1. **Section 3.6** gains, after the table:

   "A thread is made with everything it needs to wait: its wait record, a section for the call it sleeps in, and room to keep four
   calls. These are charged to the job that pays for the thread, and `thread_spawn` and `process_start` answer NO_MEMORY or QUOTA
   when they cannot be had. A wait (`object_wait`, `object_wait_bytes`, `port_wait_many`, the wait of `channel_reply_wait`, the futex
   waits) is never refused for memory, needs none to be woken, and needs none to deliver what it waited for."

2. **Section 4.2, the last bullet**, "Allocation failure on a path a process can drive returns NO_MEMORY and never panics (T-SPEC
   decision 5, kept).", becomes:

   "Allocation failure on a path a process can drive returns NO_MEMORY and never panics (T-SPEC decision 5, kept). **A call that
   makes nothing never answers NO_MEMORY.** To make is to create an object, put a handle in a table, queue a message or a packet,
   make a binding or a mapping, or arm a timer. Closing, signalling, reading bytes, cancelling, suspending, resuming, interrupting
   and waiting make nothing. `SYSCALLS.md` names the calls; a call not named there may be refused."

3. **Section 3.1's API design principles** (the amendment of 2026-12-03) gain one line: "NO_MEMORY and QUOTA are answers to a
   request to make something. A program that is refused can always close, signal and wait."

4. **The amendment of 2026-12-21 (fifth), "a call never waits for room"**, gains item 4:

   "4. A call woken from a wait does not wait for room either. `channel_call`, refused the room to take a reply after its request
   was delivered, keeps the call and answers NO_MEMORY with the call's id; `channel_call_resume` takes the reply. A kept call is
   never lost for want of memory."

   (Item 4 is Q-WN6's answer (a). If the owner answers otherwise, item 4 is redrafted.)

## CONCURRENCY.md, rule 4, the last sub-item

"*Not met yet:* the waits after a refusal for memory that T354 lists, swap's among them, which the owner decides there; and the
bounded waits for the IOMMU's hardware, also T354's." gains: "The wake of a wait and the entry of a call that makes nothing are met
(WN3, WN5, WN6)."

**Approved by the owner, 2026-12-29** (OD474). The line above saying it is not approved is superseded.
