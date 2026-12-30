//! SGN8: the server's signal queues against a reference: order of number and then of arrival, the counts, and what each sender is
//! charged (a stash here counts the records its sender has paid for and not had back, and refuses past the sender's limit).

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::rc::Rc;

use pidtable::{
    Act, Disposition, Message, Pid, Record, Sent, Siginfo, Stash, Table, BATCH, INIT, SI_QUEUE,
    SI_USER,
};

#[global_allocator]
static A: failalloc::Failing = failalloc::Failing;

/// A sender's account: records paid for and not given back, the most it may have, and its stashes.
#[derive(Default)]
struct Account {
    used: u32,
    limit: u32,
    stashes: u32,
}

struct Paid {
    records: VecDeque<Record>,
    account: Rc<RefCell<Account>>,
}

impl Stash for Paid {
    fn push(&mut self, r: Record) -> bool {
        let mut a = self.account.borrow_mut();
        if a.used >= a.limit {
            return false;
        }
        a.used += 1;
        self.records.push_back(r);
        true
    }
    fn read(&self, max: u32, f: &mut dyn FnMut(Record)) {
        self.records.iter().take(max as usize).for_each(|&r| f(r));
    }
    fn pop(&mut self, n: u32) {
        self.records.drain(..n as usize);
        self.account.borrow_mut().used -= n;
    }
}

impl Drop for Paid {
    fn drop(&mut self) {
        let mut a = self.account.borrow_mut();
        a.used -= self.records.len() as u32;
        a.stashes -= 1;
    }
}

type T = Table<(), Paid>;

fn account(limit: u32) -> Rc<RefCell<Account>> {
    Rc::new(RefCell::new(Account {
        limit,
        ..Account::default()
    }))
}

fn stash(a: &Rc<RefCell<Account>>) -> Option<Paid> {
    a.borrow_mut().stashes += 1;
    Some(Paid {
        // (room made first: the test's own queue is not what an allocation failure is aimed at)
        records: VecDeque::with_capacity(4),
        account: a.clone(),
    })
}

/// `sigqueue`, with the stash sent when the table asks for one, as the client does.
fn send(t: &mut T, from: Pid, to: Pid, sig: u32, value: u64, a: &Rc<RefCell<Account>>) -> Sent {
    let mut none = None;
    match t
        .sigqueue(from, to, sig, SI_QUEUE, value, &mut none)
        .unwrap()
    {
        Sent::NeedStash => {
            let mut s = stash(a);
            let r = t.sigqueue(from, to, sig, SI_QUEUE, value, &mut s).unwrap();
            assert_ne!(r, Sent::NeedStash);
            r
        }
        r => r,
    }
}

fn process(t: &mut T, parent: Pid) -> Pid {
    let p = t.reserve(parent, 0, ()).unwrap();
    t.bind(p).unwrap();
    p
}

fn bit(sig: u32) -> u64 {
    1 << (sig - 1)
}

fn settle(t: &mut T) {
    while t.step(8, &mut |_, _| {}) {}
}

/// The next message to `to`, and for a batch its sender and values; written.
fn take(t: &mut T, to: Pid) -> Option<(u32, Pid, Vec<u64>)> {
    loop {
        let (pid, m) = t.next_message()?;
        let got = match m {
            Message::Queued { sig, n } => {
                let mut v = Vec::new();
                let from = t.records(pid, sig, n, &mut |r| v.push(r.value));
                Some((sig, from, v))
            }
            Message::Signal(sig) => {
                let i = t.siginfo(pid, sig);
                Some((sig, i.sender, vec![i.value]))
            }
            _ => None,
        };
        t.written(pid, m, &mut |_, _| {});
        if pid == to && got.is_some() {
            return got;
        }
    }
}

