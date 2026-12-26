//! S9 step 1: the stream data-path prototype (S9-SPEC 4.7). Included by `suite.rs` as a child module (it uses the suite's
//! helpers). No TCP is involved: these tests pin what the proposal of S9-SPEC 4 relies on the kernel doing for a socket
//! pair that a *client* creates and hands to a *server*, and they print the numbers the owner decides on (`##PROTO`).
//!
//! The "client" and the "server" are children running the socket hand (`crash.rs` behaviour 70) in jobs of their own, so
//! the jobs' ledgers (`object_get_info`'s JOB topic, selector 5: IPC bytes) show who is charged. Where the test needs the server to be the
//! program under test (the stack's side of a stream), the suite process itself plays the server, in the root job.
use super::*;
#[path = "storm_pattern.rs"]
mod storm_pattern;
use storm_pattern::{msg_byte, msg_len, stream_byte};

const MAX: u64 = u64::MAX;
/// A job with an IPC byte limit and nothing else limited.
pub(crate) fn ipc_job(root: u64, ipc: u64) -> Result<u64, Detail> {
    Ok(ok(
        sys::job_create(root, &[MAX, MAX, MAX, MAX, MAX, ipc, 0, u64::MAX]),
        "an IPC-limited job",
    )?
    .a1 as u64)
}

/// A socket hand: a child that obeys one-letter commands on its bootstrap channel.
pub(crate) struct Hand {
    pub(crate) proc: u64,
    pub(crate) ch: u64,
}

pub(crate) struct Reply {
    pub(crate) a: u32,
    pub(crate) status: i32,
    /// The reply's last word (`'Q'`: the running hash).
    pub(crate) c: u32,
    pub(crate) handle: Option<u64>,
}

impl Hand {
    pub(crate) fn start(job: u64) -> Result<Hand, Detail> {
        Hand::start_as(job, 70)
    }

    /// A child running behaviour `arg` of `crash.rs` (70 is the socket hand, 174 the accepter), in `job`.
    pub(crate) fn start_as(job: u64, arg: u64) -> Result<Hand, Detail> {
        let (proc, ch) = launch_image_in(IMAGE.load(Ordering::Relaxed), arg, job)?;
        Ok(Hand { proc, ch })
    }

    /// Send the command `cmd` followed by `data` (and a handle) without waiting for the answer.
    pub(crate) fn send_data(&self, cmd: u8, data: &[u8], h: Option<u64>) -> Outcome {
        let mut m = alloc::vec![cmd];
        m.extend_from_slice(data);
        let hs = [h.unwrap_or(0)];
        ok(
            sys::channel_write(
                self.ch,
                m.as_ptr(),
                m.len(),
                hs.as_ptr(),
                usize::from(h.is_some()),
            ),
            "send a command",
        )?;
        Ok(())
    }

    /// Send a command (`cmd`, `n`, and an optional handle) without waiting for the reply.
    pub(crate) fn send(&self, cmd: u8, n: u8, h: Option<u64>) -> Outcome {
        let m = [cmd, n];
        let hs = [h.unwrap_or(0)];
        ok(
            sys::channel_write(
                self.ch,
                m.as_ptr(),
                2,
                hs.as_ptr(),
                usize::from(h.is_some()),
            ),
            "send a command",
        )?;
        Ok(())
    }

    fn reply(&self) -> Result<Reply, Detail> {
        self.reply_within(5000)
    }

    /// The hand's answer, waiting `ms` for it.
    pub(crate) fn reply_within(&self, ms: u64) -> Result<Reply, Detail> {
        let r = sys::object_wait(
            self.ch,
            sig::READABLE | sig::PEER_CLOSED,
            sys::clock_get() + ms,
        );
        ensure_eq!(r.status, 0, "the hand answered in time");
        let mut b = [0u8; 13];
        let mut h = [0u64; 1];
        let r = sys::channel_read(self.ch, b.as_mut_ptr(), 13, h.as_mut_ptr(), 1);
        ensure_eq!((r.status, r.a1), (0, 13), "a reply of 13 bytes");
        Ok(Reply {
            a: u32::from_le_bytes([b[1], b[2], b[3], b[4]]),
            status: i32::from_le_bytes([b[5], b[6], b[7], b[8]]),
            c: u32::from_le_bytes([b[9], b[10], b[11], b[12]]),
            handle: (r.a2 == 1).then_some(h[0]),
        })
    }

    pub(crate) fn cmd(&self, cmd: u8, n: u8, h: Option<u64>) -> Result<Reply, Detail> {
        self.send(cmd, n, h)?;
        self.reply()
    }

    pub(crate) fn finish(self) {
        let _ = self.send(b'X', 0, None);
        let _ = wait_ended(self.proc, 3000);
        sys::handle_close(self.proc);
        sys::handle_close(self.ch);
    }
}

pub(crate) fn ipc_used(j: u64) -> Result<u64, Detail> {
    Ok(job_use(j, R::IpcBytes)?.0)
}

/// IPK2: the kernel bytes the job holds (a socket's pages are the maker's kernel bytes, not queued IPC bytes).
pub(crate) fn kernel_used(j: u64) -> Result<u64, Detail> {
    Ok(job_use(j, R::KernelBytes)?.0)
}

const KIB: u64 = 1024;

