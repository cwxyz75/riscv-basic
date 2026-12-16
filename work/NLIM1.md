---
id: NLIM1
kind: slice
title: "net-limits 1: TCP window scaling (RFC 7323 section 2), growable buffers, autotuning decisions and scalable out-of-order ranges in nettcp; the smoltcp peer"
area: net
horizon: long
complexity: H
change_risk: H
epic: net-limits
blocked_by: []
refs: [NLIM0, OD411, OD406, OD103, S9-SPEC, T86, Q-SMOLTCP]
---

**Today.**
- `netwire/src/tcp.rs:66-95` `parse_options`: kind 3 sets only `window_scale_offered: bool` (`:32`); the shift is not read. The builder has
  only `mss_option` (`:142-146`).
- `nettcp/src/conn.rs`: `Config.rcv_buf` "at most 65,535 (no window scaling)" (`:69-77`); R is `Reasm::new(cfg.rcv_buf.min(65535))`
  (`:225`); every advertised edge clamps to 65535 (`:295`, `:497`, `:511`, `:566`, `:1025`, `:1102`); the peer's window is taken unscaled
  (`:296`, `:568`, `:654`, `:772-783`); the SYN and SYN-ACK carry only MSS (`:1082`, `:1097`).
- Buffers are `vec![0; cap]` fixed at creation (`nettcp/src/sendbuf.rs:12`, `nettcp/src/reasm.rs:37`): they cannot grow.
- `nettcp/src/reasm.rs:8` `MAX_RANGES` 8: a segment that needs a ninth range is dropped (`:113-117`). Ranges are a `Vec` of offsets from
  `RCV.NXT`: each insert clones, sorts and merges the whole list (`:100-112`), each advance rewrites every range (`:126-133`).