#[test]
fn queued_signals_come_lowest_number_first_and_each_number_in_order_of_arrival() {
    let mut t = T::with_queues(()).unwrap();
    let (x, y, to) = (
        process(&mut t, INIT),
        process(&mut t, INIT),
        process(&mut t, INIT),
    );
    let (ax, ay) = (account(u32::MAX), account(u32::MAX));
    t.set_sets(to, bit(34) | bit(40), 0, 0).unwrap();
    assert_eq!(send(&mut t, x, to, 40, 1, &ax), Sent::Queued);
    assert_eq!(send(&mut t, x, to, 40, 2, &ax), Sent::Queued);
    assert_eq!(send(&mut t, y, to, 40, 3, &ay), Sent::Queued);
    assert_eq!(send(&mut t, x, to, 40, 4, &ax), Sent::Queued);
    assert_eq!(send(&mut t, y, to, 34, 5, &ay), Sent::Queued);
    assert_eq!(t.info(to).unwrap().pending, bit(34) | bit(40));
    assert_eq!(take(&mut t, to), Some((34, y, vec![5])));
    assert_eq!(take(&mut t, to), Some((40, x, vec![1, 2])));
    // (one message of each signal is out at a time: the rest wait in the server, still charged)
    assert_eq!(take(&mut t, to), None);
    assert_eq!((ax.borrow().used, ay.borrow().used), (3, 2));
    t.ack(to, bit(34) | bit(40));
    assert_eq!((ax.borrow().used, ay.borrow().used), (1, 1));
    assert_eq!(take(&mut t, to), Some((40, y, vec![3])));
    t.ack(to, bit(40));
    assert_eq!(take(&mut t, to), Some((40, x, vec![4])));
    t.ack(to, bit(40));
    assert_eq!(take(&mut t, to), None);
    assert_eq!(t.info(to).unwrap().pending, 0);
    assert_eq!((ax.borrow().used, ay.borrow().used), (0, 0));
    assert_eq!((ax.borrow().stashes, ay.borrow().stashes), (0, 0));
    assert_eq!(t.queue_totals(), (0, 0));
}

#[test]
fn a_batch_is_at_most_thirty_two() {
    let mut t = T::with_queues(()).unwrap();
    let (x, to) = (process(&mut t, INIT), process(&mut t, INIT));
    let a = account(u32::MAX);
    t.set_sets(to, 0, 0, bit(34)).unwrap();
    for v in 0..80 {
        assert_eq!(send(&mut t, x, to, 34, v, &a), Sent::Queued);
    }
    let mut next = 0;
    while let Some((_, _, v)) = take(&mut t, to) {
        assert!(v.len() <= BATCH as usize);
        for value in v {
            assert_eq!(value, next);
            next += 1;
        }
        t.ack(to, bit(34));
    }
    assert_eq!(next, 80);
    assert_eq!(a.borrow().used, 0);
}

#[test]
fn a_sender_at_its_limit_is_refused_and_nothing_is_left() {
    let mut t = T::with_queues(()).unwrap();
    let (x, y, to) = (
        process(&mut t, INIT),
        process(&mut t, INIT),
        process(&mut t, INIT),
    );
    let (ax, ay, nothing) = (account(3), account(u32::MAX), account(0));
    t.set_sets(to, bit(34), 0, 0).unwrap();
    for v in 0..3 {
        assert_eq!(send(&mut t, x, to, 34, v, &ax), Sent::Queued);
    }
    assert_eq!(send(&mut t, x, to, 34, 3, &ax), Sent::Limit);
    // (a new stash that cannot take its first record goes)
    assert_eq!(
        send(&mut t, x, to, 35, 3, &nothing),
        Sent::Told(
            Disposition::Default,
            Act::Kill(pidtable::SIGNALED_BASE - 35)
        )
    );
    assert_eq!(send(&mut t, y, to, 34, 9, &nothing), Sent::Limit);
    assert_eq!(nothing.borrow().stashes, 0);
    // another sender is not hurt, and the target has all that were taken
    assert_eq!(send(&mut t, y, to, 34, 7, &ay), Sent::Queued);
    assert_eq!(take(&mut t, to), Some((34, x, vec![0, 1, 2])));
    t.ack(to, bit(34));
    assert_eq!(send(&mut t, x, to, 34, 8, &ax), Sent::Queued);
    assert_eq!(take(&mut t, to), Some((34, y, vec![7])));
    t.ack(to, bit(34));
    assert_eq!(take(&mut t, to), Some((34, x, vec![8])));
}