/// P1, both variants: who is charged for the bytes queued in a socket pair, before and after the end changed hands (IPK2: the pages are the maker's kernel bytes).
fn charged_to(client_creates: bool) -> Outcome {
    let root = root_job()?;
    let jc = ipc_job(root, 1024 * KIB)?;
    let js = ipc_job(root, 1024 * KIB)?;
    let client = Hand::start(jc)?;
    let server = Hand::start(js)?;
    let (creator, other, creator_job, other_job) = if client_creates {
        (&client, &server, jc, js)
    } else {
        (&server, &client, js, jc)
    };
    let (c0, o0) = (kernel_used(creator_job)?, kernel_used(other_job)?);
    let end = creator.cmd(b'C', 0, None)?.handle;
    ensure!(end.is_some(), "the creator sent an end back");
    // hand the end over: it moves to the other process, the creator keeps the other end
    ensure_eq!(other.cmd(b'H', 0, end)?.status, 0, "the end changed hands");
    // 64 KiB into each direction: 16 units of 4 KiB from each side (the first page of each end's queue is its reserve, paid with the pair)
    let w1 = creator.cmd(b'W', 16, None)?;
    let w2 = other.cmd(b'W', 16, None)?;
    ensure_eq!(
        (w1.status, w1.a),
        (0, 64 * 1024),
        "64 KiB queued by the creator"
    );
    ensure_eq!(
        (w2.status, w2.a),
        (0, 64 * 1024),
        "64 KiB queued by the other side"
    );
    let (c1, o1) = (kernel_used(creator_job)?, kernel_used(other_job)?);
    let who = if client_creates { "client" } else { "server" };
    println!(
        "##PROTO p1 creator={who} creator_job_delta={} other_job_delta={}",
        c1 as i64 - c0 as i64,
        o1 as i64 - o0 as i64
    );
    ensure!(
        c1 >= c0 + 120 * KIB && c1 <= c0 + 190 * KIB, // (IPK2: 32 pages of 4,364 bytes, the two ends' reserves, floors and claim lists)
        "the creator's job holds both directions' 64 KiB, as pages, and the pair ({c0} -> {c1})"
    );
    ensure!(
        o1 <= o0 + 8 * KIB,
        "the other job's ledger did not move for the bytes ({o0} -> {o1})"
    );
    // the other side lets go of its end (it exits): what was queued toward it is freed, the creator's own direction stays
    // (T308: `finish_ref` waits for the process's TERMINATED, after which what its end held is credited: one reading)
    other.finish_ref();
    let u = kernel_used(creator_job)?;
    ensure!(
        u <= c0 + 64 * KIB + 40 * KIB,
        "the bytes queued toward the closed end were freed ({u})"
    );
    creator.finish_ref();
    ensure_eq!(
        ipc_used(creator_job)?,
        0,
        "no queued IPC bytes: a socket's data is pages"
    );
    job_is(creator_job, R::KernelBytes, 0).or_else(|_| {
        // (a few hundred bytes of channel messages may linger a moment; the bound is what matters)
        let u = kernel_used(creator_job)?;
        ensure!(u <= c0 + 8 * KIB, "the creator's job ledger came back: {u}");
        Ok(())
    })?;
    sys::handle_close(client.proc);
    sys::handle_close(client.ch);
    sys::handle_close(server.proc);
    sys::handle_close(server.ch);
    sys::handle_close(jc);
    sys::handle_close(js);
    sys::handle_close(root);
    Ok(())
}

impl Hand {
    /// Ask the hand to exit and wait for it, keeping the handles (the caller closes them).
    fn finish_ref(&self) {
        let _ = self.send(b'X', 0, None);
        let _ = wait_ended(self.proc, 3000);
    }
}

pub fn stream_buffers_are_charged_to_the_client() -> Outcome {
    charged_to(true)?;
    charged_to(false)
}

/// P2: a client whose job has almost no kernel bytes left for pages (NR14, IPK2): the server's write is refused for the limit with the client holding unread bytes,
/// so it is SHOULD_WAIT and the end's WRITABLE is low, with no timer anywhere; another client is unaffected, and the first resumes as its read gives a page back
/// (the read raises WRITABLE, which a level binding reports).
pub fn a_client_at_quota_stalls_only_itself() -> Outcome {
    let root = root_job()?;
    let poor = ipc_job(root, MAX)?;
    let rich = ipc_job(root, MAX)?;
    let c1 = Hand::start(poor)?;
    let c2 = Hand::start(rich)?;
    let e1 = c1
        .cmd(b'C', 0, None)?
        .handle
        .ok_or_else(|| msg_at(line!()))?;
    // (ten pages of room beyond the pair, the reserve of each end paid with it: the eleventh page is the reserve's)
    pin_kernel_bytes_plus(poor, 10 * rt::abi::limits::SOCKET_PAGE_COST)?;
    let e2 = c2
        .cmd(b'C', 0, None)?
        .handle
        .ok_or_else(|| msg_at(line!()))?;
    // the suite plays the server: write into each client's pair until it says no
    let block = [5u8; 1024];
    let fill = |h: u64| -> (u64, i32) {
        let mut n = 0u64;
        loop {
            let w = sys::socket_write(h, block.as_ptr(), block.len());
            if w.status != 0 {
                return (n, w.status as i32);
            }
            n += w.a1 as u64;
        }
    };
    let (n1, s1) = fill(e1);
    ensure_eq!(
        s1,
        S::ShouldWait.code(),
        "the poor client holds unread bytes, so a read will give a page back: SHOULD_WAIT, not QUOTA"
    );
    ensure!(
        (40 * KIB..=48 * KIB).contains(&n1),
        "the poor client took {n1} bytes of ten pages and the reserve (the limit ended it, not the 64 KiB buffer)"
    );
    ensure!(
        sys::object_signals(e1).a1 as u32 & sig::WRITABLE == 0,
        "WRITABLE is low after a refusal for room"
    );
    // a level binding on WRITABLE is not ready: the server has nothing to wake for until the client reads (no timer)
    let port = ok(sys::port_create(), "a port")?.a1 as u64;
    ok(
        sys::port_bind(port, e1, sig::WRITABLE, 1),
        "a level WRITABLE binding",
    )?;
    ensure_eq!(
        sys::port_wait(port, 0).status,
        S::TimedOut.code(),
        "the binding is not ready while the client does not read"
    );
    // another client is not affected: its whole buffer fills, and it is the buffer (SHOULD_WAIT) that ends it
    let (n2, s2) = fill(e2);
    ensure_eq!(s2, S::ShouldWait.code(), "the rich client fills its buffer");
    ensure_eq!(n2, 64 * KIB, "all 64 KiB");
    // the poor client reads what is queued: its pages come back and the server's next write goes in
    let r = c1.cmd(b'R', 0, None)?;
    ensure_eq!(r.a as u64, n1, "the client read what the server wrote");
    let r = sys::port_wait(port, sys::clock_get() + 1000);
    ensure_eq!(
        (r.status, r.a1 as u64),
        (0, 1),
        "the read raised WRITABLE and the binding reports it"
    );
    let w = sys::socket_write(e1, block.as_ptr(), block.len());
    ensure_eq!(w.status, 0, "the stalled client resumed");
    sys::handle_close(port);
    sys::handle_close(e1);
    sys::handle_close(e2);
    c1.finish();
    c2.finish();
    sys::handle_close(poor);
    sys::handle_close(rich);
    sys::handle_close(root);
    Ok(())
}

