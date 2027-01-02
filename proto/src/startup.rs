//! The startup message ("process args", S4-SPEC section 5): exactly one message on the
//! bootstrap channel. The handles travel in the message's handle array; this module only
//! encodes and decodes the bytes and checks the indices against the handle count.

//!
//! Version 2 (LLIM3, OD408): no count limits. The message is a **head** (counts, namespace entries, roles: always inline) and the
//! **strings** (the arguments, then the environment, each a `u32` length and its bytes), which follow the head inline while they are
//! at most [`INLINE_STRINGS`] bytes and otherwise travel in a VMO named by `strings_handle` (a handle of the message, counted as named).

use crate::{rd_u32, Enc};
use falloc::{FVec, NoMemory};

pub const MAGIC: u32 = 0x5354_4152;
pub const VERSION: u32 = 2;
/// The most bytes of an inline startup message: what a channel message carries less the launcher request's header (`launch::HEADER`), so that
/// the message fits the request that carries it.
pub const MAX_BYTES: usize = abi::limits::MAX_MSG_BYTES - crate::launch::HEADER;
/// The most handles a startup message names: what a channel message carries less the launch request's image VMO (252 beside the image; Linux's
/// `SCM_MAX_FD` is 253).
pub const MAX_HANDLES: usize = abi::limits::MAX_MSG_HANDLES - 1;
/// Bytes of a startup head before the namespace entries: magic, version, argc, envc, nsc, nroles, strings_len, strings_handle.
pub const HEAD_FIXED: usize = 32;
/// Linux's `ARG_MAX` for a program started with the default stack limit (RLIMIT_STACK / 4 of 8 MiB), counted as `execve` counts it: over the
/// program path, every argument and every environment string, `len + 1`, plus 8 bytes for each argument and environment pointer
/// ([`arg_size`]). Enforced where a program asks for another to be started; the decoder bounds only [`BLOCK_MAX`].
pub const ARG_MAX: usize = 2 * 1024 * 1024;
/// Linux's `MAX_ARG_STRLEN` (`32 * PAGE_SIZE`): a string and its NUL fit in this many bytes (131,071 bytes pass, 131,072 is E2BIG).
pub const ARG_STRLEN_MAX: usize = 131_072;
/// The most bytes of strings that travel inline; more go in a VMO. Every message the kernel, `init` and the supervisors build is inline.
pub const INLINE_STRINGS: usize = 32 * 1024;
/// The wire bound on what a reader copies out of the strings VMO: ARG_MAX plus what the shell adds (its own environment, with room).
pub const BLOCK_MAX: usize = 4 * 1024 * 1024;
/// `strings_handle` when the strings follow the head inline.
pub const NO_BLOCK: u32 = u32::MAX;
/// The longest namespace prefix (`PATH_MAX`).
pub const MAX_PREFIX: usize = 4096;

/// What one argument or environment string costs against [`ARG_MAX`]: its bytes, the NUL and the 8-byte pointer.
pub const fn arg_cost(len: usize) -> usize {
    len + 1 + 8
}

/// The size of a program's arguments by Linux's rule: `prog` (the path's length: its bytes and NUL, no pointer) plus [`arg_cost`] of each of
/// `strings` (the arguments and the environment). Saturates.
pub fn arg_size<'a>(prog: usize, strings: impl IntoIterator<Item = &'a [u8]>) -> usize {
    strings.into_iter().fold(prog.saturating_add(1), |n, s| {
        n.saturating_add(arg_cost(s.len()))
    })
}

