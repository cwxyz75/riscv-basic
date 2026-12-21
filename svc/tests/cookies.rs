//! The cookie table of a stream endpoint channel (OD207): a repeated `Connect` or `Accept` cookie is acted on once, the first notice
//! is sent again, the handles of a repeat are closed, and the table is bounded (`MAX_ANSWERED`) and charged to the connection's account.
//!
//! The toy stack below is what netd does: ask the table first, act only on `New`, and record the notice it sends. `connections` is
//! the effect (one per acted-on request); `closed_handles` counts the handles of requests that were not acted on.

use svc::cookies::MAX_ANSWERED;
use svc::cookies::{ENTRY_BYTES, RESERVE};
use svc::{Accounts, ConnTable, CookieBegin, Limits, ROOT};

const POOL: Limits = Limits {
    conns: 64,
    held_bytes: 64 * 1024,
    inflight: 64,
    stream_bytes: 0,
    file_bytes: u32::MAX,
};

struct Stack {
    accounts: Accounts,
    conns: ConnTable<()>,
    connections: u32,
    closed_handles: u32,
    /// Notices sent to the client, in order.
    sent: Vec<Vec<u8>>,
    /// Mutation switch: a stack that ignores the cookie.
    ignore_cookies: bool,
}

impl Stack {
    fn new(pool: Limits) -> Stack {
        Stack {
            accounts: Accounts::new(pool).unwrap(),
            conns: ConnTable::new(),
            connections: 0,
            closed_handles: 0,
            sent: Vec::new(),
            ignore_cookies: false,
        }
    }

    fn open(&mut self) -> u64 {
        self.conns.insert(&mut self.accounts, ROOT, ()).unwrap()
    }

    /// A request carrying `handles` handles arrives. Returns what was decided.
    fn request(&mut self, key: u64, cookie: u32, handles: u32) -> CookieBegin {
        let begin = if self.ignore_cookies {
            CookieBegin::New
        } else {
            self.conns
                .begin_cookie(&mut self.accounts, key, cookie)
                .unwrap()
        };
        match &begin {
            CookieBegin::New => self.connections += 1,
            CookieBegin::Replay(bytes) => {
                self.closed_handles += handles;
                self.sent.push(bytes.to_vec());
            }
            CookieBegin::InFlight | CookieBegin::Quota | CookieBegin::NoMemory => {
                self.closed_handles += handles
            }
        }
        begin
    }

    /// The stack sends the notice that answers `cookie`.
    fn answer(&mut self, key: u64, cookie: u32, notice: &[u8]) {
        if !self.ignore_cookies {
            self.conns
                .record_cookie(&mut self.accounts, key, cookie, notice);
        }
        self.sent.push(notice.to_vec());
    }

    fn held(&self) -> u32 {
        self.accounts.usage(ROOT).unwrap().1
    }
}

#[test]
fn a_repeated_accept_cookie_is_one_accept_and_one_accepted() {
    let mut s = Stack::new(POOL);
    let k = s.open();
    assert_eq!(s.request(k, 7, 2), CookieBegin::New);
    // the repeat arrives while the first is still posted: its handles are closed and nothing is acted on
    assert_eq!(s.request(k, 7, 2), CookieBegin::InFlight);
    assert_eq!((s.connections, s.closed_handles), (1, 2));
    // the one notice answers both
    s.answer(k, 7, b"accepted-7");
    assert_eq!(s.sent, vec![b"accepted-7".to_vec()]);
}

#[test]
fn a_repeat_after_the_answer_gets_the_same_notice_again() {
    let mut s = Stack::new(POOL);
    let k = s.open();
    assert_eq!(s.request(k, 7, 2), CookieBegin::New);
    s.answer(k, 7, b"accepted-7");
    assert_eq!(
        s.request(k, 7, 2),
        CookieBegin::Replay(svc::cookies::Notice::new(b"accepted-7").unwrap())
    );
    assert_eq!(s.connections, 1, "one connection");
    assert_eq!(s.closed_handles, 2, "the repeat's handles are closed");
    assert_eq!(s.sent, vec![b"accepted-7".to_vec(), b"accepted-7".to_vec()]);
    // a fresh cookie is a second accept
    assert_eq!(s.request(k, 8, 2), CookieBegin::New);
    assert_eq!(s.connections, 2);
}

#[test]
fn a_repeated_connect_cookie_makes_one_connection_and_a_failure_replays_too() {
    let mut s = Stack::new(POOL);
    let k = s.open();
    assert_eq!(s.request(k, 1, 1), CookieBegin::New);
    s.answer(k, 1, b"connected-1");
    assert_eq!(
        s.request(k, 1, 1),
        CookieBegin::Replay(svc::cookies::Notice::new(b"connected-1").unwrap())
    );
    assert_eq!(s.connections, 1);
    assert_eq!(s.closed_handles, 1);
    // a different channel has its own cookies
    let k2 = s.open();
    assert_eq!(s.request(k2, 1, 1), CookieBegin::New);
    s.answer(k2, 1, b"failed-1");
    assert_eq!(
        s.request(k2, 1, 1),
        CookieBegin::Replay(svc::cookies::Notice::new(b"failed-1").unwrap())
    );
}

