//! The contract between the OS-track kernel and everything that talks to it.
//! S0 holds only what the boot test needs; the syscall table arrives with S3 and
//! is specified in `SYSCALLS.md` first.
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::arithmetic_side_effects,
        clippy::panic,
        clippy::unreachable,
        clippy::undocumented_unsafe_blocks
    )
)] // KT3 (KERNEL-V1-SPEC 7.4); sites that remain carry `#[allow] // INVARIANT:`
#![no_std]
#![forbid(unsafe_code)]

/// The values of QEMU's test finisher (a SiFive test device; its address comes from the device tree): writing one ends the emulation with
/// an exit status.
pub mod arch;
pub mod version;

pub mod finisher {
    /// Write this to exit QEMU with status 0.
    pub const PASS: u32 = 0x5555;
    /// The value that exits QEMU with status `code` (1 to 0xffff).
    pub const fn fail(code: u16) -> u32 {
        ((code as u32) << 16) | 0x3333
    }
}

/// Status codes returned in `a0` by every syscall (SYSCALLS.md, "Status codes").
pub mod status {
    #[repr(i32)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Status {
        Ok = 0,
        BadHandle = -1,
        WrongType = -2,
        AccessDenied = -3,
        InvalidArgs = -4,
        NoMemory = -5,
        ShouldWait = -6,
        PeerClosed = -7,
        BufferTooSmall = -8,
        TooBig = -9,
        BadState = -10,
        NotSupported = -11,
        TimedOut = -12,
        BadSyscall = -13,
        /// A blocking call that was told to stop by `thread_interrupt` (slice T, T56), or a call whose wait a kill or an interrupt ended: nothing it was
        /// waiting for happened, and a call that changed nothing may be made again by the caller if it still wants it.
        Interrupted = -14,
        /// A call refused because the caller's job, or a job above it, is at one of its limits (OD188, KERNEL-V1-SPEC 4.7): the caller can
        /// free its own memory or ask for a larger limit. A machine with no memory to give (RAM, a system-wide backstop) is `NoMemory`.
        Quota = -15,
        // -16 was RETRY until ABI major 27 (OD419, NR9): no call answers "call again", the kernel waits for what held the call off and makes it again itself.
        // Never reuse -16.
        /// `channel_reply` named a reply id whose call is not waiting any more (it timed out, was abandoned, its thread ended, or it was never a call, or it
        /// has its reply already). The reply was not kept and the handles it carried were closed (OD421, CALL2). -17; -16 stays retired (OD419).
        CallerGone = -17,
        /// A `channel_call` was interrupted before the server read its request: the kernel took the request back out of the server's queue and its handles back into
        /// the caller's table, in the slots they left. **Nothing happened**, so the call may be made again (OD421, CALL3). -18.
        NotDelivered = -18,
        /// A file server's volume has no room left for the write (a full disk; STR10, ABI 35.1): what `pager_fail_grant` says when the server cannot give the pages
        /// even after taking back what it had spared. The library's `ENOSPC`. A server's own memory or an account's limit is `Quota`. -19.
        NoSpace = -19,
        /// A file server refused a write for **its own budget** of unwritten data, not for want of room on the volume (STR10, OD451, ABI 35.1): the file library makes a
        /// `MakeRoom` request and tries again, so a program sees this status only from a server it has no connection to. Told apart from `NoSpace`, so that a
        /// full disk and a busy one are not the same error. The library's `ENOBUFS`. -20.
        Budget = -20,
    }

    impl Status {
        pub const fn code(self) -> i32 {
            self as i32
        }

        pub fn from_code(code: i32) -> Option<Status> {
            Some(match code {
                0 => Status::Ok,
                -1 => Status::BadHandle,
                -2 => Status::WrongType,
                -3 => Status::AccessDenied,
                -4 => Status::InvalidArgs,
                -5 => Status::NoMemory,
                -6 => Status::ShouldWait,
                -7 => Status::PeerClosed,
                -8 => Status::BufferTooSmall,
                -9 => Status::TooBig,
                -10 => Status::BadState,
                -11 => Status::NotSupported,
                -12 => Status::TimedOut,
                -13 => Status::BadSyscall,
                -14 => Status::Interrupted,
                -15 => Status::Quota,
                -17 => Status::CallerGone,
                -18 => Status::NotDelivered,
                -19 => Status::NoSpace,
                -20 => Status::Budget,
                _ => return None,
            })
        }
    }
}

/// A handle value as userland sees it (SYSCALLS.md, "ABI").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Handle(pub u64);

impl Handle {
    pub const INVALID: Handle = Handle(0);
}

/// Rights carried by a handle (SYSCALLS.md, "Rights"). Rights only ever shrink.
///
/// The 32 bits are in three ranges (AC2, P3, OD257): bits 0 to 15 are **generic** (the same meaning for every kind of object), bits 16 to 30 are **per kind**
/// (the meaning is given by the object's kind, and two kinds use the same bit for different things), and bit 31 is [`Rights::SAME`], which is no right.
/// The generic rights are constants of [`Rights`]; the per-kind rights are typed constants of the kind's own type ([`VmoRights`], [`ProcessRights`],
/// [`JobRights`], [`DomainRights`]), so that a right of one kind cannot be named where another kind's handle is looked up (`Need<K>`).
pub mod rights {
    use core::marker::PhantomData;

    /// The generic range: bits 0 to 15.
    pub const GENERIC_MASK: u32 = 0xffff;
    /// The per-kind range: bits 16 to 30.
    pub const KIND_MASK: u32 = 0x7fff_0000;

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct Rights(pub u32);

    /// Markers for the kinds that have per-kind rights.
    pub mod kind {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum Vmo {}
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum File {}
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum Process {}
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum Job {}
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum Domain {}
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum Timer {}
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum Clock {}
    }

    /// A set of per-kind rights (bits 16 to 30) of the kind `K`. Only the constants of the kind's own `impl` make one.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct KindRights<K>(u32, PhantomData<K>);

    pub type VmoRights = KindRights<kind::Vmo>;
    pub type FileRights = KindRights<kind::File>;
    pub type ProcessRights = KindRights<kind::Process>;
    pub type JobRights = KindRights<kind::Job>;
    pub type DomainRights = KindRights<kind::Domain>;
    pub type TimerRights = KindRights<kind::Timer>;
    pub type ClockRights = KindRights<kind::Clock>;

    impl<K> KindRights<K> {
        const fn bit(n: u32) -> KindRights<K> {
            KindRights(1u32.wrapping_shl(16u32.wrapping_add(n)), PhantomData)
        }
        pub const NONE: KindRights<K> = KindRights(0, PhantomData);
        pub const fn bits(self) -> u32 {
            self.0
        }
        /// As a plain rights word (for a handle's default rights, an argument of `handle_duplicate`, and so on).
        pub const fn rights(self) -> Rights {
            Rights(self.0)
        }
        pub const fn union(self, other: KindRights<K>) -> KindRights<K> {
            KindRights(self.0 | other.0, PhantomData)
        }
    }

    impl VmoRights {
        /// Map the VMO executable (`process_map` with `PF_X`).
        pub const EXECUTE: VmoRights = Self::bit(0);
        /// Map the VMO into an address space (`process_map`).
        pub const MAP: VmoRights = Self::bit(1);
        /// Change a VMO's size or take its committed pages away (`vmo_set_size`, `vmo_decommit`, with WRITE; T326, OD241). The handle `vmo_create` returns
        /// has it; the handle a file server gives for a file's VMO never does (S4-SPEC 7), so a client cannot change the size or the pages of the server's
        /// file behind its back. A duplicate has it only if its source had it.
        pub const RESIZE: VmoRights = Self::bit(2);
        /// Commit a RESERVE VMO's pages now (`vmo_commit`): the pages are charged to the VMO's creating job, so a holder with this right spends the
        /// creator's quota (slice V). Only the handle `vmo_create` returns for a RESERVE VMO has it (OD213 (6)); a creator narrows it away before handing
        /// the VMO to someone else. An ordinary VMO, charged whole when it was made, is committed with WRITE.
        pub const COMMIT: VmoRights = Self::bit(3);
        /// The VMO may be mapped into a device domain (`iodomain_map`, IOMMU-SPEC 4.1; a DMA VMO handle only). It does not lead to a physical address:
        /// no call returns one (IOMMU-SPEC 4.8, IOMMU12).
        pub const DMA: VmoRights = Self::bit(4);
        /// Every VMO right.
        pub const MASK: VmoRights = Self::EXECUTE
            .union(Self::MAP)
            .union(Self::RESIZE)
            .union(Self::COMMIT)
            .union(Self::DMA);
    }

    impl FileRights {
        /// Map the File executable (`process_map` with `PF_X`). The same bit as [`VmoRights::EXECUTE`] (STR20: a File's rights are numbered as a VMO's, so a program names a right once).
        pub const EXECUTE: FileRights = Self::bit(0);
        /// Map the File into an address space (`process_map`).
        pub const MAP: FileRights = Self::bit(1);
        /// Every File right of its own kind. A File never has RESIZE, COMMIT or DMA (STR20): `file_create` refuses them with INVALID_ARGS.
        pub const MASK: FileRights = Self::EXECUTE.union(Self::MAP);
    }

    impl ProcessRights {
        /// `process_start`, and the target of `process_clone_handles` (the handles are installed into a process that has not started).
        pub const START: ProcessRights = Self::bit(0);
        /// Change the process's address space from outside: `process_map`, `process_unmap`, `process_protect`, and the target of `process_clone_region`.
        pub const MAP_INTO: ProcessRights = Self::bit(1);
        /// Add threads to the process (`thread_spawn`).
        pub const THREADS: ProcessRights = Self::bit(2);
        /// End the process (`process_kill`).
        pub const KILL: ProcessRights = Self::bit(3);
        /// Stop and continue the process (`process_suspend`, `process_resume`).
        pub const SUSPEND: ProcessRights = Self::bit(4);
        /// Handle the process's faults (`process_exception_channel`).
        pub const EXCEPTION: ProcessRights = Self::bit(5);
        /// The source of `process_clone_region` and `process_clone_handles`: the right to take a copy of the process's regions and handles. It is as strong as control of the process: a SHARE maps the source's own VMOs (writable ones too) into the target, and the handles copied are the source's.
        pub const CLONE_FROM: ProcessRights = Self::bit(6);
        /// Every process right.
        pub const MASK: ProcessRights = Self::START
            .union(Self::MAP_INTO)
            .union(Self::THREADS)
            .union(Self::KILL)
            .union(Self::SUSPEND)
            .union(Self::EXCEPTION)
            .union(Self::CLONE_FROM);
    }

    impl JobRights {
        /// End everything in the job (`job_kill`).
        pub const KILL: JobRights = Self::bit(0);
        /// Change a job's limits (`job_set_limits` and the calls that fold into it). Apart from MANAGE so that a program can be given the power to make
        /// things inside a job without the power to lift the job's limits.
        pub const SET_LIMITS: JobRights = Self::bit(1);
        /// Every job right.
        pub const MASK: JobRights = Self::KILL.union(Self::SET_LIMITS);
    }

    impl TimerRights {
        /// Arm, re-arm and cancel the timer (`timer_set`, `timer_cancel`) and take its expiry count (`timer_take`, which clears it). A handle without it can only wait
        /// for the timer, bind it to a port and inspect it (OF1).
        pub const SET: TimerRights = Self::bit(0);
        /// Every timer right.
        pub const MASK: TimerRights = Self::SET;
    }

    impl ClockRights {
        /// Say how wall time follows from the monotonic clock (`clock_set`, CLK1). The one right that changes a clock object: a handle without it arms
        /// timers on the clock, waits for a step and inspects it.
        pub const SET: ClockRights = Self::bit(0);
        /// Every clock right.
        pub const MASK: ClockRights = Self::SET;
    }

    impl DomainRights {
        /// Map a DMA VMO into the domain (`iodomain_map`, IOMMU-SPEC 4.1).
        pub const IO_MAP: DomainRights = Self::bit(0);
        /// Remove a mapping of the domain (`iodomain_unmap`).
        pub const IO_UNMAP: DomainRights = Self::bit(1);
        /// Grant an interrupt vector of the domain (`iodomain_grant_vector`, IOMMU7).
        pub const IO_GRANT: DomainRights = Self::bit(2);
        /// Destroy the domain (`iodomain_destroy`).
        pub const IO_DESTROY: DomainRights = Self::bit(3);
        /// Every device-domain right.
        pub const MASK: DomainRights = Self::IO_MAP
            .union(Self::IO_UNMAP)
            .union(Self::IO_GRANT)
            .union(Self::IO_DESTROY);
    }

    /// What a lookup of a handle of kind `K` requires: generic rights, and rights of `K`. A rights word with per-kind bits in it (that of another kind,
    /// say) becomes a need no handle can meet, so a right of the wrong kind is refused and never silently dropped.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Need<K>(Rights, PhantomData<K>);

    impl<K> Need<K> {
        pub const fn rights(self) -> Rights {
            self.0
        }
    }

    impl<K> From<Rights> for Need<K> {
        fn from(r: Rights) -> Need<K> {
            if r.0 & KIND_MASK != 0 {
                // (no handle holds all fifteen per-kind bits: the largest kind has seven)
                Need(Rights(r.0 | KIND_MASK), PhantomData)
            } else {
                Need(r, PhantomData)
            }
        }
    }

    impl<K> From<KindRights<K>> for Need<K> {
        fn from(r: KindRights<K>) -> Need<K> {
            Need(Rights(r.0), PhantomData)
        }
    }

    impl<K> core::ops::BitOr<Rights> for KindRights<K> {
        type Output = Need<K>;
        fn bitor(self, o: Rights) -> Need<K> {
            Need::from(o).or(Need::from(self))
        }
    }

    impl<K> core::ops::BitOr<KindRights<K>> for Rights {
        type Output = Need<K>;
        fn bitor(self, o: KindRights<K>) -> Need<K> {
            o | self
        }
    }

    impl<K> core::ops::BitOr<KindRights<K>> for KindRights<K> {
        type Output = KindRights<K>;
        fn bitor(self, o: KindRights<K>) -> KindRights<K> {
            self.union(o)
        }
    }

    impl<K> core::ops::BitOr<KindRights<K>> for Need<K> {
        type Output = Need<K>;
        fn bitor(self, o: KindRights<K>) -> Need<K> {
            self.or(Need::from(o))
        }
    }

    impl<K> core::ops::BitOr<Rights> for Need<K> {
        type Output = Need<K>;
        fn bitor(self, o: Rights) -> Need<K> {
            self.or(Need::from(o))
        }
    }

    impl<K> Need<K> {
        const fn or(self, o: Need<K>) -> Need<K> {
            Need(Rights(self.0 .0 | o.0 .0), PhantomData)
        }
    }

    impl Rights {
        pub const NONE: Rights = Rights(0);
        // ---- the generic range, bits 0 to 15 ----
        pub const DUPLICATE: Rights = Rights(1 << 0);
        pub const TRANSFER: Rights = Rights(1 << 1);
        pub const READ: Rights = Rights(1 << 2);
        pub const WRITE: Rights = Rights(1 << 3);
        pub const SIGNAL: Rights = Rights(1 << 6);
        pub const WAIT: Rights = Rights(1 << 7);
        /// The generic control right of the kinds that have one (thread, job, port, pager, interrupt, resource, exception). Not a process right (AC2, T5).
        pub const MANAGE: Rights = Rights(1 << 8);
        pub const INSPECT: Rights = Rights(1 << 9);
        /// Set the object's display name (`object_set_name`, OF6): a generic right, so one rule serves the seven kinds that have a name (process, thread, VMO,
        /// job, channel, port, timer). **A name is for display only (NM1)**: holding this right changes what a dump or `ps` shows and nothing else.
        pub const SET_NAME: Rights = Rights(1 << 10);
        /// Set and clear the user bits of the **other end** of a channel or socket (`object_signal_peer`, IPK1, OD397): the right to ring the peer's doorbell. A generic right: the two kinds that have a peer carry it by default.
        pub const SIGNAL_PEER: Rights = Rights(1 << 11);
        /// Every assigned right bit: the generic range and the per-kind range (not `SAME`). What a particular kind may hold is `valid_for`.
        pub const ALL: Rights = Rights(GENERIC_MASK | KIND_MASK);
        /// Not a right: "the same rights as the source", for duplicate and replace.
        pub const SAME: Rights = Rights(1 << 31);