/// What a handle is for. No role names a standard stream: a program's descriptors 0, 1 and 2 are records of the bundle ([`Role::Descriptors`]; S4-SPEC,
/// amendment 2026-12-30 (sixth)). The numbers 1, 2 and 17, which did, are not used again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum Role {
    ServiceFs = 3,
    ServiceLaunch = 4,
    ServiceConsole = 5,
    BootImage = 6,
    Serial = 7,
    ServiceInit = 8,
    /// The console server's end of the shell's terminal socket.
    Tty = 9,
    /// A job handle: for the launcher, the job it makes each program's job under; for `init` and the test harness's programs, the root job, which the
    /// kernel sends in their startup message (AC1: no call returns it).
    Job = 10,
    /// A block driver's device memory (IOMMU10): a VMO over the PCI BAR that holds the function's virtio structures (never its MSI-X
    /// table where the table has a BAR of its own). The layout inside it travels as the driver's second argument
    /// (`proto::devmgr::encode_claim_arg`).
    BlkMmio = 11,
    /// A block driver's data buffer: a DMA VMO with the DMA right (`vmo_create_dma_in`, charged to the driver's job), which the
    /// driver maps into its device's domain itself. (13, the old wired interrupt of the virtio-mmio disk, is retired: a PCI disk's
    /// interrupts are `DeviceIrqConfig` and `DeviceIrqQueue0`.)
    BlkDma = 12,
    /// The channel a block driver serves the block protocol on.
    ServiceBlk = 14,
    /// The root resource (the device manager's authority); `init` and the test harness's programs get it from the kernel in their startup message (AC1).
    Resource = 15,
    /// The channel the device manager serves (`proto::devmgr`).
    ServiceDevmgr = 16,
    /// The channel the service registry serves (`proto::file` as a directory, slice SD).
    ServiceRegistry = 18,
    /// The network driver's device memory (IOMMU11): a VMO over the PCI BAR that holds the `virtio-net-pci` function's virtio
    /// structures, like `BlkMmio`; the layout travels as the driver's second argument (`proto::devmgr::encode_claim_arg`).
    NetMmio = 19,
    /// The network driver's DMA memory, each with the DMA right, which it maps **into its device's domain** (`DeviceDomain`), never
    /// into its own address space but for the queue memory (IOMMU11; NET-SPEC amendment 2026-11-25): the receive pool (READ and
    /// WRITE: read-write for the device), the transmit pool (READ, **no WRITE**: it can only be mapped read-only for the device) and
    /// the virtqueue pages (read-write, and MAP). (23, the old wired interrupt of the virtio-mmio network device, is retired: the
    /// network function's interrupts are `DeviceIrqConfig`, `DeviceIrqQueue0` (receive) and `DeviceIrqQueue1` (transmit).)
    NetRxDma = 20,
    NetTxDma = 21,
    NetQueueDma = 22,
    /// The shared ring VMO (control header and the four rings) of the driver/stack data path.
    NetRing = 24,
    /// (25 and 26, the two doorbell events of the driver/stack data path, are retired: the doorbell is a user bit of `NetCtl`, SKT9.)
    /// The control channel between the driver and the stack (READY, ATTACH, DETACH).
    NetCtl = 27,
    /// The stack's views of the pools: no DMA right (the stack never learns a physical address); the receive pool is read-only.
    NetRxPool = 28,
    NetTxPool = 29,
    /// The one-page configuration blob `netsup` holds across restarts (NET-SPEC 8.4).
    NetConfigBlob = 30,
    /// The block channel a filesystem server stores its volume on (FS-SPEC section 5): the protocol of `proto::blk`.
    BlockDevice = 31,
    /// A listener channel a volume server (`fsd`) serves: the registry forwards each open of a published volume name to it,
    /// and each forwarded endpoint becomes a connection to the volume's root.
    ServiceListener = 32,
    /// A second listener (the same volume under another name).
    ServiceListenerAlt = 33,
    /// A writable connection to the directory the shell makes each program's private `/tmp` in (UV2).
    TmpDir = 34,
    /// A connection to the `/dev` server's root (UV2).
    DevDir = 35,
    /// A channel a volume server writes one byte to once it has mounted its volume and is ready to serve (`volmgr` publishes
    /// the volume's names only then; a server that exits first closes it). `clockd` is instead called on it: it answers after its first reading of the
    /// clock device, and `sessiond` starts the shell only then.
    Ready = 36,
    /// The channel `authd` serves (UV5a): one request, one reply, in text.
    ServiceAuth = 37,
    /// A connection to `procd`'s root, the shell's `/proc` (UV6).
    ProcDir = 39,
    /// The channel a terminal backend provider uses to attach, detach and hang up (UV7): `proto::console::term`.
    ServiceTerm = 40,
    /// The channel a program asks the shell on to start another program (UV8, OD118): `proto::spawn`. Present only when the
    /// starter granted it; a child's own grant is never wider than its parent's.
    ServiceSpawn = 41,
    /// A debug resource (HD4): the authority to write to the kernel's console and read its counters. Given only to the programs that need it (the
    /// kernel sends one to `init` and the test harness's programs, AC1; no call makes one); a program without one cannot print through `debug_write` or
    /// forge a `##TEST` line.
    Debug = 43,
    /// A device driver's interrupt handles (IOMMU9; `proto::devmgr::PciClaim::irqs`): the configuration-change interrupt, and the
    /// interrupt of queue `n` (`DeviceIrqQueue(n)`, up to [`MAX_DEVICE_IRQ_QUEUES`] queues: MSI-X's table less the configuration entry). The role says what the handle is for
    /// and so which MSI-X entry the driver maps the event to (`proto::devmgr::irq_entry`: 0 for the configuration change, `n + 1`
    /// for queue `n`).
    DeviceIrqConfig = 44,
    /// The interrupt of queue `n` (`n` below [`MAX_DEVICE_IRQ_QUEUES`]); its number on the wire is [`DEVICE_IRQ_QUEUE_BASE`] + `n`, which is
    /// not this variant's discriminant (see [`Role::to_u32`]).
    DeviceIrqQueue(u16),
    /// A device driver's handle to its device's domain (IOMMU10; IOMMU-SPEC 9 step 5): IO_MAP and IO_UNMAP only (and TRANSFER), so the
    /// driver maps its buffers itself and learns their I/O addresses from the call, and can neither destroy the domain, grant a vector
    /// nor read its faults.
    DeviceDomain = 53,
    /// A block driver's queue memory: the DMA VMO its virtqueue lives in (one page, the DMA right), mapped by the driver like `BlkDma`.
    BlkQueueDma = 54,
    /// A connection to the memory filesystem's root with every right, in an account of its own (T293, OD191): what the shell mints
    /// each program's account from. On `memfsd` every node but `/tmp` is read-only whatever the connection's rights, so it lets
    /// the holder do no more than the shell's own connections do; it is the source from which the shell derives the program's
    /// connections to that server, so that all of them are in one account.
    FsRoot = 55,
    /// A connection to `memd` (T322, `proto::memd`): a client's end (a pager that takes trim notices, a reader of the scope's memory figures).
    ServiceMemd = 56,
    /// `memd`'s end of the control channel `init` holds the other end of: the only channel that may mark a job `oom: kill`.
    MemdControl = 57,
    /// The attach channel between the session manager and `memd` (both ends hold this role): the manager opens each session's scope on it.
    MemdAttach = 58,
    /// The job the program runs in, INSPECT only: for reading its limits (the stack's memory budget is derived from the room its job has).
    OwnJob = 59,
    /// A second client's channel to the launcher (AVR4): the launcher serves every connection it is given, each with one start at a time. The session gives it
    /// one (the shell's, `ServiceLaunch`); the suite gives it two, to show that a start waiting on a client's pager stalls that client's connection and no other.
    ServiceLaunchSecond = 60,
    /// The descriptor bundle (DSC2, OD428; S4-SPEC, the amendment of 2026-12-20 (second)): a channel end whose queue holds the records and handles of the open
    /// descriptions a C program passes to the program it starts (`fdbundle`). The shell and the launcher pass it on unread; the C library reads it to its end
    /// before `main`. Present only when the starter sent one.
    Descriptors = 64,
    /// A process's own connection to the process server (SGN6, `proto::pid`): the server knows the process by it.
    Process = 65,
    /// A connection to the process server that is no process's: the launcher binds programs on it, `procd` reads through it.
    ServicePid = 66,
    /// SGN5: a read-only view of `clockd`'s clock page (`clockmodel::page`); `clockd`'s own, writable.
    Clock = 67,
    /// SGN5, CLK1: the clock object `clockd` sets (`clock_set`); its `STEPPED` signal says the clock jumped, and a wall-clock timer is armed on it.
    /// `clockd` alone gets SET.
    ClockStep = 68,
    /// A `Process` connection of a program that an `exec` started (SGN9): `rt::startup` makes the `HELLO` on it, which is answered when
    /// the exec is committed, before anything else is done with the program, and then knows it as [`Role::Process`].
    ProcessExec = 69,
    /// The console server's end of its terminal's channel to the process server (SGN10, `proto::pid::ttysig`): it may set the
    /// signal bits there and nothing else.
    Terminal = 70,
    /// DL1: **the program itself**, for its interpreter (`libos.so`) to load: a File with EXECUTE, or a VMO, holding the program from its first byte. The
    /// starter gives it to a program that has a `PT_INTERP`, and no asker may name it (`svc::aload`).
    ProgramImage = 71,
    /// DL1: a channel of the loader service ([`crate::ldsvc`]), which the program's libraries are asked of. The starter chooses it; a program without one
    /// loads nothing beyond its interpreter.
    LoaderService = 72,
}

