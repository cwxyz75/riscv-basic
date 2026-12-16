//! RFC 7323 section 2 (OD411): window scaling. The negotiation (both sides must offer; a shift above 14 is used as 14; a SYN's
//! window is never scaled), the scaled send window, and the honest edge: what is advertised is rounded up to the scale unit and
//! backed by slack in R, so nothing inside it is ever cut.
mod common;
use common::*;
use netsim::Rng;
use nettcp::conn::{wscale_for, Config, Conn, State, MAX_WSCALE};
use netwire::tcp::{self, ACK, SYN};

/// 128 KiB to start, up to 6 MiB: the shift offered is 7.
fn big() -> Config {
    Config {
        snd_buf: 16 * 1024,
        rcv_buf: 128 * 1024,
        snd_buf_max: 4 << 20,
        rcv_buf_max: 6 << 20,
        ..Config::default()
    }
}

fn raw_options(bytes: &[u8], from: [u8; 4], to: [u8; 4]) -> Vec<u8> {
    tcp::parse(bytes, from, to).unwrap().options_raw.to_vec()
}

fn syn_of(c: &mut Conn) -> Vec<u8> {
    let o = drain(c, 0);
    assert_eq!(o.len(), 1);
    o[0].clone()
}

fn syn_from_peer(ws: Option<u8>) -> Vec<u8> {
    let mut s = seg(SYN, 100, 0, 65535, b"");
    s.mss = Some(1460);
    s.ws = ws;
    encode(&s, A, B, 40000, 80)
}

#[test]
fn the_shift_is_the_smallest_that_covers_the_largest_buffer() {
    assert_eq!(MAX_WSCALE, 14);
    assert_eq!(wscale_for(16 * 1024), 0);
    assert_eq!(wscale_for(65535), 0);
    assert_eq!(wscale_for(65536), 1);
    assert_eq!(
        wscale_for(6 << 20),
        7,
        "Linux's shift for tcp_rmem[2] of 6 MiB"
    );
    assert_eq!(
        wscale_for(4 << 20),
        7,
        "65535 << 6 is 64 bytes short of 4 MiB"
    );
    assert_eq!(wscale_for(4_194_177), 6);
    assert_eq!(wscale_for(4_194_178), 7, "the 63 bytes of slack count");
    assert_eq!(wscale_for(usize::MAX / 2), 14);
    // the slack counts: at shift 1 there is one byte of it, so 131070 bytes of buffer is one too many
    assert_eq!(wscale_for(131069), 1);
    assert_eq!(wscale_for(131070), 2);
}

#[test]
fn an_active_open_offers_shift_7_and_scales_only_when_the_peer_agrees() {
    let mut lim = limiter();
    // the SYN: MSS 1460, no-op, window scale 7, and a window that is not scaled
    let mut a = Conn::connect(tuple_a(), 100, big(), 0);
    let syn = syn_of(&mut a);
    assert_eq!(raw_options(&syn, A, B), [2, 4, 5, 0xb4, 1, 3, 3, 7]);
    assert_eq!(tcp::parse(&syn, A, B).unwrap().window, 65535);

    // a SYN-ACK without the option: nothing is scaled, either way
    let mut sa = seg(SYN | ACK, 300, 101, 65535, b"");
    sa.mss = Some(1460);
    feed(&mut a, &sa, 0, &mut lim);
    assert_eq!(a.state(), State::Established);
    assert_eq!((a.snd_wscale(), a.rcv_wscale()), (0, 0));
    feed(&mut a, &seg(ACK, 301, 101, 1000, b""), 0, &mut lim);
    assert_eq!(a.snd_wnd(), 1000, "unscaled");
    for s in out_segs(&mut a, 0) {
        // (a field is 16 bits; unscaled it is the window itself, and R's 128 KiB is more than it can say)
        assert_eq!(s.win, 65535);
    }

    // with window scale 3: the same pure ACK is 8,000 bytes
    let mut a = Conn::connect(tuple_a(), 100, big(), 0);
    syn_of(&mut a);
    let mut sa = seg(SYN | ACK, 300, 101, 65535, b"");
    sa.mss = Some(1460);
    sa.ws = Some(3);
    feed(&mut a, &sa, 0, &mut lim);
    assert_eq!((a.snd_wscale(), a.rcv_wscale()), (3, 7));
    assert_eq!(a.snd_wnd(), 65535, "the SYN-ACK's own window is not scaled");
    feed(&mut a, &seg(ACK, 301, 101, 1000, b""), 0, &mut lim);
    assert_eq!(a.snd_wnd(), 8000);
    assert_eq!(a.take_notes().wscale_on, 1);
}