/// IPK2: a pair that does not fit its maker's kernel-byte limit is refused at creation (QUOTA), not at a first write: the limit is spent, the client's `socket_create`
/// says so and makes nothing. And an end that is empty takes a write at a spent limit: its reserve was paid with it (`an_empty_socket_takes_a_write_at_a_spent_quota`).
pub fn a_pair_at_the_jobs_limit_is_refused_at_creation() -> Outcome {
    let root = root_job()?;
    let poor = ipc_job(root, MAX)?;
    let c = Hand::start(poor)?;
    let first = c
        .cmd(b'C', 0, None)?
        .handle
        .ok_or_else(|| msg_at(line!()))?;
    pin_kernel_bytes_plus(poor, 0)?;
    let before = kernel_used(poor)?;
    let r = c.cmd(b'C', 0, None)?;
    ensure_eq!(
        r.status,
        S::Quota.code(),
        "a second pair does not fit the limit: QUOTA at creation"
    );
    ensure!(r.handle.is_none(), "no end was made");
    ensure_eq!(kernel_used(poor)?, before, "nothing was charged");
    // the first pair's empty end takes a write of PIPE_BUF whole, with the limit spent
    let block = [5u8; 4096];
    let w = sys::socket_write(first, block.as_ptr(), block.len());
    ensure_eq!(
        (w.status, w.a1),
        (0, 4096),
        "an empty socket takes a write at a spent limit"
    );
    ensure_eq!(
        sys::socket_write(first, block.as_ptr(), 1).status(),
        Some(S::ShouldWait),
        "and the next waits for a page to be read (QUOTA is no answer of a write)"
    );
    sys::handle_close(first);
    c.finish();
    sys::handle_close(poor);
    sys::handle_close(root);
    Ok(())
}

/// The writer of `a_writer_at_the_readers_quota_waits_for_its_read`: 48 KiB through `rt::io::write_all` into a 40 KiB quota. Exits 0 when it all went,
/// 1 when it saw QUOTA (a socket write never answers it now: IPK2), 2 on any other error.
extern "C" fn worker_write_all_at_a_quota(arg: usize) -> ! {
    // (a static: the suite's thread stacks are small)
    static DATA: [u8; 48 * 1024] = [9u8; 48 * 1024];
    let code = match rt::io::write_all(arg as u64, &DATA) {
        Ok(()) => 0,
        Err(rt::io::IoError::Other(s)) if s == rt::abi::status::Status::Quota.code() => 1,
        Err(_) => 2,
    };
    sys::thread_exit(code)
}

/// NR14: a blocked `rt::io::write_all` at the reader's limit finishes when the reader reads, and sees no QUOTA: the refusal was SHOULD_WAIT, so the
/// writer waited on WRITABLE, which the read raised.
pub fn a_writer_at_the_readers_quota_waits_for_its_read() -> Outcome {
    let root = root_job()?;
    let poor = ipc_job(root, MAX)?;
    let c = Hand::start(poor)?;
    let e = c
        .cmd(b'C', 0, None)?
        .handle
        .ok_or_else(|| msg_at(line!()))?;
    pin_kernel_bytes_plus(poor, 6 * rt::abi::limits::SOCKET_PAGE_COST)?;
    let t = new_thread(worker_write_all_at_a_quota, e as usize)?;
    // the writer fills the quota, is refused with SHOULD_WAIT (WRITABLE low) and sleeps on WRITABLE: wait for that state, not for a time
    let mut refused = false;
    for _ in 0..500 {
        if sys::object_signals(e).a1 as u32 & sig::WRITABLE == 0 {
            refused = true;
            break;
        }
        nap(10)?;
    }
    ensure!(refused, "the writer was never refused for room");
    ensure_eq!(
        sys::object_wait(t, sig::TERMINATED, sys::clock_get() + 50).status,
        S::TimedOut.code(),
        "the writer is waiting for the reader"
    );
    let r = c.cmd(b'R', 0, None)?;
    ensure!(r.a as u64 >= 24 * KIB, "the client read what was queued");
    let r = sys::object_wait(t, sig::TERMINATED, sys::clock_get() + 5000);
    ensure_eq!(r.status, 0, "the read woke the writer and it finished");
    ensure_eq!(
        sys::thread_exit_code(t).a1,
        0,
        "all of it written, and no QUOTA seen"
    );
    sys::handle_close(e);
    c.finish();
    sys::handle_close(poor);
    sys::handle_close(root);
    Ok(())
}