        pub const CHANNEL: Rights = Rights(
            Self::DUPLICATE.0
                | Self::TRANSFER.0
                | Self::READ.0
                | Self::WRITE.0
                | Self::SIGNAL.0
                | Self::SIGNAL_PEER.0
                | Self::WAIT.0
                | Self::INSPECT.0
                | Self::SET_NAME.0,
        );
        /// A VMO: the VMO rights without COMMIT, DMA and WAIT (WAIT, for NO_HOLDERS, is given only to a file's maker: `PAGER_FILE`, and the handle `vmo_create_maker` returns, STR15).
        pub const VMO: Rights = Rights(
            Self::DUPLICATE.0
                | Self::TRANSFER.0
                | Self::READ.0
                | Self::WRITE.0
                | Self::INSPECT.0
                | Self::SET_NAME.0
                | VmoRights::EXECUTE.bits()
                | VmoRights::MAP.bits()
                | VmoRights::RESIZE.bits(),
        );
        /// A File (STR20): READ, WRITE, EXECUTE, MAP, INSPECT, DUPLICATE and TRANSFER. Never COMMIT, RESIZE, WAIT or SET_NAME: a File is what a file server lets others hold, and it is not memory they run.
        pub const FILE: Rights = Rights(
            Self::DUPLICATE.0
                | Self::TRANSFER.0
                | Self::READ.0
                | Self::WRITE.0
                | Self::INSPECT.0
                | FileRights::EXECUTE.bits()
                | FileRights::MAP.bits(),
        );
        /// A process, as `process_create` and `process_start`'s parent see it: every process right, and no MANAGE.
        pub const PROCESS: Rights = Rights(
            Self::DUPLICATE.0
                | Self::TRANSFER.0
                | Self::INSPECT.0
                | Self::WAIT.0
                | Self::SET_NAME.0
                | ProcessRights::MASK.bits(),
        );
        /// A process's own view of itself (`process_self`): its memory, threads and fault channel, and to be a source of a clone; it cannot be sent away,
        /// and it cannot end, stop or start the process.
        pub const PROCESS_SELF: Rights = Rights(
            Self::DUPLICATE.0
                | Self::INSPECT.0
                | Self::WAIT.0
                | Self::SET_NAME.0
                | ProcessRights::MAP_INTO.bits()
                | ProcessRights::THREADS.bits()
                | ProcessRights::EXCEPTION.bits()
                | ProcessRights::CLONE_FROM.bits(),
        );
        /// A socket end: SIGNAL (its own user bits, `object_signal`: a reader lowers its own doorbell) and SIGNAL_PEER (the other end's, `object_signal_peer`) since ABI 40.0 (IPK1),
        /// and INSPECT (the SOCKET topic of `object_get_info`: IPK3).
        pub const SOCKET: Rights = Rights(
            Self::DUPLICATE.0
                | Self::TRANSFER.0
                | Self::READ.0
                | Self::WRITE.0
                | Self::SIGNAL.0
                | Self::SIGNAL_PEER.0
                | Self::INSPECT.0
                | Self::WAIT.0,
        );
        /// A port: bind and unbind (MANAGE), wait (WAIT), and **queue a user packet (WRITE, OF3)**: the right to queue is the right to spend the port's job's
        /// queued-data quota, so a duplicate given to a sender carries WRITE only when that is meant.
        pub const PORT: Rights = Rights(
            Self::DUPLICATE.0
                | Self::TRANSFER.0
                | Self::MANAGE.0
                | Self::WAIT.0
                | Self::WRITE.0
                | Self::INSPECT.0
                | Self::SET_NAME.0,
        );
        /// An exception (EX2): resolve it (`exception_resume`), pass it on, hand it to another thread.
        pub const EXCEPTION: Rights = Rights(Self::TRANSFER.0 | Self::MANAGE.0);
        /// A pager (MM9): create its VMOs, supply and fail their pages (MANAGE).
        pub const PAGER: Rights = Rights(Self::DUPLICATE.0 | Self::TRANSFER.0 | Self::MANAGE.0);
        /// The handle `pager_create_vmo` returns (STR15, STR22): the VMO rights **without TRANSFER**, and WAIT, the right to wait for the signal NO_HOLDERS. It cannot be sent in a message, and nor can a duplicate
        /// (`handle_duplicate` cannot add a right), so no program is sent a pager's VMO (`process_clone_handles` into a process of the same job copies it, as it copies any handle with DUPLICATE: that is no message, and the caller need not be its holder). The object is the file's maker from its creation, and this is the only handle to a **new** object (made by
        /// the call, handed to its caller alone) that has WAIT by default; the other is the handle `vmo_create_maker` returns (the source's rights and WAIT).
        pub const PAGER_FILE: Rights = Rights((Self::VMO.0 & !Self::TRANSFER.0) | Self::WAIT.0);
        pub const THREAD: Rights = Rights(
            Self::DUPLICATE.0
                | Self::TRANSFER.0
                | Self::MANAGE.0
                | Self::INSPECT.0
                | Self::WAIT.0
                | Self::SET_NAME.0,
        );
        /// What `thread_self` gives (SGN1): every thread right but SET_NAME.
        pub const THREAD_SELF: Rights = Rights(
            Self::DUPLICATE.0 | Self::TRANSFER.0 | Self::MANAGE.0 | Self::INSPECT.0 | Self::WAIT.0,
        );
        /// A job: create children and processes in it (MANAGE), set limits (SET_LIMITS), end everything in it (KILL), read usage (INSPECT), wait for its
        /// processes to be gone (WAIT: `NO_PROCESSES`, T308).
        pub const JOB: Rights = Rights(
            Self::DUPLICATE.0
                | Self::TRANSFER.0
                | Self::MANAGE.0
                | Self::INSPECT.0
                | Self::WAIT.0
                | Self::SET_NAME.0
                | JobRights::MASK.bits(),
        );
        /// The root resource: mint device memory, DMA buffers and interrupts. Held only by early boot code.
        pub const RESOURCE: Rights = Rights(Self::DUPLICATE.0 | Self::TRANSFER.0 | Self::MANAGE.0);
        /// A debug resource (HD4): `debug_write` needs WRITE, `debug_stat` INSPECT; it can be duplicated and handed on.
        pub const DEBUG: Rights =
            Rights(Self::DUPLICATE.0 | Self::TRANSFER.0 | Self::WRITE.0 | Self::INSPECT.0);
        /// An interrupt object: wait for it, inspect it, acknowledge it (MANAGE).
        pub const INTERRUPT: Rights = Rights(
            Self::DUPLICATE.0 | Self::TRANSFER.0 | Self::WAIT.0 | Self::INSPECT.0 | Self::MANAGE.0,
        );
        /// A memory-pressure object (T320, OD236 (4)): wait for its level signals; no right to change anything.
        pub const PRESSURE: Rights = Rights(Self::DUPLICATE.0 | Self::TRANSFER.0 | Self::WAIT.0);
        pub const EVENT: Rights =
            Rights(Self::DUPLICATE.0 | Self::TRANSFER.0 | Self::SIGNAL.0 | Self::WAIT.0);
        /// A timer (OF1): set, cancel and take it (SET), wait for it, inspect it.
        pub const TIMER: Rights = Rights(
            Self::DUPLICATE.0
                | Self::TRANSFER.0
                | Self::WAIT.0
                | Self::INSPECT.0
                | Self::SET_NAME.0
                | TimerRights::MASK.bits(),
        );
        /// A clock object (`clock_create`, CLK1): arm timers on it (INSPECT), wait for its step (WAIT), set it (SET).
        pub const CLOCK: Rights = Rights(
            Self::DUPLICATE.0
                | Self::TRANSFER.0
                | Self::WAIT.0
                | Self::INSPECT.0
                | ClockRights::MASK.bits(),
        );
        /// A read request (AVR2, OD416): wait for it (WAIT), take its bytes and look at it (READ). **Neither DUPLICATE nor TRANSFER**: the one handle's close is the cancel.
        pub const READ_REQUEST: Rights = Rights(Self::WAIT.0 | Self::READ.0);
        /// A stream (STR1, OD394): read and write through it (READ, WRITE), look at it (INSPECT), hand it on (DUPLICATE, TRANSFER). `stream_seek` and `stream_set_flags` need
        /// no right beyond a handle: they change the stream's own offset and append flag, which every handle shares.
        pub const STREAM: Rights = Rights(
            Self::DUPLICATE.0 | Self::TRANSFER.0 | Self::READ.0 | Self::WRITE.0 | Self::INSPECT.0,
        );
        /// A device domain, as `iodomain_create` returns it (the supervisor's control handle, IOMMU-SPEC 4.1): map, unmap, grant,
        /// destroy, and wait for and read its faults.
        pub const IODOMAIN: Rights = Rights(
            DomainRights::MASK.bits()
                | Self::DUPLICATE.0
                | Self::TRANSFER.0
                | Self::WAIT.0
                | Self::INSPECT.0,
        );
        /// What a driver is given (a duplicate of the control handle): map and unmap its own buffers, nothing else.
        pub const IODOMAIN_DRIVER: Rights =
            Rights(DomainRights::IO_MAP.bits() | DomainRights::IO_UNMAP.bits());

        pub const fn union(self, other: Rights) -> Rights {
            Rights(self.0 | other.0)
        }

        /// Does `self` include every right in `other`?
        pub const fn contains(self, other: Rights) -> bool {
            self.0 & other.0 == other.0
        }

        /// Does `self` include the per-kind rights `r`? (For a handle whose kind has been checked.)
        pub const fn has<K>(self, r: KindRights<K>) -> bool {
            self.0 & r.0 == r.0
        }

        /// Are all of `self`'s rights also in `other`?
        pub const fn is_subset_of(self, other: Rights) -> bool {
            self.0 & !other.0 == 0
        }

        /// Only assigned bits are set (the generic range and the per-kind range together, whatever the kind).
        pub const fn is_valid(self) -> bool {
            self.0 & !Self::ALL.0 == 0
        }

        /// Only rights an object whose per-kind rights are `kind_mask` may hold: the generic range, and those bits of the per-kind range.
        pub const fn is_valid_for(self, kind_mask: u32) -> bool {
            self.0 & !(GENERIC_MASK | (kind_mask & KIND_MASK)) == 0
        }
    }
}

/// Signal bits (SYSCALLS.md, "Signals").
/// Flags for `port_bind` (its fifth argument).
/// Flags for `vmo_create` (its third argument, MM6).
/// Streams (STR1, OD394, KERNEL-V1-SPEC amendment of 2026-12-20).
pub mod stream {
    /// `stream_create`'s `flags`: read through the stream (needs READ on the VMO handle).
    pub const READ: u64 = 1;
    /// Write through the stream (needs WRITE on the VMO handle).
    pub const WRITE: u64 = 2;
    /// Every write starts at the content size and is one piece (`stream_set_flags` may set or clear it later).
    pub const APPEND: u64 = 4;
    /// Every flag `stream_create` knows.
    pub const FLAGS: u64 = READ | WRITE | APPEND;
    /// `stream_seek`'s `whence`: from the start, from the current offset, from the content size.
    pub const SEEK_SET: u64 = 0;
    pub const SEEK_CUR: u64 = 1;
    pub const SEEK_END: u64 = 2;
    /// The `offset` word of a transfer record that means "the stream's seek offset".
    pub const AT_SEEK: u64 = u64::MAX;
    /// The record `stream_readv` and `stream_writev` take: `version`, `iov`, `iov_count`, `offset` (four words); its `size` argument is [`ARGS_BYTES`].
    pub const ARGS_BYTES: usize = 32;
    /// The only version of the record.
    pub const ARGS_V1: u64 = 1;
    /// The most buffers one transfer names.
    pub const IOV_MAX: u64 = 1024;
    /// One buffer of the vector: its address and its length, two words.
    pub const IOV_BYTES: usize = 16;
    /// The most bytes one chunk of a transfer moves under one hold of the VMO's family (the call loops over chunks, with an interrupt window between them).
    pub const CHUNK: usize = 64 * 1024;
}

pub mod vmo_flags {
    /// The VMO's size may change (`vmo_set_size`).
    pub const RESIZABLE: u64 = 1;
    /// Charge nothing at creation (OD192 point 3): the VMO's pages are committed, and charged, by `vmo_commit`, and a touch of a page that is not
    /// committed ends the process. An ordinary VMO is charged its whole size when it is made.
    pub const RESERVE: u64 = 2;
    /// Large pages (T318, OD235 (6), NT's `MEM_LARGE_PAGES`): the size is a multiple of `LARGE_BLOCK_BYTES`, every block is committed at once in physically
    /// contiguous memory (NO_MEMORY, nothing changed, when the allocator has no block; QUOTA when the job's large-page limit is spent), the VMO is charged
    /// whole and never reclaimed or swapped, a mapping of it at a block-aligned address and offset uses 2 MiB leaves, a protect or unmap of it covers whole
    /// blocks, and it has no children, no SNAPSHOT clone, no decommit and no resize. Alone: not with RESIZABLE or RESERVE.
    pub const LARGE: u64 = 4;
    /// The bytes of one large page (a level-1 leaf of Sv39) and the size a LARGE VMO is a multiple of.
    pub const LARGE_BLOCK_BYTES: u64 = 2 << 20;
    /// `pager_create_vmo` only (STR5, OD394, ABI 27.7; the only flag of that call from ABI 37.0, STR22: every VMO it makes is a file VMO, and the bits 1, 8 and 16 are INVALID_ARGS): **the writer pays**. A page of the VMO that a process of another job than the VMO's makes (a write that grows the file) or
    /// dirties (a write through a File, a store through a mapping, a kernel copy) is charged to that process's job and not to the VMO's (the server's), and goes back to the VMO's job when
    /// the page is clean again (`pager_writeback_done`, whose second result register `a2` counts the pages it could not give back). A writer with no room is refused QUOTA. Without the
    /// flag the VMO's job pays for every page, as before 27.7.
    pub const WRITER_PAYS: u64 = 32;
}

/// The seals of `vmo_seal(vmo, seals)` (DSC4, OD428, ABI 39.0): Linux's four (`memfd`'s `F_SEAL_*`). They add up and never come off; they bind every holder of the VMO.
pub mod vmo_seals {
    /// The VMO may not get smaller: a `vmo_set_size` or `vmo_set_content_size` that makes it so is ACCESS_DENIED.
    pub const SHRINK: u64 = 1;
    /// The VMO may not get larger: a `vmo_set_size` or `vmo_set_content_size` that makes it so, and a stream write that would, is ACCESS_DENIED.
    pub const GROW: u64 = 2;
    /// No byte of the VMO changes, whatever handle asks: `vmo_write`, `vmo_commit`, `vmo_decommit`, a stream write, a new writable mapping, a protect to writable, and the VMO as
    /// the source of a `pager_supply` are ACCESS_DENIED. Refused with BAD_STATE while a writable mapping of the VMO lives, and for a PRIVATE child while its parent is not itself so sealed.
    pub const WRITE: u64 = 4;
    /// No further seal: every later `vmo_seal` of the VMO is ACCESS_DENIED.
    pub const SEAL: u64 = 8;
    /// Every seal this ABI knows; a bit past them is INVALID_ARGS.
    pub const ALL: u64 = SHRINK | GROW | WRITE | SEAL;
}

/// Flags for `vmo_create_child` (its fifth argument, MM8): exactly one of SNAPSHOT and PRIVATE, and PRIVATE may carry WRITABLE.
pub mod child_flags {
    /// The source and the child each see the source's contents as they were; later writes are private to the writer. The child is charged to the source's job.
    pub const SNAPSHOT: u64 = 1;
    /// The child sees the source's pages, including later changes to those it has not written; its writes are private to it.
    pub const PRIVATE: u64 = 2;
    /// Only with PRIVATE: the child is writable whatever the source handle's WRITE, charged its whole size when it is made, its writes private to it
    /// (NT's `FILE_MAP_COPY`, OD235 (2)). Without it a child made from a handle without WRITE is read-only (OD213 (9)).
    pub const WRITABLE: u64 = 4;
}

/// Flags of `file_copy` (STR20, ABI 32.0). A copy is always private; the one flag is the one `vmo_create_child` has for a PRIVATE child.
pub mod file_copy_flags {
    /// The copy is writable (through a mapping only) whatever the source File's WRITE, charged its whole size when it is made, its writes private to it (NT's `FILE_MAP_COPY`, OD235 (2)).
    pub const WRITABLE: u64 = 1;
}

/// Flags of `process_map` beyond the permissions (R 1, W 2, X 4): MM7.
pub mod map_flags {
    /// The kernel picks a free place at random (`vaddr` must be 0); the address is returned in `a1`.
    pub const ANYWHERE: u64 = 8;
    /// The range may already be mapped (T306, KERNEL-V1-SPEC 3.5 as amended 2026-11-30): whatever is mapped there is replaced by the new mapping in one
    /// call, all or nothing, as NT's `MEM_REPLACE_PLACEHOLDER`; the C library's `MAP_FIXED` uses it. Not with ANYWHERE.
    pub const REPLACE: u64 = 16;
    /// A grow-down mapping (KLIM4, OD407 (4)): the VMO must be a RESERVE one (INVALID_ARGS otherwise), and a fault on one of its pages that is not committed
    /// commits the 16 pages that hold it (`user::STACK_GROW_PAGES`, clipped to the mapping) and charges the VMO's job, as `vmo_commit` does, instead of ending the
    /// process; a refusal ends it with `arch::fault::STACK_OVERFLOW`. The one kind of touch that charges. Not with REPLACE.
    pub const GROWSDOWN: u64 = 32;
    /// The caller asks for a mapping whose touch may wait for another program (STR21, OD445, ABI 33.0): **`process_map` of a File, and of a VMO a user pager supplies, is refused with NOT_SUPPORTED
    /// without it**, whatever backs the File (a `/tmp` file included, so that a program does not work on one and fail on the other). Decided once, at the call: a mapping that was made stays, a fault never
    /// asks, and `process_clone_region` and `process_protect` ask nothing. Any other mapping may carry it and means nothing by it.
    pub const MAY_WAIT: u64 = 64;
    /// Reserved (HD5, KERNEL-V1-SPEC 7.5): a shadow-stack mapping. Named so that adding the mechanism changes nothing that exists; refused with
    /// NOT_SUPPORTED.
    pub const SHADOW_STACK: u64 = 1 << 8;
    /// Reserved (HD5): refused with NOT_SUPPORTED.
    pub const RESERVED_9: u64 = 1 << 9;
}

/// The `flags` word of `process_map_info`'s record (T208): the rest is reserved and reads 0.
pub mod map_info_flags {
    /// The mapping is of a LARGE VMO (2 MiB leaves where its blocks are whole).
    pub const LARGE: u64 = 1;
    /// A guard: mapped, or protected, with no permission at all (its `perms` word is 0).
    pub const GUARD: u64 = 2;
}

/// `process_map_info`'s record: the smallest `size` it accepts (one word, the base), the largest (4096, as every versioned record), and (T208).
pub mod map_info {
    /// The smallest `size` the call takes: the base word.
    pub const MIN_BYTES: u64 = 8;
    /// The largest `size`: a longer buffer only gets the record this kernel knows, and the rest of it is untouched.
    pub const MAX_BYTES: u64 = 4096;
}

/// The record `process_start` reads (AC3, SYSCALLS.md "Versioned records"): five little-endian `u64` words, `entry`, `sp`, `bootstrap` (0 with
/// `start_features::NO_BOOTSTRAP`), `arg` and `features`. This is its first version.
pub mod start_record {
    /// Bytes in the record.
    pub const BYTES: usize = 40;
}

/// The `features` word of `process_start` (the last word of its record, HD5). The first three bits are mechanisms this kernel does not have, and are refused with
/// NOT_SUPPORTED; `NO_BOOTSTRAP` (bit 3, OD238) is the one bit that does something; any other bit is INVALID_ARGS.
pub mod start_features {
    /// Forward-edge control-flow integrity (landing pads).
    pub const LANDING_PADS: u64 = 1;
    /// A shadow stack.
    pub const SHADOW_STACK: u64 = 2;
    /// Pointer masking.
    pub const POINTER_MASKING: u64 = 4;
    /// Start the process with no bootstrap channel (OD238, KERNEL-V1-SPEC's amendment of 2026-12-01 "starting a process whose handles were cloned"): the
    /// `bootstrap` argument must be 0, no channel is made and no handle is inserted. A process whose handle table has held a handle (a clone made by
    /// `process_clone_handles`) is started only with it, and its handles are the clone's.
    pub const NO_BOOTSTRAP: u64 = 8;
    /// The bits of mechanisms this kernel does not have (refused with NOT_SUPPORTED).
    pub const ALL: u64 = LANDING_PADS | SHADOW_STACK | POINTER_MASKING;
    /// Every bit the call knows; any other bit is INVALID_ARGS.
    pub const KNOWN: u64 = ALL | NO_BOOTSTRAP;
}