#[test]
fn a_passive_open_answers_ws_only_to_ws() {
    // a SYN with the option: the SYN-ACK has it, and both shifts are in force at once
    let bytes = syn_from_peer(Some(5));
    let syn = tcp::parse(&bytes, A, B).unwrap();
    let mut b = Conn::accept(tuple_b(), &syn, 300, big(), 0);
    assert_eq!((b.snd_wscale(), b.rcv_wscale()), (5, 7));
    let sa = syn_of(&mut b);
    assert_eq!(raw_options(&sa, B, A), [2, 4, 5, 0xb4, 1, 3, 3, 7]);
    assert_eq!(
        tcp::parse(&sa, B, A).unwrap().window,
        65535,
        "a SYN-ACK's window is not scaled: 128 KiB does not fit"
    );

    // a SYN without it: the SYN-ACK has the MSS only and nothing is scaled
    let bytes = syn_from_peer(None);
    let syn = tcp::parse(&bytes, A, B).unwrap();
    let mut b = Conn::accept(tuple_b(), &syn, 300, big(), 0);
    assert_eq!((b.snd_wscale(), b.rcv_wscale()), (0, 0));
    let sa = syn_of(&mut b);
    assert_eq!(raw_options(&sa, B, A), [2, 4, 5, 0xb4]);
    assert_eq!(b.take_notes().wscale_on, 0);

    // an option of the wrong form is not an offer
    let mut s = seg(SYN, 100, 0, 65535, b"");
    s.mss = Some(1460);
    let mut bytes = encode(&s, A, B, 40000, 80);
    // rewrite the options by hand: MSS, then a length-4 window scale
    let hdr = 20 + 8;
    let mut raw = vec![0u8; hdr];
    raw[..20].copy_from_slice(&bytes[..20]);
    raw[12] = ((hdr / 4) as u8) << 4;
    raw[20..28].copy_from_slice(&[2, 4, 5, 0xb4, 3, 4, 7, 0]);
    raw[16] = 0;
    raw[17] = 0;
    let c = netwire::checksum::fold(netwire::checksum::sum16(
        &raw,
        netwire::checksum::pseudo(A, B, 6, raw.len() as u16),
    ));
    raw[16..18].copy_from_slice(&(!c).to_be_bytes());
    bytes = raw;
    let syn = tcp::parse(&bytes, A, B).unwrap();
    assert!(syn.options.window_scale_offered && syn.options.window_scale.is_none());
    let mut b = Conn::accept(tuple_b(), &syn, 300, big(), 0);
    assert_eq!(raw_options(&syn_of(&mut b), B, A), [2, 4, 5, 0xb4]);
}

#[test]
fn a_shift_above_14_is_used_as_14() {
    let mut lim = limiter();
    let mut a = Conn::connect(tuple_a(), 100, big(), 0);
    syn_of(&mut a);
    let mut sa = seg(SYN | ACK, 300, 101, 65535, b"");
    sa.mss = Some(1460);
    sa.ws = Some(15);
    feed(&mut a, &sa, 0, &mut lim);
    assert_eq!(a.snd_wscale(), 14);
    feed(&mut a, &seg(ACK, 301, 101, 100, b""), 0, &mut lim);
    assert_eq!(a.snd_wnd(), 100 << 14);
    let n = a.take_notes();
    assert_eq!((n.wscale_on, n.wscale_clamped), (1, 1));
    // exactly 14 is not clamped
    let mut a = Conn::connect(tuple_a(), 100, big(), 0);
    syn_of(&mut a);
    sa.ws = Some(14);
    feed(&mut a, &sa, 0, &mut lim);
    assert_eq!(a.snd_wscale(), 14);
    assert_eq!(a.take_notes().wscale_clamped, 0);
    // the passive side reads it the same way
    let bytes = syn_from_peer(Some(200));
    let syn = tcp::parse(&bytes, A, B).unwrap();
    let mut b = Conn::accept(tuple_b(), &syn, 300, big(), 0);
    assert_eq!(b.snd_wscale(), 14);
    assert_eq!(b.take_notes().wscale_clamped, 1);
}