/// P3: two one-shot bindings on one socket end in one port, with different keys and masks, re-armed independently.
pub fn one_socket_two_one_shot_bindings() -> Outcome {
    let (a, b) = {
        let r = ok(sys::socket_create(), "a socket pair")?;
        (r.a1 as u64, r.a2 as u64)
    };
    let port = ok(sys::port_create(), "a port")?.a1 as u64;
    let (rd, wr) = (1u64, 2u64);
    let bind = |mask: u32, key: u64| sys::port_bind_flags(port, a, mask, key, abi_oneshot());
    let first = bind(sig::READABLE, rd);
    let second = bind(sig::WRITABLE, wr);
    if first.status != 0 || second.status != 0 {
        println!(
            "##PROTO p3 two_bindings=refused (statuses {} {})",
            first.status, second.status
        );
        return Err(msg_at(line!()));
    }
    println!("##PROTO p3 two_bindings=accepted");
    let wait = |ms: u64| sys::port_wait(port, sys::clock_get() + ms);
    let r = wait(100);
    ensure_eq!(
        (r.status, r.a1 as u64),
        (0, wr),
        "WRITABLE fires first: the buffer is empty"
    );
    ensure_eq!(
        wait(30).status,
        S::TimedOut.code(),
        "one-shot: not again until re-armed, and nothing is readable yet"
    );
    ok(sys::socket_write(b, b"x".as_ptr(), 1), "write to the peer")?;
    let r = wait(100);
    ensure_eq!(
        (r.status, r.a1 as u64),
        (0, rd),
        "READABLE fires after the peer wrote"
    );
    ensure_eq!(wait(30).status, S::TimedOut.code(), "both are disarmed");
    ok(
        sys::port_rearm(port, wr),
        "re-arm the WRITABLE binding alone",
    )?;
    let r = wait(100);
    ensure_eq!(
        (r.status, r.a1 as u64),
        (0, wr),
        "it fires at once: still writable"
    );
    ensure_eq!(
        wait(30).status,
        S::TimedOut.code(),
        "the READABLE binding stayed disarmed"
    );
    ok(sys::port_rearm(port, rd), "re-arm READABLE")?;
    let r = wait(100);
    ensure_eq!(
        (r.status, r.a1 as u64),
        (0, rd),
        "it fires: the byte is still there"
    );
    sys::handle_close(port);
    sys::handle_close(a);
    sys::handle_close(b);
    Ok(())
}

fn abi_oneshot() -> u64 {
    rt::abi::port_flags::ONESHOT
}

/// P4: numbers, no pass threshold. A client-created pair; the suite is the server and reads 64 KiB the client writes after
/// being told to (so the reader really waits and wakes), and writes 64 KiB the client drains. Bytes per `socket_*` call,
/// wakes and time per MiB, for three chunk sizes.
pub fn stream_pipe_numbers() -> Outcome {
    let root = root_job()?;
    let j = ipc_job(root, 1024 * KIB)?;
    let hand = Hand::start(j)?;
    let end = hand
        .cmd(b'C', 0, None)?
        .handle
        .ok_or_else(|| msg_at(line!()))?;
    let mut buf = vec![0u8; 16 * 1024];
    // (chunk size, 4 KiB units per round, rounds): 4 KiB a byte at a time, 256 KiB in 512-byte chunks, 1 MiB in 16 KiB chunks
    for &(chunk, units, rounds) in &[(1usize, 1u8, 1u64), (512, 16, 4), (16 * 1024, 16, 16)] {
        let round = u64::from(units) * 4 * KIB;
        // server reads (client writes)
        let (mut wakes, mut calls) = (0u64, 0u64);
        let t0 = sys::clock_get();
        for _ in 0..rounds {
            hand.send(b'W', units, None)?;
            let mut got = 0usize;
            let deadline = sys::clock_get() + 10_000;
            while (got as u64) < round {
                ensure!(
                    sys::clock_get() < deadline,
                    "the hand wrote the round in time"
                );
                let r = sys::socket_read(end, buf.as_mut_ptr(), chunk);
                calls += 1;
                match r.status() {
                    Some(S::Ok) => got += r.a1,
                    Some(S::ShouldWait) => {
                        wakes += 1;
                        let w = sys::object_wait(
                            end,
                            sig::READABLE | sig::PEER_CLOSED,
                            sys::clock_get() + 2000,
                        );
                        ensure_eq!(w.status, 0, "the hand wrote something");
                    }
                    _ => return Err(msg_at(line!())),
                }
            }
            let _ = hand.reply()?;
        }
        let ms = sys::clock_get() - t0;
        let bytes = rounds * round;
        println!(
            "##PROTO p4 read chunk={chunk} bytes={bytes} ms={ms} wakes={wakes} calls={calls} bytes_per_wake={}",
            bytes / wakes.max(1)
        );
        // server writes (client drains)
        let (mut calls, t0) = (0u64, sys::clock_get());
        let data = vec![9u8; chunk];
        for _ in 0..rounds {
            let mut sent = 0u64;
            while sent < round {
                let w =
                    sys::socket_write(end, data.as_ptr(), data.len().min((round - sent) as usize));
                calls += 1;
                match w.status() {
                    Some(S::Ok) => sent += w.a1 as u64,
                    _ => return Err(msg_at(line!())),
                }
            }
            let r = hand.cmd(b'R', 0, None)?;
            ensure_eq!(u64::from(r.a), round, "the client drained the round");
        }
        let ms = sys::clock_get() - t0;
        println!("##PROTO p4 write chunk={chunk} bytes={bytes} ms={ms} calls={calls}");
    }
    sys::handle_close(end);
    hand.finish();
    sys::handle_close(j);
    sys::handle_close(root);
    Ok(())
}