#[test]
fn a_standard_signal_keeps_one_bit_and_the_first_siginfo() {
    let mut t = T::with_queues(()).unwrap();
    let (x, y, to) = (
        process(&mut t, INIT),
        process(&mut t, INIT),
        process(&mut t, INIT),
    );
    let a = account(0);
    t.set_sets(to, 0, 0, bit(10)).unwrap();
    assert_eq!(
        send(&mut t, x, to, 10, 1, &a),
        Sent::Told(Disposition::Kept, Act::Nothing)
    );
    assert_eq!(
        send(&mut t, y, to, 10, 2, &a),
        Sent::Told(Disposition::Kept, Act::Nothing)
    );
    t.signal(y, to, 10).unwrap();
    assert_eq!(take(&mut t, to), Some((10, x, vec![1])));
    // (one that comes after it was written is the next instance's)
    assert_eq!(
        send(&mut t, y, to, 10, 3, &a),
        Sent::Told(Disposition::Kept, Act::Nothing)
    );
    t.ack(to, bit(10));
    assert_eq!(take(&mut t, to), Some((10, y, vec![3])));
    assert_eq!(
        t.siginfo(to, 10),
        Siginfo {
            sender: y,
            code: SI_QUEUE,
            value: 3
        }
    );
    t.ack(to, bit(10));
    t.signal(x, to, 10).unwrap();
    assert_eq!(
        t.siginfo(to, 10),
        Siginfo {
            sender: x,
            code: SI_USER,
            value: 0
        }
    );
    assert_eq!(a.borrow().used, 0);
}

#[test]
fn a_real_time_signal_raised_with_no_record_is_one_instance() {
    let mut t = T::with_queues(()).unwrap();
    let (x, to) = (process(&mut t, INIT), process(&mut t, INIT));
    let a = account(u32::MAX);
    t.set_sets(to, bit(34), 0, 0).unwrap();
    t.raise_from(x, to, 34);
    t.raise_from(x, to, 34);
    assert_eq!(send(&mut t, x, to, 34, 5, &a), Sent::Queued);
    assert_eq!(take(&mut t, to), Some((34, x, vec![0])));
    t.ack(to, bit(34));
    assert_eq!(take(&mut t, to), Some((34, x, vec![5])));
    // (one raised while records are out stays)
    t.raise_from(x, to, 34);
    t.ack(to, bit(34));
    assert_eq!(take(&mut t, to), Some((34, x, vec![0])));
    t.ack(to, bit(34));
    assert_eq!(t.info(to).unwrap().pending, 0);
}

#[test]
fn ignoring_and_ending_give_every_charge_back() {
    let mut t = T::with_queues(()).unwrap();
    let (x, to) = (process(&mut t, INIT), process(&mut t, INIT));
    let a = account(u32::MAX);
    t.set_sets(to, bit(34) | bit(35), 0, 0).unwrap();
    for v in 0..50 {
        send(&mut t, x, to, 34, v, &a);
        send(&mut t, x, to, 35, v, &a);
    }
    // (ignored from now on: discarded, blocked or not)
    t.set_sets(to, 0, bit(34), bit(34) | bit(35)).unwrap();
    settle(&mut t);
    assert_eq!(a.borrow().used, 50);
    assert!(take(&mut t, to).is_some());
    t.set_sets(to, 0, bit(34), 0).unwrap();
    t.set_sets(to, bit(34), 0, 0).unwrap();
    // (sent after the ignoring was asked for: it stays)
    assert_eq!(send(&mut t, x, to, 34, 1000, &a), Sent::Queued);
    settle(&mut t);
    assert_eq!(a.borrow().used, 51);
    // (the message of the discarded ones is acknowledged: it takes none of the new)
    t.ack(to, bit(34) | bit(35));
    t.set_sets(to, bit(34) | bit(35), 0, 0).unwrap();
    let mut left = Vec::new();
    while let Some((sig, _, v)) = take(&mut t, to) {
        left.extend(v.into_iter().map(|v| (sig, v)));
        t.ack(to, bit(sig));
    }
    assert_eq!(left.iter().filter(|x| x.0 == 34).count(), 1);
    assert_eq!(a.borrow().used, 0);
    for v in 0..40 {
        send(&mut t, x, to, 34, v, &a);
    }
    t.exit(to, 0, &mut |_, _| {});
    settle(&mut t);
    assert_eq!((a.borrow().used, a.borrow().stashes), (0, 0));
}