#[test]
fn syn_windows_are_never_scaled() {
    let mut lim = limiter();
    // in: a SYN-ACK with the largest shift and a window of 65535 is 65535, not 65535 << 14
    let mut a = Conn::connect(tuple_a(), 100, big(), 0);
    syn_of(&mut a);
    let mut sa = seg(SYN | ACK, 300, 101, 65535, b"");
    sa.mss = Some(1460);
    sa.ws = Some(14);
    feed(&mut a, &sa, 0, &mut lim);
    assert_eq!(a.snd_wnd(), 65535);
    // a passive open: the SYN's window is read as it is
    let mut s = seg(SYN, 100, 0, 1234, b"");
    s.mss = Some(1460);
    s.ws = Some(9);
    let bytes = encode(&s, A, B, 40000, 80);
    let syn = tcp::parse(&bytes, A, B).unwrap();
    let b = Conn::accept(tuple_b(), &syn, 300, big(), 0);
    assert_eq!(b.snd_wnd(), 1234);
    // out: the first segment after the handshake carries the window scaled, the SYN-ACK did not
    let (mut a, _b) = established(big(), 100, 300);
    assert_eq!((a.rcv_wscale(), a.snd_wscale()), (7, 7));
    a.write(b"x");
    let o = out_segs(&mut a, 0);
    assert!(
        u32::from(o[0].win) << 7 >= 128 * 1024 - 127
            && u32::from(o[0].win) << 7 <= 128 * 1024 + 127,
        "the 128 KiB buffer is {} << 7",
        o[0].win
    );
}

#[test]
fn a_simultaneous_open_reads_both_syn_windows_unscaled() {
    let mut lim = limiter();
    let mut a = Conn::connect(tuple_a(), 100, big(), 0);
    syn_of(&mut a);
    // their SYN crosses ours
    let mut s = seg(SYN, 300, 0, 40000, b"");
    s.mss = Some(1460);
    s.ws = Some(4);
    feed(&mut a, &s, 0, &mut lim);
    assert_eq!(a.state(), State::SynReceived);
    assert_eq!((a.snd_wscale(), a.rcv_wscale()), (4, 7));
    assert_eq!(a.snd_wnd(), 40000);
    let sa = out_segs(&mut a, 0);
    assert_eq!(sa[0].flags, SYN | ACK);
    assert_eq!(sa[0].ws, Some(7));
    assert_eq!(sa[0].win, 65535, "unscaled");
    // their SYN-ACK: a window that is not scaled either
    let mut s = seg(SYN | ACK, 300, 101, 30000, b"");
    s.mss = Some(1460);
    s.ws = Some(4);
    feed(&mut a, &s, 0, &mut lim);
    assert_eq!(a.state(), State::Established);
    assert_eq!(a.snd_wnd(), 30000);
    feed(&mut a, &seg(ACK, 301, 101, 30000, b""), 0, &mut lim);
    assert_eq!(a.snd_wnd(), 30000 << 4, "an ACK's is");
}

#[test]
fn a_window_above_65535_carries_a_whole_buffer_between_two_connections() {
    let (mut a, mut b) = established(big(), 100, 300);
    let mut lim = limiter();
    a.write(&vec![5u8; 16 * 1024]);
    // b's window is 128 KiB: the sender is limited by its own buffer and cwnd, not by 65535
    let data = out_segs(&mut a, 0);
    assert!(!data.is_empty());
    assert!(b.snd_wnd() >= 128 * 1024 - 127, "{}", b.snd_wnd());
    for s in &data {
        feed(&mut b, s, 0, &mut lim);
    }
    assert_eq!(
        b.readable(),
        data.iter().map(|s| s.data.len()).sum::<usize>()
    );
    // and b's window, read as a's snd_wnd, is what R has free, rounded up to 128
    let ack = out_segs(&mut b, 0);
    feed(&mut a, ack.last().unwrap(), 0, &mut lim);
    let free = 128 * 1024 - b.readable();
    assert!(
        a.snd_wnd() as usize >= free && (a.snd_wnd() as usize) < free + 128 + 1460,
        "{} for {free}",
        a.snd_wnd()
    );
}