/// Modes of `process_clone_region` (its fourth argument, MM8).
pub mod clone_mode {
    /// The target maps the same VMO with the same permissions.
    pub const SHARE: u64 = 1;
    /// The target maps a SNAPSHOT child of the source's VMO.
    pub const SNAPSHOT: u64 = 2;
}

/// The records of `port_wait_many` and the payload of `port_queue` (OF3, SYSCALLS.md): `key: u64` at 0, `observed: u32` at 8, `kind: u32` at 12, the payload at 16.
pub mod port_packet {
    /// A binding's signals changed: `observed` is `signals & mask`, the payload is zero. (The word was zero before OF3: the old record is a signal record.)
    pub const SIGNAL: u32 = 0;
    /// A packet a thread posted with `port_queue`: `key` is the caller's, `observed` is 0 and the payload is what was posted.
    pub const USER: u32 = 1;
    /// Bytes of a user packet's payload (four registers).
    pub const PAYLOAD_BYTES: usize = 32;
    /// Offsets of the fields in a record.
    pub const OFF_KEY: usize = 0;
    pub const OFF_OBSERVED: usize = 8;
    pub const OFF_KIND: usize = 12;
    pub const OFF_PAYLOAD: usize = 16;
}

/// The flags word of the futex calls (OF4, SYSCALLS.md): `futex_wait` (`a3`), `futex_wake` (`a2`), `futex_requeue` (`a5`), `futex_lock_pi` (`a2`) and `futex_unlock_pi`
/// (`a1`). The plain calls pass 0. A bit not defined for a call is INVALID_ARGS.
pub mod futex_flags {
    /// The futex is **shared**: its key is the VMO the word's mapping maps and the byte offset in it, not the process and the address, so that processes that
    /// map the VMO sleep and wake on one word. The mapping must be of a VMO whose pages are always its own (no copy-on-write child, no VMO with children), and a wake
    /// needs a writable mapping (OD151).
    pub const SHARED: u64 = 1;
    /// `futex_wait` and `futex_wake` only: the call has a 32-bit bitset in its next argument (`a4` of a wait, `a3` of a wake), which must not be 0. A wake leaves a
    /// sleeper whose bitset shares no bit with its own asleep. Without the flag the bitset is every bit.
    pub const BITSET: u64 = 2;
    /// Every bit defined.
    pub const ALL: u64 = SHARED | BITSET;
}

/// `port_create(job, flags, limit)`'s flags (IPF2). Any other bit is INVALID_ARGS.
pub mod port_create_flags {
    /// The port has a concurrency limit, `limit` (1 to `limits::PORT_LIMIT_MAX`): it wakes a waiter only while fewer than that many of the threads
    /// that last took from it are running. Without the flag `limit` is 0.
    pub const LIMIT: u64 = 1;
}

pub mod port_flags {
    /// The binding disarms itself when `port_wait` reports it, until `port_rearm`.
    pub const ONESHOT: u64 = 1;
    /// The binding is **edge-triggered** (WOB3, OD311; W-SPEC amendment of 2026-12-04 item 3; Linux's EPOLLET): it is listed ready each time a mutation of its object
    /// asserts a bit of its mask (writes it to 1, whether or not it was already 1), once, coalesced, until a poll takes it; the poll reports the bits asserted since
    /// the last report and the binding is then quiet until the next such mutation, whatever the level. With `ONESHOT` it is reported once and disarmed until
    /// `port_rearm`, which does not report the level. A binding made EDGE reports the bits of its mask that are set when it is made, once.
    pub const EDGE: u64 = 2;
    /// The binding carries its own **byte count** (D32, ABI 41.0): the call's sixth word, 1 to `u32::MAX`, is the count, and the binding's READABLE means "at least that many
    /// bytes are queued, or the stream has ended, or the peer can add no more", whatever the end's low-water mark (`SO_RCVLOWAT`, which only the end's own READABLE follows).
    /// The mask must name READABLE and the object must be a stream socket end. Without the flag the sixth word is not read.
    pub const BYTES: u64 = 4;
    /// With `BYTES` (D32, ABI 41.0): the count is **capped at the end's low-water mark**, the threshold being `min(count, mark)` as the mark stands when the binding is looked at. A
    /// blocking read shorter than the mark passes its length and the kernel caps it, so the caller need not know the mark. INVALID_ARGS without `BYTES`.
    pub const CAPPED: u64 = 8;
    /// Every flag defined.
    pub const ALL: u64 = ONESHOT | EDGE | BYTES | CAPPED;
}

/// The flags word of `object_wait_bytes` (its fifth argument, `a4`; D32, ABI 41.0).
pub mod wait_flags {
    /// The count is **capped at the end's low-water mark**: READABLE means "at least `min(bytes, mark)` bytes are queued" as the mark stands when the wait is looked at (a change of
    /// the mark re-judges the wait). Other bits are INVALID_ARGS.
    pub const CAPPED: u64 = 1;
    /// Every flag defined.
    pub const ALL: u64 = CAPPED;
}

/// Device domains (IOMMU-SPEC 4, 7.4): the `access` word of `iodomain_map` and the words `iodomain_fault_read` returns.
pub mod iodomain {
    /// The device may read the memory (`access`: READ, or READ | WRITE; there is no write-only access).
    pub const READ: u64 = 1;
    /// The device may also write it.
    pub const WRITE: u64 = 2;
    /// `iodomain_fault_read`'s `a1`: the cause in bits 15:0, the direction in bits 23:16, the faults dropped since the previous read in
    /// bits 63:32 (`a2` is the I/O address).
    pub const DIRECTION_SHIFT: u32 = 16;
    pub const DROPPED_SHIFT: u32 = 32;
    /// The directions: not a transaction, a read, a write (a message is a write), an instruction fetch.
    pub const DIR_NONE: u64 = 0;
    pub const DIR_READ: u64 = 1;
    pub const DIR_WRITE: u64 = 2;
    pub const DIR_EXEC: u64 = 3;
    /// The data word of every granted vector's MSI-X entry (IOMMU-SPEC 8.2): the kernel enables only identity 1 in a vector's own
    /// interrupt file. `iodomain_grant_vector` returns the address (`a2`); the data word is this constant.
    pub const MSI_DATA: u64 = 1;
}

/// `object_get_info(handle, topic, buffer, size) -> actual, avail` (AC5, P7, OD260; SYSCALLS.md "object_get_info"): one introspection call with a topic
/// per kind. Each topic's record is a list of little-endian `u64` words; the kernel writes the first `min(size, record)` bytes (`actual`) and says how
/// long the record is (`avail`), so a shorter buffer gets a prefix and a newer record only grows at the end (a minor bump), as the `(ptr, size)` input
/// records do (AC3). HANDLE_BASIC needs no right; every other topic needs INSPECT.
pub mod info {
    /// Any handle: the object's koid, its peer's koid (0: none), its kind ([`kind`]) and the handle's rights. No right needed.
    pub const HANDLE_BASIC: u64 = 0;
    /// A VMO: [`VmoInfo`].
    pub const VMO: u64 = 1;
    /// A process: [`ProcessInfo`].
    pub const PROCESS: u64 = 2;
    /// A thread: [`ThreadInfo`]. Handle 0 names the calling thread (no right needed: the caller's own).
    pub const THREAD: u64 = 3;
    /// A job: [`JobInfo`].
    pub const JOB: u64 = 4;
    /// A timer (OF1): [`TimerInfo`].
    pub const TIMER: u64 = 5;
    /// The display name of a process, thread, VMO, job, channel, port or timer (OF6): [`NameInfo`]. **For display only (NM1, [`crate::name`]).**
    pub const NAME: u64 = 6;
    /// The machine (KLIM9, OD407 (9)): [`MachineInfo`]. Handle 0 is the only handle it takes, and it needs no right: these are machine-wide figures.
    pub const MACHINE: u64 = 7;
    /// A channel end (KLIM6, OD407 (6)): [`ChannelInfo`], the end's inbound queue. Needs INSPECT, which a channel's default rights include.
    pub const CHANNEL: u64 = 8;
    /// A read request (AVR2, ABI 25.7): [`ReadRequestInfo`]. Needs INSPECT, which the request's handle carries.
    pub const READ_REQUEST: u64 = 9;
    /// A stream (STR1, ABI 27.2): [`StreamInfo`]. Needs INSPECT, which the stream's handle carries.
    pub const STREAM: u64 = 10;
    /// A File (STR20, ABI 32.0): [`FileInfo`]. Needs INSPECT. The VMO topic on a File is WRONG_TYPE.
    pub const FILE: u64 = 11;
    /// A socket end (IPK3): [`SocketInfo`], the end's inbound queue and the peer's room, with the bytes ever queued and taken at both ends. Needs INSPECT, which a socket's default rights include.
    pub const SOCKET: u64 = 12;
    /// One more than the largest topic: a topic at or above it is INVALID_ARGS.
    pub const TOPICS: u64 = 13;

    /// The kind of object a handle names (HANDLE_BASIC's `kind`). The numbers are the ABI's (a new kind is a new number, a minor bump).
    pub mod kind {
        pub const CHANNEL: u64 = 1;
        pub const EVENT: u64 = 2;
        pub const VMO: u64 = 3;
        pub const PROCESS: u64 = 4;
        pub const THREAD: u64 = 5;
        pub const EXCEPTION: u64 = 6;
        pub const PAGER: u64 = 7;
        pub const SOCKET: u64 = 8;
        pub const PORT: u64 = 9;
        pub const JOB: u64 = 10;
        pub const INTERRUPT: u64 = 11;
        pub const RESOURCE: u64 = 12;
        pub const DEVICE_DOMAIN: u64 = 13;
        pub const DEBUG: u64 = 14;
        pub const PRESSURE: u64 = 15;
        pub const SWAP: u64 = 16;
        pub const TIMER: u64 = 17;
        /// A read request (AVR2, ABI 25.7).
        pub const READ_REQUEST: u64 = 18;
        /// A stream (STR1, OD394).
        pub const STREAM: u64 = 19;
        /// A File (STR20, ABI 32.0): what a file server lets others hold of a file's VMO, and any private copy of one.
        pub const FILE: u64 = 20;
        /// A clock object (CLK1).
        pub const CLOCK: u64 = 21;
    }

    /// A process's or a thread's `state` (PROCESS and THREAD).
    pub mod state {
        /// A process made by `process_create` that has not been started (a thread is never NEW).
        pub const NEW: u64 = 0;
        pub const RUNNING: u64 = 1;
        /// Stopped: a process by `process_suspend`, a thread by `thread_suspend`.
        pub const SUSPENDED: u64 = 2;
        /// Over: the exit code is final (a process once it is TERMINATED, a thread once it has ended).
        pub const ENDED: u64 = 3;
    }

    /// The bytes of a record of `words` words.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the records are a few dozen words
    const fn bytes_of(words: usize) -> usize {
        words * 8
    }

