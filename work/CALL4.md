---
id: CALL4
kind: slice
title: "User space moves to reply ids and stops resending: rt::service replies by reply id, the four direct repliers follow, every client resend and late-reply drain goes, fork's id prefixes go, and the request-id machinery (proto::retry, IdTable, REQUEST-IDS) is deleted"
area: ipc
horizon: long
complexity: M
change_risk: M
epic: no-retry
blocked_by: [CALL2]
refs: [CALL1, CALL2, CALL3, OD421, OD189, OD193, OD208, OD376, OD207, S4-SPEC, R-SPEC, SD-SPEC, OS-ARCHITECTURE, NET-DESIGN]
---

**The owner's rulings (2026-12-17, OD421).** Out-of-band reply ids. Local clients do not resend, and servers keep no table of request
ids. The resend machinery is deleted outright ("Delete it all"). S4-SPEC, R-SPEC, SD-SPEC and OS-ARCHITECTURE were amended the same
day. **A timeout still means the outcome is unknown.** A program asks the server about the state; it does not resend.

## The change

1. **`rt::service` replies by reply id.** Today `Core::send` (`rt/src/service.rs:675`) sends replies, notices and outgoing requests
   alike: memd's trim notices, netd's notices, fsd's requests to memd.
   - The request a read hands to the server carries the reply id from `channel_read`'s a3 (CALL2).
   - Add `Core::reply(req, ..)`, and `reply_handles`, which call `channel_reply`, or `channel_reply_wait` with the V2 reply-id word.
   - Keep `send` for notices and requests. Move every reply site to `reply`: `send_copy`, `send_vec`, `send_handles`, the
     `channel_reply_wait` reply (:378-393), and the replay in `dispatch` (:1187-1222), whose table goes in step 5.
   - **CALLER_GONE** from a reply: drop it. Its handles were closed by the kernel, so a grant comes back as PEER_CLOSED. Count it in a
     per-server statistic, and do not log it as an error.
   - **Held replies:** a reply no longer waits for the caller's queue to have room, so the WRITABLE hold applies only to notices and
     datagrams. Remove the hold from the reply path. A reply refused for QUOTA or NO_MEMORY gets NR12's header-only error reply.
2. **The servers that reply with plain writes.** Any of these whose client uses `channel_call` replies with `channel_reply`:
   - consoled (`consoled.rs:330-339`, replays at :376 and :517);
   - the shell's spawn broker (`sh.rs:1143`, :1162, :1249-1255), whose client is libc's `shell_call`, a `channel_call`;
   - netsup's control channel (`netsup.rs:850-935`);
   - authd (`authd.rs:55-57`).
   A client that writes and then reads stays a plain exchange, and its server keeps plain writes. That is netsup's suite client and
   authd's session client today. Read each before choosing.
3. **Clients stop resending, and stop checking ids.** Delete:
   - `rt/src/fs.rs:199-222`, the halfway resend with the mark; also `exchange`'s `sent` flag and the stale-reply drop in
     `read_reply_within` (:247-284);
   - `rt/src/net.rs`: `LATE`, `LATE_FOR`, `RETRY_WINDOW` (OD376's margin), `MIN_HALF`, the halves and the resend (:159-197),
     `expect_late`, `drop_late_replies` (:229-273) and its call at :151;
   - `rt/src/launch.rs:58-69`, the discard and the resend, and `rt/src/rpc.rs:42-61`, `discard_queued` (keep `gave_up` if `net` still
     uses it);
   - `libc/src/spawn.rs:463-467`, `shell_call`'s resend;
   - `init/src/bin/sh.rs:775-850`, the console control's resend and its skip of late replies;
   - `init/src/bin/probe.rs:182-275`, the `probe retry` helper, and `scripts/s4e_shell_test.py:335-337`;
   - the reply-id checks `rt/src/launch.rs:84-85` and `libc/src/spawn.rs` :614-615, :656-657, :763-764: a call's reply is the call's.
4. **The id-range schemes that existed only to keep ids distinct on a shared end:**
   - fork's prefix (`libc/src/fork.rs:264-276`, :288-290, :521-524);
   - `rt::fs::TXID_PREFIX` and `next_txid`'s prefixing (`rt/src/fs.rs:82`, :142-147);
   - libc's `FILE_IDS` and `view_step` (`libc/src/fd.rs:1067-1086`), `rebase_tx` (`libc/src/spawn.rs:371-373`) and `NET_TXIDS`
     (`libc/src/socket.rs:41`, :71-74).
   Protocol headers keep their id field; clients may fill it with anything. Where a protocol is pipelined over plain writes (SIO2's
   `rt/src/pipeline.rs`, clock, random, devmgr requests), its own ids stay, since the kernel never looks at them.
5. **Delete the request-id machinery:**
   - `proto/src/retry.rs`: `RETRY` 0x8000, `Retry`, `Key`, `mark`, `marked`, `clear` and the fingerprint;
   - every protocol's `REQUESTS` table (blk, file, devmgr, clock, net, memd, launch, console, random, spawn);
   - `svc::IdTable` (`svc/src/ids.rs`) and its wiring in `dispatch` and `begin_request` (`service.rs:322-326`) and in registryd, fsd,
     devd, memfsd, procd, launcher, memd, devmgr and netd;
   - `svc::Standalone` in sh, consoled and authd (`auth/src/service.rs`);
   - `docs/reference/REQUEST-IDS.md` and `scripts/request_ids.py`, with their `make docs-check` hook and `docs/README.md` entry.
   - **netd's `svc::CookieTable`** (OD207, Connect and Accept cookies on notices) stays: it is not about resends.
6. **The resume API for interrupted calls** (needs CALL3; do this part after CALL3 lands if this ticket starts first).
   - `rt::fs::Fs::exchange`, `rt::rpc::call` and libc's `shell_call` return `Interrupted(id)` on INTERRUPTED and offer `resume(id)`,
     which calls `channel_call_resume`.
   - NOT_DELIVERED maps to "not sent", which a caller may send again.
   - Nothing interrupts these calls until SIG4. This is the API SIG4 will use, with a suite test that interrupts a call with
     `thread_interrupt`.

## Acceptance

- **Tests deleted, with the machinery:**
  - the seven `init/src/request_ids_tests.rs` tests (`suite.rs:58339-58345`);
  - `net_request_ids` (`init/src/net_tests.rs:3527`);
  - `svc/tests/ids.rs`, `proto/tests/request_ids.rs`, and any use of the retry bit in `proto/tests/memd.rs`.
- **Tests rewritten:**
  - `memfsd_refuses_endpoints_it_cannot_serve_and_orphans` (`suite.rs` ~:31174): its stale-reply part plain-writes `0xffff_ffff`;
  - `memfsd_listing_pages_and_a_slow_client_stalls_only_itself` (~:32217, `read_next_reply`);
  - `reply_and_wait_deadline_and_interrupt…` (~:6495), under the V2 record.
- **Suite, new:**
  - `a_forked_child_and_its_parent_call_one_server_with_no_id_scheme`;
  - `a_server_reply_to_a_timed_out_call_is_counted_as_caller_gone`;
  - `an_interrupted_file_call_resumes` (after CALL3).
- **The workspace builds** with `proto::retry` gone, so every use is found by the compiler. This is the feature gate's job.
- **Docs:** `docs/README.md`, R-SPEC's typed client as amended, and the rt docs of `service`, `fs`, `net`, `launch` and `rpc`.
