//! The kernel's own ends of channels and sockets (`KernelEnd`, `KernelSocket`), and the kernel's handle table.

use super::call::{call_end, CallCx};
use super::*;

/// The creator's end of a process's bootstrap channel, held by the kernel (S3c-1). Kernel
/// code (a test helper today, the launcher later) talks to the new process through it.
pub struct KernelEnd {
    pub(super) handle: Handle,
}

impl Drop for KernelEnd {
    /// Dropping an end closes it, so a forgotten end cannot leak a kernel-table slot.
    fn drop(&mut self) {
        locked_state(|s| {
            let _ = s.shared.ktable.lock().close(
                &mut kcore::ipc::Kobjs::new(&s.shared.reg, &mut s.sec),
                self.handle,
            );
        });
        notify();
    }
}

/// Take the kernel's end of `pid`'s bootstrap channel (once). Whoever takes it must `close` it.
pub fn take_bootstrap(pid: u64) -> Option<KernelEnd> {
    locked_state(|s| {
        s.procs
            .get(&pid)?
            .lock()
            .kernel_end
            .take()
            .map(|handle| KernelEnd { handle })
    })
}

impl KernelEnd {
    pub fn write(&self, data: &[u8]) -> Result<(), Status> {
        let r = locked_state(|s| {
            ipc::channel_write_in(
                &mut kcore::ipc::Kobjs::new(&s.shared.reg, &mut s.sec),
                &mut s.shared.ktable.lock(),
                self.handle,
                data,
                &[],
                &mut kmem::lazy_jobs(),
            )
        });
        notify();
        r
    }

    /// Take the oldest message (handles in it are closed: the kernel does not keep them).
    pub fn read(&self) -> Result<Vec<u8>, Status> {
        let r = locked_state(|s| {
            let got = ipc::channel_read_in(
                &mut kcore::ipc::Kobjs::new(&s.shared.reg, &mut s.sec),
                &mut s.shared.ktable.lock(),
                self.handle,
                MAX_MSG_BYTES,
                MAX_MSG_HANDLES,
                &mut kmem::lazy_jobs(),
            );
            match got {
                Ok(msg) => {
                    for h in msg.handles {
                        let _ = s
                            .shared
                            .ktable
                            .lock()
                            .close(&mut kcore::ipc::Kobjs::new(&s.shared.reg, &mut s.sec), h);
                    }
                    Ok(msg.data)
                }
                Err(ReadError::Status(st)) => Err(st),
                Err(ReadError::TooSmall { .. }) => Err(Status::BadState),
            }
        });
        notify();
        r
    }

    /// Send `data` together with a new VMO holding `image` (the receiver gets a VMO handle
    /// with the default VMO rights). Used to hand a program image to a launcher.
    pub fn write_with_vmo(&self, data: &[u8], image: &[u8]) -> Result<(), Status> {
        let r = locked_state(|s| {
            // (charged to the root job whole, now: a machine with no commit left refuses it)
            let id = crate::vmofam::vmo_with_bytes(image, JobId::ROOT)?;
            // (the ledger lazily: its gate for each charge alone, OBJ before it)
            let mut jobs_l = kmem::lazy_jobs();
            let h = match ipc::vmo_object_create_in(
                &mut kcore::ipc::Kobjs::new(&s.shared.reg, &mut s.sec),
                &mut s.shared.ktable.lock(),
                id,
                &mut ipc::Quota::new(&mut jobs_l, kcore::job::Payer::unpoliced(JobId::ROOT)),
            ) {
                Ok(h) => h,
                Err(e) => {
                    crate::vmofam::release_vmo(id);
                    return Err(e);
                }
            };
            let r = ipc::channel_write_in(
                &mut kcore::ipc::Kobjs::new(&s.shared.reg, &mut s.sec),
                &mut s.shared.ktable.lock(),
                self.handle,
                data,
                &[h],
                &mut jobs_l,
            );
            if r.is_err() {
                let _ = s
                    .shared
                    .ktable
                    .lock()
                    .close(&mut kcore::ipc::Kobjs::new(&s.shared.reg, &mut s.sec), h);
            }
            r
        });
        notify();
        r
    }

    /// Send `data` with handles that are in the kernel's table (`ktable_*` helpers make them);
    /// they move into the message. Nothing moves if the write fails.
    pub fn write_handles(&self, data: &[u8], handles: &[Handle]) -> Result<(), Status> {
        let r = locked_state(|s| {
            ipc::channel_write_in(
                &mut kcore::ipc::Kobjs::new(&s.shared.reg, &mut s.sec),
                &mut s.shared.ktable.lock(),
                self.handle,
                data,
                handles,
                &mut kmem::lazy_jobs(),
            )
        });
        notify();
        r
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
        super::waits::awake(&mut cx.objs());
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
        any_state(|s| {
            let _ = s.shared.ktable.lock().close(
                &mut kcore::ipc::Kobjs::new(&s.shared.reg, &mut s.sec),
                self.handle,
            );
        });
        notify();
    }
}