#[test]
fn a_fetched_batch_is_the_same_until_it_is_acknowledged() {
    let mut t = T::with_queues(()).unwrap();
    let (x, to) = (process(&mut t, INIT), process(&mut t, INIT));
    let a = account(u32::MAX);
    t.set_sets(to, bit(34), 0, 0).unwrap();
    send(&mut t, x, to, 34, 1, &a);
    t.hold(to);
    assert_eq!(t.next_message(), Some((to, Message::Ask)));
    t.written(to, Message::Ask, &mut |_, _| {});
    let got = t.fetch(to, 0, &mut |_, _| {});
    assert_eq!(got, (Some(Message::Queued { sig: 34, n: 1 }), 1));
    send(&mut t, x, to, 34, 2, &a);
    assert_eq!(t.fetch(to, 0, &mut |_, _| {}), got);
    let mut v = Vec::new();
    t.records(to, 34, 1, &mut |r| v.push(r.value));
    assert_eq!(v, [1]);
    assert_eq!(a.borrow().used, 2);
    t.ack(to, bit(34));
    assert_eq!(a.borrow().used, 1);
}

#[test]
fn a_kept_default_one_applies_when_its_target_is_bound() {
    let mut t = T::with_queues(()).unwrap();
    let x = process(&mut t, INIT);
    let to = t.reserve(x, 0, ()).unwrap();
    let a = account(u32::MAX);
    assert_eq!(send(&mut t, x, to, 34, 1, &a), Sent::Queued);
    t.bind(to).unwrap();
    assert_eq!(t.held(to), Some(Act::Kill(pidtable::SIGNALED_BASE - 34)));
    t.exit(to, 0, &mut |_, _| {});
    settle(&mut t);
    assert_eq!(a.borrow().used, 0);
}

#[test]
fn a_refused_allocation_queues_nothing_and_charges_nothing() {
    for n in 1..100 {
        let mut t = T::with_queues(()).unwrap();
        let (x, to) = (process(&mut t, INIT), process(&mut t, INIT));
        let a = account(u32::MAX);
        t.set_sets(to, bit(34), 0, 0).unwrap();
        let mut s = stash(&a);
        failalloc::start(n);
        failalloc::arm();
        let r = t.sigqueue(x, to, 34, SI_QUEUE, 1, &mut s);
        let made = failalloc::disarm();
        match r {
            Ok(r) => {
                assert!(made < n);
                assert_eq!(r, Sent::Queued);
                return;
            }
            Err(e) => {
                assert_eq!(e, pidtable::Error::NoMemory);
                drop(s);
                assert_eq!((a.borrow().used, a.borrow().stashes), (0, 0));
                assert_eq!(t.info(to).unwrap().pending, 0);
                assert_eq!(t.queue_totals(), (0, 0));
            }
        }
    }
    panic!("never succeeded");
}

/// The reference: each target's records, per signal, in order of arrival.
#[derive(Default)]
struct Model {
    queued: BTreeMap<(Pid, u32), VecDeque<(Pid, u64)>>,
    out: BTreeMap<(Pid, u32), usize>,
}