/// P5: kill the client in the middle of a transfer, with bytes queued both ways: the server's end sees PEER_CLOSED, what the
/// client had queued is still delivered, and every ledger of the client's job returns to nothing once the server lets go.
pub fn a_dead_client_frees_everything() -> Outcome {
    let root = root_job()?;
    let j = ipc_job(root, 1024 * KIB)?;
    let hand = Hand::start(j)?;
    let base = kernel_used(j)?;
    let end = hand
        .cmd(b'C', 0, None)?
        .handle
        .ok_or_else(|| msg_at(line!()))?;
    ensure_eq!(
        hand.cmd(b'W', 16, None)?.a as u64,
        64 * KIB,
        "64 KiB queued toward the server"
    );
    // and 32 KiB queued toward the client, which it never reads
    let chunk = [3u8; 4096];
    for _ in 0..8 {
        ok(
            sys::socket_write(end, chunk.as_ptr(), chunk.len()),
            "queue toward the client",
        )?;
    }
    ensure!(
        kernel_used(j)? >= base + 90 * KIB,
        "the client's job holds both queues, as pages"
    );
    ok(sys::process_kill(hand.proc, 9), "kill the client")?;
    let r = sys::object_wait(end, sig::PEER_CLOSED, sys::clock_get() + 2000);
    ensure!(
        r.status == 0 && r.a1 as u32 & sig::PEER_CLOSED != 0,
        "the server's end saw PEER_CLOSED"
    );
    ensure!(
        kernel_used(j)? >= 60 * KIB,
        "what the client queued toward the server is still held for it"
    );
    let mut buf = [0u8; 4096];
    let mut total = 0usize;
    loop {
        let r = sys::socket_read(end, buf.as_mut_ptr(), buf.len());
        if r.status != 0 {
            ensure_eq!(
                r.status(),
                Some(S::PeerClosed),
                "after the data: end of stream"
            );
            break;
        }
        total += r.a1;
    }
    ensure_eq!(
        total as u64,
        64 * KIB,
        "what the client queued before it died is delivered"
    );
    // the dead client's own inbound bytes went with it; once the server lets go too, nothing is left
    sys::handle_close(end);
    sys::handle_close(hand.proc);
    sys::handle_close(hand.ch);
    job_settled(j, R::IpcBytes, 0)?;
    job_settled(j, R::KernelBytes, 0)?;
    job_settled(j, R::Objects, 0)?;
    sys::handle_close(j);
    sys::handle_close(root);
    Ok(())
}

/// T233: a client writing to a socket is killed at a random moment while the server reads it in big chunks (the copy-out runs after the object lock is let go).
/// Every read ends Ok (with at most what was written), ShouldWait or PeerClosed: never INVALID_ARGS (a copy-out that was refused for a buffer that is mapped), and the
/// kernel does not panic. Rounds differ in how many reads happen before the kill and how many bytes the client had queued. T266: the client writes the stream
/// pattern (`stream_byte`) and every byte read must be the pattern at its offset, computed here (an independent oracle: a copy-out into another address space
/// that succeeds leaves this buffer as it was, and a chunk delivered twice or out of place shows too).
pub fn a_kill_storm_on_a_stream_loses_no_range() -> Outcome {
    let root = root_job()?;
    let j = ipc_job(root, 1024 * KIB)?;
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for round in 0..120u32 {
        let hand = Hand::start(j)?;
        let end = hand
            .cmd(b'C', 0, None)?
            .handle
            .ok_or_else(|| msg_at(line!()))?;
        let units = 1 + (next() % 16) as u8;
        // the client writes `units` chunks of 4 KiB of the pattern in the background while this thread reads
        hand.send(b'P', units, None)?;
        let kill_after = next() % 24;
        let mut reads = 0u64;
        let mut total = 0u64;
        let mut killed = false;
        let mut buf = [0u8; 4096];
        let mut spins = 0u32;
        loop {
            if !killed && reads >= kill_after {
                let _ = sys::process_kill(hand.proc, 9);
                killed = true;
            }
            buf.fill(0xA5);
            let r = sys::socket_read(end, buf.as_mut_ptr(), buf.len());
            match r.status() {
                Some(S::Ok) => {
                    ensure!(r.a1 <= buf.len(), "a read returned more than the buffer");
                    if let Some(k) = (0..r.a1).find(|&k| buf[k] != stream_byte(total + k as u64)) {
                        let mut d = Detail::new();
                        let _ = core::fmt::Write::write_fmt(
                            &mut d,
                            format_args!(
                                "round {round}: byte {} of the stream is {:#x}, want {:#x} (a read of {} bytes after {reads} reads)",
                                total + k as u64,
                                buf[k],
                                stream_byte(total + k as u64),
                                r.a1
                            ),
                        );
                        return Err(d);
                    }
                    total += r.a1 as u64;
                    reads += 1;
                }
                Some(S::ShouldWait) => {
                    reads += 1;
                    spins += 1;
                    if spins > 200_000 {
                        return Err(detail("the stream never ended"));
                    }
                    if killed {
                        let _ = sys::object_wait(
                            end,
                            sig::PEER_CLOSED | sig::READABLE,
                            sys::clock_get() + 50,
                        );
                    }
                }
                Some(S::PeerClosed) => break,
                other => {
                    let mut d = Detail::new();
                    let _ = core::fmt::Write::write_fmt(
                        &mut d,
                        format_args!(
                            "round {round}: a read of a stream whose client is killed returned {other:?} (status {}) after {reads} reads and {total} bytes",
                            r.status
                        ),
                    );
                    return Err(d);
                }
            }
            if !killed && total >= u64::from(units) * 4096 {
                // everything the client wrote has been read: let the client go on its own
                let _ = sys::process_kill(hand.proc, 9);
                killed = true;
            }
        }
        ensure!(
            total <= u64::from(units) * 4096,
            "a read returned more bytes than the client wrote"
        );
        sys::handle_close(end);
        sys::handle_close(hand.proc);
        sys::handle_close(hand.ch);
    }
    job_settled(j, R::IpcBytes, 0)?;
    sys::handle_close(j);
    sys::handle_close(root);
    Ok(())
}