    macro_rules! record {
        ($(#[$m:meta])* $name:ident { $($(#[$fm:meta])* $f:ident,)* }) => {
            $(#[$m])*
            #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
            pub struct $name {
                $($(#[$fm])* pub $f: u64,)*
            }
            impl $name {
                /// The words of the record this ABI knows.
                pub const WORDS: usize = [$(stringify!($f)),*].len();
                /// Its size in bytes (`avail`).
                pub const BYTES: usize = bytes_of(Self::WORDS);
                /// The fields as words, in order.
                pub const fn words(&self) -> [u64; Self::WORDS] {
                    [$(self.$f),*]
                }
                /// The record from its words; a word that is missing (a shorter prefix) reads as 0.
                pub fn from_words(w: &[u64]) -> Self {
                    let mut it = w.iter().copied();
                    Self { $($f: it.next().unwrap_or(0),)* }
                }
                /// The record as the kernel writes it: the words, little endian.
                pub fn to_bytes(&self) -> [u8; Self::BYTES] {
                    let mut out = [0u8; Self::BYTES];
                    for (c, w) in out.chunks_exact_mut(8).zip(self.words()) {
                        c.copy_from_slice(&w.to_le_bytes());
                    }
                    out
                }
                /// The record from the bytes a call wrote (a prefix of any length; the rest reads as 0).
                pub fn from_bytes(b: &[u8]) -> Self {
                    let mut words = [0u64; Self::WORDS];
                    for (w, c) in words.iter_mut().zip(b.chunks(8)) {
                        let mut x = [0u8; 8];
                        for (d, s) in x.iter_mut().zip(c) {
                            *d = *s;
                        }
                        *w = u64::from_le_bytes(x);
                    }
                    Self::from_words(&words)
                }
            }
        };
    }

    record! {
        /// HANDLE_BASIC (any kind; no right).
        HandleBasic {
            /// The object's kernel id (unique among live objects, never reused).
            koid,
            /// The peer's koid: the other end of a channel or socket; 0 for an object with none, or whose peer is gone.
            peer_koid,
            /// The object's kind ([`kind`]).
            kind,
            /// The handle's rights.
            rights,
        }
    }

    /// The bits of [`VmoInfo::flags`] (STR21, OD445, ABI 33.0): what the VMO **is**, each a field of its record. The first three are `vmo_create`'s flags ([`crate::vmo_flags`]) as they always were; the
    /// rest say what changes how a call on the VMO answers, so that a program that was sent one can ask before it touches it. **Bits 32 to 39 are the seals** (SHRINK, GROW, WRITE, SEAL of
    /// `vmo_seal`, DSC4, ABI 39.0), so that what a VMO is and what is promised about it are read together; bits 40 and up are free.
    pub mod vmo_info_flags {
        /// The size may change (`vmo_set_size`): `vmo_flags::RESIZABLE`.
        pub const RESIZABLE: u64 = 1;
        /// Made with RESERVE: `vmo_flags::RESERVE`.
        pub const RESERVE: u64 = 2;
        /// Made with LARGE: `vmo_flags::LARGE`.
        pub const LARGE: u64 = 4;
        /// A **user pager supplies its pages** (`pager_create_vmo`): `process_map` of it needs `map_flags::MAY_WAIT`, and `vmo_read` and a touch of a mapping can wait for the pager's answer.
        pub const PAGER: u64 = 8;
        /// A pager's VMO made with `vmo_flags::WRITER_PAYS`.
        pub const WRITER_PAYS: u64 = 16;
        /// A pager allows the VMO's growth by grants (`pager_grant`: a pager's own VMO, or one `pager_attach_grants` named a granter for).
        pub const GRANT_LIMITED: u64 = 32;
        /// A child made from a handle without WRITE: no handle to it can write it.
        pub const READ_ONLY: u64 = 64;
        /// Made by `vmo_create_child` (a PRIVATE or SNAPSHOT child), whatever it has become since.
        pub const CHILD: u64 = 128;
        /// Made by `vmo_create_physical`: device memory.
        pub const PHYSICAL: u64 = 256;
        /// Made by `vmo_create_dma_in`: memory a device may be given.
        pub const DMA: u64 = 512;
        /// **This handle's object** is the file's maker (`pager_create_vmo`, or `vmo_create_maker`): the VMO handle a server holds, and not another handle on the VMO.
        pub const MAKER: u64 = 1024;
        /// The VMO's seals (DSC4, ABI 39.0) are bits 32 to 39: [`vmo_seals`](crate::vmo_seals) shifted up by this.
        pub const SEALS_SHIFT: u32 = 32;
        /// `vmo_seals::SHRINK` is set.
        pub const SEAL_SHRINK: u64 = crate::vmo_seals::SHRINK << SEALS_SHIFT;
        /// `vmo_seals::GROW` is set.
        pub const SEAL_GROW: u64 = crate::vmo_seals::GROW << SEALS_SHIFT;
        /// `vmo_seals::WRITE` is set.
        pub const SEAL_WRITE: u64 = crate::vmo_seals::WRITE << SEALS_SHIFT;
        /// `vmo_seals::SEAL` is set.
        pub const SEAL_SEAL: u64 = crate::vmo_seals::SEAL << SEALS_SHIFT;
    }

    record! {
        /// VMO (needs INSPECT).
        VmoInfo {
            /// The size in bytes (whole pages).
            size,
            /// What the VMO is: [`vmo_info_flags`] (`vmo_create`'s RESIZABLE, RESERVE and LARGE, as before, and from ABI 33.0 PAGER, WRITER_PAYS, GRANT_LIMITED, READ_ONLY, CHILD, PHYSICAL, DMA and MAKER).
            flags,
            /// The pages committed in the VMO itself (a child's own pages, not those it sees through an ancestor): a count the store keeps, so reading it
            /// costs nothing.
            committed_pages,
            /// The VMO's content size in bytes: every VMO has one from its creation (STR18), the byte count it was made with, not rounded (`vmo_set_content_size`, a stream write and `vmo_set_size` move it).
            content_size,
            /// When its content last changed, on the monotonic clock in nanoseconds (its creation time until it changes, for a VMO made by `vmo_create`, `vmo_create_child` or `pager_create_vmo` and for the kernel's own; 0 until the first change for a LARGE, DMA or physical VMO).
            modified_ns,
            /// The holders outside the maker (STR7): Files, streams made from a File, regions mapped through a File, PRIVATE children made from a File and pending read requests made
            /// from a File. 0 for a VMO nothing has made a file record for (STR18).
            outside,
            /// How many of those can execute: Files made with EXECUTE and executable regions mapped through a File (STR7). Exact as of the close that ended the last one.
            exec_out,
            /// How many of those can write: Files, streams and regions that allow WRITE (STR7). Exact as of the close that ended the last one.
            write_out,
            /// How far the VMO may grow, in bytes, as the pager that allows its growth has granted (`pager_grant`, STR2; STR18): whole pages, never below the content size; `u64::MAX` where no pager does.
            limit,
        }
    }

    record! {
        /// STREAM (STR1, OD394; needs INSPECT): a look at a stream.
        StreamInfo {
            /// The stream's flags (`stream_flags`).
            flags,
            /// Its seek offset.
            seek,
            /// The content size of its VMO now.
            content_size,
            /// Which side the stream is on (STR20, ABI 32.0; a trailing word): [`stream_side::FILE`] when it was made from a File (counted in the file's `outside`, and its writes bound by the server's grants),
            /// [`stream_side::VMO`] when it was made from a VMO handle (the server's own side: it asks no grant and raises the limit).
            side,
        }
    }

    /// The values of [`StreamInfo::side`].
    pub mod stream_side {
        /// Made from a VMO handle.
        pub const VMO: u64 = 0;
        /// Made from a File.
        pub const FILE: u64 = 1;
    }

    record! {
        /// FILE (STR20, ABI 32.0; needs INSPECT): a look at a File, and at the file it names. Every field is a read of the VMO's record.
        FileInfo {
            /// [`file_flags`]: COPY for a private copy made by `file_copy`.
            flags,
            /// The content size in bytes: the file's length.
            content_size,
            /// When the content last changed, on the monotonic clock in nanoseconds.
            modified_ns,
            /// The holders outside the file's maker (STR7): Files, streams made from a File, regions mapped through a File, private copies and pending read requests.
            outside,
            /// How many of those can execute.
            exec_out,
            /// How many of those can write.
            write_out,
        }
    }

    /// The bits of [`FileInfo::flags`].
    pub mod file_flags {
        /// A private copy (`file_copy`): written through a mapping only, and a page nobody has written is still the server's.
        pub const COPY: u64 = 1;
        /// A user pager supplies the file's pages (STR21, ABI 33.0): the VMO under it is a pager's, so a touch of a mapping of it can wait for that pager. (A File needs `map_flags::MAY_WAIT` to be mapped whatever backs it.)
        pub const PAGER: u64 = 2;
    }

    record! {
        /// PROCESS (needs INSPECT).
        ProcessInfo {
            /// [`state`]: NEW, RUNNING, SUSPENDED or ENDED.
            state,
            /// The exit code (a sign-extended `i32`; `-1000 - kind` after a fault) once ENDED, else 0.
            exit_code,
            /// CPU nanoseconds its threads have run, the ended ones and the live ones (the total once it has ended).
            cpu_ns,
        }
    }

    record! {
        /// THREAD (needs INSPECT; handle 0 names the calling thread and needs none).
        ThreadInfo {
            /// [`state`]: RUNNING, SUSPENDED or ENDED.
            state,
            /// The exit code (a sign-extended `i32`) once ENDED, else 0.
            exit_code,
            /// CPU nanoseconds it has run (the total once it has ended).
            cpu_ns,
            /// The kernel thread id (what a PI futex word holds).
            tid,
            /// Its base priority (1 to 63; 0 once it has ended).
            base_priority,
            /// Its effective priority: the base raised by what is donated to it (L23; 0 once it has ended).
            effective_priority,
            /// Its scheduling flags (`thread_set_sched`: bit 0 round robin; 0 once it has ended).
            sched_flags,
            /// Its timer slack in nanoseconds, as set (`thread_set_sched`'s `SLACK`; a thread in the real-time band sleeps with 0 whatever this says); 0 once it has ended
            /// (ABI 25.6).
            timer_slack,
        }
    }

    record! {
        /// JOB (needs INSPECT). Every "used" counts the job and everything below it; a limit is the job's own unless it says "effective" (the smallest
        /// along the ancestors). `u64::MAX` is no limit. The credits of objects destroyed since the last charge are applied first, so a reading taken after
        /// the event a credit follows (a process's TERMINATED, a job's NO_PROCESSES) is exact.
        JobInfo {
            processes_used,
            processes_limit,
            threads_used,
            threads_limit,
            /// Pages committed (OD192).
            pages_used,
            pages_limit,
            /// Jobs below this one, at any depth.
            jobs_used,
            jobs_limit,
            objects_used,
            objects_limit,
            ipc_bytes_used,
            ipc_bytes_limit,
            /// Kernel memory in bytes (MM5).
            kernel_bytes_used,
            /// Its own kernel-bytes limit, or the derived default (an eighth of the page limit in bytes).
            kernel_bytes_limit,
            /// The pages of LARGE VMOs (T318).
            large_pages_used,
            large_pages_limit,
            /// The scheduling limits (`job_set_sched`): the highest base priority.
            max_prio,
            /// The real-time budget in ns per 100 ms window.
            rt_budget,
            /// The CPU weight (stored for a later fair class).
            cpu_weight,
            /// The processors its threads may run on: the online harts (there is no affinity).
            processors,
            /// Nanoseconds its own threads have run at a real-time base priority in the current 100 ms window.
            rt_used,
            /// CPU nanoseconds run by the threads of the job and of the jobs below it.
            cpu_ns,
            /// The regions one address space of its processes may hold: effective, at most `MAX_REGIONS`.
            regions_limit,
            /// The I/O-mapped pages of its device domains and of those below it (IOMMU-SPEC 5.3).
            io_pages_used,
            /// The effective limit on them.
            io_pages_limit,
            /// The interrupt vectors of its device domains and of those below it.
            io_vectors_used,
            /// The effective limit on them.
            io_vectors_limit,
            /// 1 if the job is NONPAGED (its own flag or an ancestor's, T323).
            nonpaged,
            /// 1 if it has the NONPAGED flag of its own.
            nonpaged_own,
            /// The creation policy (`abi::deny`, AC4): the job's own mask.
            deny_own,
            /// The effective one: its own OR every ancestor's.
            deny_effective,
            /// The page limit in force (KLIM9): the smallest `pages_limit` along the job and its ancestors, at most the machine's commit limit
            /// (`MachineInfo::commit_limit`). A job with no limit of its own reads its ancestors' or the machine's.
            pages_in_force,
            /// The pages the job may still commit: the smallest `limit - usage` along the chain, at most the machine's `commit_room`.
            pages_room,
            /// The job's level in the tree: the root is 1.
            depth,
        }
    }

    record! {
        /// CHANNEL (KLIM6, OD407 (6)): a channel end's inbound queue, what `FIONREAD` and `getsockopt(SO_RCVBUF)` read for a channel socket.
        ChannelInfo {
            /// The cost of the messages queued, in the bytes the receiving end's job is charged for them (data, the per-message overhead and the handles);
            /// a message a read is taking is not counted.
            queued_cost,
            /// The messages queued (the same exclusion).
            queued_messages,
            /// The queue's capacity in the same bytes (`channel_set_capacity`; the default is [`crate::limits::CHANNEL_CAPACITY_DEFAULT`]).
            capacity,
        }
    }

    /// The bits of [`SocketInfo::shutdown`] (a word of this end's state bits: the two shutdowns and, since OQ1, the pair's kind).
    pub mod socket_shutdown {
        /// This end shut down its write side (`socket_shutdown`): its writes fail with BAD_STATE and its peer reads the end of the stream.
        pub const WRITE: u64 = 1;
        /// The peer shut down its write side: this end reads the end of the stream once its queue is empty.
        pub const READ: u64 = 2;
        /// The pair was made to carry rights ([`crate::socket_create_flags::RIGHTS`]; OQ1, OD464): this end holds a ring of rights records (set by the kernel since OQ2). A kind bit, not a shutdown: a test for "any shutdown" masks it off (`shutdown & (WRITE | READ)`).
        pub const RIGHTS: u64 = 4;
    }

    record! {
        /// SOCKET (IPK3): a socket end and its peer, read in one hold of the pair, so every figure is of one moment. What `FIONREAD`, `SIOCOUTQ` and `getsockopt(SO_RCVBUF)` read.
        /// With no peer (it was closed) the peer's figures are 0.
        SocketInfo {
            /// The bytes queued for this end to read, **including those a read in progress holds out** (`written - read`).
            queued,
            /// This end's capacity in bytes (`socket_set_capacity`, or [`crate::limits::SOCKET_CAPACITY_DEFAULT`]): what its inbound queue may hold.
            capacity,
            /// The peer end's free room: the bytes a write from this end would be taken for now (WRITABLE is this at or above what an all-or-nothing write that was refused needs).
            peer_room,
            /// [`socket_shutdown`]'s bits: this end's write side shut down, the peer's write side shut down.
            shutdown,
            /// The bytes ever queued to this end (by its peer's writes), 64 bits.
            written,
            /// The bytes ever taken from this end by reads (committed, not merely begun).
            read,
            /// The bytes ever queued to the peer's end (by this end's writes).
            peer_written,
            /// The bytes ever taken from the peer's end: `peer_written - peer_read` is what this end wrote and its peer has not yet read (`SIOCOUTQ` of a pipe or socket pair; a TCP socket adds what the stack holds unacknowledged, T408).
            peer_read,
            /// This end's low-water mark in bytes (`socket_set_watermark`, T410; 1 until set): READABLE rises only once this many bytes are queued, or the stream has ended.
            watermark,
            /// The rights records queued for this end to read (OQ1, OD464; at most [`crate::limits::SOCKET_RIGHTS_MAX`]): each is one handle, delivered with the read that takes its first byte.
            /// 0 for a pair made without [`crate::socket_create_flags::RIGHTS`].
            rights,
        }
    }

    record! {
        /// READ_REQUEST (AVR2, OD416, ABI 25.7): a diagnostic look at a read request (a test reads it; nothing depends on it).
        ReadRequestInfo {
            /// The request's state: [`read_request::REGISTERED`], [`read_request::STEPPING`] or [`read_request::COMPLETE`].
            state,
            /// The VMO offset the read began at.
            offset,
            /// The bytes asked for.
            length,
            /// The bytes copied into the request's buffer so far (the cursor).
            done,
            /// The page of the VMO the request is registered for (the page the pager owes), meaningful only while REGISTERED.
            page,
        }
    }

    /// The states [`ReadRequestInfo::state`] names (a request's state word, INVARIANTS AR1; the closed mark is never seen: a closed request has no handle).
    pub mod read_request {
        /// Linked in a pager's index, waiting for a page (owned by that pager's lock).
        pub const REGISTERED: u64 = 1;
        /// A thread runs a step of it now.
        pub const STEPPING: u64 = 2;
        /// Finished: the outcome is stored and the bytes are readable.
        pub const COMPLETE: u64 = 3;
    }

    record! {
        /// MACHINE (KLIM9, OD407 (9); handle 0 only, no right needed): the machine's size, read with no lock. A page is 4096 bytes.
        MachineInfo {
            /// The RAM pages the kernel manages: the figure the backstops are derived from.
            ram_pages,
            /// The commit limit in pages: RAM less the kernel's reserve, plus the slots of the live swap areas.
            commit_limit,
            /// The pages of the commit limit not yet promised.
            commit_room,
            /// The harts online (the JOB topic's `processors`).
            harts_online,
        }
    }

    record! {
        /// The record `process_map_info` writes (T208, SYSCALLS.md "process_map_info"; not a topic of `object_get_info`): the mapping at or after an address. A
        /// record that only grows at its end, as the topics' are: the caller's `size` bytes get a prefix of it.
        MapInfo {
            /// The mapping's first address (0 with `length` 0: no mapping at or after the address).
            base,
            /// Its length in bytes.
            length,
            /// The permissions now: bit 0 read, bit 1 write, bit 2 execute (0 for a guard).
            perms,
            /// The permissions it may be raised to (`process_protect`'s ceiling).
            max_perms,
            /// The **koid** of the VMO object that was mapped (HANDLE_BASIC's `koid`: never reused, CNT1); 0 for a mapping the kernel made from a VMO that has no
            /// object (the kernel loader's image and stack, a thread's stack).
            vmo_koid,
            /// The byte offset into the VMO at which the mapping starts.
            vmo_offset,
            /// [`crate::map_info_flags`].
            flags,
            /// The pages of the mapping that are committed in the VMO itself, now: a count made in slices, so a mapping that changes under it may be counted at
            /// more than one moment.
            committed_pages,
        }
    }

    record! {
        /// TIMER (needs INSPECT; OF1).
        TimerInfo {
            /// The clock the deadline is on ([`crate::timer::CLOCK_MONOTONIC`]).
            clock,
            /// The next expiry not yet counted, in nanoseconds on the clock (`u64::MAX`: never armed). For a periodic timer the first of the periods
            /// `timer_take` has not counted; for a one-shot that has fired, the deadline it was set with.
            deadline,
            /// The period in nanoseconds (0: one-shot).
            period,
            /// The slack in nanoseconds: the timer fires at its deadline or at the next interrupt after it, and at the latest at the deadline plus this.
            slack,
            /// 1 while the deadline is waiting to pass (a one-shot is 0 from the moment it fires; a periodic timer stays 1).
            armed,
            /// The expirations `timer_take` would return now.
            expirations,
        }
    }

    /// NAME (needs INSPECT; OF6): the display name, as the bytes it was set with. **Names are for display only (NM1): never identify, look up, authorise,
    /// order, deduplicate, rate-limit, route or log-filter by one, and never compare one**; see [`crate::name`].
    #[derive(Clone, Copy)]
    pub struct NameInfo {
        len: u64,
        bytes: [u8; crate::name::MAX_BYTES],
    }

    impl NameInfo {
        /// The record's size: the length word and the 32 bytes of the name, zero padded.
        pub const BYTES: usize = 8 + crate::name::MAX_BYTES;
        /// The record as the kernel writes it: the length (a little-endian `u64`), then the name's bytes and zeros.
        pub fn from_bytes(b: &[u8; Self::BYTES]) -> NameInfo {
            let mut len = [0u8; 8];
            len.copy_from_slice(&b[..8]);
            let mut bytes = [0u8; crate::name::MAX_BYTES];
            bytes.copy_from_slice(&b[8..]);
            NameInfo {
                len: u64::from_le_bytes(len).min(crate::name::MAX_BYTES as u64),
                bytes,
            }
        }
        /// The kernel's side: a record of the name `name` (at most [`crate::name::MAX_BYTES`] bytes; a longer one is cut).
        pub fn new(name: &[u8]) -> NameInfo {
            let n = name.len().min(crate::name::MAX_BYTES);
            let mut bytes = [0u8; crate::name::MAX_BYTES];
            if let (Some(dst), Some(src)) = (bytes.get_mut(..n), name.get(..n)) {
                dst.copy_from_slice(src);
            }
            NameInfo {
                len: n as u64,
                bytes,
            }
        }
        /// The record as bytes.
        pub fn to_bytes(&self) -> [u8; Self::BYTES] {
            let mut out = [0u8; Self::BYTES];
            out[..8].copy_from_slice(&self.len.to_le_bytes());
            out[8..].copy_from_slice(&self.bytes);
            out
        }
        /// The name: for display only (NM1). It has no `PartialEq` here either: compare nothing by it.
        pub fn as_bytes(&self) -> &[u8] {
            self.bytes.get(..self.len as usize).unwrap_or(&[])
        }
    }

    /// The largest record of any topic (a buffer of this size takes any record whole).
    pub const MAX_BYTES: usize = JobInfo::BYTES;
    const _: () = assert!(
        HandleBasic::BYTES <= MAX_BYTES
            && VmoInfo::BYTES <= MAX_BYTES
            && FileInfo::BYTES <= MAX_BYTES
            && ProcessInfo::BYTES <= MAX_BYTES
            && ThreadInfo::BYTES <= MAX_BYTES
    );
}

pub mod signals {
    pub const READABLE: u32 = 1 << 0;
    pub const WRITABLE: u32 = 1 << 1;
    pub const PEER_CLOSED: u32 = 1 << 2;
    /// A process has ended.
    pub const TERMINATED: u32 = 1 << 3;
    /// The peer socket end called `socket_shutdown`: no more data will arrive beyond what is queued.
    pub const WRITE_CLOSED: u32 = 1 << 4;
    /// An interrupt object's source fired and has not been acknowledged.
    pub const INTERRUPT: u32 = 1 << 5;
    /// A process is stopped by `process_suspend` (level: cleared by `process_resume`; never set with TERMINATED).
    pub const STOPPED: u32 = 1 << 6;
    /// A device domain has a fault record waiting (IOMMU-SPEC 7.4: level, cleared by the `iodomain_fault_read` that empties its ring).
    /// The same bit as STOPPED: signal bits are per object kind.
    pub const DEVICE_FAULT: u32 = 1 << 6;
    /// A thread has stopped because of `thread_suspend` (level: cleared when its suspend count falls to 0; never set with TERMINATED; EX1). A
    /// thread blocked in a call has stopped where it is.
    pub const SUSPENDED: u32 = 1 << 7;
    /// A process that was stopped has been resumed (NR13; level: up from the `process_resume` of a stopped process until the next `process_suspend`, so a
    /// process that was never stopped does not show it; never set with TERMINATED or STOPPED). It is asserted when it rises, which an EDGE binding hears: a
    /// waiter for a process's going on waits for this and polls nothing, since STOPPED only goes down. Signal bits are per object kind: this one is a
    /// process's, and has the bit a thread's SUSPENDED has.
    pub const RESUMED: u32 = 1 << 7;
    /// A job has no process left in it or in any job below it, and the teardown of every one that was there has credited what it was
    /// charged (level: falls when a process is created in the job or below it; T308, OD214). Signal bits are per object kind: this one is
    /// a job's. **It does not say that the job's page usage is gone** (STR5, OD394: the writer pays): the pages of a pager's file VMO that a process of the job
    /// dirtied stay charged to the job until the server writes them back or drops them, and may outlive the job's processes.
    pub const NO_PROCESSES: u32 = 1 << 8;
    /// A memory-pressure object's level (T320, OD236 (4)): exactly one of the three is set, the level the machine's free memory is at. Signal bits are
    /// per object kind: these are a pressure object's.
    pub const PRESSURE_NORMAL: u32 = 1 << 9;
    pub const PRESSURE_LOW: u32 = 1 << 10;
    pub const PRESSURE_CRITICAL: u32 = 1 << 11;
    /// A timer's expiry has been seen and not taken (OF1; level: up from the first expiry until `timer_take`, `timer_set` or `timer_cancel`). Signal bits are per
    /// object kind: this one is a timer's.
    pub const SIGNALED: u32 = 1 << 12;
    /// A file VMO's maker's own handle: nothing outside the maker holds the file (STR7, OD396; KERNEL-V1-SPEC amendment of 2026-12-20, item 7). A level: up while no File, stream, mapping,
    /// PRIVATE child or read request made from a File of the VMO is alive, and so up from the claim (`pager_create_vmo`, which claims at creation, or `vmo_create_maker`, STR15)
    /// until `file_create` makes the first File. Signal bits are per object kind: this one is a VMO object's.
    pub const NO_HOLDERS: u32 = 1 << 13;
    /// A socket end's own write side is shut (SC3, OD467; bit 15, a socket end's, level): this end called `socket_shutdown` with WRITE, or its peer called it with READ. Its writes fail with
    /// BAD_STATE. Every holder of the end sees it, so a `poll(POLLOUT)` of another holder reports the write that would now fail. The peer's view of the same fact is WRITE_CLOSED. Signal
    /// bits are per object kind (the bit is a free one of a socket's; bit 14 and the other bits OQ6 retired stay unused).
    pub const WRITE_SHUT: u32 = 1 << 15;
    // (bit 14 was PREFIX_FREE, a channel end's "no read of a prefix holds a message" level, until the one-queue sockets removed the side channel it served (OQ6, OD464): retired, never reused)
    /// A thread is parked at its return to user code by `thread_suspend` (SGN1, ABI 41.1; level: up from the park, down when the thread leaves it; never set
    /// with TERMINATED). `thread_write_state` works on a thread that shows it. Signal bits are per object kind: this one is a thread's.
    pub const STOPPED_AT_USER: u32 = 1 << 16;
    /// A clock object has stepped (CLK1): wall time jumped (`clock_set` with STEP). Asserted at **every** step, which an EDGE binding hears, and a level that
    /// stays up from the first one. Signal bits are per object kind: this one is a clock's.
    pub const STEPPED: u32 = 1 << 17;
    /// User signals: bits 24 to 31, changed only by `object_signal` (an object's own) and `object_signal_peer` (the other end's of a channel or socket).
    pub const USER_MASK: u32 = 0xff00_0000;
    /// Every signal a wait or a port binding may name.
    pub const WAITABLE: u32 = READABLE
        | WRITABLE
        | PEER_CLOSED
        | TERMINATED
        | WRITE_CLOSED
        | INTERRUPT
        | STOPPED
        | SUSPENDED // (and a process's RESUMED, the same bit)
        | NO_PROCESSES
        | PRESSURE_NORMAL
        | PRESSURE_LOW
        | PRESSURE_CRITICAL
        | SIGNALED
        | NO_HOLDERS
        | WRITE_SHUT
        | STOPPED_AT_USER
        | STEPPED
        | USER_MASK;
}

/// The handle value of the bootstrap channel every process starts with.
pub const BOOTSTRAP_HANDLE: Handle = Handle(1);

/// Size of the `channel_call` argument record (SYSCALLS.md).
pub const CHANNEL_CALL_ARGS_BYTES: usize = 56;

/// The argument record of `channel_reply_wait` (IPF1, OD364, SYSCALLS.md): a versioned `(ptr, size)` record of little-endian `u64` words.
pub mod reply_wait {
    /// The channel end the message is written to.
    pub const CHANNEL: usize = 0;
    /// The message's bytes.
    pub const BYTES: usize = 1;
    /// The message's byte count.
    pub const NBYTES: usize = 2;
    /// The message's handle numbers (eight bytes each).
    pub const HANDLES: usize = 3;
    /// How many handles.
    pub const NHANDLES: usize = 4;
    /// The port waited on.
    pub const PORT: usize = 5;
    /// Where the packet records are written.
    pub const BUFFER: usize = 6;
    /// The most records.
    pub const CAPACITY: usize = 7;
    /// The absolute deadline in nanoseconds (0: poll, `u64::MAX`: none).
    pub const DEADLINE: usize = 8;
    /// The size of each packet record (`port_wait_many`'s `record_size`).
    pub const RECORD_SIZE: usize = 9;
    /// The words of the first version of the record.
    pub const WORDS_V1: usize = 10;
    /// Its size in bytes: the smallest size a caller may pass.
    pub const BYTES_V1: usize = WORDS_V1 * 8;
    /// The reply id the write half answers (CALL2, OD421; the second version): when it is not zero the write is a `channel_reply` to that id, with the same bytes
    /// and handles, and **never** a plain write; 0 is a plain `channel_write`, as the first version's record always was.
    pub const REPLY_ID: usize = 10;
    /// The words of the record the kernel knows.
    pub const WORDS: usize = 11;
    /// Its size in bytes: a longer record is accepted only with a zero tail (NOT_SUPPORTED otherwise), a shorter one down to [`BYTES_V1`] reads as zeros.
    pub const BYTES_V2: usize = WORDS * 8;
}

/// The limits record `job_create` and `job_set_limits` read (AC3, SYSCALLS.md "Versioned records"): a versioned `(ptr, size)` record of little-endian `u64` words.
/// Words 0 to 7 are its first version (the minimum size): processes, threads, pages, jobs, objects, ipc bytes, (OD213 (8), ABI version 2) kernel bytes, where 0
/// means the default (an eighth of the page limit, in bytes) and `u64::MAX` none, and (T318, ABI version 8) the pages of LARGE VMOs the job may hold, where 0
/// means none and `u64::MAX` no limit of the job's own. Words 8 to 11 (AC3) are the limits that were calls of their own: `set`, a mask of which of the next three
/// the record sets (zero, as a shorter record reads, sets none: the job has no limit of its own of those kinds), then the most regions one address space of a
/// process of the job may hold (PL8, `REGIONS`), and the job's limits on I/O-mapped pages and on interrupt vectors (IOMMU-SPEC 5.3, `IO_PAGES`, `IO_VECTORS`).
/// A mask rather than a sentinel because 0 is a limit a job may be given (no I/O at all) and a field added later must mean "as before" when it is zero.
pub mod job_limits {
    /// The words of the first version.
    pub const V1_WORDS: usize = 8;
    /// The size of the first version: the smallest record the calls accept.
    pub const MIN_BYTES: usize = V1_WORDS * 8;
    /// The words of the record the kernel knows.
    pub const WORDS: usize = 13;
    /// The size of the record the kernel knows: a longer record is accepted only with a zero tail (NOT_SUPPORTED otherwise).
    pub const BYTES: usize = WORDS * 8;
    /// `set` bit: word 9 is the job's own limit on the regions of one address space.
    pub const REGIONS: u64 = 1;
    /// `set` bit: word 10 is the job's own limit on I/O-mapped pages.
    pub const IO_PAGES: u64 = 2;
    /// `set` bit: word 11 is the job's own limit on interrupt vectors.
    pub const IO_VECTORS: u64 = 4;
    /// Every bit of `set` the kernel knows; any other is INVALID_ARGS.
    pub const SET_KNOWN: u64 = REGIONS | IO_PAGES | IO_VECTORS;
    /// The index of the word that is the job's own creation-policy mask (AC4, `abi::deny`): the kinds of object the job and every job below it may not create. It is the
    /// job's whole own mask, not a delta: `job_create` sets it, and `job_set_limits` may add bits and never clear one (ACCESS_DENIED), so a record shorter than this word
    /// (a zero) is refused on a job that has a bit of its own. A bit the kernel does not know is INVALID_ARGS.
    pub const DENY_WORD: usize = 12;
}

/// The creation-policy mask of a job (AC4, SYSCALLS.md "Creation policies"): one bit for each kind of object a call can create. A job's effective mask is its own
/// OR every ancestor's; a creating call whose charged job (the job the call names, 0 the caller's own; for `thread_spawn` the target process's job) has the call's
/// kind in its effective mask is refused with ACCESS_DENIED, with nothing charged or made. DENY only: there is no other action. The set is final (a kind added later is a
/// new bit, a minor bump).
pub mod deny {
    /// `process_create`.
    pub const PROCESS: u64 = 1 << 0;
    /// `job_create`.
    pub const JOB: u64 = 1 << 1;
    /// `thread_spawn` and the first thread `process_start` makes.
    pub const THREAD: u64 = 1 << 2;
    /// Every VMO: `vmo_create`, `vmo_create_child`, `vmo_create_physical`, `vmo_create_dma_in`, `pager_create_vmo`, `resource_dtb`.
    pub const VMO: u64 = 1 << 3;
    /// `channel_create`, and the channel `pager_create` and the exception-channel calls make.
    pub const CHANNEL: u64 = 1 << 4;
    /// `socket_create`.
    pub const SOCKET: u64 = 1 << 5;
    /// `event_create`.
    pub const EVENT: u64 = 1 << 6;
    /// `port_create`.
    pub const PORT: u64 = 1 << 7;
    /// `pager_create`.
    pub const PAGER: u64 = 1 << 8;
    /// `interrupt_create`, and the interrupt `iodomain_grant_vector` makes.
    pub const INTERRUPT: u64 = 1 << 9;
    /// `iodomain_create`.
    pub const DEVICE_DOMAIN: u64 = 1 << 10;
    /// `memory_pressure_create`.
    pub const PRESSURE: u64 = 1 << 11;
    /// `timer_create` (OF1).
    pub const TIMER: u64 = 1 << 12;
    /// `vmo_read_async` (AVR2, ABI 25.7).
    pub const READ_REQUEST: u64 = 1 << 13;
    /// The code-creation policy (DL3, OD423; ABI 26.0): this job and every job below it **may not make executable memory**. Unlike the bits above it names no creating
    /// call and is no argument of `Jobs::admit`: it is read by `Jobs::may_make_exec` where a new VMO's handle gets its rights, where a writable copy-on-write child
    /// gets its rights, and by `process_map` and `process_protect`. Refusing to make is not an error at creation: the VMO is made, and its handle lacks EXECUTE.
    /// Off by default (a clear bit is "the policy lets the job make code"); once set it is never cleared, and every job below inherits it, as for the other bits.
    pub const MAKE_EXEC: u64 = 1 << 14;
    /// `stream_create` (STR1, ABI 27.2).
    pub const STREAM: u64 = 1 << 15;
    /// `clock_create` (CLK1).
    pub const CLOCK: u64 = 1 << 16;
    /// Every bit the kernel knows; any other in a limits record is INVALID_ARGS.
    pub const KNOWN: u64 = PROCESS
        | JOB
        | THREAD
        | VMO
        | CHANNEL
        | SOCKET
        | EVENT
        | PORT
        | PAGER
        | INTERRUPT
        | DEVICE_DOMAIN
        | PRESSURE
        | TIMER
        | READ_REQUEST
        | MAKE_EXEC
        | STREAM
        | CLOCK;
}

/// Limits (SYSCALLS.md, "Limits").
pub mod limits {
    /// The largest concurrency limit a port may have (`port_create`, IPF2).
    pub const PORT_LIMIT_MAX: u32 = 1 << 16;
    /// Most packets one `port_wait_many` returns (AB4).
    pub const PORT_PACKETS_MAX: usize = 64;
    /// Bytes in the first part of a `port_wait_many` record, the part every record size has: `key: u64`, `observed: u32`, `kind: u32` ([`crate::port_packet`]).
    /// It is all a signal packet needs (and what the record was before OF3, with `kind` where four zero bytes were).
    pub const PORT_PACKET_MIN: usize = 16;
    /// Bytes in the record the kernel knows (a user packet's): the first part and the 32 bytes of payload.
    pub const PORT_PACKET_BYTES: usize = 48;
    /// The largest record size `port_wait_many` accepts (the rule of the versioned records).
    pub const PORT_PACKET_MAX_RECORD: usize = 4096;
    pub const MAX_MSG_BYTES: usize = 65536;
    /// Handles one message carries: Linux's `SCM_MAX_FD` (KLIM6, OD407 (6)). It bounds one call's work (the handles one write moves) and is a wire figure.
    pub const MAX_MSG_HANDLES: usize = 253;
    /// The default capacity of a channel end's inbound queue, in the cost bytes the receiving job is charged per message (data, the per-message
    /// overhead and the handles): Linux's `net.core.rmem_default` (KLIM6, OD407 (6)). The end's reader may set it (`channel_set_capacity`).
    pub const CHANNEL_CAPACITY_DEFAULT: usize = 212_992;
    /// Kernel objects in existence at once; creating more is NO_MEMORY. The floor of the RAM-derived backstop (`kcore::limits::Backstops::for_ram`,
    /// KERNEL-V1-SPEC 2.5); a job's quota is what a program meets first.
    pub const MAX_OBJECTS: usize = 16384;
    /// Largest device tree the kernel reads at boot and keeps for `resource_dtb` to share (T342, OD279: a `MAX_HARTS`-hart tree is about 3 MB, and a
    /// host test holds the bound over it). `kcore::fdt::MAX_BOOT_DTB_BYTES` is this number.
    pub const MAX_DTB_BYTES: usize = 16 * 1024 * 1024;
    /// Pages in all DMA VMOs together before the boot sets the backstop from RAM (RAM / 16, at least this; KERNEL-V1-SPEC 2.5). There is
    /// no per-object limit since the contiguous kind went (IOMMU12, IOMMU-SPEC 4.7).
    pub const MAX_DMA_TOTAL_PAGES: u64 = 1024;
    /// Most pages one `vmo_commit` call may commit (the kernel zeroes them inside the one call).
    pub const MAX_COMMIT_PAGES: u64 = 1024;
    /// Live processes at once on a machine with little memory: the floor of the process backstop, which is RAM / 1 MiB, at most 2^22 (`kcore::limits::Backstops`).
    pub const MAX_PROCESSES: usize = 64;
    /// Live user threads in the whole system (each costs a 32 KiB kernel stack). The floor of the RAM-derived backstop (`kcore::limits::Backstops::for_ram`,
    /// KERNEL-V1-SPEC 2.5); a job's quota is what a program meets first.
    pub const MAX_USER_THREADS: usize = 4096;
    /// The most port bindings one object takes (from all ports together), and the most one port holds (IPK4, OD406 (3)): a bound on the work of one call, since a
    /// wake of an object tells every binding of it in one hold. `port_bind` past it is QUOTA.
    pub const MAX_BINDINGS_PER_OBJECT: usize = 65_536;
    /// The default capacity of a socket end's inbound data, in bytes (IPK2): a ceiling the end's holder may set (`socket_set_capacity`), not a reservation.
    pub const SOCKET_CAPACITY_DEFAULT: usize = 65536;
    /// The most a writer may set the **peer's** inbound capacity to (`socket_set_capacity` with `PEER`, T406): Linux's `pipe-max-size`, 1 MiB. The holder of an end sets its own with no maximum (the pages are
    /// its maker's); a writer spends somebody else's kernel bytes with a larger queue, so what it may ask for is bounded.
    pub const SOCKET_PEER_CAPACITY_MAX: u64 = 1 << 20;
    /// The most bytes one `socket_write` or `socket_read` moves, whatever the capacity (IPK2): more is TOO_BIG.
    pub const SOCKET_IO_MAX: usize = 65536;
    /// The bytes of one page of socket data, the unit a socket's data is stored in, charged and sized in (IPK2): a block of the kernel heap.
    pub const SOCKET_PAGE: usize = 4096;
    /// The most bytes an all-or-nothing `socket_write` (`socket_write_flags::ATOMIC`) takes, and the most that is written without interleaving with another writer's (POSIX `PIPE_BUF`, IPK2).
    pub const PIPE_BUF: usize = 4096;
    /// The most rights records one socket end holds at once (OQ1, OD464, OD466 (3); the one-queue plan): a write that carries a handle to a pair made with
    /// [`crate::socket_create_flags::RIGHTS`] queues a record in the **peer's** ring, and past this many the write is SHOULD_WAIT and queues nothing. A count of records, each of one handle.
    pub const SOCKET_RIGHTS_MAX: usize = 64;
    /// What the ring of rights records of one socket end costs its maker in kernel bytes, charged for each end of a `RIGHTS` pair when the pair is made (OQ1, OD464): the ring's slots and
    /// its header, with room over `kcore::sockbuf::RightsQ::cost` of the kernel's entry (OQ2 holds the two together with a test against the kernel's own entry; OQ1's test checks a stand-in of three words).
    pub const SOCKET_RIGHTS_BYTES: u64 = 4096;
    /// What one page of a socket end costs its maker in kernel bytes (IPK2): the block's 4,096 bytes and the page's share of the end's queue map. `kcore::sockbuf::PAGE_COST` is the figure the kernel charges, held equal by `kcore/tests/sockbuf_model.rs`.
    pub const SOCKET_PAGE_COST: u64 = 4364;
    /// The most pages one `vmo_create_physical` may cover (KW1, AC7: the VMO's page index is built in the call, a page at a time): 64 MiB, more than
    /// any device window the system drives maps at once. A larger range is TOO_BIG.
    pub const MAX_PHYSICAL_PAGES: u64 = 16384;
    /// The most pages one `pager_supply`, `pager_fail`, `pager_query_dirty`, `pager_writeback_begin` or `pager_writeback_done` may name (KW1, AC7: each
    /// works over its range in one section; a supply's and a writeback's begin visit the mappers one address space at a time): 64 MiB. A longer range is TOO_BIG.
    pub const MAX_PAGER_RANGE_PAGES: u64 = 16384;
    /// Mapped regions in one address space: the hard backstop, Linux's `vm.max_map_count` (65,530; KLIM3, OD407 (3)); a job's regions limit (`job_create`,
    /// `job_set_limits`) lowers it for its processes (PL8). The records are charged to the job as kernel bytes, so the job's kernel bytes refuse first.
    pub const MAX_REGIONS: usize = 65_530;
}

/// Display names (OF6; KERNEL-V1-SPEC, the amendment of 2026-12-03, item 4; INVARIANTS NM1, SYSCALLS.md `object_set_name`).
///
/// **Names are for display only. They are not to be relied on as a kernel or OS mechanism for any other purpose**: not to identify, look up, authorise,
/// rate-limit, order, deduplicate, route or log-filter an object. They are not unique, whoever holds the right sets them, a program can set any name, and
/// they can be empty. (NM1.) The only call with a name argument is `object_set_name` ([`NAME_ARGUMENT`]); the only way to read one is the NAME topic of
/// `object_get_info`.
pub mod name {
    /// The longest name in bytes.
    pub const MAX_BYTES: usize = 32;
    /// The calls (by their [`crate::syscall`] constant names) that have a name argument: exactly `object_set_name`. `abi-conformance` and the docs check hold
    /// it to this list, so a call that takes a name as a key does not appear without the owner seeing it (NM1).
    pub const NAME_ARGUMENT: &[&str] = &["OBJECT_SET_NAME"];

    /// Whether `bytes` is a name the kernel accepts: at most [`MAX_BYTES`] bytes of UTF-8 with no control character (a C0 or C1 control, DEL) and no character
    /// that would let a name spoof a line of a dump (the line and paragraph separators, the bidirectional controls). The empty name is valid.
    pub fn is_valid(bytes: &[u8]) -> bool {
        if bytes.len() > MAX_BYTES {
            return false;
        }
        match core::str::from_utf8(bytes) {
            Ok(s) => !s.chars().any(is_unsafe),
            Err(_) => false,
        }
    }

    fn is_unsafe(c: char) -> bool {
        c.is_control()
            || matches!(c, '\u{2028}' | '\u{2029}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{200e}' | '\u{200f}' | '\u{feff}' | '\u{061c}' | '\u{200b}'..='\u{200d}' | '\u{2060}'..='\u{2064}' | '\u{fff9}'..='\u{fffb}')
    }
}

/// The timer object (OF1, SYSCALLS.md `timer_set`): the record `timer_set` reads, a versioned `(ptr, size)` record of little-endian `u64` words.
pub mod timer {
    /// The clock of a deadline: the monotonic clock, `clock_get`'s (nanoseconds since boot).
    pub const CLOCK_MONOTONIC: u64 = 0;
    /// The CPU clock of a thread (OF2): the deadline is absolute CPU time of the thread named by the record's `subject` (a thread handle with INSPECT), the figure the
    /// THREAD topic shows as `cpu_ns`.
    pub const CLOCK_THREAD_CPU: u64 = 1;
    /// The CPU clock of a process (OF2): the deadline is absolute CPU time of all the process's threads together (a process handle with INSPECT), the figure the PROCESS
    /// topic shows as `cpu_ns`.
    pub const CLOCK_PROCESS_CPU: u64 = 2;
    /// The words of the first version: `clock`, `deadline`, `period`, `slack`, `flags`.
    pub const V1_WORDS: usize = 5;
    /// The words of the second version (OF2): the first version and `subject`, the handle a CPU clock reads (0 on the monotonic clock).
    pub const V2_WORDS: usize = 6;
    /// The size of the first version: the smallest record the call accepts.
    pub const MIN_BYTES: usize = V1_WORDS * 8;
    /// The size of the current version: the largest the kernel knows (a longer record needs a zero tail).
    pub const BYTES: usize = V2_WORDS * 8;
    /// `slack` word: keep the slack the timer has (the creating thread's, until a set gives another).
    pub const SLACK_KEEP: u64 = u64::MAX;
    /// A time of day (CLK1): `subject` is a clock object (a handle with INSPECT) and `deadline` and `period` are wall times on it, in nanoseconds
    /// since 1970.
    pub const CLOCK_WALL: u64 = 3;
    /// `flags` (CLK1), on [`CLOCK_WALL`] only: a step of the clock is told to the next taker (`timer_take`'s second result), once.
    pub const CANCEL_ON_SET: u64 = 1 << 0;
    /// Every bit of the `flags` word the kernel knows.
    pub const FLAGS_KNOWN: u64 = CANCEL_ON_SET;
}

/// The clock object (CLK1, SYSCALLS.md `clock_set`): the record `clock_set` reads, a versioned `(ptr, size)` record of little-endian `u64` words.
pub mod clock {
    /// The words: `offset` (nanoseconds, `i64`: wall time minus monotonic time), `ppb` (the frequency correction, `i64`, parts per billion), `flags`.
    pub const V1_WORDS: usize = 3;
    /// The size of the first version: the smallest record the call accepts.
    pub const MIN_BYTES: usize = V1_WORDS * 8;
    /// The size of the current version: the largest the kernel knows (a longer record needs a zero tail).
    pub const BYTES: usize = V1_WORDS * 8;
    /// `flags`: the time jumped (a step), so the clock's `STEPPED` signal is raised and timers armed with `CANCEL_ON_SET` answer it.
    pub const STEP: u64 = 1 << 0;
    /// Every bit of the `flags` word the kernel knows.
    pub const FLAGS_KNOWN: u64 = STEP;
}

/// Time (SYSCALLS.md, "Time"): `clock_get` returns nanoseconds since boot and every deadline argument is an absolute time in
/// nanoseconds on that clock (AB2). 0 means "do not wait", `DEADLINE_NEVER` means "no deadline".
pub mod time {
    pub const NS_PER_MS: u64 = 1_000_000;
    pub const NS_PER_SEC: u64 = 1_000_000_000;
    /// No deadline: wait for ever.
    pub const DEADLINE_NEVER: u64 = u64::MAX;
}

/// The lock classes' numbers as `debug_stat` takes them (SYSCALLS.md, `debug_stat` 310 to 315 and 351 to 353: the lock-take counters and the lock census), one
/// constant per `klock::Class`, which is numbered from these (`klock` asserts at compile time that every class's number is the one here, so a class put
/// into the order moves these and every program that names a class by its constant). Debugging only: no call but `debug_stat` takes them.
pub mod lock_class {
    pub const COLLECTOR: usize = 1;
    pub const HT: usize = 2;
    pub const PROC: usize = 3;
    pub const THREAD: usize = 4;
    pub const AIA: usize = 5;
    pub const IRQSRC: usize = 6;
    pub const OBJ: usize = 7;
    pub const PORTQ: usize = 8;
    pub const TIMERQ: usize = 9;
    pub const CPUTIMERS: usize = 10;
    pub const AS: usize = 11;
    pub const PROCS: usize = 12;
    pub const FUTEX: usize = 13;
    pub const VMO: usize = 14;
    pub const VMOSTORE: usize = 15;
    pub const JOB: usize = 16;
    pub const PI: usize = 17;
    pub const TT: usize = 18;
    pub const RQ: usize = 19;
    pub const KSTACK: usize = 20;
    pub const IODOM: usize = 21;
    pub const IOMMU: usize = 22;
    pub const SLOTGROW: usize = 23;
    pub const FRAME: usize = 24;
    pub const HEAP: usize = 25;
    pub const PALLOC: usize = 26;
    pub const ENTROPY: usize = 27;
    pub const UART: usize = 28;
    pub const SLOTLIST: usize = 29;
    /// How many classes there are (the last one's number).
    pub const COUNT: usize = 29;
}

/// Syscall numbers (SYSCALLS.md, "Syscall numbers and registers"). One table (AB7): it makes the constants and `TABLE`, which `libsys` turns into one
/// `sys_<name>` wrapper per call (the name is the constant's, in lower case).
pub mod syscall {
    /// AB8: the number a call has in this build. Normally the number written in the table; when `ABI_SHUFFLE_SEED` is set in the environment at build time,
    /// every number below [`LIMIT`] is mapped by a bijection (`n * mult + add` modulo `LIMIT`, `mult` odd) chosen by the seed, so that code that
    /// writes a number of its own instead of using the table (or the library) fails the whole suite. Numbers at or above `LIMIT` are not calls and stay.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: i < bytes.len(); n < LIMIT = 256 and mult, add < 256, so the sum is small
    pub const fn number(n: usize) -> usize {
        match option_env!("ABI_SHUFFLE_SEED") {
            Some(seed) if n < LIMIT => {
                // FNV-1a of the seed text
                let bytes = seed.as_bytes();
                let mut h: u64 = 0xcbf2_9ce4_8422_2325;
                let mut i = 0;
                while i < bytes.len() {
                    h ^= bytes[i] as u64;
                    h = h.wrapping_mul(0x0100_0000_01b3);
                    i += 1;
                }
                let mut mult = (((h >> 8) as usize) & (LIMIT - 1)) | 1;
                let add = (h as usize) & (LIMIT - 1);
                if mult == 1 && add == 0 {
                    mult = 3; // (never the identity: a seed means a shuffle)
                }
                (n * mult + add) % LIMIT
            }
            _ => n,
        }
    }

    macro_rules! syscalls {
        ($($(#[$m:meta])* $name:ident = $n:expr,)*) => {
            $($(#[$m])* pub const $name: usize = number($n);)*
            /// Every call: the constant's name and its number.
            pub const TABLE: &[(&str, usize)] = &[$((stringify!($name), number($n))),*];
        };
    }
    syscalls! {
        /// `debug_write(debug, ptr, len)`: needs a debug resource handle with WRITE (HD4).
        DEBUG_WRITE = 0,
        PROCESS_EXIT = 1,
        THREAD_YIELD = 2,
        /// A kernel counter by index (a measuring aid for the boot-time suite, like `DEBUG_WRITE`).
        /// `debug_stat(debug, which)`: needs a debug resource handle with INSPECT (HD4).
        DEBUG_STAT = 4,
        /// `clock_create(job) -> clock` (CLK1): a clock object, charged to `job` (0: the caller's own).
        CLOCK_CREATE = 7,
        /// `thread_self() -> handle` (SGN1, ABI 41.1): a handle to the calling thread ([`crate::Rights::THREAD_SELF`]).
        THREAD_SELF = 6,
        HANDLE_CLOSE = 10,
        HANDLE_DUPLICATE = 11,
        HANDLE_REPLACE = 12,
        /// `object_set_name(handle, ptr, len)` (OF6): replace the object's display name (at most 32 bytes, no control characters; empty is valid). **For display only (NM1).**
        OBJECT_SET_NAME = 13,
        CHANNEL_CREATE = 20,
        CHANNEL_WRITE = 21,
        CHANNEL_READ = 22,
        /// `channel_reply(channel, reply_id, bytes, nbytes, handles, nhandles)` (CALL2, OD421): answer the call the reply id (what `channel_read` returned in `a3` for its
        /// request) names. The reply goes straight to the waiting call and never enters the channel's queue; CALLER_GONE when the call has ended.
        CHANNEL_REPLY = 23,
        CHANNEL_CALL = 24,
        /// `channel_reply_wait(args, size) -> (status, count, sent)` (IPF1, OD364): write one message to a channel, then wait on a port for up to
        /// `capacity` packets, as `port_wait_many` does (seL4's ReplyRecv, QNX's reply-then-receive). `args` is a versioned record ([`reply_wait`]).
        CHANNEL_REPLY_WAIT = 25,
        /// `channel_set_capacity(channel, bytes)` (KLIM6, OD407 (6)): set the capacity of this end's inbound queue, in cost bytes; needs READ (SO_RCVBUF's meaning).
        CHANNEL_SET_CAPACITY = 26,
        /// `channel_call_resume(channel, id, args)` (CALL3, OD421): wait again for the reply of an interrupted (or reply-copy-failed) `channel_call` the calling thread
        /// still keeps, by the id that call returned, and take it. Sends nothing; BAD_STATE for an id the thread does not keep. `args` is `channel_call`'s record
        /// (its request fields are not read).
        CHANNEL_CALL_RESUME = 27,
        EVENT_CREATE = 30,
        /// `object_signal(handle, clear, set)` (IPK1, OD397, ABI 40.0; `event_signal` until then): clear then set user bits (24 to 31) of an event, or of the caller's **own** channel end or socket end. Needs SIGNAL. A set is an edge even when the bit was up.
        OBJECT_SIGNAL = 31,
        OBJECT_SIGNALS = 32,
        /// `object_signal_peer(handle, clear, set)` (IPK1, OD397, ABI 40.0): clear then set user bits (24 to 31) of the **other end** of a channel or socket. Needs SIGNAL_PEER. PEER_CLOSED with no peer; NOT_SUPPORTED when the other end is the kernel's.
        /// A bit set before the caller closes its end (or shuts the socket down) is seen no later than PEER_CLOSED (WRITE_CLOSED): INVARIANTS K1-ORDER.
        OBJECT_SIGNAL_PEER = 19,
        OBJECT_WAIT = 33,
        /// `object_wait_bytes(handle, mask, deadline, bytes)` (D32, ABI 41.0): `object_wait` of a stream socket end whose READABLE means **at least `bytes` queued** (1 to `u32::MAX`; or
        /// the stream has ended, or the peer can add no more) for this wait alone: the end's low-water mark (`socket_set_watermark`) is neither read nor written, so a wait is never a
        /// write to the end, and a waiter killed in it leaves nothing behind. `mask` must name READABLE (INVALID_ARGS); WRONG_TYPE for an object that is not a stream socket end. The fifth word
        /// is `wait_flags` (`CAPPED`: the count is `min(bytes, the end's mark)`); the call needs READ as well as WAIT.
        OBJECT_WAIT_BYTES = 5,
        /// `object_get_info(handle, topic, buffer, size) -> (actual, avail)` (AC5): the one introspection call (`info`).
        OBJECT_GET_INFO = 34,
        /// `timer_create(job) -> timer` (OF1): a timer charged to the job (0: the caller's own).
        TIMER_CREATE = 36,
        /// `timer_set(timer, ptr, size)` (OF1): arm the timer from a versioned record (`abi::timer`); replaces any earlier arming and clears the signal and the count.
        TIMER_SET = 37,
        /// `timer_cancel(timer)` (OF1): disarm; clears the signal and the count.
        TIMER_CANCEL = 38,
        /// `timer_take(timer) -> expirations` (OF1): the expirations since the last set or take, cleared atomically (the signal goes down).
        TIMER_TAKE = 39,
        VMO_CREATE = 40,
        VMO_READ = 41,
        VMO_WRITE = 42,
        /// `vmo_read_async(vmo, offset, length, job) -> request` (AVR2, OD416, ABI 25.7): a read request, a kernel object that reads `length` bytes of the VMO with no thread of the caller waiting
        /// for it; it raises READABLE when complete. Closing its handle cancels it.
        VMO_READ_ASYNC = 43,
        /// `vmo_read_result(request, buffer, capacity) -> outcome, actual` (AVR2, OD416, ABI 25.7): copy a complete read request's bytes to the caller's buffer; SHOULD_WAIT before it is complete.
        VMO_READ_RESULT = 45,
        /// `vmo_set_content_size(vmo, bytes)` (STR1, OD394, ABI 27.2): set the byte-exact content size of a file VMO (RESIZE). Growing makes the bytes between the old end and the new zeros.
        VMO_SET_CONTENT_SIZE = 92,
        /// `file_create(vmo, rights, job) -> file` (STR20, ABI 32.0; `vmo_create_view` of STR7 until then, OD396, OD445): a **File** over a VMO (never over a File), its handle carrying `rights` (at most the source handle's own, and only READ, WRITE, EXECUTE,
        /// MAP, INSPECT, DUPLICATE and TRANSFER: never COMMIT, RESIZE or WAIT), charged to `job` (0: the caller's own) as one object and no page. What the File and the streams, mappings, private copies and read requests made from it hold
        /// is **outside**: the kernel counts it, and raises NO_HOLDERS on the maker's own object while none is left.
        FILE_CREATE = 17,
        /// `file_copy(file, offset, bytes, job, flags) -> file` (STR20, ABI 32.0): a private copy of a File, itself a File (`vmo_create_child` with PRIVATE, and its flag WRITABLE, did this for a view). Written through a mapping only.
        FILE_COPY = 14,
        /// `vmo_create_maker(vmo, job) -> maker` (STR15, ABI 28.0): a new object on a VMO that has a content size, made the file's maker (RESIZE and DUPLICATE; refused for a view or a file that has a maker), its handle
        /// carrying the source's rights and WAIT, charged to `job` (0: the caller's own) as one object and no page. How an ordinary VMO is claimed, and how a server adopts a VMO it did not make.
        VMO_CREATE_MAKER = 3,
        /// `stream_create(vmo, flags, seek, job) -> stream` (STR1, OD394, ABI 27.2): a stream over a VMO that has a content size: a seek offset, the right to read and write it, and an append flag.
        STREAM_CREATE = 94,
        /// `stream_readv(stream, args, size) -> count` (STR1, ABI 27.2): read a vector of buffers at the seek offset or at a given one.
        STREAM_READV = 95,
        /// `stream_writev(stream, args, size) -> count` (STR1, ABI 27.2): write a vector of buffers at the seek offset, at a given one or (with APPEND) at the end.
        STREAM_WRITEV = 98,
        /// `stream_seek(stream, whence, offset) -> position` (STR1, ABI 27.2).
        STREAM_SEEK = 66,
        /// `stream_set_flags(stream, flags)` (STR1, ABI 27.2): set or clear APPEND, and nothing else.
        STREAM_SET_FLAGS = 62,
        VMO_CREATE_PHYSICAL = 44,
        /// `vmo_seal(vmo, seals)` (DSC4, OD428, ABI 39.0): add Linux's seals ([`vmo_seals`]: SHRINK, GROW, WRITE, SEAL) to an ordinary VMO, for good. Needs WRITE. Before 39.0: make a PRIVATE child read-only (DL3), which is gone.
        VMO_SEAL = 46,
        VMO_COMMIT = 47,
        /// Give back the committed pages of a range of a VMO (MM6): they read as zeros afterwards.
        VMO_DECOMMIT = 48,
        /// Change the size of a resizable VMO (MM6).
        VMO_SET_SIZE = 49,
        PROCESS_CREATE = 50,
        PROCESS_SELF = 51,
        PROCESS_MAP = 52,
        PROCESS_UNMAP = 53,
        PROCESS_START = 54,
        PROCESS_KILL = 55,
        /// Stop every thread of a process until `PROCESS_RESUME` (SIG2): needs KILL.
        PROCESS_SUSPEND = 57,
        PROCESS_RESUME = 58,
        /// Change the permissions of a range of a process's mappings (MM7).
        PROCESS_PROTECT = 59,
        /// `process_sync_icache(process, vaddr, length)` (T208): make the instruction fetches of every hart that ran the process's space agree with memory for
        /// code just written through another mapping (Linux's `riscv_flush_icache`).
        PROCESS_SYNC_ICACHE = 60,
        THREAD_EXIT = 61,
        /// Reserved (T56): tell a thread to stop what it is blocked in. Validates its arguments, then
        /// answers NOT_SUPPORTED.
        THREAD_INTERRUPT = 63,
        /// Create and start a thread with a kernel-provisioned stack (SCHED-SMP-SPEC 5.3, task 9).
        THREAD_SPAWN = 64,
        /// Set a thread's base priority and flags (SCHED-SMP-SPEC 4.9, slice SC).
        THREAD_SET_SCHED = 65,
        /// `process_map_info(process, vaddr, buffer, size) -> (next, actual)`: describe the region of a process at or after an address (MM7, T208): a versioned
        /// record ([`info::MapInfo`]) of `size` bytes written at `buffer`.
        PROCESS_MAP_INFO = 67,
        /// Make a copy-on-write child of a range of a VMO (MM8): SNAPSHOT or PRIVATE.
        VMO_CREATE_CHILD = 68,
        /// Map a region of one process into another, shared or as a SNAPSHOT child (MM8): the primitive a `fork` shim loops over.
        PROCESS_CLONE_REGION = 69,
        /// `process_clone_handles(source, target)`: copy the source's handles that have DUPLICATE into the same slots of the target's empty table (OD235 (5)).
        PROCESS_CLONE_HANDLES = 99,
        /// `thread_suspend(thread, flags)`: raise one of the thread's two suspend counts ([`suspend_flags`]): it stops at its next return to user mode, and,
        /// with no flag, also where it is if it is blocked in a call (EX1, SGN1).
        THREAD_SUSPEND = 74,
        /// `thread_resume(thread, flags)`: lower the count the flag names.
        THREAD_RESUME = 75,
        /// Read a stopped thread's registers.
        THREAD_READ_STATE = 76,
        /// Write a stopped thread's registers.
        THREAD_WRITE_STATE = 77,
        /// The user end of the channel exceptions of a process's threads are delivered on (EX2).
        PROCESS_EXCEPTION_CHANNEL = 78,
        /// The same for the processes of a job that have no handler of their own.
        JOB_EXCEPTION_CHANNEL = 79,
        /// Say what becomes of a thread that took an exception: RETRY, NEXT or KILL.
        EXCEPTION_RESUME = 97,
        /// `pager_create() -> (pager, channel)` (MM9).
        PAGER_CREATE = 103,
        /// `pager_create_vmo(pager, key, bytes, flags, job) -> vmo` (STR22, ABI 37.0): a **file** VMO (the largest size, a content size of `bytes`, pages that go dirty only with the pager's grant); `flags` is `vmo_flags::WRITER_PAYS` or 0.
        PAGER_CREATE_VMO = 104,
        /// `pager_supply(pager, vmo, offset, length, source, source_offset)`.
        PAGER_SUPPLY = 105,
        /// `pager_fail(pager, vmo, offset, length, status)`.
        PAGER_FAIL = 106,
        /// `pager_query_dirty(pager, vmo, offset, length, buffer, entries) -> (actual, avail)`: the runs of dirty pages (T317).
        PAGER_QUERY_DIRTY = 107,
        /// `pager_writeback_done(pager, vmo, offset, length) -> pages`: the pages in transit are clean (T317).
        PAGER_WRITEBACK_DONE = 108,
        /// `pager_writeback_begin(pager, vmo, offset, length) -> pages`: the dirty pages are in transit and write-protected (T317).
        PAGER_WRITEBACK_BEGIN = 109,
        /// `pager_attach_grants(pager, vmo, key)` (STR2, OD394, ABI 27.3): an ordinary resizable file VMO (it has a content size) names the pager that allows its growth: it gets a limit, and a stream write past the limit asks the pager.
        /// `pager_writeback_fail(pager, vmo, offset, length) -> pages` (STR4, ABI 27.6): the pages of the range that a writeback began and the file system refused are dirty again, keep their grant, and are listed by the next
        /// `pager_query_dirty`; the waits for a grant of those pages end (the page is dirty: they need none). Returns how many pages became dirty again.
        PAGER_WRITEBACK_FAIL = 18,
        PAGER_ATTACH_GRANTS = 56,
        /// `pager_grant(pager, vmo, offset, length) -> bytes` (STR2, ABI 27.3; STR18, ABI 31.0): allow the file to grow to `offset + length` (whole pages; `offset` at or below the limit). Returns the bytes granted (the limit's rise).
        PAGER_GRANT = 124,
        /// `pager_revoke(pager, vmo, offset, length) -> bytes` (STR2, ABI 27.3; STR18, ABI 31.0): take back the grant over the range that is not in use (a file with a limit: the range must reach the limit and the limit never falls below the content size). Returns the bytes taken back.
        PAGER_REVOKE = 28,
        /// `pager_fail_grant(pager, vmo, offset, length, status)` (STR2, ABI 27.3): the stream writes waiting for a grant over the range fail with `status` (`pager_fail`'s twin for the other kind of wait; `pager_fail` ignores its sixth register as it always did).
        PAGER_FAIL_GRANT = 29,
        // (19 was `pager_fail_writeback` (STR6, ABI 27.8), which STR25 removed with the wait it ended (OD451, ABI 30.0): the number is never reused)
        SOCKET_CREATE = 70,
        SOCKET_WRITE = 71,
        SOCKET_READ = 72,
        SOCKET_SHUTDOWN = 73,
        /// `socket_set_capacity(socket, bytes, flags)` (IPK2, ABI 40.0; `flags` T406, ABI 41.0): the capacity of this end's inbound data, rounded up to a whole page; needs READ. With
        /// [`crate::socket_capacity_flags::PEER`] it sets the **peer's** inbound capacity, as a writer sizes a pipe: needs WRITE, and at most `limits::SOCKET_PEER_CAPACITY_MAX`.
        SOCKET_SET_CAPACITY = 8,
        /// `socket_set_watermark(socket, bytes)` (T410, ABI 41.0): this end's low-water mark (`SO_RCVLOWAT`): its READABLE rises only once `bytes` are queued or the stream has
        /// ended (or the peer's writes can go no further). Needs READ. `bytes` at least 1.
        SOCKET_SET_WATERMARK = 9,
        /// `socket_readv(socket, args, size)` (IPK3, ABI 40.0): `socket_read` into a vector, with the flag PEEK (`socket_read_flags`). `args` is the versioned record of [`crate::socket_vec`].
        SOCKET_READV = 15,
        /// `socket_writev(socket, args, size)` (IPK3, ABI 40.0): `socket_write` from a vector, with the flag ATOMIC (`socket_write_flags`). `args` is the versioned record of [`crate::socket_vec`].
        SOCKET_WRITEV = 16,
        PORT_CREATE = 80,
        PORT_BIND = 81,
        PORT_UNBIND = 82,
        /// `port_queue(port, key, p0, p1, p2, p3)` (OF3): post a user packet, a key and 32 bytes of payload in four registers, charged to the port's job.
        PORT_QUEUE = 83,
        PORT_REARM = 84,
        /// Up to `PORT_PACKETS_MAX` ready bindings in one call (AB4).
        PORT_WAIT_MANY = 85,
        JOB_CREATE = 90,
        JOB_SET_LIMITS = 91,
        /// Set a job's `max_prio`, `rt_budget` and `cpu_weight`.
        JOB_SET_SCHED = 96,
        JOB_KILL = 93,
        RESOURCE_DTB = 102,
        FUTEX_WAIT = 110,
        FUTEX_WAKE = 111,
        FUTEX_LOCK_PI = 112,
        FUTEX_UNLOCK_PI = 113,
        /// `futex_requeue(addr1, addr2, wake, requeue, expected, flags) -> (woken, requeued)`: if the word at `addr1` still holds `expected`, wake up to `wake` sleepers of
        /// it and move up to `requeue` of the rest to `addr2` (OF4; Linux's `FUTEX_CMP_REQUEUE`).
        FUTEX_REQUEUE = 114,
        /// `memory_pressure_create(resource) -> pressure`: a memory-pressure object (T320, OD236 (4)); needs the root resource with MANAGE.
        MEMORY_PRESSURE_CREATE = 89,
        /// `resource_swap(resource) -> swap`: the swap resource, a child of the root resource (S6-SPEC, amendment 2026-12-01; T323, OD253): the right to set a
        /// job's NONPAGED flag, and later to register a swap area; needs the root resource with MANAGE.
        RESOURCE_SWAP = 86,
        /// `swap_attach(swap, pager, window, window_pages, slots, scope)`: register the pager as a swap area (T324, OD254): `a0` the swap resource (MANAGE), `a1` a
        /// pager handle (MANAGE), `a2` a VMO handle of the caller's (READ, WRITE) whose first `a3` pages, all committed, are the area's window (the kernel pins
        /// them), `a4` the number of slots the area offers (they add to the commit limit), `a5` a job handle whose pages (and those below it) the area takes, or
        /// 0 for every job's.
        SWAP_ATTACH = 88,
        /// `swap_done(pager, index, status)`: the swap pager says the request that used window page `index` is done, with `status` (0 ok) (T324, OD254).
        SWAP_DONE = 35,
        /// `job_set_nonpaged(swap, job)`: set a job's NONPAGED flag, for good (T323, OD253); `a0` the swap resource (MANAGE), `a1` a job handle with SET_LIMITS.
        JOB_SET_NONPAGED = 87,
        /// Choose how a wake picks a hart (PM4): `a0` the root resource (MANAGE), `a1` the policy, 0 spread or 1 pack.
        SYSTEM_SET_PLACEMENT = 115,
        /// Take a hart out of the scheduler or bring it back (PM1): `a0` the root resource (MANAGE), `a1` the hart's index, `a2` 1 online or 0 offline.
        HART_SET_ONLINE = 116,
        /// A hart's state (PM1): `a0` the root resource (INSPECT), `a1` the index; returns 0 offline, 1 starting, 2 online, 3 draining.
        HART_INFO = 117,
        /// Suspend to RAM through the firmware (PM3): `a0` the root resource (MANAGE). NOT_SUPPORTED where it cannot be done.
        SYSTEM_SUSPEND = 118,
        INTERRUPT_CREATE = 100,
        INTERRUPT_ACK = 101,
        /// `iodomain_create(resource, device_id, job) -> domain` (IOMMU-SPEC 4.2).
        IODOMAIN_CREATE = 119,
        /// `iodomain_map(domain, vmo, vmo_offset, pages, access) -> io_address` (4.3).
        IODOMAIN_MAP = 120,
        /// `iodomain_unmap(domain, io_address, pages)` (4.4).
        IODOMAIN_UNMAP = 121,
        /// `iodomain_destroy(domain)` (4.5).
        IODOMAIN_DESTROY = 122,
        /// `iodomain_fault_read(domain) -> (cause | direction << 16 | dropped << 32, io_address)` (7.4; the packing is SYSCALLS.md's).
        IODOMAIN_FAULT_READ = 123,
        /// `vmo_create_dma_in(resource, pages, job) -> vmo` (4.7).
        VMO_CREATE_DMA_IN = 125,
        /// `iodomain_grant_vector(domain, index) -> (interrupt, msi_address)` (8.3; the data word is `iodomain::MSI_DATA`).
        IODOMAIN_GRANT_VECTOR = 126,
        /// `interrupt_deliver_here(interrupt)` (8.5): move the interrupt's delivery to the calling hart.
        INTERRUPT_DELIVER_HERE = 127,
        /// `clock_set(clock, ptr, size)` (CLK1): say how wall time follows from the monotonic clock ([`crate::clock`]); needs SET. Every timer armed on the
        /// clock fires by the new setting once the call has returned.
        CLOCK_SET = 128,
    }
    /// One more than the largest number in the table.
    pub const LIMIT: usize = 256;

    /// The name of the call numbered `n` in this build (the constant's name, upper case: `HANDLE_DUPLICATE`), if there is one (the lock census's path names, LA1).
    pub fn name(n: usize) -> Option<&'static str> {
        TABLE.iter().find(|&&(_, x)| x == n).map(|&(name, _)| name)
    }
}

/// Pagers (MM9, KERNEL-V1-SPEC 4.4): the request message on a pager's channel.
/// The swap pager's side of the swap interface (T324, OD254; SYSCALLS.md `swap_attach`).
pub mod swap {
    /// A request: five little-endian words (kind, window page index, slot, byte length 4096, reserved 0) on the channel of the pager the area was registered
    /// with. The page of the area's window VMO at `index * 4096` is the page of the request.
    pub const REQUEST_BYTES: usize = 40;
    /// Write the window page to the slot (the kernel copied the page in before it sent the request).
    pub const WRITE: u64 = 1;
    /// Read the slot into the window page (the kernel copies it out when `swap_done` says it is read).
    pub const READ: u64 = 2;
    /// The most pages a window holds (and the most requests in flight on an area).
    pub const WINDOW_MAX: u64 = 64;
    /// The most slots an area offers: 2^34, 64 TiB of 4 KiB pages (a slot's local number is below 2^40; the area's state word counts up to 2^35 uses). The
    /// area's map is charged to the job that attaches it as kernel bytes (about `slots / 8` bytes and a 64th more for its summary), so a quota bounds what a
    /// caller can ask for in practice (KLIM7, OD407 (7)).
    pub const SLOTS_MAX: u64 = 1 << 34;
    /// The most areas at once (Linux's `MAX_SWAPFILES`).
    pub const AREAS_MAX: u64 = 32;
}

pub mod pager {
    /// A request: five little-endian words (key, byte offset, byte length, kind, who: 0, except that the fifth word of a GRANT is 1 when a fault made the request, STR26).
    pub const REQUEST_BYTES: usize = 40;
    /// Read: supply these pages.
    pub const READ: u64 = 1;
    /// Write these pages back (T317): the VMO has gone dirty. Offset and length are the first run of dirty pages; a hint, sent when the first
    /// page goes dirty since the pager last asked (`pager_query_dirty` of the whole VMO), never queued: the pager also asks on its own interval.
    pub const WRITEBACK: u64 = 2;
    /// Grant (STR2, ABI 27.3): a stream write needs the file to be allowed to grow past its limit. Offset is the limit (the first byte not yet allowed) and length the bytes
    /// the write needs from there, to the end of the whole write; the server answers with `pager_grant` (at least the page at the offset), or `pager_fail_grant`.
    pub const GRANT: u64 = 3;
    /// The fifth word of a GRANT request when a fault made it (a mapped store, or a kernel copy into a mapped page), not a stream write (STR26, ABI 34.0): a pager never makes a call wait for room, but may leave a fault's request while it makes room.
    pub const BY_FAULT: u64 = 1;
    /// The fifth word of a GRANT request that is a **notice**, not a request (T394, ABI 38.0; the pull rule): **"look again"**. It has no offset, no length and no range (both words are 0) and means nothing but this: an
    /// idle-only `pager_revoke` of the file (`REVOKE_IDLE`) was answered busy, and the last stream-write call of the file that had asked for leave has returned since, so the pager may revoke again. It is not a request
    /// (it has no answer), it is posted at most once for the busy answer, and a spurious, duplicate or late copy only makes the pager look again: a pager that does not know it ignores it, and `asks_for_grant` says which requests to answer.
    pub const UNUSED: u64 = 2;
    /// The flag (word 4 of the call) that makes `pager_revoke` **idle-only** (T394, ABI 38.0): if a stream-write call of the file has asked the pager for leave and not yet returned, nothing is taken back, the call
    /// answers `SHOULD_WAIT` ("busy") and the pager is owed one `UNUSED` notice when the last such call returns. Any other bit of word 4 is INVALID_ARGS.
    pub const REVOKE_IDLE: u64 = 1;
    /// Is a request of kind `kind` with fifth word `who` a **request for a grant** (a GRANT that is not the notice `UNUSED`)? A pager that answers GRANT requests answers only these (T394, S4): the notice has no answer.
    pub const fn asks_for_grant(kind: u64, who: u64) -> bool {
        kind == GRANT && who != UNUSED
    }
    /// The header of the buffer `pager_query_dirty` fills (STR3, ABI 27.5; of every pager's VMO from ABI 37.0, STR22): the content size and `modified_ns`, two little-endian words, before the pairs.
    pub const DIRTY_HEADER_BYTES: usize = 16;
}

/// The user address space (SYSCALLS.md, "User address space and process start").
pub mod user {
    /// Lowest mappable user address; page 0 is never mapped.
    pub const BASE: u64 = crate::arch::USER_BASE;
    /// First address above the user half.
    pub const TOP: u64 = crate::arch::USER_TOP;
    /// Initial `sp`.
    pub const STACK_TOP: u64 = crate::arch::USER_STACK_TOP;
    /// Pages of the main stack's reservation below `STACK_TOP`: 8 MiB, Linux's default `RLIMIT_STACK` (KLIM4, OD407 (4)). The stack is a RESERVE VMO of this size
    /// mapped with `map_flags::GROWSDOWN`: only the top `STACK_COMMIT_INITIAL` pages are committed (and charged) when the process is made, and a fault on a page
    /// below them commits the 16 pages around it (and charges the VMO's job) or, when that is refused, ends the process with `arch::fault::STACK_OVERFLOW`.
    pub const STACK_RESERVE_PAGES: u64 = 2048;
    /// Pages of the main stack committed when the process is made (256 KiB, the top of the reservation).
    pub const STACK_COMMIT_INITIAL: u64 = 64;
    /// Pages a fault on a grow-down mapping commits at once (aligned down to this many pages of the VMO, clipped to the region).
    pub const STACK_GROW_PAGES: u64 = 16;
    /// Longest `debug_write`.
    pub const MAX_DEBUG_WRITE: usize = 4096;
    /// The stack arena: where `thread_spawn` maps the stacks it provisions and the loader a static-PIE's main stack (32 GiB nothing else is given).
    pub const STACK_ARENA_BASE: u64 = crate::arch::USER_STACK_ARENA_BASE;
    /// The start of the window the runtime heap's chunk range lies in (LLIM1, OD408): 4 GiB up to [`MAP_ARENA_BASE`] (32 GiB), which nothing the kernel
    /// places can reach (an ANYWHERE mapping is above it, the image of a fixed-address program below it, a stack in the stack arena). `rt::heap` draws the
    /// base of its range (half the window, 16 GiB) at random inside it, or takes this address when the program's own place is fixed. The range grows at
    /// fixed addresses and reserves nothing; a program that maps a fixed address inside the window may, and the heap steps over the chunk it meets.
    pub const HEAP_WINDOW_BASE: u64 = 0x1_0000_0000;
    /// Where the arena that ANYWHERE mappings are placed in starts: above the runtime heap's window (`HEAP_WINDOW_BASE` to here, 32 GiB), which grows at
    /// fixed addresses and reserves nothing. Blocks of the heap over 128 KiB are mappings of their own in this arena, bounded by memory alone.
    pub const MAP_ARENA_BASE: u64 = 0x9_0000_0000;
    /// The pages an ANYWHERE mapping keeps from the main stack on both sides (T208, OD266 D2; Linux's `stack_guard_gap` is 1 MiB, 256 pages): from the stack
    /// below `STACK_TOP` (`STACK_RESERVE_PAGES` pages, where the loader and `rt::spawn` put a fixed-address program's), from the base of the stack arena, and from the
    /// main stack a started process has wherever its spawner put it (`process_start` notes it). Other mappings may be adjacent.
    pub const ANYWHERE_STACK_GAP_PAGES: u64 = 256;
    /// The end of the stack arena. Nothing the kernel places (an ANYWHERE mapping, a program's image, the system library, a stack) lands in
    /// `[STACK_ARENA_END, TOP)`: those addresses are only ever mapped where a program names them (T272).
    pub const STACK_ARENA_END: u64 = crate::arch::USER_STACK_ARENA_END;
}

/// The flags of `thread_suspend` and `thread_resume` (SGN1, ABI 41.1): which of the thread's two counts.
pub mod suspend_flags {
    /// The count that stops the thread only at its return to user code; without it, the count that stops it wherever it is.
    pub const AT_USER: u64 = 1 << 0;
    /// Every bit this version defines.
    pub const ALL: u64 = AT_USER;
}

/// `socket_create`'s flags (the second argument, after the job; OQ1, OD464, the one-queue plan 2.2). Accepted by the kernel since OQ2 (another bit is INVALID_ARGS).
pub mod socket_create_flags {
    /// Make a pair whose ends can hold **rights records**: `socket_writev` with a handle (its fourth argument) queues the handle in the peer's end at the position of the first byte
    /// written with it, and `socket_readv` with [`crate::socket_read_flags::RIGHTS`] returns it. The maker is charged [`crate::limits::SOCKET_RIGHTS_BYTES`] more for each end,
    /// at creation. A pair made without the flag never holds one (a write that names a handle to it is NOT_SUPPORTED).
    pub const RIGHTS: u64 = 1;
    /// Every bit this version defines.
    pub const ALL: u64 = RIGHTS;
}

/// `socket_write`'s flags (the fourth argument, IPK2; SYSCALLS.md).
pub mod socket_write_flags {
    /// All or nothing: a write of at most `limits::PIPE_BUF` bytes is queued whole or answers SHOULD_WAIT and queues nothing; a longer one is INVALID_ARGS.
    pub const ATOMIC: u64 = 1;
    /// Every bit this version defines.
    pub const ALL: u64 = ATOMIC;
}

/// `socket_shutdown`'s `how` (the second argument, SC3, OD467, ABI 41.0; SYSCALLS.md): which half to shut. WRITE or READ or both; 0 or any other bit is INVALID_ARGS.
pub mod socket_shutdown_how {
    /// This end writes no more (its peer reads what is queued, then the end of the stream). Needs WRITE.
    pub const WRITE: u64 = 1;
    /// The **other** end writes no more (this end reads what is queued, then the end of the stream; the other end's writes fail with BAD_STATE). Needs READ.
    pub const READ: u64 = 2;
    /// Both halves.
    pub const BOTH: u64 = WRITE | READ;
}

/// `socket_set_capacity`'s flags (the third argument, T406, ABI 41.0; SYSCALLS.md).
pub mod socket_capacity_flags {
    /// Set the capacity of the **peer's** inbound queue (the one this end's writes fill), as Linux lets either end of a pipe size it. Needs WRITE on the end, not READ.
    pub const PEER: u64 = 1;
    /// Every bit this version defines.
    pub const ALL: u64 = PEER;
}

/// `socket_readv`'s flags (the record's `flags`, IPK3; SYSCALLS.md).
pub mod socket_read_flags {
    /// Copy the bytes without taking them: the end, its counts and its signals are as they were, and a read that runs beside it is not told to wait or to start again.
    pub const PEEK: u64 = 1;
    // (bit 1, value 2, was UPTO, a read up to a stream position, with the position in the bits from 8 up (D35), until OQ6: retired, never reused)
    /// Return the **handle of the rights record** whose first byte this read takes, as the call's third result (OQ1, OQ2, OD464, the one-queue plan 2.2; bit 2, value 4): the handle
    /// (never 0) or 0 when the bytes the read takes begin no record. With PEEK it returns a **duplicate** of the handle and moves nothing (OD466 (2)): the duplicate, or 0 for none, or
    /// [`PEEK_REFUSED`] when a record's first byte is among the peeked bytes and its handle has no DUPLICATE right (nothing is returned for it: `MSG_CTRUNC`).
    pub const RIGHTS: u64 = 4;
    /// A peek with [`RIGHTS`]'s third result when the record whose first byte the peeked bytes include carries a handle with no DUPLICATE right, so no duplicate was made (OQ2). Not a
    /// handle value: a handle's low 24 bits name its slot plus one, and this has none (no value with them 0 names anything).
    pub const PEEK_REFUSED: u64 = 1 << 24;
    /// Every flag bit this version defines.
    pub const ALL: u64 = PEEK | RIGHTS;
}

/// `channel_read`'s flags (the sixth argument, IPK3; SYSCALLS.md).
pub mod channel_read_flags {
    /// Copy the front message's bytes without taking it: nothing is held and no handle moves; the call returns the message's whole size and its handle count.
    pub const PEEK: u64 = 1;
    // (bit 1, value 2, was PARTIAL, a read of a prefix named by a token (D33, D34), until OQ6: retired, never reused)
    /// With PEEK: **duplicate the front message's handles into the caller's table** and write their numbers to the handle buffer as a read does, while the message stays queued with
    /// its own (OQ1, OQ2, OD466 (2): what `MSG_PEEK` of a descriptor needs, and what `unixd` reads the handles parked in its record's channel with; bit 2, value 4). The buffer gets one
    /// word for each handle of the message, in order: the duplicate, or **0 for a handle without the DUPLICATE right** (skipped: the caller sets `MSG_CTRUNC`). Without PEEK it is INVALID_ARGS.
    pub const DUP: u64 = 4;
    /// With PEEK and DUP: look at **the first message no read holds whose serial is at least `from`** instead of the front one (OQ4, OD466 (2): a bundle is a
    /// channel of messages, and a `MSG_PEEK` of the descriptors in it must see all of them). `from` is in the bits of `a5` from [`SERIAL_SHIFT`] up (serials are taken modulo 2^56, the field's width);
    /// 0 is the front. The call returns the **serial of the message it looked at** in the bits of `a2` from [`SERIAL_SHIFT`] up (beside its handle count),
    /// and a caller that walks a queue goes on with that serial plus one: the cursor rises, so no message is seen twice, whatever reads hold, take or put back meanwhile. The message's
    /// bytes, handle count and duplicates are that message's. An empty queue answers as a plain peek (SHOULD_WAIT, or PEER_CLOSED when the peer is gone); a queue with nothing at or above
    /// `from` is SHOULD_WAIT **even when the peer is gone**: it is the end of the walk, and the caller must not wait on it. A walk also ends where a refusal answers (BUFFER_TOO_SMALL, BAD_STATE for a call request that carries handles): those return no serial, so the caller cannot go on past that message. Bit 3, value 8.
    pub const FROM: u64 = 8;
    /// Every flag bit this version defines (the bits from [`SERIAL_SHIFT`] up are FROM's serial).
    pub const ALL: u64 = PEEK | DUP | FROM;
    /// Where the serial starts in `a5` (FROM's `from`) and in a FROM peek's `a2`.
    pub const SERIAL_SHIFT: u32 = 8;
    /// The serial's width in bits.
    pub const SERIAL_BITS: u32 = 56;
    /// The bits of the serial.
    pub const SERIAL_MASK: u64 = (1 << SERIAL_BITS) - 1;
}

/// The record `socket_readv` and `socket_writev` take (IPK3): `version`, `iov`, `iov_count`, `flags` (four words); its `size` argument is [`ARGS_BYTES`].
pub mod socket_vec {
    /// The record's size in bytes.
    pub const ARGS_BYTES: usize = 32;
    /// The only version of the record.
    pub const ARGS_V1: u64 = 1;
    /// The most buffers one call names (more is INVALID_ARGS); the total is at most `limits::SOCKET_IO_MAX` (more is TOO_BIG), so the work is one `socket_write`'s.
    pub const IOV_MAX: u64 = 1024;
    /// One buffer of the vector: its address and its length, two words.
    pub const IOV_BYTES: usize = 16;
}

/// `thread_set_sched`'s flags (SYSCALLS.md).
pub mod sched_flags {
    /// Round robin within the priority level.
    pub const ROUND_ROBIN: u64 = 1;
    /// `a3` is the thread's new timer slack in nanoseconds (T363, ABI 25.6). Not `u64::MAX`; 0 sets the slack the thread was made with.
    pub const SLACK: u64 = 2;
}

/// `thread_spawn` (SYSCALLS.md): the argument record and its limits.
pub mod spawn {
    /// Bytes in the argument record (AC3: a versioned `(ptr, size)` record; this is its first and only version, the reserved word is gone).
    pub const ARGS_BYTES: usize = 56;
    /// Stack bytes when the record says 0.
    pub const DEFAULT_STACK: u64 = 256 * 1024;
    /// Flag: round robin within the priority level.
    pub const ROUND_ROBIN: u32 = 1;
    /// Flag: no handle is returned (nothing to join).
    pub const DETACHED: u32 = 2;
    /// Flag: the stack is the caller's (`sp` at offset 48); the kernel provisions nothing.
    pub const CALLER_STACK: u32 = 4;
    /// Flag: the thread exists but does not run until `thread_resume` (EX1): its registers can be written first.
    pub const SUSPENDED: u32 = 8;
}

/// Exceptions (EX2, KERNEL-V1-SPEC 3.6): the message the kernel writes to an exception channel and what a handler may do about it.
pub mod exception {
    /// Bytes of the message: five little-endian words, `kind` (`abi::arch::fault`), `tid`, `pc`, `address`, `cause` (the architecture's raw cause: on
    /// RISC-V 12, 13 and 15 for a page fault on an instruction fetch, a load and a store). Two handles come with it: the thread (INSPECT,
    /// MANAGE, WAIT) and the exception.
    pub const MESSAGE_BYTES: usize = 40;
    /// Handles in the message.
    pub const MESSAGE_HANDLES: usize = 2;
    /// `exception_resume`: the thread goes on from its state (which the handler may have changed).
    pub const RETRY: u64 = 1;
    /// Offer the exception to the next level (the job, then each ancestor job); with none left the process ends as it always did.
    pub const NEXT: u64 = 2;
    /// End the process with the usual fault exit code.
    pub const KILL: u64 = 3;
}

/// `thread_read_state` / `thread_write_state` (EX1): the kinds and, for RISC-V, the layouts (per architecture: `abi::arch`).
pub mod thread_state {
    /// x1 to x31, then pc: 32 words.
    pub const GENERAL: u64 = 1;
    /// f0 to f31, then fcsr: 33 words.
    pub const FP: u64 = 2;
    /// vtype, vl, vstart, vcsr, then v0 to v31 of `vlenb` bytes each.
    pub const VECTOR: u64 = 3;
    /// Reserved (HD5): the shadow-stack pointer and the landing-pad expectation. Refused with NOT_SUPPORTED.
    pub const CFI: u64 = 4;
    /// Words of the GENERAL layout.
    pub const GENERAL_WORDS: usize = 32;
    /// Words of the FP layout.
    pub const FP_WORDS: usize = 33;
    /// Words before the vector registers in the VECTOR layout.
    pub const VECTOR_HEADER_WORDS: usize = 4;
}

/// The kernel's address-space layout (Sv39, kernel in the upper half).
pub mod layout {
    /// The virtual address the kernel image is linked at (the start of its text). Where it sits in physical memory is the loader's choice,
    /// found at boot (`arch::kernel_delta`: virtual minus physical).
    pub const KERNEL_VIRT_BASE: u64 = 0xffff_ffff_8020_0000;
    /// Start of the direct map: physical address `pa` is at `DIRECT_BASE + pa`
    /// (RAM outside the kernel image, plus the device pages the kernel uses). This is the **first** slot's address: the kernel moves the map up by a random
    /// 0 to 64 GiB at boot (HD3, `kmem::direct_base`).
    pub const DIRECT_BASE: u64 = 0xffff_ffc0_0000_0000;
    /// The direct map reaches physical addresses below this (64 GiB: 64 top-level slots from 256 + k, k = 0 to 64 chosen at boot, HD3); the slots above
    /// 384 belong to other kernel windows (the stacks at 384, the heap at 416, the self-test region at 448, the image at 510). RAM above it is not used.
    pub const DIRECT_MAP_PHYS_LIMIT: u64 = 64 << 30;
    /// First virtual address of the region the self-tests use for lazily
    /// committed memory (an otherwise empty top-level slot in the upper half).
    pub const LAZY_TEST_BASE: u64 = 0xffff_fff0_0000_0000;
    /// The region the kernel-stack window is placed in (slice T; OD293): the top-level slots 384 to 447, between the direct map at its furthest move and the
    /// self-test region. The window itself is sized at boot (one `KSTACK_SLOT_BYTES` slot for every user thread the backstop allows, RAM / 64 KiB, and a few
    /// for kernel threads: `kcore::kwindow`) and placed at a random whole GiB inside this region (HD3), so its base and size are boot-time values of the
    /// kernel (`kernel/src/kstack.rs`), not constants of the ABI. In each slot the lower half is **unmapped** (the guard: a stack that overflows runs into it
    /// and faults) and the upper half is the stack. The trap entry recognises a stack pointer in the guard half by arithmetic alone (the window's bounds are two
    /// words it reads, see `kernel/src/arch/riscv64/trap.rs`), so the slot size and the guard/stack split must stay powers of two and a window starts on a
    /// slot boundary.
    pub const KSTACK_REGION_BASE: u64 = 0xffff_ffe0_0000_0000;
    /// The bytes of the region (64 GiB: the largest window, for a machine of the 64 GiB the direct map reaches, takes 33 of them).
    pub const KSTACK_REGION_SIZE: u64 = 64 << 30;
    pub const KSTACK_SLOT_BYTES: u64 = 32 * 1024;
    /// The mapped, usable part of a slot (the top half).
    pub const KSTACK_BYTES: u64 = KSTACK_SLOT_BYTES / 2;
}

#[cfg(test)]
mod tests {
    use super::finisher;

    /// No two calls share a number (a collision once made two calls the same, PL8).
    #[test]
    fn syscall_numbers_are_unique() {
        let t = super::syscall::TABLE;
        for (i, &(name, n)) in t.iter().enumerate() {
            for &(other, m) in &t[..i] {
                assert!(n != m, "{name} and {other} share the number {n}");
            }
        }
    }

    #[test]
    fn layout_is_consistent() {
        use super::layout::*;
        // Sv39 upper half: bit 38 and everything above set.
        for va in [DIRECT_BASE, KERNEL_VIRT_BASE, LAZY_TEST_BASE] {
            assert_eq!(
                (va as i64) >> 38,
                -1,
                "{va:#x} is not in the Sv39 upper half"
            );
        }
        // The direct map and the lazy test area use top-level slots of their own.
        let slot = |va: u64| (va >> 30) & 0x1ff;
        assert_eq!(slot(DIRECT_BASE), 256);
        assert_eq!(slot(KERNEL_VIRT_BASE), 510);
        assert_eq!(slot(LAZY_TEST_BASE), 448);
        // the direct map's span, moved up by the most (64 GiB: `boot.rs` chooses k = 0 to 64), still ends where the stack window's region begins
        assert_eq!(
            DIRECT_BASE + (64 << 30) + DIRECT_MAP_PHYS_LIMIT,
            KSTACK_REGION_BASE
        );
        assert_eq!(slot(KSTACK_REGION_BASE), 384);
        assert_eq!((KSTACK_REGION_BASE as i64) >> 38, -1);
        // the region ends where the self-test region begins, whole top-level slots
        assert_eq!(KSTACK_REGION_BASE + KSTACK_REGION_SIZE, LAZY_TEST_BASE);
        assert_eq!(KSTACK_REGION_SIZE % (1 << 30), 0);
        assert!(KSTACK_SLOT_BYTES.is_power_of_two() && KSTACK_BYTES * 2 == KSTACK_SLOT_BYTES);
    }

    #[test]
    fn finisher_values_match_the_device_documentation() {
        assert_eq!(finisher::PASS, 0x5555);
        assert_eq!(finisher::fail(1), 0x0001_3333);
        assert_eq!(finisher::fail(0xffff), 0xffff_3333);
    }
}

#[cfg(test)]
mod syscall_table_tests {
    use super::syscall::*;
    #[test]
    fn table_is_complete_and_unique() {
        for (i, &(name, n)) in TABLE.iter().enumerate() {
            assert!(n < LIMIT, "{name} = {n} is not below LIMIT");
            assert!(
                TABLE[..i].iter().all(|&(_, m)| m != n),
                "number {n} used twice"
            );
        }
        assert!(TABLE.contains(&("DEBUG_WRITE", DEBUG_WRITE)));
        assert!(TABLE.len() >= 80);
        // `clock_get` and `port_wait` are library functions with no kernel number (OD158 (3), T313), and the three root calls are gone (AC1)
        for gone in [
            "CLOCK_GET",
            "PORT_WAIT",
            "JOB_ROOT",
            "RESOURCE_ROOT",
            "DEBUG_ROOT",
        ] {
            assert!(
                TABLE.iter().all(|&(c, _)| c != gone),
                "{gone} is in the table"
            );
        }
    }
}

#[cfg(test)]
mod name_tests {
    use super::info::NameInfo;
    use super::name::*;

    #[test]
    fn a_name_is_at_most_32_bytes_of_utf8_with_no_control_character() {
        assert!(is_valid(b""));
        assert!(is_valid(b"netd/rx"));
        assert!(is_valid("p\u{e9}p\u{e9} \u{1f600}".as_bytes()));
        assert!(is_valid(&[b'a'; MAX_BYTES]));
        assert!(!is_valid(&[b'a'; MAX_BYTES + 1]));
        for bad in [
            &b"a\nb"[..],
            b"a\0b",
            b"\x1b[31m",
            b"a\x7fb",
            b"\xff\xfe",
            "a\u{85}b".as_bytes(),
            "a\u{2028}b".as_bytes(),
            "a\u{202e}b".as_bytes(),
            "a\u{61c}b".as_bytes(),
            "a\u{200b}b".as_bytes(),
        ] {
            assert!(!is_valid(bad), "{bad:?}");
        }
        // (a multi-byte character cut at the limit is not UTF-8)
        let mut cut = [b'a'; MAX_BYTES];
        cut[MAX_BYTES - 1] = 0xc3;
        assert!(!is_valid(&cut));
    }

    #[test]
    fn the_name_record_round_trips() {
        for n in [&b""[..], b"x", b"timer/rx", &[b'z'; MAX_BYTES]] {
            let r = NameInfo::new(n);
            assert_eq!(r.as_bytes(), n);
            assert_eq!(NameInfo::from_bytes(&r.to_bytes()).as_bytes(), n);
        }
        // (a length word past 32 in a record is clamped, never indexed)
        let mut b = [0u8; NameInfo::BYTES];
        b[..8].copy_from_slice(&1000u64.to_le_bytes());
        assert_eq!(NameInfo::from_bytes(&b).as_bytes().len(), MAX_BYTES);
    }

    #[test]
    fn only_object_set_name_takes_a_name() {
        assert_eq!(NAME_ARGUMENT, &["OBJECT_SET_NAME"]);
        assert!(super::syscall::TABLE
            .iter()
            .any(|&(n, _)| n == "OBJECT_SET_NAME"));
    }
}