#[test]
fn random_sends_takes_ignores_and_ends_match_the_reference() {
    for seed in 1..60u64 {
        let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        let mut rng = move |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n
        };
        let mut t = T::with_queues(()).unwrap();
        let sigs = [34u32, 35, 50, 64];
        let all: u64 = sigs.iter().map(|&s| bit(s)).sum();
        let mut procs = Vec::new();
        let mut accounts = BTreeMap::new();
        for _ in 0..4 {
            let p = process(&mut t, INIT);
            t.set_sets(p, all, 0, 0).unwrap();
            accounts.insert(p, account(10 + rng(60) as u32));
            procs.push(p);
        }
        let mut m = Model::default();
        let mut value = 0;
        for _ in 0..3000 {
            match rng(20) {
                0..=10 => {
                    let (from, to) = (procs[rng(4) as usize], procs[rng(4) as usize]);
                    let sig = sigs[rng(4) as usize];
                    value += 1;
                    let a = &accounts[&from];
                    let room = a.borrow().used < a.borrow().limit;
                    let r = send(&mut t, from, to, sig, value, a);
                    if room {
                        assert_eq!(r, Sent::Queued, "seed {seed}");
                        m.queued
                            .entry((to, sig))
                            .or_default()
                            .push_back((from, value));
                    } else {
                        assert_eq!(r, Sent::Limit, "seed {seed}");
                    }
                }
                11..=14 => {
                    let to = procs[rng(4) as usize];
                    // (the lowest signal with nothing out comes first)
                    let next = sigs.iter().copied().find(|&s| {
                        !m.out.contains_key(&(to, s))
                            && m.queued.get(&(to, s)).is_some_and(|q| !q.is_empty())
                    });
                    let mut got = None;
                    // (messages for the others are taken as the server writes them, and kept in the model the same way)
                    while let Some((pid, msg)) = t.next_message() {
                        if let Message::Queued { sig, n } = msg {
                            let mut v = Vec::new();
                            let from = t.records(pid, sig, n, &mut |r| v.push(r.value));
                            let q = &m.queued[&(pid, sig)];
                            let want: Vec<u64> = q
                                .iter()
                                .take_while(|r| r.0 == from)
                                .take(BATCH as usize)
                                .map(|r| r.1)
                                .collect();
                            assert_eq!(v, want, "seed {seed}: {sig} to {pid}");
                            assert!(!m.out.contains_key(&(pid, sig)));
                            m.out.insert((pid, sig), v.len());
                            if pid == to && got.is_none() {
                                got = Some(sig);
                            }
                        }
                        t.written(pid, msg, &mut |_, _| {});
                    }
                    assert_eq!(got, next, "seed {seed}: the lowest first");
                }
                15..=17 => {
                    let to = procs[rng(4) as usize];
                    let sig = sigs[rng(4) as usize];
                    t.ack(to, bit(sig));
                    if let Some(n) = m.out.remove(&(to, sig)) {
                        let q = m.queued.get_mut(&(to, sig)).unwrap();
                        q.drain(..n.min(q.len()));
                    }
                }
                18 => {
                    let to = procs[rng(4) as usize];
                    let sig = sigs[rng(4) as usize];
                    t.set_sets(to, all & !bit(sig), bit(sig), 0).unwrap();
                    settle(&mut t);
                    t.set_sets(to, all, 0, 0).unwrap();
                    if let Some(q) = m.queued.get_mut(&(to, sig)) {
                        q.clear();
                    }
                    // (the message out stays out until it is acknowledged)
                    if let Some(n) = m.out.get_mut(&(to, sig)) {
                        *n = 0;
                    }
                }
                _ => {
                    let i = rng(4) as usize;
                    let gone = procs[i];
                    t.exit(gone, 0, &mut |_, _| {});
                    t.reap(INIT, gone, &mut |_, _| {});
                    settle(&mut t);
                    m.queued.retain(|k, _| k.0 != gone);
                    m.out.retain(|k, _| k.0 != gone);
                    let p = process(&mut t, INIT);
                    t.set_sets(p, all, 0, 0).unwrap();
                    // (the sender's end gives nothing back: what it queued stays queued, and charged to it)
                    accounts.insert(p, account(10 + rng(60) as u32));
                    procs[i] = p;
                }
            }
            for &p in &procs {
                let charged: usize = m.queued.values().flatten().filter(|r| r.0 == p).count();
                assert_eq!(accounts[&p].borrow().used as usize, charged, "seed {seed}");
                let pending: u64 = sigs
                    .iter()
                    .filter(|&&s| m.queued.get(&(p, s)).is_some_and(|q| !q.is_empty()))
                    .map(|&s| bit(s))
                    .sum();
                assert_eq!(t.info(p).unwrap().pending, pending, "seed {seed}");
            }
        }
        for &p in &procs {
            t.exit(p, 0, &mut |_, _| {});
        }
        settle(&mut t);
        assert_eq!(t.queue_totals(), (0, 0), "seed {seed}");
        for a in accounts.values() {
            assert_eq!((a.borrow().used, a.borrow().stashes), (0, 0));
        }
    }
}