/// The queues a driver's startup message can name an interrupt for: MSI-X's 2048 table entries less the configuration entry (hardware,
/// IOL4; the roles were 8 before).
pub const MAX_DEVICE_IRQ_QUEUES: u16 = 2047;
/// The wire number of `DeviceIrqQueue(0)`: queue `n` is `DEVICE_IRQ_QUEUE_BASE + n`, for `n` below [`MAX_DEVICE_IRQ_QUEUES`].
pub const DEVICE_IRQ_QUEUE_BASE: u32 = 0x1000;

impl Role {
    /// The role of the interrupt that means `what` (`proto::devmgr::IRQ_CONFIG` or a queue's index), or `None` past
    /// [`MAX_DEVICE_IRQ_QUEUES`].
    pub fn device_irq(what: u16) -> Option<Role> {
        if what == crate::devmgr::IRQ_CONFIG {
            return Some(Role::DeviceIrqConfig);
        }
        (what < MAX_DEVICE_IRQ_QUEUES).then_some(Role::DeviceIrqQueue(what))
    }

    /// What an interrupt role is for (`proto::devmgr::IRQ_CONFIG` or a queue's index), or `None` for any other role.
    pub fn device_irq_what(self) -> Option<u16> {
        match self {
            Role::DeviceIrqConfig => Some(crate::devmgr::IRQ_CONFIG),
            Role::DeviceIrqQueue(n) if n < MAX_DEVICE_IRQ_QUEUES => Some(n),
            _ => None,
        }
    }
}

impl Role {
    /// The role's number on the wire.
    pub fn to_u32(self) -> u32 {
        match self {
            Role::ServiceFs => 3,
            Role::ServiceLaunch => 4,
            Role::ServiceConsole => 5,
            Role::BootImage => 6,
            Role::Serial => 7,
            Role::ServiceInit => 8,
            Role::Tty => 9,
            Role::Job => 10,
            Role::BlkMmio => 11,
            Role::BlkDma => 12,
            Role::ServiceBlk => 14,
            Role::Resource => 15,
            Role::ServiceDevmgr => 16,
            Role::ServiceRegistry => 18,
            Role::NetMmio => 19,
            Role::NetRxDma => 20,
            Role::NetTxDma => 21,
            Role::NetQueueDma => 22,
            Role::NetRing => 24,
            Role::NetCtl => 27,
            Role::NetRxPool => 28,
            Role::NetTxPool => 29,
            Role::NetConfigBlob => 30,
            Role::BlockDevice => 31,
            Role::ServiceListener => 32,
            Role::ServiceListenerAlt => 33,
            Role::TmpDir => 34,
            Role::DevDir => 35,
            Role::Ready => 36,
            Role::ServiceAuth => 37,
            Role::ProcDir => 39,
            Role::ServiceTerm => 40,
            Role::ServiceSpawn => 41,
            Role::Debug => 43,
            Role::DeviceIrqConfig => 44,
            Role::DeviceDomain => 53,
            Role::BlkQueueDma => 54,
            Role::FsRoot => 55,
            Role::ServiceMemd => 56,
            Role::MemdControl => 57,
            Role::MemdAttach => 58,
            Role::OwnJob => 59,
            Role::ServiceLaunchSecond => 60,
            Role::Descriptors => 64,
            Role::Process => 65,
            Role::ServicePid => 66,
            Role::Clock => 67,
            Role::ClockStep => 68,
            Role::ProcessExec => 69,
            Role::Terminal => 70,
            Role::ProgramImage => 71,
            Role::LoaderService => 72,
            Role::DeviceIrqQueue(n) => DEVICE_IRQ_QUEUE_BASE + u32::from(n),
        }
    }
}