#[test]
fn the_table_keeps_the_last_sixteen_answered_and_every_pending_one() {
    let mut s = Stack::new(POOL);
    let k = s.open();
    // one pending cookie, then more answered ones than the bound
    assert_eq!(s.request(k, 1000, 0), CookieBegin::New);
    for c in 0..(MAX_ANSWERED as u32 + 4) {
        assert_eq!(s.request(k, c, 0), CookieBegin::New);
        s.answer(k, c, &c.to_le_bytes());
    }
    let (n, bytes) = s.conns.cookies_held(k).unwrap();
    assert_eq!(n, MAX_ANSWERED + 1, "sixteen answered and the pending one");
    assert_eq!(bytes, (n as u32) * (ENTRY_BYTES + RESERVE));
    // the newest answered one is still replayed; the pending one is still known
    let last = MAX_ANSWERED as u32 + 3;
    assert_eq!(
        s.request(k, last, 0),
        CookieBegin::Replay(svc::cookies::Notice::new(&last.to_le_bytes()).unwrap())
    );
    assert_eq!(s.request(k, 1000, 0), CookieBegin::InFlight);
    // the oldest answered ones are forgotten (a repeat of them is acted on as new)
    assert_eq!(s.request(k, 0, 0), CookieBegin::New);
}

#[test]
fn the_charge_is_the_connections_and_goes_when_the_channel_does() {
    let mut s = Stack::new(POOL);
    let k = s.open();
    let before = s.held();
    for c in 1..=3u32 {
        assert_eq!(s.request(k, c, 0), CookieBegin::New);
        s.answer(k, c, b"n");
    }
    assert_eq!(s.held() - before, 3 * (ENTRY_BYTES + RESERVE));
    // a forgotten (cancelled) pending accept gives its entry back
    assert_eq!(s.request(k, 9, 0), CookieBegin::New);
    s.conns.forget_cookie(&mut s.accounts, k, 9);
    assert_eq!(s.held() - before, 3 * (ENTRY_BYTES + RESERVE));
    assert_eq!(
        s.request(k, 9, 0),
        CookieBegin::New,
        "a forgotten cookie is new"
    );
    s.conns.remove(&mut s.accounts, k);
    assert_eq!(s.held(), 0, "nothing stays charged when the channel ends");
}

#[test]
fn an_account_without_room_refuses_and_forgets_answered_ones_first() {
    let room = 2 * (ENTRY_BYTES + RESERVE);
    let mut s = Stack::new(Limits {
        held_bytes: room,
        ..POOL
    });
    let k = s.open();
    assert_eq!(s.request(k, 1, 0), CookieBegin::New);
    assert_eq!(s.request(k, 2, 0), CookieBegin::New);
    // both pending, no room, nothing answered to forget: refused without acting
    assert_eq!(s.request(k, 3, 0), CookieBegin::Quota);
    assert_eq!(s.connections, 2);
    // once one is answered, a new cookie takes its place
    s.answer(k, 1, b"a");
    assert_eq!(s.request(k, 3, 0), CookieBegin::New);
    assert_eq!(s.conns.cookies_held(k).unwrap().0, 2);
}

#[test]
fn a_refused_request_repeated_gets_the_same_refusal_again() {
    let mut s = Stack::new(POOL);
    let k = s.open();
    assert_eq!(s.request(k, 5, 2), CookieBegin::New);
    // the request is refused: the failure notice is the answer, and it is remembered like any other
    s.answer(k, 5, b"failed-quota");
    assert_eq!(
        s.request(k, 5, 2),
        CookieBegin::Replay(svc::cookies::Notice::new(b"failed-quota").unwrap())
    );
    assert_eq!(
        s.request(k, 5, 2),
        CookieBegin::Replay(svc::cookies::Notice::new(b"failed-quota").unwrap())
    );
    assert_eq!(s.connections, 1, "never acted on twice");
}

#[test]
fn a_cancelled_pending_cookie_is_forgotten_and_a_new_one_works_but_an_answered_one_stays() {
    let mut s = Stack::new(POOL);
    let k = s.open();
    assert_eq!(s.request(k, 1, 0), CookieBegin::New);
    assert_eq!(s.request(k, 2, 0), CookieBegin::New);
    s.answer(k, 2, b"two");
    let before = s.held();
    s.conns.forget_cookie(&mut s.accounts, k, 1);
    s.conns.forget_cookie(&mut s.accounts, k, 2);
    assert_eq!(
        before - s.held(),
        ENTRY_BYTES + RESERVE,
        "only the pending one went"
    );
    assert_eq!(s.request(k, 3, 0), CookieBegin::New, "a new cookie works");
    assert_eq!(
        s.request(k, 2, 0),
        CookieBegin::Replay(svc::cookies::Notice::new(b"two").unwrap())
    );
}

/// NLIM3: a listener's posted accepts have no count, so a table holds as many pending cookies as the account has room for, and each
/// `begin`, `record` and `forget` is a lookup: 300,000 pending cookies begun, half answered, half forgotten in well under the time a scan
/// of the entries would take (tens of billions of entry reads), and the account is whole at the end.
#[test]
fn a_table_of_many_pending_cookies_is_indexed() {
    use svc::CookieTable;
    let big = Limits {
        conns: 64,
        held_bytes: u32::MAX,
        inflight: 64,
        stream_bytes: 0,
        file_bytes: u32::MAX,
    };
    let mut accounts = Accounts::new(big).unwrap();
    let mut t = CookieTable::new();
    let n = 300_000u32;
    let start = std::time::Instant::now();
    for c in 1..=n {
        assert_eq!(t.begin(&mut accounts, ROOT, c), CookieBegin::New);
    }
    for c in (1..=n).step_by(2) {
        t.record(&mut accounts, ROOT, c, b"n");
        assert!(matches!(
            t.begin(&mut accounts, ROOT, c),
            CookieBegin::Replay(_)
        ));
    }
    for c in (2..=n).step_by(2) {
        t.forget(&mut accounts, ROOT, c);
    }
    assert_eq!(t.len(), (n / 2) as usize);
    assert!(
        start.elapsed() < std::time::Duration::from_secs(20),
        "a scan of the entries on each call would be quadratic: {:?}",
        start.elapsed()
    );
    t.release_all(&mut accounts, ROOT);
    assert!(t.is_empty());
}