/// A new socket pair: the kernel keeps one end; the other end's handle is in the kernel's
/// table, ready to be sent to a process with [`KernelEnd::write_handles`].
#[cfg_attr(not(feature = "interactive"), allow(dead_code))]
pub fn kernel_socket_pair() -> Result<(KernelSocket, Handle), Status> {
    any_state(|s| {
        let (kernel, user) = with_quota(kcore::job::Payer::unpoliced(JobId::ROOT), |q| {
            ipc::socket_create_in(
                &mut kcore::ipc::Kobjs::new(&s.shared.reg, &mut s.sec),
                &mut s.shared.ktable.lock(),
                q,
            )
        })?;
        Ok((KernelSocket { handle: kernel }, user))
    })
}

/// A read-only VMO (READ, MAP, DUPLICATE, TRANSFER) holding `bytes`, as a handle in the
/// kernel's table.
/// Close a handle in the kernel's own table (cleanup when a send did not happen).
pub fn ktable_close(h: Handle) {
    any_state(|s| {
        let _ = s
            .shared
            .ktable
            .lock()
            .close(&mut kcore::ipc::Kobjs::new(&s.shared.reg, &mut s.sec), h);
    });
    notify();
}

pub fn ktable_readonly_vmo(bytes: &[u8]) -> Result<Handle, Status> {
    locked_state(|s| {
        let id = crate::vmofam::vmo_with_bytes(bytes, JobId::ROOT)?;
        let made = ipc::vmo_object_create_in(
            &mut kcore::ipc::Kobjs::new(&s.shared.reg, &mut s.sec),
            &mut s.shared.ktable.lock(),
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
        let replaced = s.shared.ktable.lock().replace(
            &mut kcore::ipc::Kobjs::new(&s.shared.reg, &mut s.sec),
            h,
            Rights(
                Rights::READ.0
                    | abi::rights::VmoRights::MAP.bits()
                    | Rights::DUPLICATE.0
                    | Rights::TRANSFER.0
                    | Rights::INSPECT.0, // (its size: `object_get_info`'s VMO topic, AC5)
            ),
        );
        if replaced.is_err() {
            let _ = s
                .shared
                .ktable
                .lock()
                .close(&mut kcore::ipc::Kobjs::new(&s.shared.reg, &mut s.sec), h);
        }
        replaced
    })
}

#[cfg_attr(not(feature = "interactive"), allow(dead_code))]
impl KernelSocket {
    /// Up to `max` bytes the process wrote to its end.
    pub fn read(&self, max: usize) -> Result<Vec<u8>, Status> {
        let r = any_state(|s| {
            ipc::socket_read_in(
                &mut kcore::ipc::Kobjs::new(&s.shared.reg, &mut s.sec),
                &s.shared.ktable,
                self.handle,
                max,
                &mut kmem::lazy_jobs(),
            )
        });
        notify();
        r
    }

    /// Bytes for the process to read; returns how many were accepted.
    pub fn write(&self, data: &[u8]) -> Result<usize, Status> {
        let r = any_state(|s| {
            ipc::socket_write_in(
                &mut kcore::ipc::Kobjs::new(&s.shared.reg, &mut s.sec),
                &s.shared.ktable,
                self.handle,
                data,
                &mut kmem::lazy_jobs(),
            )
        });
        notify();
        r
    }

    /// The socket's signals (READABLE, PEER_CLOSED, ...), 0 if it names nothing.
    pub fn signals(&self) -> u32 {
        any_state(|s| ipc::signals_of(&s.shared.reg, &s.shared.ktable, self.handle).unwrap_or(0))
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
        locked_state(Roots::make_in)
    }

    /// `make` over the state (a frame of its own: KT13).
    #[inline(never)]
    fn make_in(s: &mut UserState) -> Result<Roots, Status> {
        // (JBO1, OD336 (1): the root job's one object, made in `fresh_state`)
        let root = s.root_job.ok_or(Status::BadState)?;
        let UserState { shared, sec, .. } = s;
        let objs = &mut kcore::ipc::Kobjs::new(&shared.reg, sec);
        let mut kt_g = shared.ktable.lock();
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
    let msg = proto::startup::Startup {
        args: Vec::new(),
        env: Vec::new(),
        namespace: Vec::new(),
        roles: Roots::roles(0).to_vec(),
    }
    .encode();
    let Ok(msg) = msg else {
        roots.discard();
        return Err(Status::InvalidArgs);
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