/// One message of the channel storm as it came back: `n` bytes in `buf` and `nh` handles in `hs`.
struct Got<'a> {
    buf: &'a [u8],
    n: usize,
    hs: [u64; 2],
    nh: usize,
}

/// Check message `i` of round `round`: its length, its pattern from byte `from` on, and two handles that name live objects; then close them.
fn check_message(round: u32, i: u32, got: Got, from: usize) -> Outcome {
    let mut d = Detail::new();
    let _ = core::fmt::Write::write_fmt(&mut d, format_args!("round {round}, message {i}: "));
    let w = &mut d;
    let bad = if got.n != msg_len(i) || got.nh != 2 {
        core::fmt::Write::write_fmt(
            w,
            format_args!(
                "{} bytes and {} handles, want {} and 2",
                got.n,
                got.nh,
                msg_len(i)
            ),
        )
        .is_ok()
    } else if let Some(k) = (from..got.n).find(|&k| got.buf[k] != msg_byte(i, k)) {
        core::fmt::Write::write_fmt(
            w,
            format_args!("byte {k} is {:#x}, want {:#x}", got.buf[k], msg_byte(i, k)),
        )
        .is_ok()
    } else if let Some(s) = got
        .hs
        .iter()
        .map(|&h| sys::object_signals(h).status)
        .find(|&s| s != 0)
    {
        core::fmt::Write::write_fmt(
            w,
            format_args!("a handle it carried names nothing live (status {s})"),
        )
        .is_ok()
    } else {
        false
    };
    if bad {
        return Err(d);
    }
    for h in got.hs {
        sys::handle_close(h);
    }
    Ok(())
}

/// T266 (T233-d): the channel twin of the stream kill storm. A client (the socket hand, behaviours 'M' and 'S') sends messages of 1 to 64 KiB with
/// two handles each, or answers `channel_call`s with them, and is killed at a random moment while this thread reads or calls (the copy-out of a
/// message of 1 KiB or more runs after the object lock is let go, T215). Every message that arrives is whole: its length, its pattern (computed here
/// from its index, not echoed) and two live handles; every other answer is ShouldWait (a read) or PeerClosed. When the rounds are over the job's IPC
/// bytes and objects are back to zero: nothing a killed client sent outlives the handles that held it.
pub fn a_kill_storm_on_a_channel_loses_no_message() -> Outcome {
    let root = root_job()?;
    let j = ipc_job(root, 1024 * KIB)?;
    let mut seed = 0x2545_F491_4F6C_DD1Du64;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let mut buf = alloc::vec![0u8; 64 * 1024];
    for round in 0..48u32 {
        let hand = Hand::start(j)?;
        let ch = hand
            .cmd(b'K', 0, None)?
            .handle
            .ok_or_else(|| msg_at(line!()))?;
        let mut killed = false;
        let kill = |killed: &mut bool| {
            if !*killed {
                let _ = sys::process_kill(hand.proc, 9);
                *killed = true;
            }
        };
        if round % 2 == 0 {
            // reads: the client sends 24 messages (about 750 KiB) while this thread reads them, killed after a random number of reads
            hand.send(b'M', 24, None)?;
            let kill_after = next() % 40;
            let (mut reads, mut got) = (0u64, 0u32);
            // (a round reads about 750 KiB: 10 s is far beyond it, so a channel that never closes fails in proportion)
            let give_up = sys::clock_get() + 10_000;
            loop {
                if reads >= kill_after || got == 24 {
                    kill(&mut killed);
                }
                buf.fill(0xA5);
                let mut hs = [0u64; 2];
                let r = sys::channel_read(ch, buf.as_mut_ptr(), buf.len(), hs.as_mut_ptr(), 2);
                reads += 1;
                match r.status() {
                    Some(S::Ok) => {
                        let m = Got {
                            buf: &buf,
                            n: r.a1,
                            hs,
                            nh: r.a2,
                        };
                        check_message(round, got, m, 0)?;
                        got += 1;
                    }
                    Some(S::ShouldWait) => {
                        if sys::clock_get() > give_up {
                            return Err(detail("the channel never closed (10 s)"));
                        }
                        let _ = sys::object_wait(
                            ch,
                            sig::PEER_CLOSED | sig::READABLE,
                            sys::clock_get() + 50,
                        );
                    }
                    Some(S::PeerClosed) => break,
                    other => {
                        let mut d = Detail::new();
                        let _ = core::fmt::Write::write_fmt(
                            &mut d,
                            format_args!(
                                "round {round}: a read of a channel whose client is killed returned {other:?} (status {}) after {got} messages",
                                r.status
                            ),
                        );
                        return Err(d);
                    }
                }
            }
            ensure!(got <= 24, "more messages than the client sent");
        } else {
            // calls: the client answers call i with message i, and is killed before a random call
            hand.send(b'S', 0, None)?;
            let kill_before = next() % 12;
            for i in 0..16u32 {
                if u64::from(i) >= kill_before {
                    kill(&mut killed);
                }
                let mut req = [0u8; 8];
                req[..4].copy_from_slice(&(i + 1).to_le_bytes());
                req[4..].copy_from_slice(&i.to_le_bytes());
                buf.fill(0xA5);
                let mut hs = [0u64; 2];
                let args = CallArgs {
                    req_bytes: req.as_ptr() as u64,
                    req_handles: 0,
                    req_nbytes: 8,
                    req_nhandles: 0,
                    rep_bytes: buf.as_mut_ptr() as u64,
                    rep_handles: hs.as_mut_ptr() as u64,
                    rep_max_bytes: buf.len() as u32,
                    rep_max_handles: 2,
                    deadline: sys::clock_get() + 5000,
                };
                let r = sys::channel_call(ch, &args);
                match r.status() {
                    Some(S::Ok) => {
                        ensure_eq!(
                            &buf[..4],
                            &(i + 1).to_le_bytes()[..],
                            "the reply carries the call's txid"
                        );
                        let m = Got {
                            buf: &buf,
                            n: r.a1,
                            hs,
                            nh: r.a2,
                        };
                        check_message(round, i, m, 4)?;
                    }
                    Some(S::PeerClosed) if killed => break,
                    other => {
                        let mut d = Detail::new();
                        let _ = core::fmt::Write::write_fmt(
                            &mut d,
                            format_args!(
                                "round {round}: call {i} returned {other:?} (status {}; the client killed: {killed})",
                                r.status
                            ),
                        );
                        return Err(d);
                    }
                }
            }
            kill(&mut killed);
        }
        sys::handle_close(ch);
        sys::handle_close(hand.proc);
        sys::handle_close(hand.ch);
    }
    job_settled(j, R::IpcBytes, 0)?;
    job_settled(j, R::KernelBytes, 0)?;
    job_settled(j, R::Objects, 0)?;
    sys::handle_close(j);
    sys::handle_close(root);
    Ok(())
}

