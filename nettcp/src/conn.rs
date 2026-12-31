//! One TCP connection (S9-SPEC 5.2 to 5.8): RFC 9293's eleven states, driven by segments (`on_segment`), the application
//! (`write`, `read`, `close`, `abort`) and time (`on_timer`), producing segments on request (`poll`). Sans-IO: it reads no
//! clock and sends nothing by itself.
//!
//! Congestion control is RFC 5681 with NewReno recovery (RFC 6582), counted in bytes (5.7). Window scaling (RFC 7323 section
//! 2) is negotiated (5.3); SACK and timestamps are not.
use crate::reasm::Reasm;
use crate::rto::{Rto, MS};
use crate::sendbuf::SendBuf;
use crate::seq;
use netwire::tcp::{self, Header, Tcp};
use netwire::Ip;

/// Nanoseconds on the caller's monotonic clock.
pub type Instant = u64;

pub const MSS: u16 = 1460;
/// The largest window scale shift (RFC 7323 2.3): a larger one received is used as this.
pub const MAX_WSCALE: u8 = 14;
/// RFC 3742's `max_ssthresh`, in segments.
const LIMITED_SLOW_START: u32 = 100;
/// The window field is 16 bits.
const MAX_FIELD: u32 = 65535;
pub const DEFAULT_PEER_MSS: u16 = 536;
pub const DELAYED_ACK: u64 = 40 * MS;
pub const QUICK_ACKS: u32 = 16;
pub const TIME_WAIT: u64 = 10_000 * MS;
pub const GIVE_UP: u64 = 100_000 * MS;
pub const MAX_PERSIST: u64 = 60_000 * MS;
/// SYN retransmissions before the connect fails: waits of 1, 2, 4 and 8 s, so retransmissions at 1, 3 and 7 s and failure at 15 s.
pub const SYN_RETRIES: u32 = 3;
/// SYN-ACK retransmissions before a half-open connection is dropped: waits of 1, 2 and 4 s, retransmissions at 1 and 3 s, dropped at 7 s.
pub const SYNACK_RETRIES: u32 = 2;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State {
    SynSent,
    SynReceived,
    Established,
    FinWait1,
    FinWait2,
    CloseWait,
    Closing,
    LastAck,
    TimeWait,
    Closed,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Reason {
    /// The peer sent a valid RST.
    PeerReset,
    /// The peer answered our SYN with a RST: nothing listens.
    Refused,
    /// Retransmission gave up (data after 100 s, a SYN after 15 s, a SYN-ACK after 7 s).
    TimedOut,
    /// Our own abort, or a close with unread data.
    Aborted,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Event {
    /// The handshake finished.
    Connected,
    /// The peer's FIN arrived in order: every byte before it is in the receive buffer.
    PeerFin,
    /// The connection is gone.
    Reset(Reason),
    /// A clean end (both FINs done, or TIME-WAIT over).
    Closed,
}

impl Event {
    /// Is this the end of the connection?
    fn is_end(self) -> bool {
        matches!(self, Event::Reset(_) | Event::Closed)
    }
}

/// The most events a connection holds untaken. One call emits at most two (`on_segment`: the handshake's `Connected` and a
/// `PeerFin` on the same ACK; every other entry point one), and however many calls pass before `take_events`, there is one
/// `Connected` (the handshake ends once), one `PeerFin` (`fin_rcvd`) and one end. Of two ends a `Reset` is kept over a `Closed`
/// (the owner frees the connection on a `Reset`, but holds it on a `Closed` for what has not been read), else the first.
pub const EVENTS_MAX: usize = 3;

/// The events [`Conn::take_events`] took, in the order they happened.
#[derive(Clone, Copy, Debug)]
pub struct Events {
    ev: [Event; EVENTS_MAX],
    len: usize,
}

impl Events {
    const fn new() -> Events {
        Events {
            ev: [Event::Closed; EVENTS_MAX],
            len: 0,
        }
    }

    fn push(&mut self, e: Event) {
        if e.is_end() {
            if let Some(held) = self.ev[..self.len].iter_mut().find(|x| x.is_end()) {
                if *held == Event::Closed {
                    *held = e;
                }
                return;
            }
        }
        debug_assert!(self.len < EVENTS_MAX, "more events than a connection has");
        if let Some(slot) = self.ev.get_mut(self.len) {
            *slot = e;
            self.len += 1;
        }
    }
}

impl core::ops::Deref for Events {
    type Target = [Event];
    fn deref(&self) -> &[Event] {
        &self.ev[..self.len]
    }
}

impl IntoIterator for Events {
    type Item = Event;
    type IntoIter = core::iter::Take<core::array::IntoIter<Event, EVENTS_MAX>>;
    fn into_iter(self) -> Self::IntoIter {
        self.ev.into_iter().take(self.len)
    }
}

/// The most option bytes a TCP header carries.
const OPTIONS_MAX: usize = 40;

#[derive(Clone, Copy, Debug)]
pub struct Config {
    /// The send buffer's starting size.
    pub snd_buf: usize,
    /// The receive buffer's starting size.
    pub rcv_buf: usize,
    /// What autotuning may grow the send buffer to; at most `snd_buf` (or equal) means locked, as Linux's `SOCK_SNDBUF_LOCK`.
    pub snd_buf_max: usize,
    /// What autotuning may grow the receive buffer to; at most `rcv_buf` means locked (`SOCK_RCVBUF_LOCK`). The window scale
    /// shift we offer covers this size.
    pub rcv_buf_max: usize,
    /// The MSS we announce.
    pub mss: u16,
    pub nodelay: bool,
}

impl Default for Config {
    /// 16 KiB each way, locked.
    fn default() -> Config {
        Config {
            snd_buf: 16 * 1024,
            rcv_buf: 16 * 1024,
            snd_buf_max: 16 * 1024,
            rcv_buf_max: 16 * 1024,
            mss: MSS,
            nodelay: false,
        }
    }
}

impl Config {
    /// The send buffer's ceiling (never below its starting size).
    fn snd_max(&self) -> usize {
        self.snd_buf_max.max(self.snd_buf)
    }
    /// The receive buffer's ceiling (never below its starting size).
    fn rcv_max(&self) -> usize {
        self.rcv_buf_max.max(self.rcv_buf)
    }
}

/// The window scale shift to offer for a receive buffer that may grow to `rcv_buf_max`: the smallest `s <= 14` with
/// `65535 << s` at least `rcv_buf_max + (2^s - 1)` (the slack that backs a rounded-up edge); 7 for 6 MiB, as Linux's
/// `tcp_select_initial_window`.
pub fn wscale_for(rcv_buf_max: usize) -> u8 {
    let want = rcv_buf_max as u64;
    for s in 0..MAX_WSCALE {
        if (u64::from(MAX_FIELD) << s) >= want + (1u64 << s) - 1 {
            return s;
        }
    }
    MAX_WSCALE
}

/// What a connection noted for the counters of its owner, since it was last asked.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Notes {
    /// Window scaling was negotiated (at most 1, when the handshake finished its options).
    pub wscale_on: u64,
    /// A window scale shift above 14 was used as 14.
    pub wscale_clamped: u64,
    /// Out-of-order ranges pruned from the far end for a nearer segment.
    pub ooo_pruned: u64,
    /// Segments dropped for want of a range (the bound, and not nearer than the farthest).
    pub ooo_dropped: u64,
    /// Challenge ACKs the reply limit allowed (as [`Stats::challenge_acks`]).
    pub challenge_acks: u64,
    pub retransmit_timeouts: u64,
    pub fast_retransmits: u64,
    pub partial_acks: u64,
    pub persist_probes: u64,
    pub delayed_acks: u64,
    /// Resets from the peer that were acted on.
    pub rst_received: u64,
    /// Of window scale, SACK (permitted, or blocks) and timestamps, how many the peer's SYN or SYN-ACK offered.
    pub options_seen: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Tuple {
    pub local: Ip,
    pub lport: u16,
    pub remote: Ip,
    pub rport: u16,
}

/// The limited replies one connection sends in a second (S9-SPEC 12): challenge ACKs, ACKs to unacceptable segments that carry no data
/// or FIN, repeated SYN-ACKs, and resets answering a bad ACK in SYN-SENT or SYN-RECEIVED. No connection draws on another's.
pub const REPLIES_PER_SEC: u32 = 10;

/// At most `max` things per second: a connection's replies ([`REPLIES_PER_SEC`]), and the owner's resets for no connection.
#[derive(Clone, Copy, Debug)]
pub struct RateLimit {
    max: u32,
    second_start: Instant,
    used: u32,
    pub limited: u64,
}

impl RateLimit {
    pub fn new(max: u32) -> RateLimit {
        RateLimit {
            max,
            second_start: 0,
            used: 0,
            limited: 0,
        }
    }
    pub fn allow(&mut self, now: Instant) -> bool {
        if now.saturating_sub(self.second_start) >= 1000 * MS {
            self.second_start = now;
            self.used = 0;
        }
        if self.used < self.max {
            self.used += 1;
            true
        } else {
            self.limited += 1;
            false
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
    pub segs_in: u64,
    pub segs_out: u64,
    pub challenge_acks: u64,
    pub rst_received: u64,
    pub retransmit_timeouts: u64,
    pub persist_probes: u64,
    pub delayed_acks: u64,
    pub ooo_dropped: u64,
    pub dup_acks_received: u64,
    pub fast_retransmits: u64,
    pub partial_acks: u64,
    pub ooo_pruned: u64,
    /// Resets for a bad ACK in the handshake that the connection's reply limit did not allow.
    pub rst_limited: u64,
}

pub struct Conn {
    pub tuple: Tuple,
    cfg: Config,
    state: State,
    // ---- send side ----
    iss: u32,
    snd_una: u32,
    snd_nxt: u32,
    snd_wnd: u32,
    snd_wl1: u32,
    snd_wl2: u32,
    max_wnd: u32,
    peer_mss: u16,
    /// The shift of the peer's windows (0 until scaling is negotiated).
    snd_wscale: u8,
    sbuf: SendBuf,
    /// Sequence number of the first byte in `sbuf`.
    data_base: u32,
    fin_seq: Option<u32>,
    pending_close: bool,
    // ---- receive side ----
    irs: u32,
    rcv_nxt: u32,
    /// The right edge R accepts and backs: never moves left. With scaling it is the natural edge `rcv_nom` rounded up to the
    /// unit of the window field (what was advertised is inside it), at most `2^rcv_wscale - 1` bytes beyond it, which is R's slack.
    rcv_adv: u32,
    /// The natural right edge: `RCV.NXT` plus the free space as it was when the window last opened, never moving left.
    rcv_nom: u32,
    /// The shift of the windows we advertise (0 until scaling is negotiated).
    rcv_wscale: u8,
    /// Both sides offered window scaling.
    scaling: bool,
    /// The shift we offer in our SYN or SYN-ACK; `None` when we send no window scale option.
    ws_offer: Option<u8>,
    rbuf: Reasm,
    fin_rcvd: bool,
    // ---- output requests ----
    syn_pending: bool,
    synack_pending: bool,
    rtx_pending: bool,
    /// After a retransmission timeout: the next sequence number to send again, go-back-N under slow start (RFC 5681 3.1 and
    /// RFC 6298 5.5: the segments after the first are sent again as the window allows, not one a timeout each).
    gbn_next: Option<u32>,
    probe_pending: bool,
    /// The reset that ends the connection (`abort`): `SEQ`, sent once, after which the connection is Closed.
    rst_pending: Option<u32>,
    /// The sequence number of a reset owed in reply to a bad ACK (RFC 9293 3.10.7.3 and 3.10.7.4): it changes no state.
    rst_reply: Option<u32>,
    /// What is left of this second's limited replies.
    replies: RateLimit,
    ack_now: bool,
    // ---- timers ----
    rto: Rto,
    rtx_deadline: Option<Instant>,
    rtx_count: u32,
    oldest_outstanding_since: Instant,
    /// The segment being timed for an RTT sample: (last sequence number it covers, when it was sent).
    timed: Option<(u32, Instant)>,
    delack_deadline: Option<Instant>,
    unacked_in_order: u32,
    data_segs_rcvd: u32,
    last_activity: Instant,
    persist_deadline: Option<Instant>,
    persist_count: u32,
    timewait_deadline: Option<Instant>,
    events: Events,
    pub stats: Stats,
    dup_acks: u32,
    // ---- congestion control (5.7) ----
    cwnd: u32,
    ssthresh: u32,
    /// NewReno's `recover`: the highest sequence number sent when loss was detected.
    recover: u32,
    in_recovery: bool,
    /// A SYN or SYN-ACK was retransmitted: the initial window is one segment (RFC 5681).
    syn_retransmitted: bool,
    last_send: Instant,
    // ---- autotuning (the decisions; the grant is the owner's) ----
    /// Receiver RTT measurement (Linux's `tcp_rcv_rtt_measure`): a record is `rtt_seq` and when it began.
    rtt_seq: u32,
    rtt_time: Option<Instant>,
    /// The smallest sample, 0 when none yet.
    rcv_rtt: u64,
    /// Linux's `rcvq_space`: the most bytes the application took in one measurement period, and when the period began.
    space: usize,
    space_time: Instant,
    /// Bytes the application has taken since `space_time`.
    consumed: usize,
    want_snd: usize,
    want_rcv: usize,
    notes: Notes,
    /// A passive connection made from a SYN with no buffers yet (`try_accept_unbuffered`): its rings are provided when the handshake's
    /// last ACK comes, so that a half-open connection costs a record and no more.
    unbuffered: bool,
}

impl Conn {
    fn base(
        tuple: Tuple,
        cfg: Config,
        iss: u32,
        now: Instant,
        ws_offer: Option<u8>,
    ) -> Option<Conn> {
        let slack = ws_offer.map_or(0, |s| (1usize << s) - 1);
        let sbuf = SendBuf::try_new(cfg.snd_buf)?;
        let rbuf = Reasm::try_with_slack(cfg.rcv_buf, slack)?;
        Some(Conn {
            tuple,
            cfg,
            state: State::Closed,
            iss,
            snd_una: iss,
            snd_nxt: iss,
            snd_wnd: 0,
            snd_wl1: 0,
            snd_wl2: 0,
            max_wnd: 0,
            peer_mss: DEFAULT_PEER_MSS,
            snd_wscale: 0,
            sbuf,
            data_base: iss.wrapping_add(1),
            fin_seq: None,
            pending_close: false,
            irs: 0,
            rcv_nxt: 0,
            rcv_adv: 0,
            rcv_nom: 0,
            rcv_wscale: 0,
            scaling: false,
            ws_offer,
            rbuf,
            fin_rcvd: false,
            syn_pending: false,
            synack_pending: false,
            rtx_pending: false,
            gbn_next: None,
            probe_pending: false,
            rst_pending: None,
            rst_reply: None,
            replies: RateLimit::new(REPLIES_PER_SEC),
            ack_now: false,
            rto: Rto::new(),
            rtx_deadline: None,
            rtx_count: 0,
            oldest_outstanding_since: now,
            timed: None,
            delack_deadline: None,
            unacked_in_order: 0,
            data_segs_rcvd: 0,
            last_activity: now,
            persist_deadline: None,
            persist_count: 0,
            timewait_deadline: None,
            events: Events::new(),
            stats: Stats::default(),
            dup_acks: 0,
            cwnd: u32::MAX,
            ssthresh: u32::MAX,
            recover: iss,
            in_recovery: false,
            syn_retransmitted: false,
            last_send: now,
            rtt_seq: 0,
            rtt_time: None,
            rcv_rtt: 0,
            space: cfg.rcv_buf.min(10 * usize::from(cfg.mss)),
            space_time: now,
            consumed: 0,
            want_snd: 0,
            want_rcv: 0,
            notes: Notes::default(),
            unbuffered: false,
        })
    }

    /// The peer's SYN (or SYN-ACK) options: its MSS, and its window scale, which is used only if we offered ours too.
    fn peer_syn_options(&mut self, o: &netwire::tcp::Options) {
        self.peer_mss = o.mss.filter(|&m| m > 0).unwrap_or(DEFAULT_PEER_MSS);
        self.notes.options_seen += u64::from(o.window_scale.is_some())
            + u64::from(o.sack_permitted_offered || o.sack_seen)
            + u64::from(o.timestamps_offered);
        match (self.ws_offer, o.window_scale) {
            (Some(ours), Some(theirs)) => {
                if theirs > MAX_WSCALE {
                    self.notes.wscale_clamped += 1;
                }
                self.snd_wscale = theirs.min(MAX_WSCALE);
                self.rcv_wscale = ours;
                self.scaling = true;
            }
            _ => {
                self.snd_wscale = 0;
                self.rcv_wscale = 0;
                if o.window_scale.is_none() {
                    // a crossing SYN without the option: ours (the SYN-ACK of a simultaneous open) carries none either
                    self.ws_offer = None;
                }
            }
        }
    }

    /// The window of a segment from the peer, in bytes: a SYN's is never scaled.
    fn peer_window(&self, s: &Tcp<'_>) -> u32 {
        if s.has(tcp::SYN) {
            u32::from(s.window)
        } else {
            u32::from(s.window) << self.snd_wscale
        }
    }

    /// RFC 5681's initial window for the segment size in use.
    fn initial_window(&self) -> u32 {
        let mss = self.send_mss() as u32;
        if self.syn_retransmitted {
            mss
        } else if mss > 2190 {
            2 * mss
        } else if mss > 1095 {
            3 * mss
        } else {
            4 * mss
        }
    }

    pub fn cwnd(&self) -> u32 {
        self.cwnd
    }
    pub fn ssthresh(&self) -> u32 {
        self.ssthresh
    }
    pub fn in_recovery(&self) -> bool {
        self.in_recovery
    }

    /// An active open: the first `poll` sends the SYN.
    pub fn connect(tuple: Tuple, iss: u32, cfg: Config, now: Instant) -> Conn {
        Conn::try_connect(tuple, iss, cfg, now).expect("the heap has room")
    }

    /// An active open, or `None` when the heap has no room for the buffers (nothing was kept).
    pub fn try_connect(tuple: Tuple, iss: u32, cfg: Config, now: Instant) -> Option<Conn> {
        let mut c = Conn::base(tuple, cfg, iss, now, Some(wscale_for(cfg.rcv_max())))?;
        c.state = State::SynSent;
        c.syn_pending = true;
        Some(c)
    }

    /// The most [`Conn::charged_bytes`] a connection made with `cfg` can have at the start: both rings' footprints, the window-scale
    /// slack of the receive ring when scaling is offered (always for an active open), and the out-of-order allowance.
    pub fn charge_bound(cfg: &Config) -> usize {
        Conn::charge_for(cfg, true)
    }

    /// What a passive open from `syn` would charge, computed without building anything: a SYN the owner cannot afford allocates nothing.
    pub fn accept_bytes(cfg: &Config, syn: &Tcp<'_>) -> usize {
        Conn::charge_for(cfg, syn.options.window_scale.is_some())
    }

    fn charge_for(cfg: &Config, scaling: bool) -> usize {
        let slack = if scaling {
            (1usize << wscale_for(cfg.rcv_max())) - 1
        } else {
            0
        };
        crate::footprint::heap_footprint(cfg.snd_buf) + Reasm::charge_of(cfg.rcv_buf, slack)
    }

    /// A passive open from a SYN that arrived for a listener: the first `poll` sends the SYN-ACK.
    pub fn accept(tuple: Tuple, syn: &Tcp<'_>, iss: u32, cfg: Config, now: Instant) -> Conn {
        Conn::try_accept(tuple, syn, iss, cfg, now).expect("the heap has room")
    }

    /// A passive open, or `None` when the heap has no room for the buffers (nothing was kept).
    pub fn try_accept(
        tuple: Tuple,
        syn: &Tcp<'_>,
        iss: u32,
        cfg: Config,
        now: Instant,
    ) -> Option<Conn> {
        // our SYN-ACK carries the window scale option only if the SYN did
        let ws_offer = syn.options.window_scale.map(|_| wscale_for(cfg.rcv_max()));
        let mut c = Conn::base(tuple, cfg, iss, now, ws_offer)?;
        c.state = State::SynReceived;
        c.irs = syn.seq;
        c.rcv_nxt = syn.seq.wrapping_add(1);
        c.rcv_adv = c.rcv_nxt.wrapping_add(c.rbuf.free().min(65535) as u32);
        c.rcv_nom = c.rcv_adv;
        c.snd_wnd = u32::from(syn.window);
        c.snd_wl1 = syn.seq;
        c.max_wnd = c.snd_wnd;
        c.peer_syn_options(&syn.options);
        c.synack_pending = true;
        Some(c)
    }

    /// A passive open from a SYN that holds no buffers (a half-open record, as Linux's request sock): the SYN-ACK advertises
    /// `min(rcv_buf, 65535)` unscaled and, when the SYN offered scaling, the shift that covers `rcv_buf_max`. The rings come with
    /// [`Conn::provide_buffers`], which the owner calls when [`Conn::establishes_on`] says a segment would finish the handshake; until
    /// then no segment can establish the connection or put a byte in it. `None` when the heap has no room even for the record.
    pub fn try_accept_unbuffered(
        tuple: Tuple,
        syn: &Tcp<'_>,
        iss: u32,
        cfg: Config,
        now: Instant,
    ) -> Option<Conn> {
        let ws_offer = syn.options.window_scale.map(|_| wscale_for(cfg.rcv_max()));
        let empty = Config {
            snd_buf: 0,
            rcv_buf: 0,
            ..cfg
        };
        let mut c = Conn::base(tuple, empty, iss, now, None)?;
        // (the real sizes are kept: the slack and the rings are made from them later)
        c.cfg = cfg;
        c.space = cfg.rcv_buf.min(10 * usize::from(cfg.mss));
        c.ws_offer = ws_offer;
        c.unbuffered = true;
        c.state = State::SynReceived;
        c.irs = syn.seq;
        c.rcv_nxt = syn.seq.wrapping_add(1);
        c.rcv_adv = c.rcv_nxt.wrapping_add(cfg.rcv_buf.min(65535) as u32);
        c.rcv_nom = c.rcv_adv;
        c.snd_wnd = u32::from(syn.window);
        c.snd_wl1 = syn.seq;
        c.max_wnd = c.snd_wnd;
        c.peer_syn_options(&syn.options);
        c.synack_pending = true;
        Some(c)
    }

    /// Is this a connection with no rings yet?
    pub fn is_unbuffered(&self) -> bool {
        self.unbuffered
    }

    /// What [`Conn::provide_buffers`] will have the connection hold (what its owner is asked to admit at the handshake's last ACK).
    pub fn provide_bytes(&self) -> usize {
        Conn::charge_for(&self.cfg, self.ws_offer.is_some())
    }

    /// Would `s` finish the handshake of a connection with no rings: an acceptable segment whose ACK covers our SYN-ACK, without SYN or RST?
    /// The owner provides the rings (after admitting their bytes) before it gives the segment to `on_segment`; a segment for which this is
    /// false cannot establish the connection.
    pub fn establishes_on(&self, s: &Tcp<'_>) -> bool {
        self.state == State::SynReceived
            && self.unbuffered
            && self.rst_pending.is_none()
            && s.has(tcp::ACK)
            && !s.has(tcp::RST)
            && !s.has(tcp::SYN)
            && seq::lt(self.snd_una, s.ack)
            && seq::le(s.ack, self.snd_nxt)
            && self.acceptable(s)
    }

    /// Make the rings of a connection that has none, from its configuration: all or nothing. `false`, with the connection as it was, when the
    /// heap has no room.
    pub fn provide_buffers(&mut self) -> bool {
        if !self.unbuffered {
            return true;
        }
        let slack = self.ws_offer.map_or(0, |s| (1usize << s) - 1);
        let Some(sbuf) = SendBuf::try_new(self.cfg.snd_buf) else {
            return false;
        };
        let Some(rbuf) = Reasm::try_with_slack(self.cfg.rcv_buf, slack) else {
            return false;
        };
        self.sbuf = sbuf;
        self.rbuf = rbuf;
        self.unbuffered = false;
        true
    }

    /// A passive connection is handed to an accept that asked for these limits: the buffers may grow to them (the autotuning ceilings are
    /// those of the accept when lower, never above what the offered window scale covers) and the sizes it asked for are wanted at once (the
    /// owner grants them if it can). `nodelay` is the accept's.
    pub fn adopt(&mut self, accept: &Config) {
        self.cfg.snd_buf_max = accept.snd_buf_max;
        self.cfg.rcv_buf_max = accept.rcv_buf_max.min(self.cfg.rcv_max());
        self.cfg.nodelay = accept.nodelay;
        self.want_snd = self.want_snd.max(accept.snd_buf.min(self.cfg.snd_max()));
        self.want_rcv = self.want_rcv.max(accept.rcv_buf.min(self.cfg.rcv_max()));
    }

    pub fn state(&self) -> State {
        self.state
    }
    pub fn is_closed(&self) -> bool {
        self.state == State::Closed
    }
    pub fn snd_una(&self) -> u32 {
        self.snd_una
    }
    pub fn snd_nxt(&self) -> u32 {
        self.snd_nxt
    }
    pub fn rcv_nxt(&self) -> u32 {
        self.rcv_nxt
    }
    pub fn snd_wnd(&self) -> u32 {
        self.snd_wnd
    }
    /// The shift of the peer's windows (0 unless scaling was negotiated).
    pub fn snd_wscale(&self) -> u8 {
        self.snd_wscale
    }
    /// The shift of our advertised windows (0 unless scaling was negotiated).
    pub fn rcv_wscale(&self) -> u8 {
        self.rcv_wscale
    }
    /// The right edge R accepts (and backs with its slack): it never moves left, and what was advertised is inside it.
    pub fn rcv_edge(&self) -> u32 {
        self.rcv_adv
    }
    /// The send buffer's current size.
    pub fn snd_buf_size(&self) -> usize {
        self.sbuf.capacity()
    }
    /// The receive buffer's current size (the slack not counted).
    pub fn rcv_buf_size(&self) -> usize {
        self.rbuf.capacity()
    }
    /// What the connection's buffers hold in memory: S, R and R's window-scale slack. The owner charges this.
    pub fn charged_bytes(&self) -> usize {
        crate::footprint::heap_footprint(self.sbuf.capacity()) + self.rbuf.charged()
    }
    /// What the counters of the owner should add, since the last call.
    pub fn take_notes(&mut self) -> Notes {
        core::mem::take(&mut self.notes)
    }
    pub fn rto(&self) -> &Rto {
        &self.rto
    }
    pub fn peer_mss(&self) -> u16 {
        self.peer_mss
    }
    /// The size of the segments we send: the smaller of the peer's MSS and ours.
    pub fn send_mss(&self) -> usize {
        usize::from(self.peer_mss.min(self.cfg.mss).max(1))
    }
    /// The events since the last call (at most [`EVENTS_MAX`]).
    pub fn take_events(&mut self) -> Events {
        core::mem::replace(&mut self.events, Events::new())
    }
    /// Bytes that can still be written.
    pub fn send_space(&self) -> usize {
        self.sbuf.free()
    }
    /// Bytes written and not yet acknowledged.
    pub fn unacked(&self) -> usize {
        self.sbuf.len()
    }
    /// In-order bytes waiting to be read.
    pub fn readable(&self) -> usize {
        self.rbuf.readable()
    }
    /// The peer's FIN has arrived and every byte before it has been read.
    pub fn eof(&self) -> bool {
        self.fin_rcvd && self.rbuf.readable() == 0
    }
    pub fn peer_closed(&self) -> bool {
        self.fin_rcvd
    }

    fn fail(&mut self, why: Reason) {
        self.state = State::Closed;
        self.rtx_deadline = None;
        self.delack_deadline = None;
        self.persist_deadline = None;
        self.timewait_deadline = None;
        self.events.push(Event::Reset(why));
    }

    fn established(&mut self, now: Instant) {
        debug_assert!(
            !self.unbuffered,
            "a connection with no rings never establishes"
        );
        self.state = if self.pending_close {
            State::FinWait1
        } else {
            State::Established
        };
        self.pending_close = false;
        self.events.push(Event::Connected);
        self.notes.wscale_on += u64::from(self.scaling);
        self.last_activity = now;
        self.last_send = now;
        self.cwnd = self.initial_window();
        self.ssthresh = u32::MAX;
    }

    // ---------------------------------------------------------------- application

    /// Queue bytes to send; returns how many were taken (0 when the buffer is full or the write side is closed).
    pub fn write(&mut self, data: &[u8]) -> usize {
        match self.state {
            State::SynSent | State::SynReceived | State::Established | State::CloseWait
                if self.fin_seq.is_none() && !self.pending_close =>
            {
                self.sbuf.push(data)
            }
            _ => 0,
        }
    }

    /// Take in-order bytes the peer sent. Freeing buffer space may call for a window update.
    pub fn read(&mut self, out: &mut [u8]) -> usize {
        let n = self.rbuf.read(out);
        self.consumed += n;
        if n > 0 && self.window_update_due() {
            self.ack_now = true;
        }
        n
    }

    /// Set or clear NODELAY (Nagle's algorithm off).
    pub fn set_nodelay(&mut self, on: bool) {
        self.cfg.nodelay = on;
    }

    /// The in-order bytes waiting, without taking them.
    pub fn peek(&self, out: &mut [u8]) -> usize {
        self.rbuf.peek(out)
    }

    /// Take `n` bytes that `peek` showed (the application has them now). Freeing space may call for a window update.
    pub fn consume(&mut self, n: usize) {
        let n = n.min(self.rbuf.readable());
        self.rbuf.consume(n);
        self.consumed += n;
        if n > 0 && self.window_update_due() {
            self.ack_now = true;
        }
    }

    /// The application is done writing: a FIN follows the data. With unread data the connection is reset instead (RFC 1122
    /// 4.2.2.13).
    pub fn close(&mut self) {
        if self.rbuf.readable() > 0 && !matches!(self.state, State::Closed | State::TimeWait) {
            self.abort();
            return;
        }
        self.shutdown_write();
    }

    /// Half-close: a FIN follows the data, and what the peer sends is still received (the unread-data rule of `close`
    /// does not apply).
    pub fn shutdown_write(&mut self) {
        match self.state {
            State::SynSent => {
                self.state = State::Closed;
                self.syn_pending = false;
                self.rtx_deadline = None;
                self.events.push(Event::Closed);
            }
            State::SynReceived => {
                self.fin_seq = Some(self.data_base.wrapping_add(self.sbuf.len() as u32));
                self.pending_close = true;
            }
            State::Established => {
                self.fin_seq = Some(self.data_base.wrapping_add(self.sbuf.len() as u32));
                self.state = State::FinWait1;
            }
            State::CloseWait => {
                self.fin_seq = Some(self.data_base.wrapping_add(self.sbuf.len() as u32));
                self.state = State::LastAck;
            }
            _ => {}
        }
    }

    /// Reset the connection now.
    pub fn abort(&mut self) {
        match self.state {
            State::Closed | State::SynSent | State::TimeWait => {
                self.state = State::Closed;
            }
            _ => {
                self.rst_pending = Some(self.snd_nxt);
            }
        }
        self.rtx_deadline = None;
        self.delack_deadline = None;
        self.persist_deadline = None;
        self.syn_pending = false;
        self.synack_pending = false;
        self.rtx_pending = false;
        self.gbn_next = None;
        self.events.push(Event::Reset(Reason::Aborted));
        if self.rst_pending.is_none() {
            self.state = State::Closed;
        }
    }

    // ---------------------------------------------------------------- the window we advertise

    /// The natural right edge if the window were opened now: `RCV.NXT` plus the free space, at most the largest window the
    /// field can say at `shift`.
    fn natural_edge(&self, shift: u8) -> u32 {
        let most = (MAX_FIELD << shift) as usize;
        self.rcv_nxt.wrapping_add(self.rbuf.free().min(most) as u32)
    }

    fn window_update_due(&self) -> bool {
        if matches!(self.state, State::SynSent | State::SynReceived) {
            return false; // a SYN's window is the one that fits the field; the bigger one follows the handshake
        }
        let edge = self.natural_edge(self.rcv_wscale);
        if !seq::gt(edge, self.rcv_nom) {
            return false;
        }
        let grow = seq::dist(self.rcv_nom, edge) as usize;
        grow >= (2 * usize::from(self.cfg.mss)).min(self.rbuf.capacity() / 2)
    }

    /// The window field to put in the next segment (`syn`: of a SYN or SYN-ACK, which is never scaled). The natural edge
    /// never moves left, and grows only in steps of at least `min(MSS, rcv_buf / 2)` (receiver silly-window avoidance). The
    /// field is that window rounded up to the scale unit (Linux's `ALIGN`), so what the peer is told is never less than what
    /// is free; `rcv_adv`, the edge R accepts, is kept at or beyond everything ever advertised, and it is at most
    /// `2^shift - 1` bytes beyond the natural edge, which is the slack R has behind its size. With shift 0 it is the natural
    /// edge exactly.
    fn advertise(&mut self, syn: bool) -> u16 {
        let shift = if syn { 0 } else { self.rcv_wscale };
        let edge = self.natural_edge(shift);
        if seq::gt(edge, self.rcv_nom) {
            let step = seq::dist(self.rcv_nom, edge) as usize;
            let min_step = usize::from(self.cfg.mss)
                .min(self.rbuf.capacity() / 2)
                .max(1);
            if step >= min_step {
                self.rcv_nom = edge;
            }
        }
        if seq::lt(self.rcv_nom, self.rcv_nxt) {
            return 0;
        }
        let w = seq::dist(self.rcv_nxt, self.rcv_nom);
        let field = ((w + (1u32 << shift) - 1) >> shift).min(MAX_FIELD);
        let told = self.rcv_nxt.wrapping_add(field << shift);
        if seq::gt(told, self.rcv_adv) {
            self.rcv_adv = told;
        }
        field as u16
    }

    fn rcv_window(&self) -> u32 {
        if seq::lt(self.rcv_adv, self.rcv_nxt) {
            0
        } else {
            seq::dist(self.rcv_nxt, self.rcv_adv)
        }
    }

    // ---------------------------------------------------------------- autotuning decisions

    /// Linux's `tcp_rcv_rtt_measure`: a record starts at `RCV.NXT + window`; when `RCV.NXT` reaches it, the time that took is
    /// a sample of the round trip (the sender sends a window a round trip); the smallest is kept.
    fn rcv_rtt_measure(&mut self, now: Instant) {
        if let Some(t0) = self.rtt_time {
            if seq::lt(self.rcv_nxt, self.rtt_seq) {
                return;
            }
            let m = now.saturating_sub(t0).max(1);
            if self.rcv_rtt == 0 || m < self.rcv_rtt {
                self.rcv_rtt = m;
            }
        }
        self.rtt_seq = self.rcv_nxt.wrapping_add(self.rcv_window());
        self.rtt_time = Some(now);
    }

    /// Linux's `tcp_rcv_space_adjust` without timestamps: once a receiver round trip has passed, the bytes the application took
    /// in it say how big R should be. Run at the next segment or poll after a read (the application's reads add to
    /// `consumed`; time is only known here).
    fn autotune_rcv(&mut self, now: Instant) {
        if self.rcv_rtt == 0 || now.saturating_sub(self.space_time) < self.rcv_rtt {
            return;
        }
        let copied = self.consumed as u64;
        let space = self.space.max(1) as u64;
        if copied > space && self.cfg.rcv_max() > self.cfg.rcv_buf {
            let mut rcvwin = 2 * copied + 16 * u64::from(self.cfg.mss);
            let grow = rcvwin * (copied - space) / space;
            rcvwin += 2 * grow;
            let want = rcvwin.min(self.cfg.rcv_max() as u64) as usize;
            self.want_rcv = self.want_rcv.max(want);
        }
        self.space = self.space.max(self.consumed);
        self.space_time = now;
        self.consumed = 0;
    }

    /// Linux's `tcp_should_expand_sndbuf` and `tcp_sndbuf_expand`: an ACK freed send space, the buffer is not locked and fewer
    /// bytes are in flight than the congestion window allows: the buffer should hold twice the window.
    fn autotune_snd(&mut self) {
        if self.cfg.snd_max() <= self.cfg.snd_buf {
            return;
        }
        let in_flight = seq::dist(self.snd_una, self.snd_nxt);
        if in_flight >= self.cwnd {
            return;
        }
        let floor = 10 * u64::from(self.cfg.mss);
        let want = (2 * u64::from(self.cwnd).max(floor)).min(self.cfg.snd_max() as u64) as usize;
        self.want_snd = self.want_snd.max(want);
    }

    /// The buffer sizes autotuning would like, `(send, receive)`, when either is above the current size (each is the current
    /// size when it wants no more). A locked direction never wants. The grant is the owner's: `grow`.
    pub fn buffer_want(&self) -> Option<(usize, usize)> {
        let (s, r) = (self.sbuf.capacity(), self.rbuf.capacity());
        let (ws, wr) = (self.want_snd.max(s), self.want_rcv.max(r));
        (ws > s || wr > r).then_some((ws, wr))
    }

    /// What `grow(snd, rcv)` adds to [`Conn::charged_bytes`]: the owner charges it before the grant. The sizes are clamped as `grow` clamps them.
    pub fn grow_cost(&self, snd: usize, rcv: usize) -> usize {
        let snd = snd.min(self.cfg.snd_max());
        let rcv = rcv.min(self.cfg.rcv_max());
        let s = if snd > self.sbuf.capacity() {
            crate::footprint::heap_footprint(snd)
                .saturating_sub(crate::footprint::heap_footprint(self.sbuf.capacity()))
        } else {
            0
        };
        let r = if rcv > self.rbuf.capacity() {
            let slack = self.rbuf.physical() - self.rbuf.capacity();
            Reasm::charge_of(rcv, slack).saturating_sub(self.rbuf.charged())
        } else {
            0
        };
        s + r
    }

    /// Apply a grant: the buffers become `snd` and `rcv` bytes, never smaller than they are and never above their maxima. Each ring is
    /// grown alone and all or nothing, so a heap with no room for one leaves it as it was and the other may still grow; returns what
    /// [`Conn::charged_bytes`] gained (at most the cost the owner charged) and whether the heap refused a ring.
    pub fn grow(&mut self, snd: usize, rcv: usize) -> (usize, bool) {
        let before = self.charged_bytes();
        let s = self.sbuf.grow(snd.min(self.cfg.snd_max()));
        let r = self.rbuf.grow(rcv.min(self.cfg.rcv_max()));
        (self.charged_bytes().saturating_sub(before), !(s && r))
    }

    // ---------------------------------------------------------------- segments arriving

    fn challenge(&mut self, now: Instant) {
        if self.replies.allow(now) {
            self.stats.challenge_acks += 1;
            self.notes.challenge_acks += 1;
            self.ack_now = true;
        }
    }

    /// A reset answering a bad ACK in the handshake is owed, if the reply limit allows one (one already owed takes the newer number).
    fn owe_rst_reply(&mut self, ack: u32, now: Instant) {
        if self.rst_reply.is_none() && !self.replies.allow(now) {
            self.stats.rst_limited += 1;
            return;
        }
        self.rst_reply = Some(ack);
    }

    /// The reply limit as it stands: the record an owner keeps for this connection in TIME-WAIT goes on with it.
    pub fn reply_limit(&self) -> RateLimit {
        self.replies
    }

    pub fn on_segment(&mut self, s: &Tcp<'_>, now: Instant) {
        self.stats.segs_in += 1;
        self.autotune_rcv(now);
        match self.state {
            State::Closed => {}
            // aborted, its reset not yet taken: it hears nothing more
            _ if self.rst_pending.is_some() => {}
            State::SynSent => self.input_syn_sent(s, now),
            _ => self.input_synchronised(s, now),
        }
    }

    fn input_syn_sent(&mut self, s: &Tcp<'_>, now: Instant) {
        let mut ack_ok = false;
        if s.has(tcp::ACK) {
            if seq::le(s.ack, self.iss) || seq::gt(s.ack, self.snd_nxt) {
                if !s.has(tcp::RST) {
                    self.owe_rst_reply(s.ack, now);
                }
                return;
            }
            ack_ok = true;
        }
        if s.has(tcp::RST) {
            if ack_ok {
                self.stats.rst_received += 1;
                self.notes.rst_received += 1;
                self.fail(Reason::Refused);
            }
            return;
        }
        if !s.has(tcp::SYN) {
            return;
        }
        self.irs = s.seq;
        self.rcv_nxt = s.seq.wrapping_add(1);
        self.rcv_adv = self
            .rcv_nxt
            .wrapping_add(self.rbuf.free().min(65535) as u32);
        self.rcv_nom = self.rcv_adv;
        self.peer_syn_options(&s.options);
        self.snd_wnd = u32::from(s.window); // a SYN's window is not scaled
        self.snd_wl1 = s.seq;
        self.snd_wl2 = s.ack;
        self.max_wnd = self.snd_wnd;
        if ack_ok {
            self.snd_una = s.ack;
            self.sample_rtt(s.ack, now);
            self.rtx_deadline = None;
            self.rtx_count = 0;
            self.established(now);
            self.ack_now = true;
            // data riding on the SYN-ACK is unusual; take it through the ordinary path
            if !s.payload.is_empty() {
                self.accept_data(s, now);
            }
        } else {
            // simultaneous open: our SYN and theirs crossed
            self.state = State::SynReceived;
            self.synack_pending = true;
        }
    }

    /// Is the segment acceptable by RFC 9293's four-case test?
    fn acceptable(&self, s: &Tcp<'_>) -> bool {
        let len = s.seg_len();
        let wnd = self.rcv_window();
        let in_wnd = |x: u32| seq::in_range(x, self.rcv_nxt, self.rcv_nxt.wrapping_add(wnd));
        match (len, wnd) {
            (0, 0) => s.seq == self.rcv_nxt,
            (0, _) => in_wnd(s.seq),
            (_, 0) => false,
            (_, _) => in_wnd(s.seq) || in_wnd(s.seq.wrapping_add(len).wrapping_sub(1)),
        }
    }

    fn input_synchronised(&mut self, s: &Tcp<'_>, now: Instant) {
        if self.state == State::TimeWait {
            // nothing but a retransmitted FIN matters: acknowledge it and wait again. A pure ACK where one is expected is not
            // answered (two ends both in TIME-WAIT would answer each other for ever); a SYN, or one somewhere else, is, rate-limited.
            if !s.has(tcp::RST) {
                if s.has(tcp::SYN) || (s.seg_len() == 0 && s.seq != self.rcv_nxt) {
                    self.challenge(now);
                } else if s.seg_len() > 0 {
                    self.ack_now = true;
                }
                if s.has(tcp::FIN) {
                    self.timewait_deadline = Some(now + TIME_WAIT);
                }
            }
            return;
        }
        // a SYN in SYN-RECEIVED that repeats the one that opened it: the peer retransmitting (answer with the SYN-ACK again),
        // or the SYN-ACK of a simultaneous open (take its ACK)
        let reopen = self.state == State::SynReceived && s.has(tcp::SYN) && s.seq == self.irs;
        // (a connection with no rings cannot be finished by a SYN-ACK either: only a segment `establishes_on` allows, after its owner admitted
        // the rings, does that; this one is taken for the peer's retransmission)
        if reopen && (!s.has(tcp::ACK) || self.unbuffered) {
            // (rate-limited: the SYN-ACK timer sends it again in any case)
            self.synack_pending |= self.replies.allow(now);
            return;
        }
        if !reopen && !self.acceptable(s) {
            // (N17: rate-limited, except for data and FIN, as Linux's `tcp_oow_rate_limited`)
            // (a SYN on a synchronised connection, or a second one in SYN-RECEIVED, is a challenge ACK wherever its number is, RFC 5961 section 4)
            if s.has(tcp::SYN) && !s.has(tcp::RST) {
                self.challenge(now);
            } else if !s.has(tcp::RST)
                && ((s.seg_len() > 0 && !s.has(tcp::SYN)) || self.replies.allow(now))
            {
                self.ack_now = true;
            }
            return;
        }
        if s.has(tcp::RST) {
            // RFC 5961: act only on an exact match; anywhere else in the window is answered with a challenge ACK
            if s.seq == self.rcv_nxt {
                self.stats.rst_received += 1;
                self.notes.rst_received += 1;
                self.fail(Reason::PeerReset);
            } else {
                self.challenge(now);
            }
            return;
        }
        if s.has(tcp::SYN) && !reopen {
            // a SYN on a synchronised connection: challenge ACK, drop
            self.challenge(now);
            return;
        }
        if !s.has(tcp::ACK) {
            return;
        }
        // ---- ACK processing ----
        if self.state == State::SynReceived {
            if seq::lt(self.snd_una, s.ack) && seq::le(s.ack, self.snd_nxt) {
                self.snd_una = s.ack;
                self.snd_wnd = self.peer_window(s);
                self.snd_wl1 = s.seq;
                self.snd_wl2 = s.ack;
                self.max_wnd = self.max_wnd.max(self.snd_wnd);
                self.sample_rtt(s.ack, now);
                self.rtx_deadline = None;
                self.rtx_count = 0;
                self.established(now);
            } else {
                self.owe_rst_reply(s.ack, now);
                return;
            }
        } else {
            if seq::gt(s.ack, self.snd_nxt) {
                // acknowledges data we never sent
                self.challenge(now);
                return;
            }
            if seq::lt(s.ack, self.snd_una.wrapping_sub(self.max_wnd)) {
                return; // older than anything plausible
            }
            self.process_ack(s, now);
            if self.state == State::Closed {
                return;
            }
        }
        // ---- data and FIN ----
        if matches!(
            self.state,
            State::Established | State::FinWait1 | State::FinWait2
        ) && !s.payload.is_empty()
        {
            self.accept_data(s, now);
        } else if !s.payload.is_empty() {
            // data after the peer's FIN, or in a state that takes none: acknowledge, do not keep
            self.ack_now = true;
        }
        if s.has(tcp::FIN) {
            self.process_fin(s, now);
        }
        if self.state == State::TimeWait && s.has(tcp::FIN) {
            self.timewait_deadline = Some(now + TIME_WAIT);
        }
    }

    fn sample_rtt(&mut self, ack: u32, now: Instant) {
        if let Some((last, at)) = self.timed {
            if seq::ge(ack, last) {
                self.rto.sample(now.saturating_sub(at));
                self.timed = None;
            }
        }
    }

    fn process_ack(&mut self, s: &Tcp<'_>, now: Instant) {
        let was_outstanding = self.snd_una != self.snd_nxt;
        if seq::gt(s.ack, self.snd_una) {
            let newly = seq::dist(self.snd_una, s.ack);
            self.ack_congestion(newly, s.ack);
            let fin_acked = self.fin_seq.is_some_and(|f| seq::gt(s.ack, f));
            let acked_data = {
                let upto = if fin_acked {
                    self.data_base.wrapping_add(self.sbuf.len() as u32)
                } else {
                    s.ack
                };
                if seq::gt(upto, self.data_base) {
                    seq::dist(self.data_base, upto).min(self.sbuf.len() as u32)
                } else {
                    0
                }
            };
            self.sbuf.ack(acked_data as usize);
            self.data_base = self.data_base.wrapping_add(acked_data);
            self.snd_una = s.ack;
            self.dup_acks = 0;
            if !self.in_recovery {
                self.autotune_snd();
            }
            self.sample_rtt(s.ack, now);
            self.rtx_count = 0;
            self.oldest_outstanding_since = now;
            self.rtx_deadline = if self.snd_una != self.snd_nxt {
                Some(now + self.rto.rto())
            } else {
                None
            };
            if self.rtx_pending && seq::ge(self.snd_una, self.snd_nxt) {
                self.rtx_pending = false;
            }
            match self.gbn_next {
                Some(_) if seq::ge(self.snd_una, self.snd_nxt) => self.gbn_next = None,
                Some(p) if seq::lt(p, self.snd_una) => self.gbn_next = Some(self.snd_una),
                _ => {}
            }
            self.last_activity = now;
            if fin_acked {
                match self.state {
                    State::FinWait1 => {
                        self.state = if self.fin_rcvd {
                            State::TimeWait
                        } else {
                            State::FinWait2
                        };
                        if self.state == State::TimeWait {
                            self.timewait_deadline = Some(now + TIME_WAIT);
                        }
                    }
                    State::Closing => {
                        self.state = State::TimeWait;
                        self.timewait_deadline = Some(now + TIME_WAIT);
                    }
                    State::LastAck => {
                        self.state = State::Closed;
                        self.events.push(Event::Closed);
                        self.rtx_deadline = None;
                        return;
                    }
                    _ => {}
                }
            }
        } else if s.ack == self.snd_una
            && was_outstanding
            && s.payload.is_empty()
            && !s.has(tcp::SYN)
            && !s.has(tcp::FIN)
            && self.peer_window(s) == self.snd_wnd
        {
            self.stats.dup_acks_received += 1;
            self.dup_acks += 1;
            self.dup_ack_congestion();
        }
        // the window: take it from the newest segment (RFC 9293 3.10.7.4)
        if seq::lt(self.snd_wl1, s.seq) || (self.snd_wl1 == s.seq && seq::le(self.snd_wl2, s.ack)) {
            self.snd_wnd = self.peer_window(s);
            self.snd_wl1 = s.seq;
            self.snd_wl2 = s.ack;
            self.max_wnd = self.max_wnd.max(self.snd_wnd);
            if self.snd_wnd > 0 {
                self.persist_deadline = None;
                self.persist_count = 0;
            }
        }
    }

    /// New data was acknowledged: grow the window, or take part in NewReno recovery.
    fn ack_congestion(&mut self, newly: u32, ack: u32) {
        let mss = self.send_mss() as u32;
        if self.in_recovery {
            if seq::ge(ack, self.recover) {
                // a full ACK: recovery is over
                self.cwnd = self.ssthresh;
                self.in_recovery = false;
            } else {
                // a partial ACK: retransmit the next hole, deflate by what was acknowledged, add one segment back
                self.stats.partial_acks += 1;
                self.notes.partial_acks += 1;
                self.cwnd = self
                    .cwnd
                    .saturating_sub(newly)
                    .saturating_add(if newly >= mss { mss } else { 0 });
                self.rtx_pending = true;
            }
            return;
        }
        if self.cwnd < self.ssthresh {
            // limited slow start (RFC 3742): above `max_ssthresh` the window grows by a fraction of a segment per ACK, so it
            // adds at most `max_ssthresh / 2` segments a round trip and does not overshoot a large pipe by a whole window
            // (without selective acknowledgements the loss of a whole window is repaired one segment a round trip)
            let max_ssthresh = LIMITED_SLOW_START * mss;
            let grow = if self.cwnd <= max_ssthresh {
                newly.min(mss)
            } else {
                let k = self.cwnd / (max_ssthresh / 2).max(1);
                newly.min(mss) / k.max(1)
            };
            self.cwnd = self.cwnd.saturating_add(grow.max(1));
        } else {
            let grow = (mss.saturating_mul(mss) / self.cwnd.max(1)).max(1);
            self.cwnd = self.cwnd.saturating_add(grow);
        }
    }

    /// A duplicate ACK: the third starts fast retransmit and recovery; later ones inflate the window.
    fn dup_ack_congestion(&mut self) {
        let mss = self.send_mss() as u32;
        if self.in_recovery {
            self.cwnd = self.cwnd.saturating_add(mss);
        } else if self.dup_acks == 3 && seq::gt(self.snd_una, self.recover) {
            let flight = seq::dist(self.snd_una, self.snd_nxt);
            self.ssthresh = (flight / 2).max(2 * mss);
            self.cwnd = self.ssthresh.saturating_add(3 * mss);
            self.recover = self.snd_nxt;
            self.in_recovery = true;
            self.rtx_pending = true;
            self.timed = None;
            self.stats.fast_retransmits += 1;
            self.notes.fast_retransmits += 1;
        }
    }

    fn accept_data(&mut self, s: &Tcp<'_>, now: Instant) {
        // trim to the window on both sides
        let wnd = self.rcv_window();
        let mut start = s.seq;
        let mut data = s.payload;
        if seq::lt(start, self.rcv_nxt) {
            let cut = seq::dist(start, self.rcv_nxt) as usize;
            if cut >= data.len() {
                // entirely old: a duplicate. Acknowledge at once so the sender learns where we are.
                self.ack_now = true;
                return;
            }
            data = &data[cut..];
            start = self.rcv_nxt;
        }
        let off = seq::dist(self.rcv_nxt, start) as usize;
        if off >= wnd as usize {
            self.ack_now = true;
            return;
        }
        let keep = data.len().min(wnd as usize - off);
        let r = self.rbuf.insert(off, &data[..keep]);
        if r.dropped_ooo {
            self.stats.ooo_dropped += 1;
            self.notes.ooo_dropped += 1;
            self.ack_now = true;
            return;
        }
        if r.pruned_ooo {
            self.stats.ooo_pruned += 1;
            self.notes.ooo_pruned += 1;
        }
        let was_in_order = off == 0;
        self.rcv_nxt = self.rcv_nxt.wrapping_add(r.advanced as u32);
        if r.advanced > 0 {
            self.rcv_rtt_measure(now);
        }
        self.data_segs_rcvd = self.data_segs_rcvd.saturating_add(1);
        if !was_in_order || r.filled_hole || self.rbuf.has_ooo() {
            self.ack_now = true; // out of order, or it filled a hole
            return;
        }
        let idle = now.saturating_sub(self.last_activity) > self.rto.rto();
        self.unacked_in_order += r.advanced as u32;
        if self.data_segs_rcvd <= QUICK_ACKS
            || idle
            || self.unacked_in_order >= 2 * u32::from(self.peer_mss)
        {
            self.ack_now = true;
        } else if self.delack_deadline.is_none() {
            self.delack_deadline = Some(now + DELAYED_ACK);
        }
        self.last_activity = now;
    }

    fn process_fin(&mut self, s: &Tcp<'_>, now: Instant) {
        if self.fin_rcvd {
            self.ack_now = true;
            return;
        }
        // the FIN counts only when everything before it has arrived
        let fin_at = s.seq.wrapping_add(s.payload.len() as u32);
        if fin_at != self.rcv_nxt {
            return; // out of order: dropped; the peer retransmits it
        }
        self.rcv_nxt = self.rcv_nxt.wrapping_add(1);
        self.fin_rcvd = true;
        self.ack_now = true;
        self.events.push(Event::PeerFin);
        match self.state {
            State::Established => self.state = State::CloseWait,
            State::FinWait1 => {
                // our FIN not yet acknowledged (else process_ack moved us on): simultaneous close
                self.state = State::Closing;
            }
            State::FinWait2 => {
                self.state = State::TimeWait;
                self.timewait_deadline = Some(now + TIME_WAIT);
            }
            _ => {}
        }
        // a FIN-WAIT-1 whose FIN was acknowledged by this very segment is TIME-WAIT already (handled in process_ack, which
        // saw FinWait1 -> FinWait2 or TimeWait before this ran)
    }

    // ---------------------------------------------------------------- time

    /// Is a reset in reply to a bad ACK waiting to be sent? The owner limits how many it lets out.
    pub fn owes_rst_reply(&self) -> bool {
        self.rst_reply.is_some()
    }

    /// Is the reset that ends the connection waiting to be sent (the next [`Conn::poll`] gives it)?
    pub fn owes_reset(&self) -> bool {
        self.rst_pending.is_some()
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        [
            self.rtx_deadline,
            self.delack_deadline,
            self.persist_deadline,
            self.timewait_deadline,
        ]
        .into_iter()
        .flatten()
        .min()
    }

    pub fn on_timer(&mut self, now: Instant) {
        if self.state == State::Closed {
            return;
        }
        if self.timewait_deadline.is_some_and(|d| now >= d) {
            self.timewait_deadline = None;
            self.state = State::Closed;
            self.events.push(Event::Closed);
            return;
        }
        if self.delack_deadline.is_some_and(|d| now >= d) {
            self.delack_deadline = None;
            self.stats.delayed_acks += 1;
            self.notes.delayed_acks += 1;
            self.ack_now = true;
        }
        if self.rtx_deadline.is_some_and(|d| now >= d) {
            self.retransmission_timeout(now);
        }
        if self.persist_deadline.is_some_and(|d| now >= d) {
            self.persist_deadline = None;
            self.probe_pending = true;
            self.stats.persist_probes += 1;
            self.notes.persist_probes += 1;
            self.persist_count += 1;
        }
    }

    fn retransmission_timeout(&mut self, now: Instant) {
        self.stats.retransmit_timeouts += 1;
        self.notes.retransmit_timeouts += 1;
        match self.state {
            State::SynSent => {
                if self.rtx_count >= SYN_RETRIES {
                    return self.fail(Reason::TimedOut);
                }
                self.rtx_count += 1;
                self.syn_pending = true;
                self.syn_retransmitted = true;
                self.rto.after_syn_retransmit();
                self.rtx_deadline = Some(now + self.rto_backed_off_syn());
            }
            State::SynReceived => {
                if self.rtx_count >= SYNACK_RETRIES {
                    return self.fail(Reason::TimedOut);
                }
                self.rtx_count += 1;
                self.synack_pending = true;
                self.syn_retransmitted = true;
                self.rto.after_syn_retransmit();
                self.rtx_deadline = Some(now + self.rto_backed_off_syn());
            }
            _ => {
                if now.saturating_sub(self.oldest_outstanding_since) >= GIVE_UP {
                    return self.fail(Reason::TimedOut);
                }
                // RFC 5681 3.1: the window collapses to one segment and the threshold halves
                let mss = self.send_mss() as u32;
                let flight = seq::dist(self.snd_una, self.snd_nxt);
                self.ssthresh = (flight / 2).max(2 * mss);
                self.cwnd = mss;
                self.in_recovery = false;
                self.dup_acks = 0;
                self.recover = self.snd_nxt;
                self.rtx_count += 1;
                self.rtx_pending = true;
                self.gbn_next = Some(self.snd_una);
                self.timed = None; // Karn: a retransmitted segment is never timed
                self.rtx_deadline = Some(now + self.rto.backed_off(self.rtx_count));
            }
        }
    }

    /// SYN timers use the fixed 1, 2, 4, 8 s schedule, whatever the estimator says.
    fn rto_backed_off_syn(&self) -> u64 {
        1000 * MS * (1u64 << self.rtx_count.min(8))
    }

    // ---------------------------------------------------------------- segments leaving

    /// Build one segment into `out`: `data_len` bytes of the send buffer starting at sequence `seq`, with `flags`. Adds the
    /// ACK and the window unless this is a SYN to a peer we have not heard from, and clears the ACK obligations.
    fn build(
        &mut self,
        flags: u8,
        seq_no: u32,
        data_len: usize,
        opts: &[u8],
        out: &mut [u8],
    ) -> Option<usize> {
        let mut tmp = [0u8; 1500];
        let data_len = data_len.min(tmp.len());
        if data_len > 0 {
            let off = seq::dist(self.data_base, seq_no) as usize;
            let n = self.sbuf.peek(off, &mut tmp[..data_len]);
            if n != data_len {
                return None; // (cannot happen: callers stay inside the buffer)
            }
        }
        let with_ack = self.state != State::SynSent;
        let window = if with_ack {
            self.advertise(flags & tcp::SYN != 0)
        } else {
            self.cfg.rcv_buf.min(65535) as u16
        };
        let h = Header {
            src_port: self.tuple.lport,
            dst_port: self.tuple.rport,
            seq: seq_no,
            ack: if with_ack { self.rcv_nxt } else { 0 },
            flags: flags | if with_ack { tcp::ACK } else { 0 },
            window,
        };
        let n = tcp::write(
            out,
            self.tuple.local,
            self.tuple.remote,
            &h,
            opts,
            &tmp[..data_len],
        )
        .ok()?;
        self.stats.segs_out += 1;
        if with_ack {
            self.ack_now = false;
            self.delack_deadline = None;
            self.unacked_in_order = 0;
        }
        Some(n)
    }

    /// A bare RST with sequence number `seq_no`.
    fn build_rst(&mut self, seq_no: u32, out: &mut [u8]) -> Option<usize> {
        let h = Header {
            src_port: self.tuple.lport,
            dst_port: self.tuple.rport,
            seq: seq_no,
            ack: 0,
            flags: tcp::RST,
            window: 0,
        };
        let n = tcp::write(out, self.tuple.local, self.tuple.remote, &h, &[], &[]).ok()?;
        self.stats.segs_out += 1;
        Some(n)
    }

    /// The options of our SYN or SYN-ACK: the MSS, and the window scale if we offer it.
    fn syn_options(&self) -> ([u8; OPTIONS_MAX], usize) {
        let mut o = [0; OPTIONS_MAX];
        let mss = tcp::mss_option(self.cfg.mss);
        let mut n = mss.len();
        o[..n].copy_from_slice(&mss);
        if let Some(shift) = self.ws_offer {
            let ws = tcp::wscale_option(shift);
            o[n..n + ws.len()].copy_from_slice(&ws);
            n += ws.len();
        }
        (o, n)
    }

    fn start_rtx_if_idle(&mut self, now: Instant) {
        if self.rtx_deadline.is_none() {
            self.rtx_deadline = Some(now + self.rto.backed_off(self.rtx_count));
        }
    }

    /// The next segment this connection wants to send, if any: written into `out` as TCP bytes (the caller adds the IP
    /// header). Call until it returns `None`.
    pub fn poll(&mut self, now: Instant, out: &mut [u8]) -> Option<usize> {
        self.autotune_rcv(now);
        if let Some(seq_no) = self.rst_pending.take() {
            // (a reply still owed is moot: the connection is over)
            self.rst_reply = None;
            let n = self.build_rst(seq_no, out)?;
            self.state = State::Closed;
            return Some(n);
        }
        if let Some(seq_no) = self.rst_reply.take() {
            return self.build_rst(seq_no, out);
        }
        if self.state == State::Closed {
            return None;
        }
        if self.syn_pending {
            self.syn_pending = false;
            let first = self.snd_nxt == self.iss;
            let (opts, len) = self.syn_options();
            let n = self.build(tcp::SYN, self.iss, 0, &opts[..len], out)?;
            if first {
                self.snd_nxt = self.iss.wrapping_add(1);
                self.oldest_outstanding_since = now;
                self.timed = Some((self.snd_nxt, now));
                self.rtx_deadline = Some(now + 1000 * MS);
            } else {
                self.timed = None;
            }
            return Some(n);
        }
        if self.synack_pending {
            self.synack_pending = false;
            let first = self.snd_nxt == self.iss;
            let (opts, len) = self.syn_options();
            if self.rcv_adv == self.rcv_nxt {
                // the first window we ever offer (the SYN-ACK has no earlier edge to respect)
                self.rcv_adv = self
                    .rcv_nxt
                    .wrapping_add(self.rbuf.free().min(65535) as u32);
                self.rcv_nom = self.rcv_adv;
            }
            let n = self.build(tcp::SYN, self.iss, 0, &opts[..len], out)?;
            if first {
                self.snd_nxt = self.iss.wrapping_add(1);
                self.oldest_outstanding_since = now;
                self.timed = Some((self.snd_nxt, now));
                self.rtx_deadline = Some(now + 1000 * MS);
            } else {
                self.timed = None;
            }
            return Some(n);
        }
        let can_send = matches!(
            self.state,
            State::Established
                | State::CloseWait
                | State::FinWait1
                | State::LastAck
                | State::Closing
        );
        let data_end = self.data_base.wrapping_add(self.sbuf.len() as u32);
        // a retransmission: the earliest unacknowledged segment, never advancing SND.NXT
        if self.rtx_pending && can_send {
            self.rtx_pending = false;
            let mss = self.send_mss();
            let sent_data = if seq::gt(self.snd_nxt, data_end) {
                data_end
            } else {
                self.snd_nxt
            };
            let outstanding_data = if seq::gt(sent_data, self.snd_una) {
                seq::dist(self.snd_una, sent_data) as usize
            } else {
                0
            };
            let len = outstanding_data.min(mss);
            let fin_here = self.fin_seq.is_some_and(|f| {
                self.snd_una.wrapping_add(len as u32) == f && seq::gt(self.snd_nxt, f)
            });
            if len > 0 || fin_here {
                let flags = if fin_here { tcp::FIN } else { 0 };
                if self.gbn_next == Some(self.snd_una) {
                    self.gbn_next =
                        Some(self.snd_una.wrapping_add(len as u32 + u32::from(fin_here)));
                }
                return self.build(flags, self.snd_una, len, &[], out);
            }
        }
        // after a timeout: the segments behind the first are sent again as the window allows
        if can_send {
            if let Some(p) = self.gbn_next {
                if seq::ge(p, self.snd_nxt) {
                    self.gbn_next = None;
                } else if seq::dist(self.snd_una, p) < self.cwnd {
                    let sent_data = if seq::gt(self.snd_nxt, data_end) {
                        data_end
                    } else {
                        self.snd_nxt
                    };
                    let left = if seq::gt(sent_data, p) {
                        seq::dist(p, sent_data) as usize
                    } else {
                        0
                    };
                    let len = left.min(self.send_mss());
                    let fin_here = self.fin_seq.is_some_and(|f| {
                        p.wrapping_add(len as u32) == f && seq::gt(self.snd_nxt, f)
                    });
                    if len > 0 || fin_here {
                        self.gbn_next = Some(p.wrapping_add(len as u32 + u32::from(fin_here)));
                        let flags = if fin_here { tcp::FIN } else { 0 };
                        return self.build(flags, p, len, &[], out);
                    }
                    self.gbn_next = None;
                }
            }
        }
        if self.probe_pending && can_send {
            self.probe_pending = false;
            if seq::gt(data_end, self.snd_nxt) {
                let seq_no = self.snd_nxt;
                let n = self.build(0, seq_no, 1, &[], out)?;
                self.snd_nxt = self.snd_nxt.wrapping_add(1);
                self.start_rtx_if_idle(now);
                return Some(n);
            }
        }
        if can_send {
            let unsent = if seq::gt(data_end, self.snd_nxt) {
                seq::dist(self.snd_nxt, data_end) as usize
            } else {
                0
            };
            let fin_unsent = self.fin_seq.is_some_and(|f| {
                f == self.snd_nxt.wrapping_add(unsent as u32) && !seq::gt(self.snd_nxt, f)
            });
            let in_flight = seq::dist(self.snd_una, self.snd_nxt);
            // after an idle period longer than the RTO the window restarts from the initial window (RFC 5681 4.1)
            if in_flight == 0 && now.saturating_sub(self.last_send) > self.rto.rto() {
                self.cwnd = self.cwnd.min(self.initial_window());
            }
            let usable = self.snd_wnd.min(self.cwnd).saturating_sub(in_flight) as usize;
            if (unsent > 0 || fin_unsent)
                && self.snd_wnd == 0
                && in_flight == 0
                && self.persist_deadline.is_none()
            {
                self.persist_deadline =
                    Some(now + self.rto.backed_off(self.persist_count).min(MAX_PERSIST));
            }
            let mss = self.send_mss();
            let len = unsent.min(usable).min(mss);
            let carries_fin = fin_unsent && len == unsent && usable > len;
            let nagle_ok = self.cfg.nodelay || in_flight == 0 || carries_fin;
            let send_data = len > 0
                && (len >= mss
                    || (self.max_wnd > 0 && len as u32 >= self.max_wnd / 2)
                    || (len == unsent && nagle_ok));
            if send_data || (len == 0 && carries_fin) {
                let mut flags = 0;
                if send_data && len == unsent {
                    flags |= tcp::PSH;
                }
                if carries_fin {
                    flags |= tcp::FIN;
                }
                let seq_no = self.snd_nxt;
                self.last_send = now;
                let n = self.build(flags, seq_no, if send_data { len } else { 0 }, &[], out)?;
                let advance = (if send_data { len } else { 0 }) as u32 + u32::from(carries_fin);
                if self.snd_una == self.snd_nxt {
                    self.oldest_outstanding_since = now;
                }
                self.snd_nxt = self.snd_nxt.wrapping_add(advance);
                if self.timed.is_none() && send_data {
                    self.timed = Some((self.snd_nxt, now));
                }
                self.start_rtx_if_idle(now);
                return Some(n);
            }
        }
        if (self.ack_now || self.window_update_due()) && self.state != State::SynSent {
            let seq_no = self.snd_nxt;
            return self.build(0, seq_no, 0, &[], out);
        }
        None
    }
}

/// The reset a segment for no connection draws (RFC 9293 3.10.7.1), as `(seq, ack, has_ack)`; `None` for a RST (never answered).
/// The caller applies its own limits (no broadcast or multicast addresses, 100 a second).
pub fn reset_for(s: &Tcp<'_>) -> Option<(u32, u32, bool)> {
    if s.has(tcp::RST) {
        return None;
    }
    if s.has(tcp::ACK) {
        Some((s.ack, 0, false))
    } else {
        Some((0, s.seq.wrapping_add(s.seg_len()), true))
    }
}
