//! The data page (read-only for programs, written by the kernel): ten little-endian `u64` words at the start of the library's second segment.

/// The page's size.
pub const SIZE: usize = 4096;

/// Word 0: the ABI major version (`ABI`): the layout of this page and the meaning of every call. A program runs only on the same major (P10).
pub const ABI_VERSION: usize = 0;
/// Word 1: `ns = (ticks * mult) >> shift` for the `time` counter.
pub const TIME_MULT: usize = 1;
/// Word 2: the shift of the line above.
pub const TIME_SHIFT: usize = 2;
/// Word 3: the page size.
pub const PAGE_SIZE: usize = 3;
/// Word 4: the cache-block size of `cbo.clean/flush/inval`.
pub const CBOM_BLOCK: usize = 4;
/// Word 5: the cache-block size of `cbo.zero`.
pub const CBOZ_BLOCK: usize = 5;
/// Word 6: the harts that are online (changes as harts go offline and return).
pub const HARTS_ONLINE: usize = 6;
/// Word 7: flags (none yet).
pub const FLAGS: usize = 7;
/// Word 8: the `time` counter's value at the clock's zero (boot): `clock_get` is `((time - TIME_BASE) * TIME_MULT) >> TIME_SHIFT`.
pub const TIME_BASE: usize = 8;
/// Word 9: the ABI minor version (`ABI_MINOR`): additions since the major; a program runs on a kernel whose minor is at least its own (P10, AC1b).
pub const ABI_MINOR_WORD: usize = 9;
/// How many words are defined.
pub const WORDS: usize = 10;

/// The major version the kernel writes in word 0 (AB9 gave the numbering its rules; AC1b made the number a major and a minor, `abi::version`, the one source of both): 2 since the limits record of `job_create` and `job_set_limits` gained
/// its kernel-bytes word (OD213 (8), T254); 3 since `process_map` takes REPLACE and `process_map` and `process_protect` take no permissions (a guard
/// page) (T306); 4 since `vmo_commit` of an ordinary VMO takes a handle with WRITE and no COMMIT (OD213 (6), T307); 5 since `process_clone_handles` and the `WRITABLE` flag of `vmo_create_child` (OD235 (2), (5), T315); 6 since the RESIZE right: `vmo_set_size` and `vmo_decommit` need it, and a VMO with children may grow (OD241, T326); 7 since `process_start`'s `NO_BOOTSTRAP` feature bit (OD238); 8 since the limits record's large-pages word and `vmo_create`'s `LARGE` flag (OD235 (6), T318); 9 since `memory_pressure_create` and the pressure object's signals (OD236 (4), T320); 10 since `resource_swap`, `job_set_nonpaged` and the JOB topic's NONPAGED (OD253, T323); 11 since `swap_attach` and `swap_done` (OD254, T324); 12 since the root job, resource and debug handles arrive in the startup message and `job_root`, `resource_root`, `debug_root` and the two library stubs are gone (AC1); 13 since the data page has a minor word, `sys_abi_version` returns it in `a2`, and every program carries its version pair in an ELF note, which the loaders check (AC1b); 14 since the rights are two ranges, generic and per kind (AC2); 15 since the records are versioned `(ptr, size)` records (AC3); 16 since every creating call names the job it charges and a job has a creation-policy mask (AC4); 17 since `object_get_info` replaced `object_info`, `vmo_get_size`, `process_info`, `thread_info`, `job_info` and `thread_get_sched` (AC5); 18 since the status RETRY (-16) took SHOULD_WAIT's "try again" meanings and the calls bounded their work (KW1: `process_clone_handles`, `vmo_create_physical` and the pager range calls gained limits and `port_bind` checks the system-wide budget, AC6 and AC7). 19 since a channel's WRITABLE means room for a message of the largest size, `port_queue` and the user packets, and the 48-byte `port_wait_many` record with its `record_size` argument (OF3, OD269). 20 since the futex calls take a flags word (`futex_flags::SHARED`, `BITSET`: a bit not defined is INVALID_ARGS, which was ignored), `futex_requeue` and shared PI futexes (OF4, OD270). 27 since no call answers RETRY and the status -16 is deleted, never reused (OD419, NR9; 18's note above is history).
pub const ABI: u64 = abi::version::MAJOR as u64;
/// The minor version the kernel writes in word 9 (`abi::version::MINOR`).
pub const ABI_MINOR: u64 = abi::version::MINOR as u64;

/// What the kernel puts in the page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Page {
    /// The ABI major.
    pub abi_version: u64,
    /// The ABI minor.
    pub abi_minor: u64,
    pub time_mult: u64,
    pub time_shift: u64,
    pub page_size: u64,
    pub cbom_block: u64,
    pub cboz_block: u64,
    pub harts_online: u64,
    pub flags: u64,
    pub time_base: u64,
}

impl Page {
    /// The page's first `WORDS * 8` bytes (the rest is zero).
    pub fn to_bytes(&self) -> [u8; WORDS * 8] {
        let words = [
            self.abi_version,
            self.time_mult,
            self.time_shift,
            self.page_size,
            self.cbom_block,
            self.cboz_block,
            self.harts_online,
            self.flags,
            self.time_base,
            self.abi_minor,
        ];
        let mut out = [0u8; WORDS * 8];
        for (i, w) in words.iter().enumerate() {
            out[i * 8..i * 8 + 8].copy_from_slice(&w.to_le_bytes());
        }
        out
    }

    /// The inverse of [`Page::to_bytes`].
    pub fn from_bytes(b: &[u8]) -> Option<Page> {
        let w = |i: usize| -> Option<u64> {
            let s = b.get(i * 8..i * 8 + 8)?;
            Some(u64::from_le_bytes(s.try_into().ok()?))
        };
        Some(Page {
            abi_version: w(ABI_VERSION)?,
            time_mult: w(TIME_MULT)?,
            time_shift: w(TIME_SHIFT)?,
            page_size: w(PAGE_SIZE)?,
            cbom_block: w(CBOM_BLOCK)?,
            cboz_block: w(CBOZ_BLOCK)?,
            harts_online: w(HARTS_ONLINE)?,
            flags: w(FLAGS)?,
            time_base: w(TIME_BASE)?,
            abi_minor: w(ABI_MINOR_WORD)?,
        })
    }
}
