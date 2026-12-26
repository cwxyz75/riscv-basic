//! Per-job accounting of kernel objects and queued IPC bytes (S4.5c). An object's creator pays
//! for the object; the job that created an endpoint pays for what is queued in it.
use abi::status::Status;
use abi::Handle;
use kcore::handle::HandleTable;
use kcore::ipc::{self, Quota};
use kcore::job::{JobId, Jobs, Limits, Resource, UNLIMITED};

fn limits(objects: u64, ipc_bytes: u64) -> Limits {
    Limits {
        objects,
        ipc_bytes,
        ..Limits::UNLIMITED
    }
}

struct W {
    reg: kcore::ipc::KOwned,
    table: HandleTable,
    jobs: Jobs,
}

fn world() -> W {
    W {
        reg: kcore::ipc::KOwned::new(),
        table: HandleTable::new(4000),
        jobs: Jobs::new(),
    }
}

impl W {
    fn channel(&mut self, job: JobId) -> Result<(Handle, Handle), Status> {
        let mut q = Quota::new(&mut self.jobs, kcore::job::Payer::unpoliced(job));
        ipc::channel_create_in(&mut self.reg.cx(), &mut self.table, &mut q)
    }
    fn socket(&mut self, job: JobId) -> Result<(Handle, Handle), Status> {
        let mut q = Quota::new(&mut self.jobs, kcore::job::Payer::unpoliced(job));
        ipc::socket_create_in(&mut self.reg.cx(), &mut self.table, &mut q)
    }
    fn send(&mut self, ch: Handle, n: usize) -> Result<(), Status> {
        ipc::channel_write_in(
            &mut self.reg.cx(),
            &mut self.table,
            ch,
            &vec![7u8; n],
            &[],
            &mut self.jobs,
        )
    }
    fn recv(&mut self, ch: Handle) {
        ipc::channel_read_in(
            &mut self.reg.cx(),
            &mut self.table,
            ch,
            4096,
            0,
            &mut self.jobs,
        )
        .expect("a message was queued");
    }
    fn used(&self, job: JobId, r: Resource) -> u64 {
        self.jobs.usage(job).unwrap().get(r)
    }
}

#[test]
fn objects_are_counted_refused_at_the_limit_and_credited_when_destroyed() {
    let mut w = world();
    let j = w.jobs.create(JobId::ROOT, limits(4, UNLIMITED)).unwrap();
    let (a, b) = w.channel(j).unwrap();
    let (_c, _d) = w.channel(j).unwrap();
    assert_eq!(w.used(j, Resource::Objects), 4);
    assert_eq!(w.channel(j).err(), Some(Status::Quota), "a fifth object");
    assert_eq!(w.used(j, Resource::Objects), 4, "a refusal charges nothing");
    assert_eq!(
        w.used(JobId::ROOT, Resource::Objects),
        4,
        "an ancestor counts its subtree"
    );
    // one end closed: that object dies, its credit is applied by the next charging call, but one
    // object of room is not enough for a pair
    w.table.close(&mut w.reg.cx(), a).unwrap();
    assert_eq!(w.channel(j).err(), Some(Status::Quota));
    w.table.close(&mut w.reg.cx(), b).unwrap();
    assert!(
        w.channel(j).is_ok(),
        "room for a pair once both ends are gone"
    );
    assert_eq!(w.used(j, Resource::Objects), 4);
}

#[test]
fn another_jobs_objects_do_not_count_and_uncharged_objects_never_credit() {
    let mut w = world();
    let small = w.jobs.create(JobId::ROOT, limits(2, UNLIMITED)).unwrap();
    let other = w
        .jobs
        .create(JobId::ROOT, limits(UNLIMITED, UNLIMITED))
        .unwrap();
    for _ in 0..50 {
        w.channel(other).unwrap();
    }
    assert!(
        w.channel(small).is_ok(),
        "50 objects elsewhere are not this job's"
    );
    // an uncharged object (the pure tests' convenience calls) is invisible to the ledger
    let (u, v) = ipc::channel_create(&mut w.reg.cx(), &mut w.table).unwrap();
    w.table.close(&mut w.reg.cx(), u).unwrap();
    w.table.close(&mut w.reg.cx(), v).unwrap();
    assert_eq!(w.used(small, Resource::Objects), 2);
}

