//! The kernel entropy pool (HD1, KERNEL-V1-SPEC 7.1): a ChaCha20 generator with fast key erasure (`rngcore::Drbg`) keyed at boot from the
//! device tree's seeds (`/chosen/rng-seed`, `/chosen/kaslr-seed`), the `seed` CSR on a hart that has Zkr, and the clock. It serves address
//! choices inside the kernel only; programs have `rngd`. Without a seed (none in the tree, no Zkr) the pool still produces bytes from the
//! clock, but `seeded()` is false and the kernel does not randomise (first-fit addresses), says so at boot and in the system data page.
//!
//! **A generator per hart (MLK4, OD315 (7)).** The pool's lock is not on any call's path: each hart has its own generator (`rngcore::hart::HartRng`, in its
//! `PerHart` record), keyed from the pool on its first draw and rekeyed after `rngcore::hart::REKEY_BYTES` of output, so `ENTROPY` is taken once per rekey, inside
//! the census's refill bracket (a rekey is a per-hart refill from the shared pool, exception 1). The pool itself is keyed at boot as before and serves the harts'
//! keys, and `init` (boot) and the self-tests' reads of it.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use rngcore::pool::{self, Inputs};
use rngcore::Drbg;

/// The generator, behind a spinlock of its own class (`Entropy`, after `Heap`): taken for a draw and never held across a call out.
static POOL: klock::Spin<Option<Drbg>, crate::lockcheck::Machine> =
    klock::Spin::new(klock::Class::Entropy, 0, None);
static SEEDED: AtomicBool = AtomicBool::new(false);
/// Test builds only (`aslr=off` on the kernel line, HD2): every placement the kernel makes at random is first-fit instead, so a test can see
/// that the randomisation is what moves an address.
static ASLR_OFF: AtomicBool = AtomicBool::new(false);
/// The first eight bytes the pool produced after it was keyed, for the boot tests (`debug_stat` 107).
static FIRST: AtomicU64 = AtomicU64::new(0);

/// Does the boot hart's `cpu` node list the Zkr extension? Read a hart at a time, nothing kept (T340: the early-boot arena never reuses a free).
fn hart_has_zkr(blob: Option<&[u8]>, hart_id: usize) -> bool {
    let mut zkr = false;
    if let Some(b) = blob {
        let read = kcore::fdt::for_each_cpu(b, |n| {
            use kcore::fdt::Props;
            if n.u32_prop("reg").map(|r| r as usize) == Some(hart_id)
                && kcore::isa::extensions_of(n).iter().any(|e| e == "zkr")
            {
                zkr = true;
            }
        });
        if read.is_err() {
            return false; // (a tree that cannot be read has no harts, as before)
        }
    }
    zkr
}

/// Up to 32 bytes from the `seed` CSR: 16 bits per read that says ES16, retrying while the source is gathering, giving up on a failure or
/// after a bounded number of reads.
fn read_zkr(out: &mut [u8; 32]) -> usize {
    let mut got = 0;
    let mut tries = 0u32;
    while got < out.len() && tries < 100_000 {
        tries = tries.saturating_add(1);
        let v = crate::arch::seed_csr_read();
        match (v >> 30) & 3 {
            0b10 => {
                if let Some(dst) = out.get_mut(got..got.saturating_add(2)) {
                    dst.copy_from_slice(&(v as u16).to_le_bytes());
                }
                got = got.saturating_add(2);
            }
            0b11 => break, // the source has failed
            _ => {}        // still testing or gathering: ask again
        }
    }
    got
}