/// SGN9: the records are the server's until they are acknowledged, so an `exec` loses none and repeats none: what was written to the old
/// image and not acknowledged goes to the new one; during the `exec` nothing is written; an abandoned one goes on as it was.
#[test]
fn queued_signals_survive_an_exec_in_order_once_each() {
    for abort in [false, true] {
        let mut t = T::with_queues(()).unwrap();
        let (x, y, to) = (
            process(&mut t, INIT),
            process(&mut t, INIT),
            process(&mut t, INIT),
        );
        let (ax, ay) = (account(u32::MAX), account(u32::MAX));
        t.set_sets(to, bit(34), 0, bit(34)).unwrap();
        for v in 0..40 {
            send(&mut t, x, to, 34, v, &ax);
        }
        // (the first 32 are written and not acknowledged)
        let (_, _, first) = take(&mut t, to).unwrap();
        assert_eq!(first, (0..32).collect::<Vec<_>>());
        t.exec_prepare(to).unwrap();
        // (the old image had used five of them, and gives the batch back)
        t.returned(to, 34, 5);
        for v in 40..50 {
            send(&mut t, y, to, 34, v, &ay);
        }
        assert_eq!(take(&mut t, to), None);
        let mut got = first[..5].to_vec();
        if abort {
            t.exec_abort(to);
        } else {
            t.exec_commit(to, bit(34), 0).unwrap();
        }
        while let Some((sig, _, v)) = take(&mut t, to) {
            got.extend(v);
            t.ack(to, bit(sig));
        }
        assert_eq!(got, (0..50).collect::<Vec<_>>(), "abort {abort}");
        assert_eq!((ax.borrow().used, ay.borrow().used), (0, 0));
    }
}

#[test]
fn a_later_ignoring_does_not_widen_the_discarding_of_an_earlier_one() {
    let mut t = T::with_queues(()).unwrap();
    let (x, to) = (process(&mut t, INIT), process(&mut t, INIT));
    let a = account(u32::MAX);
    t.set_sets(to, bit(34) | bit(35), 0, 0).unwrap();
    for v in 0..600 {
        send(&mut t, x, to, 34, v, &a);
    }
    send(&mut t, x, to, 35, 0, &a);
    t.set_sets(to, bit(35), bit(34), 0).unwrap();
    // (some of the discarding is done, not all)
    t.step(8, &mut |_, _| {});
    t.set_sets(to, bit(34) | bit(35), 0, 0).unwrap();
    assert_eq!(send(&mut t, x, to, 34, 7777, &a), Sent::Queued);
    t.set_sets(to, bit(34), bit(35), 0).unwrap();
    settle(&mut t);
    let mut left = Vec::new();
    while let Some((sig, _, v)) = take(&mut t, to) {
        left.extend(v.into_iter().map(|v| (sig, v)));
        t.ack(to, bit(sig));
    }
    assert!(left.contains(&(34, 7777)), "{left:?}");
    assert!(!left.iter().any(|&(sig, _)| sig == 35));
    assert_eq!(a.borrow().used, 0);
}

#[test]
fn a_batch_says_whether_more_are_behind_it() {
    let mut t = T::with_queues(()).unwrap();
    let (x, y, to) = (
        process(&mut t, INIT),
        process(&mut t, INIT),
        process(&mut t, INIT),
    );
    let (a, b) = (account(u32::MAX), account(u32::MAX));
    t.set_sets(to, bit(34), 0, 0).unwrap();
    for v in 0..u64::from(BATCH) {
        send(&mut t, x, to, 34, v, &a);
    }
    assert!(!t.behind(to, 34, BATCH));
    send(&mut t, x, to, 34, 100, &a);
    assert!(t.behind(to, 34, BATCH));
    assert!(t.behind(to, 34, BATCH - 1));
    let (_, _, v) = take(&mut t, to).unwrap();
    assert_eq!(v.len(), BATCH as usize);
    t.ack(to, bit(34));
    assert!(!t.behind(to, 34, 1));
    // (another sender's, later, is behind too)
    send(&mut t, y, to, 34, 200, &b);
    assert!(t.behind(to, 34, 1));
}