#[test]
fn the_receive_buffer_has_the_slack_and_charges_for_it() {
    use nettcp::footprint::heap_footprint as fp;
    use nettcp::reasm::Reasm;
    let (a, _b) = established(big(), 100, 300);
    assert_eq!(a.rcv_buf_size(), 128 * 1024);
    assert_eq!(a.snd_buf_size(), 16 * 1024);
    assert_eq!(
        a.charged_bytes(),
        fp(16 * 1024) + Reasm::charge_of(128 * 1024, 127),
        "S + R + 2^7 - 1, as the heap commits them, and the room for the out-of-order ranges"
    );
    // a connection that never offers scaling at this size has none
    let locked = Config::default();
    let (a, _b) = established(locked, 100, 300);
    assert_eq!(
        a.charged_bytes(),
        fp(16 * 1024) + Reasm::charge_of(16 * 1024, 0)
    );
}

#[test]
fn the_edge_r_accepts_never_moves_left_and_holds_everything_advertised_under_rounding() {
    for seed in 1..=300u64 {
        let mut r = Rng::new(seed);
        let cap = (4000 + r.below(60_000)) as usize;
        let cfg = Config {
            snd_buf: 4096,
            rcv_buf: cap,
            snd_buf_max: 4096,
            rcv_buf_max: 6 << 20,
            mss: 1000 + r.below(460) as u16,
            ..Config::default()
        };
        let (mut a, _b) = established(cfg, 100, 300);
        assert_eq!(a.rcv_wscale(), 7, "seed {seed}");
        let mut lim = limiter();
        let mut next_seq = 301u32;
        let mut max_wire_edge = a.rcv_nxt();
        // what the first segment out says
        a.write(b"x");
        for s in out_segs(&mut a, 0) {
            let edge = s.ack.wrapping_add(u32::from(s.win) << 7);
            if nettcp::seq::gt(edge, max_wire_edge) {
                max_wire_edge = edge;
            }
        }
        let mut last_edge = a.rcv_edge();
        let mut unread = 0usize;
        for step in 0..400u64 {
            // time passes, so the delayed ACK of what arrived goes out: every arrival is acknowledged
            let now = step * 50 * MS;
            a.on_timer(now);
            let before_nxt = a.rcv_nxt();
            if r.chance(35) && unread > 0 {
                let n = (1 + r.below(unread as u64 + 1) as usize).min(unread);
                let mut buf = vec![0u8; n];
                let got = a.read(&mut buf);
                unread -= got;
            } else {
                // the peer sends as much as the largest edge we ever advertised allows, in an odd-sized piece
                let room = max_wire_edge.wrapping_sub(a.rcv_nxt()) as usize;
                if room > 0 {
                    // sometimes all of it: the peer uses the window to the last byte
                    let len = if r.chance(30) {
                        room
                    } else {
                        (1 + r.below(room as u64) as usize).min(1 + r.below(3000) as usize)
                    };
                    feed(
                        &mut a,
                        &seg(ACK, next_seq, 101, 8000, &vec![9u8; len]),
                        now,
                        &mut lim,
                    );
                    let took = a.rcv_nxt().wrapping_sub(before_nxt) as usize;
                    assert_eq!(
                        took, len,
                        "seed {seed} step {step}: a byte inside an advertised edge was cut ({len} sent, room {room})"
                    );
                    next_seq = next_seq.wrapping_add(len as u32);
                    unread += len;
                }
            }
            for s in out_segs(&mut a, now) {
                let edge = s.ack.wrapping_add(u32::from(s.win) << 7);
                if nettcp::seq::gt(edge, max_wire_edge) {
                    max_wire_edge = edge;
                }
                // what the peer was told is always inside what R accepts and backs
                assert!(
                    !nettcp::seq::gt(edge, a.rcv_edge()),
                    "seed {seed} step {step}: told more than R takes"
                );
            }
            let edge = a.rcv_edge();
            assert!(
                !nettcp::seq::lt(edge, last_edge),
                "seed {seed} step {step}: the edge R accepts moved left"
            );
            last_edge = edge;
            // backed: the edge is never beyond the ring (size + slack) counted from the first unread byte
            let first_unread = a.rcv_nxt().wrapping_sub(unread as u32);
            assert!(
                (edge.wrapping_sub(first_unread) as usize) <= cap + 127,
                "seed {seed} step {step}: the edge is beyond the ring"
            );
        }
    }
}
