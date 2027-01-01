//! The kernel's own ends of channels and sockets (`KernelEnd`, `KernelSocket`), and the kernel's handle table.

use super::call::{call_end, with_section, CallCx};
use super::*;

/// One operation of the kernel on its own table (ORG4, E1 to E15, U1): a call with no process (`CallCx::kernel`), ended as a call ends (its wakes, its list of
/// destructions paid, the reaps). Interrupts off, as for a user's call (the lookups pin an epoch, which needs preemption off). `Err`: no memory for the
/// call's section.
pub(super) fn kernel_call<R>(
    f: impl FnOnce(&mut ipc::Kobjs<'_>, &klock::htcell::HtCell) -> R,
) -> Result<R, Status> {
    crate::irq::off(|| {
        let mut cx = CallCx::kernel()?;
        // (a kernel read of a call's request has no user thread to lend to: the answer's reader, left by an earlier user read, is cleared, CALL3)
        cx.objs().answer().set_reader(0);
        let r = f(&mut cx.objs(), ktable());
        call_end(cx);
        Ok(r)
    })
}

/// The creator's end of a process's bootstrap channel, held by the kernel (S3c-1). Kernel
/// code (a test helper today, the launcher later) talks to the new process through it.
pub struct KernelEnd {
    pub(super) handle: Handle,
}

impl Drop for KernelEnd {
    /// Dropping an end closes it, so a forgotten end cannot leak a kernel-table slot.
    fn drop(&mut self) {
        ktable_close(self.handle);
    }
}

/// Take the kernel's end of `pid`'s bootstrap channel (once). Whoever takes it must `close` it.
pub fn take_bootstrap(pid: u64) -> Option<KernelEnd> {
    with_process(pid, |p| p.lock().kernel_end.take())
        .flatten()
        .map(|handle| KernelEnd { handle })
}

impl KernelEnd {
    pub fn write(&self, data: &[u8]) -> Result<(), Status> {
        self.write_handles(data, &[])
    }

    /// Take the oldest message (handles in it are closed: the kernel does not keep them), and its reply id when it is a `channel_call`'s request (0 for a plain message, CALL2): the answer to a call is
    /// `reply_handles` or `reply_with_vmo` with that id.
    pub fn read_request(&self) -> Result<(Vec<u8>, u64), Status> {
        kernel_call(|objs, kt| {
            let got = ipc::channel_read_in(
                objs,
                &mut kt.lock(),
                self.handle,
                MAX_MSG_BYTES,
                MAX_MSG_HANDLES,
                &mut kmem::lazy_jobs(),
            );
            match got {
                Ok(msg) => {
                    for h in msg.handles {
                        let _ = kt.lock().close(objs, h);
                    }
                    Ok((msg.data, msg.lent.map_or(0, |t| t.id)))
                }
                Err(ReadError::Status(st)) => Err(st),
                Err(ReadError::TooSmall { .. }) => Err(Status::BadState),
            }
        })?
    }

    /// Send `data` together with a new VMO holding `image` (the receiver gets a VMO handle
    /// with the default VMO rights), as the reply to call `call_id` (CALL2; 0: a plain write). Used to hand a program image to a launcher.
    pub fn reply_with_vmo(&self, call_id: u64, data: &[u8], image: &[u8]) -> Result<(), Status> {
        kernel_call(|objs, kt| {
            // (charged to the root job whole, now: a machine with no commit left refuses it)
            let id = crate::vmofam::vmo_with_bytes(image, JobId::ROOT)?;
            // (the ledger lazily: its gate for each charge alone, OBJ before it)
            let mut jobs_l = kmem::lazy_jobs();
            let h = match ipc::vmo_object_create_in(
                objs,
                &mut kt.lock(),
                id,
                &mut ipc::Quota::new(&mut jobs_l, kcore::job::Payer::unpoliced(JobId::ROOT)),
            ) {
                Ok(h) => h,
                Err(e) => {
                    crate::vmofam::release_vmo(id);
                    return Err(e);
                }
            };
            let r = send_or_reply(objs, kt, self.handle, call_id, data, &[h], &mut jobs_l);
            if r.is_err() {
                let _ = kt.lock().close(objs, h);
            }
            r
        })?
    }

    /// Send `data` with handles that are in the kernel's table (`ktable_*` helpers make them);
    /// they move into the message. Nothing moves if the write fails.
    pub fn write_handles(&self, data: &[u8], handles: &[Handle]) -> Result<(), Status> {
        self.reply_handles(0, data, handles)
    }

    /// [`KernelEnd::write_handles`] as the reply to call `id` (CALL2; 0: a plain write).
    pub fn reply_handles(&self, id: u64, data: &[u8], handles: &[Handle]) -> Result<(), Status> {
        kernel_call(|objs, kt| {
            send_or_reply(
                objs,
                kt,
                self.handle,
                id,
                data,
                handles,
                &mut kmem::lazy_jobs(),
            )
        })?
    }

    /// Wait until a message is readable or the peer has closed; false on timeout. The wait is the prepare-first protocol (`thread::wait_prepared`) over the
    /// kernel's table, which is read with no lock (E7): the thread is admitted to the observers for the wait and retired after it.
    pub fn wait_readable(&self, deadline: u64) -> bool {
        let h = self.handle;
        let me = thread::current();
        let Some(reg) = registry() else {
            return false;
        };
        let Ok(mut cx) = CallCx::kernel() else {
            return false;
        };
        let Ok(rec) = cx.objs().obs_admit(me) else {
            call_end(cx);
            return false;
        };
        let kt = ktable();
        let mask = abi::signals::READABLE | abi::signals::PEER_CLOSED;
        let r = {
            let mut objs = cx.objs();
            thread::wait_prepared(
                || {
                    ipc::signals_of(reg, kt, h)
                        .map(|sig| sig & mask != 0)
                        .unwrap_or(true)
                },
                || {
                    let via = kcore::observe::Via {
                        table: kcore::hview::Lookup::id(kt),
                        handle: h.0,
                    };
                    match ipc::resolve(reg, kt, h, None, abi::rights::Rights::NONE).map(|r| r.id) {
                        Ok(obj) => match objs.obs_register_rec(
                            rec,
                            obj,
                            kcore::observe::ObsKind::Mask(mask),
                            via,
                        ) {
                            Ok(true) => {
                                objs.obs_idle();
                                thread::Registered::Yes
                            }
                            Ok(false) => thread::Registered::Met,
                            Err(_) => thread::Registered::Poll,
                        },
                        // (the end's handle is gone: the look is made again)
                        Err(_) => thread::Registered::Met,
                    }
                },
                deadline,
            )
        };
        cx.objs().obs_retire_rec(rec); // (forgets its registration first)
        call_end(cx);
        r
    }

    /// Close the end (the same as dropping it).
    pub fn close(self) {
        drop(self);
    }
}

/// The kernel's end of a socket (in the kernel's own handle table), for the serial bridge.
#[cfg_attr(not(feature = "interactive"), allow(dead_code))]
pub struct KernelSocket {
    pub(super) handle: Handle,
}

impl Drop for KernelSocket {
    fn drop(&mut self) {
        ktable_close(self.handle);
    }
}

/// A new socket pair: the kernel keeps one end; the other end's handle is in the kernel's
/// table, ready to be sent to a process with [`KernelEnd::write_handles`].
#[cfg_attr(not(feature = "interactive"), allow(dead_code))]
pub fn kernel_socket_pair() -> Result<(KernelSocket, Handle), Status> {
    kernel_call(|objs, kt| {
        let (kernel, user) = with_quota(kcore::job::Payer::unpoliced(JobId::ROOT), |q| {
            ipc::socket_create_in(objs, &mut kt.lock(), q)
        })?;
        Ok((KernelSocket { handle: kernel }, user))
    })?
}

/// Close a handle in the kernel's own table (cleanup when a send did not happen). It cannot be refused: a section that is there for what cannot be (KT9).
pub fn ktable_close(h: Handle) {
    with_section(|s| {
        let _ = ktable().lock().close(&mut s.objs(), h);
    });
    notify();
}

/// A read-only VMO (READ, MAP, EXECUTE, DUPLICATE, TRANSFER) holding `bytes`, as a handle in the kernel's table. It is the boot image's: **the kernel is the authority for
/// its own image, so the handle carries EXECUTE** (DL3, OD423: a read-only child of it, made by the file server for each file, keeps the right, as a child has EXECUTE only if
/// the handle it was made from had it). It is never writable, so no code can be put into it.
pub fn ktable_readonly_vmo(bytes: &[u8]) -> Result<Handle, Status> {
    kernel_call(|objs, kt| {
        let id = crate::vmofam::vmo_with_bytes(bytes, JobId::ROOT)?;
        // (sealed before any object names it: nobody, the kernel's own callers included, writes it again, and `object_get_info` says so)
        if let Err(e) = crate::vmofam::seal_for_good(id) {
            crate::vmofam::release_vmo(id);
            return Err(e);
        }
        let made = ipc::vmo_object_create_in(
            objs,
            &mut kt.lock(),
            id,
            &mut ipc::Quota::new(
                &mut kmem::lazy_jobs(),
                kcore::job::Payer::unpoliced(JobId::ROOT),
            ),
        );
        let h = match made {
            Ok(h) => h,
            Err(e) => {
                crate::vmofam::release_vmo(id);
                return Err(e);
            }
        };
        let replaced = kt.lock().replace(
            objs,
            h,
            Rights(
                Rights::READ.0
                    | abi::rights::VmoRights::MAP.bits()
                    | abi::rights::VmoRights::EXECUTE.bits()
                    | Rights::DUPLICATE.0
                    | Rights::TRANSFER.0
                    | Rights::INSPECT.0, // (its size: `object_get_info`'s VMO topic, AC5)
            ),
        );
        if replaced.is_err() {
            let _ = kt.lock().close(objs, h);
        }
        replaced
    })?
}

#[cfg_attr(not(feature = "interactive"), allow(dead_code))]
impl KernelSocket {
    /// Up to `max` bytes the process wrote to its end.
    pub fn read(&self, max: usize) -> Result<Vec<u8>, Status> {
        kernel_call(|objs, kt| {
            ipc::socket_read_in(objs, kt, self.handle, max, &mut kmem::lazy_jobs())
        })?
    }

    /// Bytes for the process to read; returns how many were accepted.
    pub fn write(&self, data: &[u8]) -> Result<usize, Status> {
        kernel_call(|objs, kt| {
            ipc::socket_write_in(objs, kt, self.handle, data, 0, &mut kmem::lazy_jobs())
        })?
    }

    /// The socket's signals (READABLE, PEER_CLOSED, ...), 0 if it names nothing.
    pub fn signals(&self) -> u32 {
        crate::irq::off(|| {
            registry().map_or(0, |reg| {
                ipc::signals_of(reg, ktable(), self.handle).unwrap_or(0)
            })
        })
    }
}

/// The root authority, as three handles in the kernel's table (AC1, P2, INVARIANTS H5): the root job (the rights `Rights::JOB`: every job and process is
/// below it), the root resource (`Rights::RESOURCE`: device memory, DMA, interrupts, the harts) and a debug resource (`Rights::DEBUG`: `debug_write` and
/// `debug_stat`). The two resources are objects the kernel makes here, once for each program it starts (there is no other maker); the root job is a new
/// handle to the root job's one object, made once at boot (JBO1, `ksys::roots`); no system call makes one, and no process is "privileged": the kernel sends them in the startup
/// message of the processes it starts itself (`init`, the test harness's `suite` and the `crash` starts that need them), and everything else holds only
/// what one of those gave it.
pub struct Roots {
    pub job: Handle,
    pub resource: Handle,
    pub debug: Handle,
}

impl Roots {
    /// The three handles: the two resource objects made, charged to the root job (they are its own), and a new handle to the root job's object.
    pub fn make() -> Result<Roots, Status> {
        kernel_call(Roots::make_in)?
    }

    /// `make` over the kernel's call (a frame of its own: KT13).
    #[inline(never)]
    fn make_in(objs: &mut ipc::Kobjs<'_>, ktable: &klock::htcell::HtCell) -> Result<Roots, Status> {
        // (JBO1, OD336 (1): the root job's one object, made in `fresh_state`)
        let root = root_job().ok_or(Status::BadState)?;
        let mut kt_g = ktable.lock();
        let kt = &mut *kt_g;
        // (a new handle to the root job's one object; nothing is made or charged for it)
        let job = ksys::roots::give_root_job(objs, kt, kmem::job_heads(), root, Rights::JOB)?;
        match Roots::make_resources(objs, kt) {
            Ok((resource, debug)) => Ok(Roots {
                job,
                resource,
                debug,
            }),
            Err(e) => {
                let _ = kt.close(objs, job);
                Err(e)
            }
        }
    }

    /// The two resource objects, charged to the root job (a frame of its own: KT13). Neither is left behind on an error.
    #[inline(never)]
    fn make_resources(
        objs: &mut kcore::ipc::Kobjs<'_>,
        kt: &mut kcore::handle::HandleTable,
    ) -> Result<(Handle, Handle), Status> {
        // (the ledger lazily: its gate for each charge alone, OBJ before it)
        let mut jobs_l = kmem::lazy_jobs();
        let mut q = ipc::Quota::new(&mut jobs_l, kcore::job::Payer::unpoliced(JobId::ROOT));
        let resource = ipc::resource_object_create_in(objs, kt, &mut q)?;
        match ipc::debug_object_create_in(objs, kt, &mut q) {
            Ok(debug) => Ok((resource, debug)),
            Err(e) => {
                let _ = kt.close(objs, resource);
                Err(e)
            }
        }
    }

    /// The three handles, in the order of [`Roots::roles`].
    pub fn handles(&self) -> [Handle; 3] {
        [self.job, self.resource, self.debug]
    }

    /// The startup message's roles for the three, from handle index `first` on: `Role::Job` (the root job), `Role::Resource` (the root resource) and
    /// `Role::Debug`.
    pub fn roles(first: u32) -> [(proto::startup::Role, u32); 3] {
        use proto::startup::Role;
        [
            (Role::Job, first),
            (Role::Resource, first.saturating_add(1)),
            (Role::Debug, first.saturating_add(2)),
        ]
    }

    /// Close the three in the kernel's table (a send that did not happen).
    pub fn discard(self) {
        for h in self.handles() {
            ktable_close(h);
        }
    }
}

/// Send `roots` as the first message on the bootstrap channel of a program the kernel started (`end` is the kernel's end): a startup message with the
/// three root roles and no arguments. The handles move into the message; nothing does if the write fails. The program reads it with `rt::startup::read`,
/// before any other message the helper protocols put on the channel.
#[cfg_attr(feature = "interactive", allow(dead_code))]
pub fn send_roots(end: &KernelEnd, roots: Roots) -> Result<(), Status> {
    // (the message is built with fallible calls: a machine out of memory refuses the start, it does not abort the kernel)
    let msg = proto::startup::Startup::of(&[], &Roots::roles(0))
        .map_err(|_| Status::NoMemory)
        .and_then(|s| s.encode_inline().map_err(|_| Status::NoMemory));
    let msg = match msg {
        Ok(m) => m,
        Err(e) => {
            roots.discard();
            return Err(e);
        }
    };
    match end.write_handles(&msg, &roots.handles()) {
        Ok(()) => Ok(()),
        Err(e) => {
            roots.discard();
            Err(e)
        }
    }
}

/// Start `image` with start argument `arg`, and send it the root handles as its first message (see [`send_roots`]): `(process id, thread id)` as
/// `start` answers, and the kernel's end of the bootstrap channel for the caller that wants to talk on. A failure after the start (only a machine out of
/// memory can cause one) closes the kernel's end, so the program, which waits for its message, ends, and reaps it before answering the error.
#[cfg_attr(feature = "interactive", allow(dead_code))]
pub fn start_with_roots(image: &[u8], arg: u64) -> Result<(u64, Tid, KernelEnd), LoadError> {
    let roots = Roots::make().map_err(|_| LoadError::NoMemory)?;
    let (pid, tid) = match start(image, arg) {
        Ok(p) => p,
        Err(e) => {
            roots.discard();
            return Err(e);
        }
    };
    let Some(end) = take_bootstrap(pid) else {
        roots.discard();
        let _ = finish(pid, tid);
        return Err(LoadError::NoMemory);
    };
    if send_roots(&end, roots).is_err() {
        // the program waits for its startup message: closing the kernel's end ends the wait (no message: it exits), and `finish` reaps it
        drop(end);
        let _ = finish(pid, tid);
        return Err(LoadError::NoMemory);
    }
    Ok((pid, tid, end))
}

/// A message on the peer of `ch`: the reply to call `id` when it is not 0 (`ipc::channel_reply_in`: the kernel's own reader lent nothing, so there is no lend to end),
/// else a plain write.
fn send_or_reply(
    objs: &mut ipc::Kobjs,
    kt: &klock::htcell::HtCell,
    ch: Handle,
    id: u64,
    data: &[u8],
    handles: &[Handle],
    jobs: &mut dyn kcore::job::JobsAt,
) -> Result<(), Status> {
    if id == 0 {
        ipc::channel_write_in(objs, &mut kt.lock(), ch, data, handles, jobs)
    } else {
        ipc::channel_reply_in(
            objs,
            &mut kt.lock(),
            ch,
            id,
            data,
            handles,
            jobs,
            &mut |_, _| {},
        )
    }
}