/// What the stack must check about a socket a client passes in (S9-SPEC 8.3). Prototype of the check, written here so it can be
/// tested against the real kernel before it is written into `netd`.
#[derive(Debug, PartialEq, Eq)]
enum Refuse {
    NotASocket,
    NoReadOrWrite,
    NotBindable,
    BothEndsOfOnePair,
    AlreadyInUse,
}

struct Held(Vec<(u64, u64)>);

impl Held {
    fn admit(&mut self, h: u64) -> Result<(), Refuse> {
        // a zero-length read and write must both succeed: it is a socket and it has READ and WRITE
        let mut b = [0u8; 1];
        let (r, w) = (
            sys::socket_read(h, b.as_mut_ptr(), 0),
            sys::socket_write(h, b.as_ptr(), 0),
        );
        for x in [r, w] {
            match x.status() {
                Some(S::Ok) | Some(S::ShouldWait) | Some(S::PeerClosed) => {}
                Some(S::WrongType) | Some(S::BadHandle) => return Err(Refuse::NotASocket),
                _ => return Err(Refuse::NoReadOrWrite),
            }
        }
        // it can be bound (WAIT): probe with a throwaway port
        let port = sys::port_create();
        if port.status != 0 {
            return Err(Refuse::NotBindable);
        }
        let p = port.a1 as u64;
        let bound = sys::port_bind_flags(p, h, sig::READABLE, 0, abi_oneshot());
        sys::handle_close(p);
        if bound.status != 0 {
            return Err(Refuse::NotBindable);
        }
        let info = sys::koids(h);
        let (koid, peer) = (info.a1 as u64, info.a2 as u64);
        if self
            .0
            .iter()
            .any(|&(k, p2)| k == koid || p2 == koid || k == peer)
        {
            return Err(if self.0.iter().any(|&(k, _)| k == koid) {
                Refuse::AlreadyInUse
            } else {
                Refuse::BothEndsOfOnePair
            });
        }
        self.0.push((koid, peer));
        Ok(())
    }
}

/// P6: a passed handle that is not a usable socket is refused and harms nothing.
pub fn a_bad_stream_handle_is_refused() -> Outcome {
    let mut held = Held(Vec::new());
    let sock = |what: &str| -> Result<(u64, u64), Detail> {
        let r = ok(sys::socket_create(), what)?;
        Ok((r.a1 as u64, r.a2 as u64))
    };
    let (a, b) = sock("a pair")?;
    ensure_eq!(held.admit(a), Ok(()), "a good socket is admitted");
    ensure_eq!(
        held.admit(a),
        Err(Refuse::AlreadyInUse),
        "the same socket twice"
    );
    ensure_eq!(
        held.admit(b),
        Err(Refuse::BothEndsOfOnePair),
        "both ends of one pair"
    );
    // a channel instead of a socket
    let ch = ok(sys::channel_create(), "a channel")?;
    ensure_eq!(
        held.admit(ch.a1 as u64),
        Err(Refuse::NotASocket),
        "a channel"
    );
    // a socket whose rights lack READ, or WRITE, or WAIT
    for (what, rights, want) in [
        (
            "without READ",
            Rights(Rights::WRITE.0 | Rights::WAIT.0 | Rights::TRANSFER.0),
            Refuse::NoReadOrWrite,
        ),
        (
            "without WRITE",
            Rights(Rights::READ.0 | Rights::WAIT.0 | Rights::TRANSFER.0),
            Refuse::NoReadOrWrite,
        ),
        (
            "without WAIT",
            Rights(Rights::READ.0 | Rights::WRITE.0 | Rights::TRANSFER.0),
            Refuse::NotBindable,
        ),
    ] {
        let (x, y) = sock(what)?;
        let weak = ok(sys::handle_replace(x, rights.0), what)?.a1 as u64;
        ensure_eq!(held.admit(weak), Err(want), "{what}");
        sys::handle_close(weak);
        sys::handle_close(y);
    }
    // nothing above harmed the good one, and a fresh good socket is still admitted
    let (c, d) = sock("another pair")?;
    ensure_eq!(held.admit(c), Ok(()), "a fresh socket after the refusals");
    for h in [a, b, c, d, ch.a1 as u64, ch.a2 as u64] {
        sys::handle_close(h);
    }
    Ok(())
}