impl Role {
    pub fn from_u32(v: u32) -> Option<Role> {
        Some(match v {
            v if (DEVICE_IRQ_QUEUE_BASE
                ..DEVICE_IRQ_QUEUE_BASE + u32::from(MAX_DEVICE_IRQ_QUEUES))
                .contains(&v) =>
            {
                Role::DeviceIrqQueue((v - DEVICE_IRQ_QUEUE_BASE) as u16)
            }
            3 => Role::ServiceFs,
            4 => Role::ServiceLaunch,
            5 => Role::ServiceConsole,
            6 => Role::BootImage,
            7 => Role::Serial,
            8 => Role::ServiceInit,
            9 => Role::Tty,
            10 => Role::Job,
            11 => Role::BlkMmio,
            12 => Role::BlkDma,
            14 => Role::ServiceBlk,
            15 => Role::Resource,
            16 => Role::ServiceDevmgr,
            18 => Role::ServiceRegistry,
            19 => Role::NetMmio,
            20 => Role::NetRxDma,
            21 => Role::NetTxDma,
            22 => Role::NetQueueDma,
            24 => Role::NetRing,
            27 => Role::NetCtl,
            28 => Role::NetRxPool,
            29 => Role::NetTxPool,
            30 => Role::NetConfigBlob,
            31 => Role::BlockDevice,
            32 => Role::ServiceListener,
            33 => Role::ServiceListenerAlt,
            34 => Role::TmpDir,
            35 => Role::DevDir,
            36 => Role::Ready,
            37 => Role::ServiceAuth,
            39 => Role::ProcDir,
            40 => Role::ServiceTerm,
            41 => Role::ServiceSpawn,
            43 => Role::Debug,
            44 => Role::DeviceIrqConfig,
            53 => Role::DeviceDomain,
            54 => Role::BlkQueueDma,
            55 => Role::FsRoot,
            56 => Role::ServiceMemd,
            57 => Role::MemdControl,
            58 => Role::MemdAttach,
            59 => Role::OwnJob,
            60 => Role::ServiceLaunchSecond,
            64 => Role::Descriptors,
            65 => Role::Process,
            66 => Role::ServicePid,
            67 => Role::Clock,
            68 => Role::ClockStep,
            69 => Role::ProcessExec,
            70 => Role::Terminal,
            71 => Role::ProgramImage,
            72 => Role::LoaderService,
            _ => return None,
        })
    }
}

/// Is `prefix` a namespace prefix? `"/"` (the root), or an absolute path of
/// components of printable ASCII (no `/` inside, no `..` or `.`), such as `"/svc"` (slice SD: service
/// connections are named entries, not roles). No trailing slash, no empty component. At most [`MAX_PREFIX`] bytes. **`"."` is no prefix** (OT7): the working
/// directory is not a namespace entry but a record of the descriptor bundle (`fdbundle`), so the encoder and the decoder both refuse it.
pub fn valid_prefix(prefix: &[u8]) -> bool {
    if prefix == b"/" {
        return true;
    }
    if prefix.len() > MAX_PREFIX || prefix.first() != Some(&b'/') {
        return false;
    }
    prefix[1..].split(|&b| b == b'/').all(|c| {
        !c.is_empty() && c != b"." && c != b".." && c.iter().all(|&b| (0x21..0x7f).contains(&b))
    })
}

/// A decoded startup message. Handle indices index the message's handle array. Every part is a fallible vector: a message is built with
/// the `push_*` methods (each reserves, and answers `NoMemory`), or in one go with [`Startup::of`].
#[derive(Debug, PartialEq, Eq, Default)]
// (`repr(C)`: it crosses from `libos.so` to a dynamic program of the system set inside `rt::startup::Env`, DL8)
#[repr(C)]
pub struct Startup {
    pub args: FVec<FVec<u8>>,
    pub env: FVec<FVec<u8>>,
    /// (prefix, handle index): `"/"` the root, or an absolute prefix ([`valid_prefix`]).
    pub namespace: FVec<(FVec<u8>, u32)>,
    pub roles: FVec<(Role, u32)>,
}

impl Startup {
    /// A message with these arguments and roles (no environment, no namespace), or `NoMemory`.
    pub fn of(args: &[&[u8]], roles: &[(Role, u32)]) -> Result<Startup, NoMemory> {
        let mut s = Startup::default();
        for a in args {
            s.push_arg(a)?;
        }
        s.roles.try_extend_from_slice(roles)?;
        Ok(s)
    }

    /// A message with these arguments, environment strings, namespace entries and roles, or `NoMemory`.
    pub fn with(
        args: &[&[u8]],
        env: &[&[u8]],
        namespace: &[(&[u8], u32)],
        roles: &[(Role, u32)],
    ) -> Result<Startup, NoMemory> {
        let mut s = Startup::of(args, roles)?;
        for e in env {
            s.push_env(e)?;
        }
        for (p, i) in namespace {
            s.push_namespace(p, *i)?;
        }
        Ok(s)
    }

    /// Add an argument (a copy of `a`).
    pub fn push_arg(&mut self, a: &[u8]) -> Result<(), NoMemory> {
        let v = FVec::try_from_slice(a)?;
        self.args.try_push(v)
    }

    /// Add an environment string (a copy of `e`).
    pub fn push_env(&mut self, e: &[u8]) -> Result<(), NoMemory> {
        let v = FVec::try_from_slice(e)?;
        self.env.try_push(v)
    }

    /// Add an environment string `name=value`.
    pub fn push_var(&mut self, name: &[u8], value: &[u8]) -> Result<(), NoMemory> {
        let mut v = FVec::try_with_capacity(name.len() + 1 + value.len())?;
        v.try_extend_from_slice(name)?;
        v.try_push(b'=')?;
        v.try_extend_from_slice(value)?;
        self.env.try_push(v)
    }

    /// Add a namespace entry: `prefix` names the handle at `index`.
    pub fn push_namespace(&mut self, prefix: &[u8], index: u32) -> Result<(), NoMemory> {
        let v = FVec::try_from_slice(prefix)?;
        self.namespace.try_push((v, index))
    }