/// Key the pool (boot hart, after the heap, the trap vector and the clock exist).
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
pub fn init(boot_hart_id: usize) {
    let blob = crate::dtb::dtb_blob();
    let seeds = blob.and_then(kcore::fdt::chosen_seeds).unwrap_or_default();
    let slice = |r: Option<(usize, usize)>| -> &[u8] {
        match (blob, r) {
            (Some(b), Some((o, l))) => b.get(o..o.saturating_add(l)).unwrap_or(&[]),
            _ => &[],
        }
    };
    let mut zkr = [0u8; 32];
    let zkr_len = if hart_has_zkr(blob, boot_hart_id) {
        read_zkr(&mut zkr)
    } else {
        0
    };
    let (key, seeded) = pool::derive_key(&Inputs {
        rng_seed: slice(seeds.rng_seed),
        kaslr_seed: slice(seeds.kaslr_seed),
        zkr: zkr.get(..zkr_len).unwrap_or(&[]),
        time: crate::timer::now(),
    });
    // keyed in place inside the lock (no copy of the generator is left in this frame), then the key and the CSR bytes are wiped
    let mut key = key;
    let mut first = [0u8; 8];
    {
        let mut pool = POOL.lock();
        let d = pool.insert(Drbg::new());
        d.reseed(&key);
        // the first output, for the boot tests (a test build reports it; a release build does not)
        let _ = d.fill(&mut first);
    }
    FIRST.store(u64::from_le_bytes(first), Ordering::Relaxed);
    SEEDED.store(seeded, Ordering::Release);
    if !crate::RELEASE && crate::dtb::boot_arg_value("aslr=").as_deref() == Some("off") {
        ASLR_OFF.store(true, Ordering::Relaxed);
    }
    rngcore::drbg::wipe(&mut key);
    rngcore::drbg::wipe(&mut zkr);
    if seeded {
        if !crate::RELEASE {
            use core::fmt::Write;
            let _ = writeln!(
                crate::console::Console,
                "entropy: seeded (rng-seed {} bytes, kaslr-seed {} bytes, Zkr {zkr_len} bytes); first output {:#018x}",
                seeds.rng_seed.map_or(0, |r| r.1),
                seeds.kaslr_seed.map_or(0, |r| r.1),
                u64::from_le_bytes(first)
            );
        }
    } else {
        use core::fmt::Write;
        let _ = writeln!(
            crate::console::Console,
            "entropy: unseeded (no rng-seed, kaslr-seed or Zkr): the kernel will not randomise addresses"
        );
    }
}

/// Did the pool get a real seed? When false, the kernel chooses addresses first-fit.
pub fn seeded() -> bool {
    SEEDED.load(Ordering::Acquire)
}

/// 32 bytes of the pool's output to rekey a hart's generator with (one take of `ENTROPY`, in the refill column of the census); false if the pool is not keyed yet.
fn pool_key(key: &mut [u8; 32]) -> bool {
    crate::census::refill_begin();
    let ok = POOL.lock().as_mut().is_some_and(|d| d.fill(key));
    crate::census::refill_end();
    ok
}

/// Fill `out` from this hart's generator (at most 64 KiB; false if the pool is not keyed yet or the request is too long). The hart's own cell, with interrupts off.
pub fn fill(out: &mut [u8]) -> bool {
    let was = crate::irq::save_and_disable();
    // SAFETY: this hart's own generator, interrupts off until `restore`, and nothing under `with` re-enters it (the rekey takes the pool's lock, which draws nothing
    // from a hart's generator).
    let ok = unsafe { crate::percpu::this().rng.with(|g| g.fill(out, pool_key)) };
    crate::irq::restore(was);
    ok
}

/// A number below `n` for the placement of a mapping: 0 (the first fit) when the pool is not seeded or `aslr=off` was given.
pub fn placement_below(n: u64) -> u64 {
    if ASLR_OFF.load(Ordering::Relaxed) {
        return 0;
    }
    below(n).unwrap_or(0)
}

/// Is `aslr=off` in force (test builds)?
pub fn aslr_off() -> bool {
    ASLR_OFF.load(Ordering::Relaxed)
}

/// A uniform number below `n` (`None` for 0, or while the pool is not keyed).
pub fn below(n: u64) -> Option<u64> {
    let was = crate::irq::save_and_disable();
    // SAFETY: as in `fill`.
    let r = unsafe {
        crate::percpu::this()
            .rng
            .with(|g| pool::below(|b| g.fill(b, pool_key), n))
    };
    crate::irq::restore(was);
    r
}

/// The first output after keying (test builds only).
pub fn first_output() -> u64 {
    if crate::RELEASE {
        0
    } else {
        FIRST.load(Ordering::Relaxed)
    }
}