/// P7: the budgets. How many sockets a job with 256 objects and 192 KiB of IPC bytes can hold (a measurement with explicit limits), and what
/// stalled streams cost against it. Numbers for S9-SPEC 6.4.
pub fn stream_budgets_with_256_objects_and_192_kib() -> Outcome {
    let root = root_job()?;
    // explicit limits: 256 objects, 192 KiB of IPC bytes
    let j = Ok::<u64, Detail>(
        ok(
            sys::job_create(root, &[MAX, MAX, MAX, MAX, 256, MAX, 0, u64::MAX]),
            "a job with the launcher's defaults",
        )?
        .a1 as u64,
    )?;
    let hand = Hand::start(j)?;
    // empty pairs: how many before the object quota ends it (each pair is two objects; the process and its channel count too)
    let mut pairs = 0u32;
    let mut ends = Vec::new();
    loop {
        let r = hand.cmd(b'C', 0, None)?;
        if r.status != 0 {
            break;
        }
        ends.extend(r.handle);
        pairs += 1;
        if pairs > 300 {
            break;
        }
    }
    println!("##PROTO p7 empty_pairs_before_the_object_quota={pairs}");
    ensure!(
        (64..=200).contains(&pairs),
        "{pairs} empty pairs in 256 objects"
    );
    for h in ends.drain(..) {
        sys::handle_close(h);
    }
    hand.finish();
    // stalled streams, 64 KiB queued each: how many fit in 192 KiB of kernel bytes beyond the hand (a socket's data is pages of the maker's kernel bytes, IPK2)
    let hand = Hand::start(j)?;
    pin_kernel_bytes_plus(j, 192 * KIB)?;
    let mut stalled = 0u32;
    let mut held = Vec::new();
    loop {
        let r = hand.cmd(b'C', 0, None)?;
        if r.status != 0 {
            break;
        }
        held.extend(r.handle);
        let w = hand.cmd(b'W', 16, None)?;
        if w.status != 0 || w.a < 64 * 1024 {
            break;
        }
        stalled += 1;
        if stalled > 10 {
            break;
        }
    }
    ensure!(
        (1..=3).contains(&stalled),
        "{stalled} one-direction-full streams in 192 KiB"
    );
    println!("##PROTO p7 full_64k_streams_in_192k={stalled}");
    for h in held.drain(..) {
        sys::handle_close(h);
    }
    hand.finish();
    sys::handle_close(j);
    sys::handle_close(root);
    Ok(())
}

/// P8: the bystander cost (T60). A thread sleeps in `port_wait` on a port with many one-shot bindings while two unrelated
/// threads ping-pong over a channel; the ping-pong's time with 0, 64, 256 and 768 bindings is the cost, printed for the
/// owner. The pass condition is only that the sleeper is not woken for nothing (spurious wakes stay near the quiet run's).
pub fn bystander_cost_of_sleeping_bindings() -> Outcome {
    let quiet = ping_pong()?;
    println!(
        "##PROTO p8 bindings=0 ticks={} spurious={}",
        quiet.0, quiet.2
    );
    for want in [64usize, 256, 768] {
        let port = port()?;
        let mut socks = Vec::new();
        let mut bound = 0usize;
        // two bindings per socket end (READABLE and WRITABLE-after-full is not needed: two one-shot READABLE-class masks
        // with different keys), so 768 bindings need 384 sockets
        'outer: while bound < want {
            let r = sys::socket_create();
            if r.status != 0 {
                break;
            }
            let (a, b) = (r.a1 as u64, r.a2 as u64);
            socks.push((a, b));
            for (mask, key) in [(sig::READABLE, 1u64), (sig::PEER_CLOSED, 2)] {
                let k = ((socks.len() as u64) << 8) | key;
                if sys::port_bind_flags(port, a, mask, k, abi_oneshot()).status != 0 {
                    break 'outer;
                }
                bound += 1;
            }
        }
        new_thread(port_bystander, port as usize)?;
        nap_ticks(5);
        let busy = ping_pong()?;
        println!(
            "##PROTO p8 bindings={bound} ticks={} spurious={} blocks={}",
            busy.0, busy.2, busy.1
        );
        ensure!(
            busy.2 <= quiet.2 + 30,
            "{bound} sleeping bindings caused {} spurious wakes against {}",
            busy.2,
            quiet.2
        );
        sys::handle_close(port);
        nap_ticks(3);
        for (a, b) in socks {
            sys::handle_close(a);
            sys::handle_close(b);
        }
    }
    Ok(())
}