- Pinned by `nettcp/tests/buffers.rs:3,63,130,181-191` (`a_ninth_out_of_order_range_is_dropped`, the model's bound); `nettcp/tests/congestion.rs:14,22,353`
  and `netwire/tests/tcp.rs:97` use 65535 unscaled (still valid).
- No host peer other than our own: slirp negotiates no scaling (S9-SPEC 3.2), so nothing independent exercises a window above 65,535.

**Design.**
1. **`netwire::tcp`.** `Options.window_scale: Option<u8>`: kind 3, length 3, **on a SYN only**, the raw shift (the `_offered` flag stays for
   the counter). `wscale_option(shift) -> [u8; 4]` = `[NOP, 3, 3, shift]`. A SYN's option block is MSS then that (8 bytes).
2. **`nettcp::conn::Config`** becomes `{ snd_buf, rcv_buf, snd_buf_max, rcv_buf_max, mss, nodelay }`: `*_buf` the starting size, `*_max`
   what autotuning may grow it to; `*_max == *_buf` means locked (Linux's `SOCK_RCVBUF_LOCK`/`SOCK_SNDBUF_LOCK`). `Default` keeps 16 KiB
   each, locked. New const `MAX_WSCALE: u8 = 14` (RFC 7323 2.3).
3. **Negotiation.** Our shift `rcv_wscale` is the smallest `s <= 14` with `65535 << s >= rcv_buf_max + slack(s)` (6 MiB gives 7, as Linux's
   `tcp_select_initial_window` from `tcp_rmem[2]`). An active open always sends WS. A passive open sends WS in its SYN-ACK only if the SYN
   carried it. Scaling is on only if both sides sent it; otherwise both shifts are 0. A received shift above 14 is used as 14 and counted
   (`tcp_wscale_clamped`). The window field of any segment with SYN is never scaled, in or out.
4. **Send side.** `snd_wnd = u32::from(seg.window) << snd_wscale` on every non-SYN segment (the four sites above), `max_wnd` likewise.
   Widths stay `u32` (the largest window, `65535 << 14`, is below 2^30).
5. **Receive side, the honest edge (NET16).** R keeps `2^rcv_wscale - 1` bytes of slack beyond its nominal size (allocated, and counted in
   the size the adapter charges: `Conn::charged_bytes()` = S + R + slack). `advertise()` computes the edge as today (never moves left, the
   receiver SWS step); the field is `ceil((rcv_adv - rcv_nxt) >> rcv_wscale)` and `rcv_adv` becomes `rcv_nxt + (field << rcv_wscale)`: what
   the peer was told, rounded up (Linux's `ALIGN` in `__tcp_select_window`) and always backed by the slack, so nothing inside it is ever
   cut. `acceptable()` and `accept_data()` keep using `rcv_adv`. With shift 0 this is today's behaviour exactly.
6. **Growable buffers.** `SendBuf::grow(cap)` and `Reasm::grow(cap)` copy the ring into a new `Vec` of the new size, linearised (offsets
   from `RCV.NXT` unchanged, ranges unchanged); never shrink. Doubling from 128 KiB to 6 MiB is at most six growths per connection.
7. **Autotuning decisions (pure; the grant is the adapter's, NLIM2).**
   - Receive, Linux's `tcp_rcv_space_adjust` without timestamps: a receiver RTT `rcv_rtt` measured as Linux's `tcp_rcv_rtt_measure` (at
     the start of a measurement record `rtt_seq = rcv_nxt + rcv_window()` and `rtt_time = now`; when `RCV.NXT` passes `rtt_seq` the sample
     is `now - rtt_time`; keep the minimum, as Linux's `win_dep` path; start the next). On every `read`/`consume`: if `rcv_rtt > 0` and
     `now - space_time >= rcv_rtt`: `copied` = bytes consumed since `space_time`; if `copied > space`: `rcvwin = 2*copied + 16*MSS;
     grow = rcvwin*(copied - space)/space; rcvwin += 2*grow; want_rcv = min(rcvwin, rcv_buf_max)`; then `space = max(space, copied)`,
     `space_time = now`, the consumed count restarts. Initial `space = min(rcv_buf, 10*MSS)`. (Linux multiplies by `rcvmem/advmss` for
     sk_buff overhead; R holds payload only, so the factor is 1.)
   - Send, Linux's `tcp_should_expand_sndbuf` and `tcp_sndbuf_expand`: when an ACK frees send space, the buffer is not locked, and bytes
     in flight are below `cwnd`: `want_snd = min(snd_buf_max, 2 * max(cwnd, 10*MSS))`.
   - `Conn::buffer_want() -> Option<(usize, usize)>` reports a want above the current sizes; `Conn::grow(snd, rcv)` applies a grant (and
     resizes); a want that was not granted is reported again only after it rises further. A locked direction never wants.
8. **Out-of-order ranges.** Ranges become a `BTreeMap<u64, u64>` of absolute stream offsets (bytes since `IRS + 1`, a `u64` the connection
   keeps), so advancing `RCV.NXT` rewrites nothing. **An insert visits only the ranges it touches; today's walk from the first range
   (`reasm.rs:80-91`) and its clone, sort and merge of the whole list (`:100-112`) are deleted.** For a segment `[s, e)` (absolute):
   (a) the predecessor `range(..=s).next_back()`, if its end is `>= s`, is the first touched range; (b) then `range(s..=e)` in order, the
   ranges that start inside or at the end of the segment; nothing else is read. From those alone come the new parts (the gaps between the
   touched ranges inside `[s, e)`, where the bytes are written: first copy still wins) and the change in range count, `1 - touched` (a
   segment touching nothing adds one range; touching k merges them into one). That count is checked against the bound **before** any byte is
   written. The merge removes the touched keys and inserts one `(min start, max end)`. When the merged range starts at `RCV.NXT` it is taken
   by `pop_first` and joins the ready bytes. So an insert costs `O(log n + touched)`. The bound is derived from the buffer:
   `max_ranges(cap) = max(8, cap / 1024)` (128 KiB: 128; 6 MiB: 6144; bookkeeping under 2% of R: the analogue of Linux charging each
   out-of-order sk_buff's truesize to `sk_rcvbuf`). When a segment needs a range past the bound, the **farthest** range, the map's
   `last_key_value()` (`O(log n)`, never a search), is dropped if the new segment starts nearer `RCV.NXT` (Linux's `tcp_prune_ofo_queue`
   prunes from the far end), otherwise the segment is dropped; counted `ooo_pruned` and `ooo_dropped`. `Reasm` counts the ranges each insert
   reads in `ranges_visited: u64` (a `#[doc(hidden)]` getter, like `tcp_visits`). `MAX_RANGES` is deleted; `Reasm::ooo_ranges()` returns a
   `Vec` of relative pairs for the tests.
9. **`netcore`.** `TcpConfig` passes through. `ConnInfo` gains `snd_wscale`, `rcv_wscale`, `snd_buf`, `rcv_buf`. Counters `tcp_wscale_on`
   (connections that negotiated scaling), `tcp_wscale_clamped`, `tcp_ooo_pruned`. A want queue like `work`: `take_tcp_buffer_wants() ->
   Vec<(ConnId, usize, usize)>` (connections whose `buffer_want` rose since the last call, each once) and `tcp_grow(id, snd, rcv)`.
   `tcp_charged_bytes(id)` returns `Conn::charged_bytes()`. netd is not changed in this ticket beyond compiling: it passes locked
   configs (`*_max == *_buf`), so nothing grows until NLIM2 grants.
10. **smoltcp, the independent peer (OD411).** `smoltcp` as a `[dev-dependencies]` entry of `netcore` only (default features off; `medium-ip`,
    `proto-ipv4`, `socket-tcp`), version pinned in `Cargo.lock`; never a dependency of anything that is built for the target. OD411 records the decision.

**Acceptance check (written first; each fails today).**
- `netwire/tests/tcp.rs` `the_window_scale_option_is_read_on_a_syn_only`: `[1,3,3,7]` on a SYN gives `Some(7)`; on a non-SYN, with length
  2 or 4, or cut short, `None`; 15 is returned raw. Fails: the field does not exist.
- `nettcp/tests/wscale.rs` (new; the helpers of `nettcp/tests/common`):
  - `an_active_open_offers_shift_7_and_scales_only_when_the_peer_agrees`: the SYN's options are exactly `MSS 1460, NOP, WS 7` for
    `rcv_buf_max` 6 MiB; a SYN-ACK without WS leaves later windows unscaled and at most 65535; with WS 3, a pure ACK with window 1000
    gives `snd_wnd` 8000.
  - `a_passive_open_answers_ws_only_to_ws`; `a_shift_above_14_is_used_as_14`; `syn_windows_are_never_scaled`.
  - `the_advertised_edge_never_moves_left_under_rounding`: property test, 300 seeds, shift 7, random reads and arrivals: `rcv_nxt +
    (field << 7)` never decreases and no byte inside it is cut.
- `nettcp/tests/buffers.rs`: the model (`Model::ranges`) uses `max_ranges(cap)` and the far-end pruning; `a_nearer_segment_displaces_the_farthest_range`;
  `ranges_survive_growth` (grow R with ranges present: the byte map is unchanged). `a_ninth_out_of_order_range_is_dropped` becomes
  `a_range_past_the_bound_is_dropped` (the 129th at 128 KiB, farther than all others).
  `an_insert_reads_only_the_ranges_it_touches` (step count at two sizes): R of 6 MiB with 60 and then 6,000 disjoint ranges; 1,000
  one-byte segments each into a gap between two ranges, then 1,000 that bridge two neighbours: `ranges_visited` grows by at most 3 per
  insert at both sizes (the same total at 60 and at 6,000); and a segment past the bound reads the farthest range once. Fails today: no
  counter, and the walk reads every range.
- `nettcp/tests/autotune.rs` (new): a reader that drains at once over a 50 ms RTT makes `buffer_want` rise to at least twice the bytes
  delivered per RTT, capped at `rcv_buf_max`; a reader that never reads makes no want; a locked buffer never wants; the send want follows
  `2 * cwnd` while cwnd-limited.
- `netcore/tests/simulation.rs` `a_big_window_fills_a_long_fat_link`: two cores over `netsim` with a rate limit (100 Mbit/s, 50 ms RTT,
  queue 2 x BDP), defaults autotuned to 6 MiB / 4 MiB with a grant-everything adapter, 32 MiB transferred: SHA-equal, the largest bytes in
  flight seen above 4 x 65535, finished within 1.5 x the ideal time. Fails today: 65535 per RTT is about 10 Mbit/s. The existing lossy-link
  seeds (H16, H17, NET11) also run with scaling on.
- `netcore/tests/smoltcp_peer.rs` (new; NET-SPEC's H5, T86): `netcore` against smoltcp's TCP over `netsim`, smoltcp's receive buffer
  1 MiB: both negotiate scaling (smoltcp's remote shift is ours, ours is smoltcp's), 8 MiB each way SHA-equal, bytes in flight above 65535
  in both directions; plus one lossy seed with the byte model (NET11).

**Tests and docs in the same PR.** The tests above. INVARIANTS.md: NET16 (the edge is in scaled units, rounded up and backed by slack;
SYN windows unscaled), NET5 (the out-of-order bound is derived: `max(8, R/1024)`, far end pruned), NET11's check names the smoltcp peer.
TEST-TOOLS.md: a row for `netcore/tests/smoltcp_peer.rs` (tier 0, `make test`, the independent TCP peer). On landing, T86's H5 part is
struck (its note says so).

**Review and gates.** **Fable** (remote input, NET16/NET17, a new option on the wire); its own feature PR. No kernel locking: no census.
About 1,150 lines, half of them tests.