#[test]
fn queued_channel_bytes_are_charged_to_the_endpoint_job_and_credited_on_read() {
    let mut w = world();
    let j = w.jobs.create(JobId::ROOT, limits(UNLIMITED, 5000)).unwrap();
    let (tx, rx) = w.channel(j).unwrap();
    w.send(tx, 100).unwrap();
    let one = w.used(j, Resource::IpcBytes);
    assert!(one >= 100, "a message costs at least its bytes ({one})");
    let mut sent = 1;
    while w.send(tx, 100).is_ok() {
        sent += 1;
        assert!(sent < 20, "the job's budget never applied");
    }
    assert_eq!(w.send(tx, 100), Err(Status::Quota));
    assert!(w.used(j, Resource::IpcBytes) <= 5000);
    assert_eq!(sent as u64, 5000 / one, "as many as the budget holds");
    // reading gives each message's cost back, and then there is room again
    w.recv(rx);
    assert_eq!(w.used(j, Resource::IpcBytes), one * (sent - 1) as u64);
    assert!(w.send(tx, 100).is_ok());
    // destroying the receiving end gives back everything still queued in it
    w.table.close(&mut w.reg.cx(), rx).unwrap();
    w.table.close(&mut w.reg.cx(), tx).unwrap();
    assert_eq!(w.used(j, Resource::IpcBytes), 0);
    assert_eq!(w.used(j, Resource::Objects), 0);
}

#[test]
fn a_writer_from_another_job_does_not_pay_but_cannot_exceed_the_receivers_budget() {
    // The creator of the conversation pays for both buffers: a service that is handed an end
    // cannot be made to spend more than the client's job allows, and cannot spend the client's
    // allowance on anything but that client's own queues.
    let mut w = world();
    let client = w.jobs.create(JobId::ROOT, limits(UNLIMITED, 3000)).unwrap();
    let server = w
        .jobs
        .create(JobId::ROOT, limits(UNLIMITED, UNLIMITED))
        .unwrap();
    let (mine, theirs) = w.channel(client).unwrap();
    // the server writes replies into the client's queue: they are the client's to pay for
    let mut replies = 0;
    while w.send(theirs, 100).is_ok() {
        replies += 1;
        assert!(replies < 20);
    }
    assert!((1..6).contains(&replies));
    assert_eq!(
        w.used(server, Resource::IpcBytes),
        0,
        "the server paid nothing"
    );
    w.recv(mine);
    assert!(w.send(theirs, 100).is_ok(), "reading made room");
}