    /// Add a role.
    pub fn push_role(&mut self, role: Role, index: u32) -> Result<(), NoMemory> {
        self.roles.try_push((role, index))
    }

    /// A copy, or `NoMemory`.
    pub fn try_clone(&self) -> Result<Startup, NoMemory> {
        Ok(Startup {
            args: try_clone_strings(&self.args)?,
            env: try_clone_strings(&self.env)?,
            namespace: try_clone_prefixes(&self.namespace)?,
            roles: self.roles.try_clone()?,
        })
    }
}

fn try_clone_strings(v: &FVec<FVec<u8>>) -> Result<FVec<FVec<u8>>, NoMemory> {
    let mut out = FVec::try_with_capacity(v.len())?;
    for s in v {
        out.try_push(s.try_clone()?)?;
    }
    Ok(out)
}

fn try_clone_prefixes(v: &FVec<(FVec<u8>, u32)>) -> Result<FVec<(FVec<u8>, u32)>, NoMemory> {
    let mut out = FVec::try_with_capacity(v.len())?;
    for (p, i) in v {
        out.try_push((p.try_clone()?, *i))?;
    }
    Ok(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartupError {
    /// A message over [`MAX_BYTES`], more than [`MAX_HANDLES`] handles, or strings over [`BLOCK_MAX`].
    TooBig,
    BadMagic,
    BadVersion,
    Truncated,
    /// (No longer produced: version 2 has no count limits.)
    TooMany,
    /// A string of [`ARG_STRLEN_MAX`] bytes or more (with its NUL).
    StringTooLong,
    TrailingBytes,
    /// A handle index at or beyond the message's handle count.
    BadIndex,
    /// A handle index used twice.
    DuplicateHandle,
    UnknownRole,
    DuplicateRole,
    /// Encoding: a field exceeds its limit.
    Limit,
    /// A handle that arrived with the message but nothing refers to: unreferenced authority.
    UnreferencedHandle,
    /// A namespace prefix that is not one ([`valid_prefix`]), or one used twice.
    BadNamespace,
    /// A NUL byte in an argument, environment string or prefix.
    NulInString,
    /// The heap refused the room the message needs (nothing was built).
    NoMemory,
    /// [`Startup::decode`] of a message whose strings are in a VMO: use [`Startup::decode_head`] and [`Head::with_strings`].
    BlockMissing,
}

impl From<NoMemory> for StartupError {
    fn from(_: NoMemory) -> StartupError {
        StartupError::NoMemory
    }
}

/// An encoded startup message: inline, or a head and the strings that go in a VMO (`handle index` in the head: [`Startup::encode_with_handles`]).
#[derive(Debug, PartialEq, Eq)]
pub enum Encoded {
    Inline(FVec<u8>),
    Split { head: FVec<u8>, strings: FVec<u8> },
}

impl Encoded {
    /// The message bytes (the head of a split one).
    pub fn bytes(&self) -> &[u8] {
        match self {
            Encoded::Inline(b) => b,
            Encoded::Split { head, .. } => head,
        }
    }

    /// The inline message; callers that build small fixed messages (the kernel, `init`, the supervisors) use this.
    pub fn inline(self) -> Option<FVec<u8>> {
        match self {
            Encoded::Inline(b) => Some(b),
            Encoded::Split { .. } => None,
        }
    }
}

/// The checked head of a startup message: everything but the strings.
#[derive(Debug, PartialEq, Eq)]
pub struct Head {
    pub argc: usize,
    pub envc: usize,
    /// (prefix, handle index).
    pub namespace: FVec<(FVec<u8>, u32)>,
    pub roles: FVec<(Role, u32)>,
    /// Bytes of strings, inline or in the VMO.
    pub strings_len: usize,
    /// The index of the VMO handle that holds the strings, or `None` when they follow the head inline.
    pub strings_handle: Option<u32>,
    /// Bytes of the head (where the inline strings start).
    pub head_len: usize,
}

impl Head {
    /// A copy, or `NoMemory`.
    pub fn try_clone(&self) -> Result<Head, NoMemory> {
        Ok(Head {
            argc: self.argc,
            envc: self.envc,
            namespace: try_clone_prefixes(&self.namespace)?,
            roles: self.roles.try_clone()?,
            strings_len: self.strings_len,
            strings_handle: self.strings_handle,
            head_len: self.head_len,
        })
    }

    /// The handle index of a role, if present.
    pub fn handle_of(&self, role: Role) -> Option<u32> {
        self.roles.iter().find(|(r, _)| *r == role).map(|(_, i)| *i)
    }

    /// The head as a message of a split startup (its strings in the VMO at `strings_handle`): what `rt::spawn` re-encodes to add a role (HD4).
    /// `None` for a head whose strings are inline (re-encode those with [`Startup::encode`]), or one that no longer fits a message.
    /// `Err(NoMemory)` if the message could not be built.
    pub fn encode_split(&self) -> Result<Option<FVec<u8>>, NoMemory> {
        let Some(h) = self.strings_handle else {
            return Ok(None);
        };
        let fits = head_size(&self.namespace, &self.roles) <= MAX_BYTES
            && self.namespace.len() + self.roles.len() < MAX_HANDLES;
        if !fits {
            return Ok(None);
        }
        let out = write_head(
            self.argc,
            self.envc,
            &self.namespace,
            &self.roles,
            self.strings_len,
            h,
            &[],
        )?;
        Ok(Some(out))
    }

    /// The head and `strings` (what follows the head of an inline message) as one inline message again, for a head that changed (a role added); `None`
    /// when the result would not fit a message or `strings` is not this head's.
    /// `Err(NoMemory)` if the message could not be built.
    pub fn encode_inline(&self, strings: &[u8]) -> Result<Option<FVec<u8>>, NoMemory> {
        if self.strings_handle.is_some() || strings.len() != self.strings_len {
            return Ok(None);
        }
        let fits = head_size(&self.namespace, &self.roles).saturating_add(strings.len())
            <= MAX_BYTES
            && self.namespace.len() + self.roles.len() <= MAX_HANDLES;
        if !fits {
            return Ok(None);
        }
        let out = write_head(
            self.argc,
            self.envc,
            &self.namespace,
            &self.roles,
            self.strings_len,
            NO_BLOCK,
            strings,
        )?;
        Ok(Some(out))
    }

    /// The whole startup, given the strings (`block` is exactly `strings_len` bytes: the inline tail or what was read from the VMO).
    pub fn with_strings(&self, block: &[u8]) -> Result<Startup, StartupError> {
        if block.len() < self.strings_len {
            return Err(StartupError::Truncated);
        }
        if block.len() > self.strings_len {
            return Err(StartupError::TrailingBytes);
        }
        // Each string is at least its 4-byte length, so the counts cannot ask for more than the block holds.
        let total = self
            .argc
            .checked_add(self.envc)
            .ok_or(StartupError::TooBig)?;
        if total.checked_mul(4).is_none_or(|n| n > block.len()) {
            return Err(StartupError::Truncated);
        }
        let mut at = 0;
        let mut s = Startup {
            args: FVec::try_with_capacity(self.argc)?,
            env: FVec::try_with_capacity(self.envc)?,
            namespace: try_clone_prefixes(&self.namespace)?,
            roles: self.roles.try_clone()?,
        };
        for i in 0..total {
            let v = get_str(block, &mut at)?;
            if v.contains(&0) {
                return Err(StartupError::NulInString);
            }
            let v = FVec::try_from_slice(v)?;
            if i < self.argc {
                s.args.try_push(v)?;
            } else {
                s.env.try_push(v)?;
            }
        }
        if at != block.len() {
            return Err(StartupError::TrailingBytes);
        }
        Ok(s)
    }
}

impl Startup {
    /// Everything the decoder checks that does not need the handle count, so that the encoder
    /// produces nothing the decoder would refuse.
    fn validate(&self) -> Result<(), StartupError> {
        for s in self.args.iter().chain(self.env.iter()) {
            if s.contains(&0) {
                return Err(StartupError::NulInString);
            }
            if s.len() >= ARG_STRLEN_MAX {
                return Err(StartupError::StringTooLong);
            }
        }
        let mut prefixes: FVec<&[u8]> = FVec::try_with_capacity(self.namespace.len())?;
        for (prefix, _) in &self.namespace {
            if !valid_prefix(prefix) {
                return Err(StartupError::BadNamespace);
            }
            prefixes.try_push(prefix)?;
        }
        prefixes.sort_unstable();
        if prefixes.windows(2).any(|w| w[0] == w[1]) {
            return Err(StartupError::BadNamespace);
        }
        let mut roles: FVec<u32> = FVec::try_collect(self.roles.iter().map(|(r, _)| r.to_u32()))?;
        roles.sort_unstable();
        if roles.windows(2).any(|w| w[0] == w[1]) {
            return Err(StartupError::DuplicateRole);
        }
        let mut idxs: FVec<u32> = FVec::try_collect(
            self.namespace
                .iter()
                .map(|(_, i)| *i)
                .chain(self.roles.iter().map(|(_, i)| *i)),
        )?;
        idxs.sort_unstable();
        if idxs.windows(2).any(|w| w[0] == w[1]) {
            return Err(StartupError::DuplicateHandle);
        }
        Ok(())
    }

    /// The bytes of the strings block: the arguments, then the environment, each a `u32` length and its bytes.
    fn strings_len(&self) -> usize {
        self.args
            .iter()
            .chain(self.env.iter())
            .map(|s| 4 + s.len())
            .sum()
    }

    /// The strings block, appended to `out` (the room is the caller's).
    fn put_strings(&self, out: &mut Enc<'_>) {
        for s in self.args.iter().chain(self.env.iter()) {
            out.u32(s.len() as u32).bytes(s);
        }
    }

    /// Encode; fails if any limit is exceeded (so an encoder cannot produce what the decoder would refuse). Strings of at most
    /// [`INLINE_STRINGS`] bytes follow the head ([`Encoded::Inline`]); more come back as `Split`, the head naming handle index
    /// `namespace.len() + roles.len()` for the VMO (the next after the handles the message already names).
    pub fn encode(&self) -> Result<Encoded, StartupError> {
        self.encode_with_handles(self.namespace.len() + self.roles.len())
    }

    /// Encode a message that must be inline: the small fixed messages the kernel, `init` and the supervisors build (no program's arguments), which never
    /// need a VMO. `TooBig` if the strings would not follow the head inline.
    pub fn encode_inline(&self) -> Result<FVec<u8>, StartupError> {
        self.encode()?.inline().ok_or(StartupError::TooBig)
    }

    /// [`Startup::encode`] with the strings' VMO, if there is one, at handle index `n`: the caller appends it as handle `n`.
    pub fn encode_with_handles(&self, n: usize) -> Result<Encoded, StartupError> {
        self.validate()?;
        if self.namespace.len() + self.roles.len() > MAX_HANDLES {
            return Err(StartupError::TooBig);
        }
        let strings_len = self.strings_len();
        if strings_len > BLOCK_MAX {
            return Err(StartupError::TooBig);
        }
        if strings_len <= INLINE_STRINGS {
            let head_len = head_size(&self.namespace, &self.roles);
            if head_len + strings_len <= MAX_BYTES {
                // (one reservation for the head and the strings after it)
                let mut out = FVec::try_with_capacity(head_len + strings_len)?;
                let mut w = Enc::new(&mut out, 0)?;
                put_head(
                    &mut w,
                    self.args.len(),
                    self.env.len(),
                    &self.namespace,
                    &self.roles,
                    strings_len,
                    NO_BLOCK,
                );
                self.put_strings(&mut w);
                w.done()?;
                return Ok(Encoded::Inline(out));
            }
        }
        if n >= MAX_HANDLES {
            return Err(StartupError::TooBig);
        }
        if self.namespace.iter().any(|(_, i)| *i as usize == n)
            || self.roles.iter().any(|(_, i)| *i as usize == n)
        {
            return Err(StartupError::DuplicateHandle);
        }
        if head_size(&self.namespace, &self.roles) > MAX_BYTES {
            return Err(StartupError::TooBig);
        }
        let head = write_head(
            self.args.len(),
            self.env.len(),
            &self.namespace,
            &self.roles,
            strings_len,
            n as u32,
            &[],
        )?;
        let mut strings = FVec::try_with_capacity(strings_len)?;
        let mut w = Enc::new(&mut strings, 0)?;
        self.put_strings(&mut w);
        w.done()?;
        Ok(Encoded::Split { head, strings })
    }

    /// Decode the head of a message and validate it against the number of handles that arrived with it. For an inline message `b` is the whole message,
    /// and the strings are `b[head.head_len..]`; for a split one `b` is the head alone.
    pub fn decode_head(b: &[u8], nhandles: usize) -> Result<Head, StartupError> {
        if b.len() > MAX_BYTES || nhandles > MAX_HANDLES {
            return Err(StartupError::TooBig);
        }
        if rd_u32(b, 0).ok_or(StartupError::Truncated)? != MAGIC {
            return Err(StartupError::BadMagic);
        }
        if rd_u32(b, 4).ok_or(StartupError::Truncated)? != VERSION {
            return Err(StartupError::BadVersion);
        }
        let argc = rd_u32(b, 8).ok_or(StartupError::Truncated)? as usize;
        let envc = rd_u32(b, 12).ok_or(StartupError::Truncated)? as usize;
        let nsc = rd_u32(b, 16).ok_or(StartupError::Truncated)? as usize;
        let nroles = rd_u32(b, 20).ok_or(StartupError::Truncated)? as usize;
        let strings_len = rd_u32(b, 24).ok_or(StartupError::Truncated)? as usize;
        let strings_handle = rd_u32(b, 28).ok_or(StartupError::Truncated)?;
        if strings_len > BLOCK_MAX {
            return Err(StartupError::TooBig);
        }
        let mut used: FVec<bool> = FVec::try_with_capacity(nhandles)?;
        used.try_resize(nhandles, false)?;
        let mut claim = |idx: u32| -> Result<u32, StartupError> {
            let i = idx as usize;
            if i >= nhandles {
                return Err(StartupError::BadIndex);
            }
            if core::mem::replace(&mut used[i], true) {
                return Err(StartupError::DuplicateHandle);
            }
            Ok(idx)
        };
        // The strings' VMO is claimed first, so a namespace entry or role that names it again is a duplicate.
        let block = (strings_handle != NO_BLOCK)
            .then(|| claim(strings_handle))
            .transpose()?;
        let mut at = HEAD_FIXED;
        let mut namespace: FVec<(FVec<u8>, u32)> = FVec::new();
        for _ in 0..nsc {
            let n = rd_u32(b, at).ok_or(StartupError::Truncated)? as usize;
            if n > MAX_PREFIX {
                return Err(StartupError::BadNamespace);
            }
            let start = at + 4;
            let end = start.checked_add(n).ok_or(StartupError::Truncated)?;
            let prefix = b.get(start..end).ok_or(StartupError::Truncated)?;
            let idx = rd_u32(b, end).ok_or(StartupError::Truncated)?;
            at = end + 4;
            if !valid_prefix(prefix) || namespace.iter().any(|(p, _)| **p == *prefix) {
                return Err(StartupError::BadNamespace);
            }
            let idx = claim(idx)?;
            namespace.try_push((FVec::try_from_slice(prefix)?, idx))?;
        }
        let mut roles: FVec<(Role, u32)> = FVec::new();
        for _ in 0..nroles {
            let role = rd_u32(b, at).ok_or(StartupError::Truncated)?;
            let idx = rd_u32(b, at + 4).ok_or(StartupError::Truncated)?;
            at += 8;
            let role = Role::from_u32(role).ok_or(StartupError::UnknownRole)?;
            if roles.iter().any(|(r, _)| *r == role) {
                return Err(StartupError::DuplicateRole);
            }
            roles.try_push((role, claim(idx)?))?;
        }
        match block {
            // inline: exactly `strings_len` bytes follow, nothing after
            None => {
                let tail = b.len() - at;
                if tail < strings_len {
                    return Err(StartupError::Truncated);
                }
                if tail > strings_len {
                    return Err(StartupError::TrailingBytes);
                }
            }
            Some(_) => {
                if at != b.len() {
                    return Err(StartupError::TrailingBytes);
                }
            }
        }
        // Every handle that arrived must be named: a handle nobody refers to is authority the
        // parent handed over by mistake.
        if used.iter().any(|u| !u) {
            return Err(StartupError::UnreferencedHandle);
        }
        Ok(Head {
            argc,
            envc,
            namespace,
            roles,
            strings_len,
            strings_handle: block,
            head_len: at,
        })
    }

    /// Decode an inline message and validate it against the number of handles that arrived with it (a split one is `BlockMissing`).
    pub fn decode(b: &[u8], nhandles: usize) -> Result<Startup, StartupError> {
        let head = Startup::decode_head(b, nhandles)?;
        if head.strings_handle.is_some() {
            return Err(StartupError::BlockMissing);
        }
        head.with_strings(&b[head.head_len..])
    }

    /// The handle index of a role, if present.
    pub fn handle_of(&self, role: Role) -> Option<u32> {
        self.roles.iter().find(|(r, _)| *r == role).map(|(_, i)| *i)
    }
}

/// The bytes of a head: the fixed part, each namespace entry (`prefix_len:u32, prefix, index:u32`) and each role (`role:u32, index:u32`).
fn head_size(namespace: &[(FVec<u8>, u32)], roles: &[(Role, u32)]) -> usize {
    let ns: usize = namespace.iter().map(|(p, _)| 8 + p.len()).sum();
    HEAD_FIXED + ns + 8 * roles.len()
}

fn put_head(
    out: &mut Enc<'_>,
    argc: usize,
    envc: usize,
    namespace: &[(FVec<u8>, u32)],
    roles: &[(Role, u32)],
    strings_len: usize,
    strings_handle: u32,
) {
    for v in [
        MAGIC,
        VERSION,
        argc as u32,
        envc as u32,
        namespace.len() as u32,
        roles.len() as u32,
        strings_len as u32,
        strings_handle,
    ] {
        out.u32(v);
    }
    for (prefix, idx) in namespace {
        out.u32(prefix.len() as u32).bytes(prefix).u32(*idx);
    }
    for (role, idx) in roles {
        out.u32(role.to_u32()).u32(*idx);
    }
}

/// A head, then `after` (the inline strings, or nothing), in one reservation.
fn write_head(
    argc: usize,
    envc: usize,
    namespace: &[(FVec<u8>, u32)],
    roles: &[(Role, u32)],
    strings_len: usize,
    strings_handle: u32,
    after: &[u8],
) -> Result<FVec<u8>, NoMemory> {
    let mut out = FVec::new();
    let mut w = Enc::new(&mut out, head_size(namespace, roles) + after.len())?;
    put_head(
        &mut w,
        argc,
        envc,
        namespace,
        roles,
        strings_len,
        strings_handle,
    );
    w.bytes(after);
    w.done()?;
    Ok(out)
}

fn get_str<'a>(b: &'a [u8], at: &mut usize) -> Result<&'a [u8], StartupError> {
    let len = rd_u32(b, *at).ok_or(StartupError::Truncated)? as usize;
    if len >= ARG_STRLEN_MAX {
        return Err(StartupError::StringTooLong);
    }
    let start = *at + 4;
    let end = start.checked_add(len).ok_or(StartupError::Truncated)?;
    let bytes = b.get(start..end).ok_or(StartupError::Truncated)?;
    *at = end;
    Ok(bytes)
}

