//! What the tests add to the core's calls: the events of a call collected (owned), and the queues of TCP events drained into a list.
#![allow(dead_code)] // each test binary uses its own part
use netcore::{
    Admission, Admit, ConnId, Core, Device, EpId, EventSink, Instant, ListenerId, TcpEvent,
};
use netwire::Ip;

/// `netcore::Event` with its payload copied out.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Event {
    Deliver {
        ep: EpId,
        src: Ip,
        src_port: u16,
        payload: Vec<u8>,
    },
    EchoReply {
        ep: EpId,
        src: Ip,
        seq: u16,
        ttl: u8,
        payload: Vec<u8>,
    },
    UdpError {
        ep: EpId,
    },
    Notice {
        ep: EpId,
        code: u16,
        cookie: u32,
        detail: u32,
    },
}

impl From<netcore::Event<'_>> for Event {
    fn from(e: netcore::Event<'_>) -> Event {
        match e {
            netcore::Event::Deliver {
                ep,
                src,
                src_port,
                payload,
            } => Event::Deliver {
                ep,
                src,
                src_port,
                payload: payload.to_vec(),
            },
            netcore::Event::EchoReply {
                ep,
                src,
                seq,
                ttl,
                payload,
            } => Event::EchoReply {
                ep,
                src,
                seq,
                ttl,
                payload: payload.to_vec(),
            },
            netcore::Event::UdpError { ep } => Event::UdpError { ep },
            netcore::Event::Notice {
                ep,
                code,
                cookie,
                detail,
            } => Event::Notice {
                ep,
                code,
                cookie,
                detail,
            },
        }
    }
}

/// An owner that admits everything and keeps the events.
#[derive(Default)]
pub struct Collect(pub Vec<Event>);

impl EventSink for Collect {
    fn event(&mut self, e: netcore::Event<'_>) {
        // (the collector's own memory is not the code under test: not counted, not refused)
        failalloc::EXEMPT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.0.push(e.into());
        failalloc::EXEMPT.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

impl Admission for Collect {
    fn admit(&mut self, _: ListenerId, _: usize, _: Admit) -> bool {
        true
    }
    fn refund(&mut self, _: ListenerId, _: usize) {}
}

pub trait CoreExt {
    fn ingress(&mut self, frame: &[u8], now: Instant) -> Vec<Event>;
    fn poll(&mut self, now: Instant) -> Vec<Event>;
    fn egress(&mut self, dev: &mut impl Device, now: Instant, max: usize) -> (usize, Vec<Event>);
    fn link(&mut self, up: bool) -> Vec<Event>;
    fn take_tcp_events(&mut self) -> Vec<TcpEvent>;
    fn take_tcp_ready(&mut self) -> Vec<ConnId>;
    fn take_tcp_buffer_wants(&mut self) -> Vec<(ConnId, usize, usize)>;
}

impl CoreExt for Core {
    fn ingress(&mut self, frame: &[u8], now: Instant) -> Vec<Event> {
        let mut c = Collect::default();
        self.ingress_with(frame, now, &mut c);
        c.0
    }
    fn poll(&mut self, now: Instant) -> Vec<Event> {
        let mut c = Collect::default();
        self.poll_with(now, &mut c);
        c.0
    }
    fn egress(&mut self, dev: &mut impl Device, now: Instant, max: usize) -> (usize, Vec<Event>) {
        let mut c = Collect::default();
        let n = self.egress_with(dev, now, max, &mut c);
        (n, c.0)
    }
    fn link(&mut self, up: bool) -> Vec<Event> {
        let mut c = Collect::default();
        self.link_with(up, &mut c);
        c.0
    }
    fn take_tcp_events(&mut self) -> Vec<TcpEvent> {
        std::iter::from_fn(|| self.next_tcp_event()).collect()
    }
    fn take_tcp_ready(&mut self) -> Vec<ConnId> {
        std::iter::from_fn(|| self.next_tcp_ready()).collect()
    }
    fn take_tcp_buffer_wants(&mut self) -> Vec<(ConnId, usize, usize)> {
        std::iter::from_fn(|| self.next_tcp_buffer_want()).collect()
    }
}