#[test]
fn a_socket_write_takes_what_the_job_has_room_for() {
    // IPK2: a socket's bytes are pages of the maker's kernel bytes (not queued IPC bytes): the pair is paid for at creation, then each page written.
    const COST: u64 = abi::limits::SOCKET_PAGE_COST;
    let mut w = world();
    let j = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let (a, b) = w.socket(j).unwrap();
    let base = w.used(j, Resource::KernelBytes);
    w.jobs
        .set_limits(
            j,
            Limits {
                kernel_bytes: base + 2 * COST,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    let wr = |w: &mut W, n: usize| {
        ipc::socket_write_in(&mut w.reg.cx(), &w.table, a, &vec![1u8; n], 0, &mut w.jobs)
    };
    assert_eq!(wr(&mut w, 4096), Ok(4096));
    assert_eq!(wr(&mut w, 4096), Ok(4096));
    assert_eq!(wr(&mut w, 4096), Ok(4096), "the reserve");
    assert_eq!(w.used(j, Resource::KernelBytes), base + 2 * COST);
    assert_eq!(wr(&mut w, 1), Err(Status::ShouldWait)); // (the reader holds bytes, so a read frees a page)
    assert_eq!(w.used(j, Resource::IpcBytes), 0, "not queued IPC bytes");
    let got = ipc::socket_read_in(&mut w.reg.cx(), &w.table, b, 4096, &mut w.jobs).unwrap();
    assert_eq!(got.len(), 4096);
    assert_eq!(w.used(j, Resource::KernelBytes), base + COST);
    assert_eq!(wr(&mut w, 800), Ok(800));
    // dropping both ends credits what was left in the buffer, and the ends
    w.table.close(&mut w.reg.cx(), a).unwrap();
    w.table.close(&mut w.reg.cx(), b).unwrap();
    assert_eq!(w.used(j, Resource::KernelBytes), 0);
}

#[test]
fn random_operations_keep_the_ledger_equal_to_the_registrys_own_counts() {
    // Independent check: the objects and bytes the ledger says are charged equal what the
    // registry actually holds, after any mix of creating, writing, reading and closing.
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut rnd = move |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };
    let mut w = world();
    let j = w.jobs.create(JobId::ROOT, limits(60, 3000)).unwrap();
    let mut chans: Vec<(Handle, Handle)> = Vec::new();
    let mut socks: Vec<(Handle, Handle)> = Vec::new();
    for step in 0..30_000 {
        match rnd(7) {
            0 => {
                if let Ok(p) = w.channel(j) {
                    chans.push(p);
                }
            }
            1 => {
                if let Ok(p) = w.socket(j) {
                    socks.push(p);
                }
            }
            2 if !chans.is_empty() => {
                let (t, _) = chans[rnd(chans.len() as u64) as usize];
                let _ = w.send(t, rnd(300) as usize);
            }
            3 if !chans.is_empty() => {
                let (_, r) = chans[rnd(chans.len() as u64) as usize];
                let _ =
                    ipc::channel_read_in(&mut w.reg.cx(), &mut w.table, r, 4096, 0, &mut w.jobs);
            }
            4 if !socks.is_empty() => {
                let (a, _) = socks[rnd(socks.len() as u64) as usize];
                let _ = ipc::socket_write_in(
                    &mut w.reg.cx(),
                    &w.table,
                    a,
                    &vec![2u8; rnd(400) as usize],
                    0,
                    &mut w.jobs,
                );
            }
            5 if !socks.is_empty() => {
                let (_, b) = socks[rnd(socks.len() as u64) as usize];
                let _ = ipc::socket_read_in(&mut w.reg.cx(), &w.table, b, 300, &mut w.jobs);
            }
            _ if !chans.is_empty() || !socks.is_empty() => {
                if rnd(2) == 0 && !chans.is_empty() {
                    let (a, b) = chans.swap_remove(rnd(chans.len() as u64) as usize);
                    let _ = w.table.close(&mut w.reg.cx(), a);
                    if rnd(2) == 0 {
                        let _ = w.table.close(&mut w.reg.cx(), b);
                    } else {
                        chans.push((b, b)); // keep the other end around alone
                    }
                } else if !socks.is_empty() {
                    let (a, b) = socks.swap_remove(rnd(socks.len() as u64) as usize);
                    let _ = w.table.close(&mut w.reg.cx(), a);
                    let _ = w.table.close(&mut w.reg.cx(), b);
                }
            }
            _ => {}
        }
        assert_eq!(
            w.used(j, Resource::Objects),
            w.reg.cx().live() as u64,
            "step {step}: objects"
        );
        assert_eq!(
            w.used(j, Resource::IpcBytes),
            w.reg.cx().queued_bytes_scan() as u64,
            "step {step}: queued bytes"
        );
        assert!(w.used(j, Resource::Objects) <= 60 && w.used(j, Resource::IpcBytes) <= 3000);
    }
}

impl W {
    fn port(&mut self, job: JobId) -> Result<Handle, Status> {
        let mut q = Quota::new(&mut self.jobs, kcore::job::Payer::unpoliced(job));
        ipc::port_create_in(&mut self.reg.cx(), &mut self.table, &mut q)
    }
    fn event(&mut self, job: JobId) -> Result<Handle, Status> {
        let mut q = Quota::new(&mut self.jobs, kcore::job::Payer::unpoliced(job));
        ipc::event_create_in(&mut self.reg.cx(), &mut self.table, &mut q)
    }
}

#[test]
fn port_bindings_are_charged_to_the_ports_job() {
    // (found by the S4.5c review: 255 ports x 256 bindings could fill the whole global budget
    // while the job's own usage read zero)
    let mut w = world();
    // (IPK4: a binding is charged what it holds of the heap, `BINDING_COST`, as the test's own ledger sees it)
    let cost = ipc::BINDING_COST as u64;
    // (and the port's first binding makes its index of keys, charged once and kept until the port goes)
    let floor = ipc::KEYS_FLOOR_BYTES;
    let j = w
        .jobs
        .create(JobId::ROOT, limits(UNLIMITED, 10 * cost + floor))
        .unwrap();
    let port = w.port(j).unwrap();
    let ev = w.event(j).unwrap();
    let mut bound = 0u64;
    while ipc::port_bind_in(
        &mut w.reg.cx(),
        &w.table,
        port,
        ev,
        1 << 3,
        bound,
        &mut w.jobs,
    )
    .is_ok()
    {
        bound += 1;
        assert!(bound < 100, "the budget never applied");
    }
    assert_eq!(bound, 10, "ten bindings' cost");
    assert_eq!(w.used(j, Resource::IpcBytes), 10 * cost + floor);
    ipc::port_unbind_in(&mut w.reg.cx(), &w.table, port, 3, &mut w.jobs).unwrap();
    assert_eq!(w.used(j, Resource::IpcBytes), 9 * cost + floor);
    assert!(
        ipc::port_bind_in(&mut w.reg.cx(), &w.table, port, ev, 1 << 3, 99, &mut w.jobs).is_ok(),
        "room after an unbind"
    );
    // destroying the bound-to object prunes its bindings (and their charge) at the next look
    w.table.close(&mut w.reg.cx(), ev).unwrap();
    let _ = ipc::port_poll_in(&mut w.reg.cx(), &w.table, port, &mut w.jobs).unwrap();
    assert_eq!(
        w.used(j, Resource::IpcBytes),
        floor,
        "the index of keys stays with the port"
    );
    // and a port that goes with bindings still on it gives them back
    let ev2 = w.event(j).unwrap();
    ipc::port_bind_in(&mut w.reg.cx(), &w.table, port, ev2, 1 << 3, 1, &mut w.jobs).unwrap();
    w.table.close(&mut w.reg.cx(), port).unwrap();
    assert_eq!(w.used(j, Resource::IpcBytes), 0);
}

#[test]
fn a_charge_sees_the_credits_of_objects_closed_just_before_without_an_explicit_settle() {
    let mut w = world();
    let j = w.jobs.create(JobId::ROOT, limits(UNLIMITED, 3000)).unwrap();
    let (tx, rx) = w.channel(j).unwrap();
    let (tx2, _rx2) = w.channel(j).unwrap(); // made before the job fills up
    while w.send(tx, 50).is_ok() {}
    assert!(w.send(tx2, 50).is_err(), "the job is full");
    // closing the first pair frees all of its queue; a write on the other pair, with nothing
    // created in between, must already see that room
    w.table.close(&mut w.reg.cx(), tx).unwrap();
    w.table.close(&mut w.reg.cx(), rx).unwrap();
    assert!(w.send(tx2, 50).is_ok(), "the write settled the old credits");
}

#[test]
fn swept_cycles_and_handles_in_flight_are_credited() {
    let mut w = world();
    let j = w
        .jobs
        .create(JobId::ROOT, limits(UNLIMITED, UNLIMITED))
        .unwrap();
    let (a, b) = w.channel(j).unwrap();
    let (c, d) = w.channel(j).unwrap();
    // a message that carries a handle costs its entry too, and the meter agrees with the ledger
    ipc::channel_write_in(
        &mut w.reg.cx(),
        &mut w.table,
        a,
        &[1, 2, 3],
        &[c],
        &mut w.jobs,
    )
    .unwrap();
    assert_eq!(
        w.used(j, Resource::IpcBytes),
        w.reg.cx().queued_bytes_scan() as u64
    );
    assert!(
        w.reg.cx().queued_bytes_scan() > 3 + 32,
        "the handle entry is part of the cost"
    );
    // a cycle: each pair's far end travels in the other's queue; then every handle is dropped
    ipc::channel_write_in(&mut w.reg.cx(), &mut w.table, d, &[], &[b], &mut w.jobs).unwrap();
    w.table.close(&mut w.reg.cx(), a).unwrap();
    w.table.close(&mut w.reg.cx(), d).unwrap();
    let roots: Vec<_> = w.table.objects().collect();
    assert!(roots.is_empty());
    let swept = w.reg.sweep(&roots);
    assert!(swept >= 2, "the unreachable objects were destroyed");
    assert_eq!(w.used(j, Resource::Objects), w.reg.cx().live() as u64);
    assert_eq!(
        w.used(j, Resource::IpcBytes),
        w.reg.cx().queued_bytes_scan() as u64
    );
    assert_eq!(w.reg.cx().live(), 0);
    assert_eq!(w.used(j, Resource::IpcBytes), 0);
    // the job record lives while credits are pending and goes with the last one
    w.jobs.release(j);
    assert!(!w.jobs.exists(j));
}

/// D33: a read of a prefix gives the receiving job back exactly what left the queue: after it the job is charged the cost of the rest (a message of what is left, with no handle),
/// and the read of the rest brings it to nothing. Negative control `fault-prefix-keeps-charge` (the commit leaves the charge as it was) fails the first equality.
#[test]
fn a_read_of_a_prefix_credits_the_job_what_left_the_queue() {
    use kcore::job::JobsAt;
    let mut w = world();
    let j = w
        .jobs
        .create(JobId::ROOT, limits(UNLIMITED, UNLIMITED))
        .unwrap();
    let (a, b) = w.channel(j).unwrap();
    w.send(a, 20000).unwrap();
    assert_eq!(
        w.used(j, Resource::IpcBytes),
        ipc::message_cost(20000, 0) as u64,
        "the queued message is charged"
    );
    let ((_, _, token), _) = ipc::channel_peek_part(&mut w.reg.cx(), &w.table, b, 0).unwrap();
    let held = ipc::channel_take_part(&mut w.reg.cx(), &w.table, b, None, (12000, 0), Some(token))
        .unwrap();
    let jobs: &mut dyn JobsAt = &mut w.jobs;
    let got = ipc::channel_finish_with(
        &mut w.reg.cx(),
        &mut w.table,
        held,
        jobs,
        |_, _| Ok(()),
        ipc::as_ledger,
    )
    .unwrap();
    assert_eq!(got.data.len(), 12000);
    assert_eq!(
        w.used(j, Resource::IpcBytes),
        ipc::message_cost(8000, 0) as u64,
        "after a prefix the job is charged for the rest alone"
    );
    ipc::channel_read_in(&mut w.reg.cx(), &mut w.table, b, 65536, 0, &mut w.jobs).unwrap();
    assert_eq!(
        w.used(j, Resource::IpcBytes),
        0,
        "the rest read: nothing is charged"
    );
}