/// Why a role that a program must have could not be added ([`with_required_role`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoleRefused {
    NoMemory,
    /// The message has no room for one more role and handle.
    NoRoom,
    /// `make` gave no handle.
    NoHandle,
}

/// [`with_role_handle`] for a role the program must not start without (SGN5: the clock's): a refusal where that one gives the message back as it
/// was. A message that does not decode (the program refuses it itself) and one that names the role already are still given back.
pub fn with_required_role(
    startup: &[u8],
    handles: &[u64],
    role: Role,
    make: impl FnOnce() -> Option<u64>,
) -> Result<(FVec<u8>, FVec<u64>), RoleRefused> {
    let mut no_handle = false;
    let (bytes, hs) = with_role_handle(startup, handles, role, || {
        let h = make();
        no_handle = h.is_none();
        h
    })
    .map_err(|_| RoleRefused::NoMemory)?;
    if hs.len() > handles.len() {
        return Ok((bytes, hs));
    }
    if no_handle {
        return Err(RoleRefused::NoHandle);
    }
    match Startup::decode_head(startup, handles.len()) {
        Ok(h) if h.handle_of(role).is_none() => Err(RoleRefused::NoRoom),
        Err(StartupError::NoMemory) => Err(RoleRefused::NoMemory),
        _ => Ok((bytes, hs)),
    }
}

/// A startup message and its handles with one more role added (HD4: the debug resource; moved here from `rt::spawn` so that the builder is host-tested under
/// the failing allocator, FA5): the message and handles as copies **owned by the caller** (room made for all of it first), with `role` naming the handle
/// `make` gave, **if** the message can be extended (a head that decodes, that has no such role and that still fits) **and** `make` gave one; otherwise
/// plain copies of what was given. `make` runs last, once everything else that can be refused has been, so a handle it makes is never left over by a
/// refusal. `NoMemory` if the copies could not be made (nothing is left behind, and `make` has not run).
pub fn with_role_handle(
    startup: &[u8],
    handles: &[u64],
    role: Role,
    make: impl FnOnce() -> Option<u64>,
) -> Result<(FVec<u8>, FVec<u64>), NoMemory> {
    let plain = || {
        Ok((
            FVec::try_from_slice(startup)?,
            FVec::try_from_slice(handles)?,
        ))
    };
    let mut head = match Startup::decode_head(startup, handles.len()) {
        Ok(h) => h,
        Err(StartupError::NoMemory) => return Err(NoMemory),
        Err(_) => return plain(),
    };
    if head.handle_of(role).is_some() {
        return plain();
    }
    // (every refusal first: the room for the handles, the role, the message)
    let mut hs: FVec<u64> = FVec::try_with_capacity(handles.len().saturating_add(1))?;
    hs.try_extend_from_slice(handles)?;
    head.roles
        .try_push((role, u32::try_from(handles.len()).unwrap_or(u32::MAX)))?;
    let bytes = if head.strings_handle.is_some() {
        head.encode_split()?
    } else {
        match startup.get(head.head_len..) {
            Some(strings) => head.encode_inline(strings)?,
            None => None,
        }
    };
    let Some(bytes) = bytes else {
        return plain();
    };
    let Some(h) = make() else {
        return plain();
    };
    // (room was made: this cannot refuse)
    falloc::Reserved::reserved(hs.try_push(h));
    Ok((bytes, hs))
}
