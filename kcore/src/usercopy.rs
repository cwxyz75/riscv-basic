//! Copying between the kernel and user memory (SYSCALLS.md, "Copying from and to user
//! memory"; OD42). Every user pointer is *validated and walked*, never dereferenced:
//! the range must lie in the user half, each page must be mapped (a lazily backed page is
//! committed through the fault path first), user-accessible and permit the access; the
//! bytes then move through the direct map. Anything else is `INVALID_ARGS`, and a call
//! that fails changes no user memory.

use crate::aspace::{Access, AddressSpace, FaultError, Vmos};
use crate::frame::PAGE_SIZE;
use crate::job::Jobs;
use crate::pagetable::PhysMem;
use crate::Mm;
use abi::status::Status;
use abi::user::{BASE, TOP};
use alloc::vec::Vec;

/// The physical address backing `va` for the given access, committing the page if it is
/// lazily backed and not yet mapped.
fn resolve<M: PhysMem>(
    aspace: &mut AddressSpace,
    mem: &mut dyn crate::vmofam::MemAccess<M>,
    va: u64,
    access: Access,
) -> Result<u64, Status> {
    let page = va & !(PAGE_SIZE - 1);
    let mut t = aspace.table().translate(mem.mm(), page);
    // a page mapped read-only under a writable region is shared copy-on-write (MM8): the fault path makes the writer's own copy
    let cow = access == Access::Write && t.is_some_and(|t| !t.perms.write);
    if t.is_none() || cow {
        // (the fault runs under the family of the region's VMO, T305 B; its climb is sliced, VID4: the section ends and opens again inside it)
        aspace
            .handle_fault_mapped_in(mem, page, access)
            .map_err(|e| fault_status(&e))?;
        t = aspace.table().translate(mem.mm(), page);
    }
    let t = t.ok_or(Status::InvalidArgs)?;
    let allowed = t.perms.user
        && match access {
            Access::Read => t.perms.read,
            Access::Write => t.perms.write,
            Access::Exec => t.perms.exec,
        };
    // device memory (an MMIO mapping) is reachable by user code only, never through the
    // kernel's direct map
    if !allowed || !mem.mm().db.is_managed(t.pfn) {
        return Err(Status::InvalidArgs);
    }
    Ok((t.pfn << 12) | (va & (PAGE_SIZE - 1)))
}

/// A caller's way to an address space for a user copy (OSP4 part 2: `AS` comes after the object locks and before the memory locks): the space, its
/// lock taken at the first reach if the holder did not hold it ([`SpaceAt::space`]), and let go after the copy ([`SpaceAt::let_go`]), so the caller's
/// next object take finds it free. An `AddressSpace` itself is a space its caller holds already: on the host it marks the order oracle
/// (`crate::order`), and nothing else.
pub trait SpaceAt {
    /// The space, its lock taken now if it was not held.
    fn space(&mut self) -> &mut AddressSpace;
    /// The copy is done: a lock `space` took is let go.
    fn let_go(&mut self);
}

impl SpaceAt for AddressSpace {
    fn space(&mut self) -> &mut AddressSpace {
        crate::order::check_take(crate::order::After::As);
        crate::order::section_hold(crate::order::After::As);
        self
    }

    fn let_go(&mut self) {
        crate::order::section_clear(crate::order::After::As);
    }
}

/// The status a user copy reports for a fault the walk could not resolve (OD161; SYSCALLS.md, "Copying from and to user memory", whose
/// table `kcore/tests/usercopy_status.rs` checks this against). A bad address is the status the caller would have met touching the memory
/// itself (its own access would fault): INVALID_ARGS. NO_MEMORY is only real exhaustion of the machine, QUOTA only a job at its limit (OD188), the refusal carrier (`crate::refuse`) only for a page a pager owes or a page a walk over its VMO's mappings holds off (T335 C): the need is posted, the kernel waits for it and makes the call again (AC6, NR9), so no call answers it. Every arm is
/// named: a new kind of fault must be given its status here, deliberately.
pub fn fault_status(e: &FaultError) -> Status {
    match e {
        // no region at the address: the caller's own access would fault
        FaultError::NoRegion => Status::InvalidArgs,
        // the region does not allow the access (a write to a read-only mapping, say): the caller's own access would fault
        FaultError::Denied => Status::InvalidArgs,
        // the region's VMO was destroyed and the page never mapped: the caller's own access would fault (a fault with no page to give)
        FaultError::VmoGone => Status::InvalidArgs,
        // the page table refused the mapping for a reason other than memory: the address cannot be mapped, as for the caller's own access
        FaultError::MapFailed(_) => Status::InvalidArgs,
        // (T233) a commit or copy that found no memory is real exhaustion, not the caller's bad address
        FaultError::NoMemory => Status::NoMemory,
        // (OD188) the VMO's job, or one above it, is at its page or kernel-byte limit
        FaultError::Quota => Status::Quota,
        // (MM9) the page is not supplied yet: the kernel asks the pager, waits, and makes the call again
        FaultError::NeedPager(_) => crate::refuse(),
        // (OD192) the page is of a RESERVE VMO and was never committed: the caller's own access would fault
        FaultError::Uncommitted => Status::InvalidArgs,
        // (KLIM4) a grow-down mapping's page could not be committed: the job at its limit, or the machine out of frames (the same statuses as a commit)
        FaultError::StackQuota => Status::Quota,
        FaultError::StackNoMemory => Status::NoMemory,
        // (T335 C) a walk over the VMO's mappings holds the access off (a write during a SNAPSHOT, any access to a supply's source): nothing
        // changed, the kernel waits for the hold's end and makes the call again
        FaultError::Fenced => crate::refuse(),
        // (STR3) the page is at or past the end of a file a pager serves: the caller's own access would fault (an exception of kind PAGER), and the pager is asked for nothing
        FaultError::PastEnd => Status::InvalidArgs,
    }
}

fn check_range(va: u64, len: usize) -> Result<(), Status> {
    let end = va.checked_add(len as u64).ok_or(Status::InvalidArgs)?;
    if va < BASE || end > TOP {
        return Err(Status::InvalidArgs);
    }
    Ok(())
}

/// Read the 32-bit word at user address `va` with **one aligned 64-bit load** (so a store by another
/// hart's user thread is seen whole, never half: a bytewise copy could tear). `va` must be 4-aligned
/// and readable (`INVALID_ARGS`); a lazily backed page is committed first.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: (pa & 4) * 8 is 0 or 32, below the shift width of a u64
pub fn read_user_u32<M: PhysMem>(
    aspace: &mut AddressSpace,
    mm: &mut Mm<M>,
    vmos: &mut Vmos,
    jobs: &mut Jobs,
    va: u64,
) -> Result<u32, Status> {
    read_user_u32_in(aspace, &mut crate::vmofam::Single::new(mm, vmos, jobs), va)
}

/// `read_user_u32`, each page faulted in under the family of its region's VMO (T305 B).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: (pa & 4) * 8 is 0 or 32, below the shift width of a u64
fn read_user_u32_in_sec<M: PhysMem>(
    aspace: &mut AddressSpace,
    mem: &mut dyn crate::vmofam::MemAccess<M>,
    va: u64,
) -> Result<u32, Status> {
    if va & 3 != 0 {
        return Err(Status::InvalidArgs);
    }
    check_range(va, 4)?;
    let pa = resolve(aspace, mem, va, Access::Read)?;
    let word = mem.mm().mem.read_u64(pa & !7);
    Ok((word >> ((pa & 4) * 8)) as u32)
}

/// `read_user_u32_in_sec`, then the memory section it used ended (OSP4 part 2): a user copy is a section of its own, so the caller's next take of an object's
/// lock, which comes before the memory locks in the order, finds none of them held.
pub fn read_user_u32_in<M: PhysMem>(
    aspace: &mut dyn SpaceAt,
    mem: &mut dyn crate::vmofam::MemAccess<M>,
    va: u64,
) -> Result<u32, Status> {
    mem.end(); // (AS before the memory locks: a section the caller left open ends first)
    let r = read_user_u32_in_sec(aspace.space(), mem, va);
    mem.end();
    aspace.let_go();
    r
}

/// The physical address of the 32-bit word at user address `va` (4-aligned, readable), with its page made resident (a lazily backed page is
/// committed). `futex_wait` (L14) reads the word again under its bucket lock with `PhysMem::read_u64` on the address this returns, so that the
/// compare and the enqueue are one step without a memory lock held; the caller keeps the page from going (its own lock) until then.
pub fn resolve_user_word<M: PhysMem>(
    aspace: &mut AddressSpace,
    mm: &mut Mm<M>,
    vmos: &mut Vmos,
    jobs: &mut Jobs,
    va: u64,
) -> Result<u64, Status> {
    resolve_user_word_in(aspace, &mut crate::vmofam::Single::new(mm, vmos, jobs), va)
}

/// `resolve_user_word`, each page faulted in under the family of its region's VMO (T305 B).
fn resolve_user_word_in_sec<M: PhysMem>(
    aspace: &mut AddressSpace,
    mem: &mut dyn crate::vmofam::MemAccess<M>,
    va: u64,
) -> Result<u64, Status> {
    if va & 3 != 0 {
        return Err(Status::InvalidArgs);
    }
    check_range(va, 4)?;
    resolve(aspace, mem, va, Access::Read)
}

/// `resolve_user_word_in_sec`, then the memory section it used ended (OSP4 part 2): a user copy is a section of its own, so the caller's next take of an object's
/// lock, which comes before the memory locks in the order, finds none of them held.
pub fn resolve_user_word_in<M: PhysMem>(
    aspace: &mut dyn SpaceAt,
    mem: &mut dyn crate::vmofam::MemAccess<M>,
    va: u64,
) -> Result<u64, Status> {
    mem.end(); // (AS before the memory locks: a section the caller left open ends first)
    let r = resolve_user_word_in_sec(aspace.space(), mem, va);
    mem.end();
    aspace.let_go();
    r
}

/// `resolve_user_word` for a word the kernel will write (a PI futex's lock word, L23: 64 bits, 8-byte aligned, OD289; any other address is INVALID_ARGS): the page must be writable by the user, and a copy-on-write
/// page is replaced by the caller's own first.
pub fn resolve_user_word_for_write<M: PhysMem>(
    aspace: &mut AddressSpace,
    mm: &mut Mm<M>,
    vmos: &mut Vmos,
    jobs: &mut Jobs,
    va: u64,
) -> Result<u64, Status> {
    resolve_user_word_for_write_in(aspace, &mut crate::vmofam::Single::new(mm, vmos, jobs), va)
}

/// `resolve_user_word_for_write`, each page faulted in under the family of its region's VMO (T305 B).
fn resolve_user_word_for_write_in_sec<M: PhysMem>(
    aspace: &mut AddressSpace,
    mem: &mut dyn crate::vmofam::MemAccess<M>,
    va: u64,
) -> Result<u64, Status> {
    if va & 7 != 0 {
        return Err(Status::InvalidArgs);
    }
    check_range(va, 8)?;
    resolve(aspace, mem, va, Access::Write)
}

/// `resolve_user_word_for_write_in_sec`, then the memory section it used ended (OSP4 part 2): a user copy is a section of its own, so the caller's next take of an object's
/// lock, which comes before the memory locks in the order, finds none of them held.
pub fn resolve_user_word_for_write_in<M: PhysMem>(
    aspace: &mut dyn SpaceAt,
    mem: &mut dyn crate::vmofam::MemAccess<M>,
    va: u64,
) -> Result<u64, Status> {
    mem.end(); // (AS before the memory locks: a section the caller left open ends first)
    let r = resolve_user_word_for_write_in_sec(aspace.space(), mem, va);
    mem.end();
    aspace.let_go();
    r
}

/// `resolve_user_word_for_write` without the fault: the physical address of the 64-bit word at `va` when its page is mapped now, user-writable and
/// ordinary memory, else `None` (and nothing is done). A lookup in the page table: it allocates nothing, so a path that cannot be refused (a PI
/// futex owner's death, T257) uses it first and the full, fallible resolve only for a page that is not there.
pub fn resolve_user_word_present<M: PhysMem>(
    aspace: &AddressSpace,
    mm: &Mm<M>,
    va: u64,
) -> Option<u64> {
    if va & 7 != 0 || check_range(va, 8).is_err() {
        return None;
    }
    let t = aspace.table().translate(mm, va & !(PAGE_SIZE - 1))?;
    (t.perms.user && t.perms.write && mm.db.is_managed(t.pfn))
        .then_some((t.pfn << 12) | (va & (PAGE_SIZE - 1)))
}

/// Read `len` bytes at user address `va`. A zero length succeeds without looking at `va`.
#[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: check_range proved va + len does not overflow and stays below the user limit; done < len bounds every slice and sum
pub fn copy_from_user<M: PhysMem>(
    aspace: &mut AddressSpace,
    mm: &mut Mm<M>,
    vmos: &mut Vmos,
    jobs: &mut Jobs,
    va: u64,
    len: usize,
) -> Result<Vec<u8>, Status> {
    copy_from_user_in(
        aspace,
        &mut crate::vmofam::Single::new(mm, vmos, jobs),
        va,
        len,
    )
}

/// `copy_from_user` appended to `out`, which has room for `len` more bytes already (a socket page's block, IPK2: the copy allocates nothing, so a write to an
/// empty socket still goes through when the heap is out). The same errors; `out` is unchanged on one.
#[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: check_range proved va + len does not overflow and stays below the user limit; done < len bounds every slice and sum
pub fn copy_from_user_append_in<M: PhysMem>(
    aspace: &mut dyn SpaceAt,
    mem: &mut dyn crate::vmofam::MemAccess<M>,
    va: u64,
    len: usize,
    out: &mut Vec<u8>,
) -> Result<(), Status> {
    mem.end();
    let r = (|| {
        if len == 0 {
            return Ok(());
        }
        check_range(va, len)?;
        // (a no-op when the room is there, as the caller made it)
        out.try_reserve(len).map_err(|_| Status::NoMemory)?;
        let start = out.len();
        // (the space taken once, as `copy_from_user_in` takes it: a second take after a page's fault-in held a ledger section would be out of order)
        let space = aspace.space();
        out.resize(start + len, 0);
        let mut done = 0;
        while done < len {
            let at = va + done as u64;
            let n = ((PAGE_SIZE - (at & (PAGE_SIZE - 1))) as usize).min(len - done);
            match resolve(space, mem, at, Access::Read) {
                Ok(pa) => mem
                    .mm()
                    .mem
                    .read_bytes(pa, &mut out[start + done..start + done + n]),
                Err(e) => {
                    out.truncate(start);
                    return Err(e);
                }
            }
            done += n;
        }
        Ok(())
    })();
    mem.end();
    aspace.let_go();
    r
}

/// [`copy_from_user_in`] into room the caller already has (a buffer on its stack): nothing is allocated.
#[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: check_range proved va + len does not overflow; done < len in the loop, n <= len - done
pub fn copy_from_user_into_in<M: PhysMem>(
    aspace: &mut dyn SpaceAt,
    mem: &mut dyn crate::vmofam::MemAccess<M>,
    va: u64,
    dst: &mut [u8],
) -> Result<(), Status> {
    if dst.is_empty() {
        return Ok(());
    }
    check_range(va, dst.len())?;
    mem.end(); // (AS before the memory locks, as `copy_from_user_in`)
    let space = aspace.space();
    let (len, mut done, mut r) = (dst.len(), 0, Ok(()));
    while done < len {
        let at = va + done as u64;
        let n = ((PAGE_SIZE - (at & (PAGE_SIZE - 1))) as usize).min(len - done);
        match resolve(space, mem, at, Access::Read) {
            Ok(pa) => mem.mm().mem.read_bytes(pa, &mut dst[done..done + n]),
            Err(e) => {
                r = Err(e);
                break;
            }
        }
        done += n;
    }
    mem.end();
    aspace.let_go();
    r
}

/// `copy_from_user`, each page faulted in under the family of its region's VMO (T305 B).
#[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: check_range proved va + len does not overflow and stays below the user limit; done < len bounds every slice and sum
fn copy_from_user_in_sec<M: PhysMem>(
    aspace: &mut AddressSpace,
    mem: &mut dyn crate::vmofam::MemAccess<M>,
    va: u64,
    len: usize,
) -> Result<Vec<u8>, Status> {
    if len == 0 {
        return Ok(Vec::new());
    }
    check_range(va, len)?;
    let mut out: Vec<u8> = Vec::new();
    out.try_reserve_exact(len).map_err(|_| Status::NoMemory)?;
    out.resize(len, 0);
    let mut done = 0;
    while done < len {
        let at = va + done as u64;
        let n = ((PAGE_SIZE - (at & (PAGE_SIZE - 1))) as usize).min(len - done);
        let pa = resolve(aspace, mem, at, Access::Read)?;
        mem.mm().mem.read_bytes(pa, &mut out[done..done + n]);
        done += n;
    }
    Ok(out)
}

/// `copy_from_user_in_sec`, then the memory section it used ended (OSP4 part 2): a user copy is a section of its own, so the caller's next take of an object's
/// lock, which comes before the memory locks in the order, finds none of them held.
pub fn copy_from_user_in<M: PhysMem>(
    aspace: &mut dyn SpaceAt,
    mem: &mut dyn crate::vmofam::MemAccess<M>,
    va: u64,
    len: usize,
) -> Result<Vec<u8>, Status> {
    mem.end(); // (AS before the memory locks: a section the caller left open ends first)
    let r = copy_from_user_in_sec(aspace.space(), mem, va, len);
    mem.end();
    aspace.let_go();
    r
}

/// The largest versioned record a call may pass (SYSCALLS.md, "Versioned records", AC3, P6): a `size` above it is INVALID_ARGS.
pub const VERSIONED_MAX: usize = 4096;

/// Read a versioned `(ptr, size)` record (AC3, SYSCALLS.md "Versioned records"): the kernel knows the record at its first version (`min` bytes) up to
/// its current one (`known` bytes). Returns exactly `known` bytes: the first `min(size, known)` are the caller's, the rest are zero, so every field
/// added after the first version must mean "the behaviour from before it existed" when zero.
///
/// - `size` below `min` or above [`VERSIONED_MAX`]: INVALID_ARGS, before the pointer is looked at.
/// - a bad pointer, anywhere in the `size` bytes: the status of the copy (INVALID_ARGS, OD161), whatever the record would have said.
/// - a non-zero byte at or past `known` (a field a newer program set, which this kernel cannot honour): NOT_SUPPORTED.
///
/// The whole record is copied and checked here, before the caller has any effect: an error changes nothing. (Pure of the call: the pieces that
/// decide are [`versioned_fit`] and [`versioned_finish`].)
pub fn read_versioned_in<M: PhysMem>(
    aspace: &mut dyn SpaceAt,
    mem: &mut dyn crate::vmofam::MemAccess<M>,
    ptr: u64,
    size: u64,
    min: usize,
    known: usize,
) -> Result<Vec<u8>, Status> {
    let len = versioned_fit(size, min)?;
    let raw = copy_from_user_in(aspace, mem, ptr, len)?;
    versioned_finish(raw, known)
}

/// `read_versioned_in` over the memory, objects and jobs separately (the host tests' and the simple callers' form).
pub fn read_versioned<M: PhysMem>(
    aspace: &mut AddressSpace,
    mm: &mut Mm<M>,
    vmos: &mut Vmos,
    jobs: &mut Jobs,
    ptr: u64,
    size: u64,
    (min, known): (usize, usize),
) -> Result<Vec<u8>, Status> {
    read_versioned_in(
        aspace,
        &mut crate::vmofam::Single::new(mm, vmos, jobs),
        ptr,
        size,
        min,
        known,
    )
}

/// The length to copy for a record of `size` bytes whose first version is `min` bytes: INVALID_ARGS below `min` or above [`VERSIONED_MAX`].
pub fn versioned_fit(size: u64, min: usize) -> Result<usize, Status> {
    if size < min as u64 || size > VERSIONED_MAX as u64 {
        return Err(Status::InvalidArgs);
    }
    Ok(size as usize)
}

/// A record as the caller wrote it, `raw`, to the kernel's `known` bytes: a tail past `known` must be zero (NOT_SUPPORTED), and a short record is
/// padded with zeros (NO_MEMORY if the room cannot be had).
pub fn versioned_finish(mut raw: Vec<u8>, known: usize) -> Result<Vec<u8>, Status> {
    if raw.get(known..).is_some_and(|t| t.iter().any(|&b| b != 0)) {
        return Err(Status::NotSupported);
    }
    if raw.len() < known {
        // (zero-extended: the room is asked for, so that a refusal is NO_MEMORY and the call's allocations are all fallible)
        raw.try_reserve_exact(known.saturating_sub(raw.len()))
            .map_err(|_| Status::NoMemory)?;
    }
    raw.resize(known, 0); // (longer: only zeros are dropped)
    Ok(raw)
}

/// Write `data` at user address `va`. Every page is checked before the first byte is
/// written, so a bad range leaves user memory untouched.
#[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: check_range proved va + len does not overflow; done < data.len() bounds every slice and sum; the page list was reserved for len / PAGE_SIZE + 2 entries
pub fn copy_to_user<M: PhysMem>(
    aspace: &mut AddressSpace,
    mm: &mut Mm<M>,
    vmos: &mut Vmos,
    jobs: &mut Jobs,
    va: u64,
    data: &[u8],
) -> Result<(), Status> {
    copy_to_user_in(
        aspace,
        &mut crate::vmofam::Single::new(mm, vmos, jobs),
        va,
        data,
    )
}

/// `copy_to_user`, each page faulted in under the family of its region's VMO (T305 B).
#[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: check_range proved va + len does not overflow; done < data.len() bounds every slice and sum; the page list was reserved for len / PAGE_SIZE + 2 entries
fn copy_to_user_in_sec<M: PhysMem>(
    aspace: &mut AddressSpace,
    mem: &mut dyn crate::vmofam::MemAccess<M>,
    va: u64,
    data: &[u8],
) -> Result<(), Status> {
    if data.is_empty() {
        return Ok(());
    }
    check_range(va, data.len())?;
    // (a copy of a page or less lies in two pages at most: listed on the stack, so it allocates nothing, WN4)
    let mut few = [(0u64, 0usize); 2];
    let mut many: Vec<(u64, usize)> = Vec::new();
    let list: &mut [(u64, usize)] = if data.len() <= PAGE_SIZE as usize {
        &mut few
    } else {
        let most = data.len() / PAGE_SIZE as usize + 2;
        many.try_reserve(most).map_err(|_| Status::NoMemory)?;
        many.resize(most, (0, 0));
        &mut many
    };
    let pages = writable_pages(aspace, mem, va, data.len(), list)?;
    let mut at = 0;
    for &(pa, n) in pages {
        mem.mm().mem.write_bytes(pa, &data[at..at + n]);
        at += n;
    }
    Ok(())
}

/// The frames of the `len` bytes at `va` (a checked range), each resolved for a write, listed into `list` (room for every page): the pieces listed.
/// A frame of its own (KT13).
#[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
// INVARIANT: check_range proved va + len does not overflow; the list has room for every page of the range
#[inline(never)]
fn writable_pages<'a, M: PhysMem>(
    aspace: &mut AddressSpace,
    mem: &mut dyn crate::vmofam::MemAccess<M>,
    va: u64,
    len: usize,
    list: &'a mut [(u64, usize)],
) -> Result<&'a [(u64, usize)], Status> {
    let (mut done, mut count) = (0, 0);
    while done < len {
        let at = va + done as u64;
        let n = ((PAGE_SIZE - (at & (PAGE_SIZE - 1))) as usize).min(len - done);
        list[count] = (resolve(aspace, mem, at, Access::Write)?, n);
        count += 1;
        done += n;
    }
    Ok(&list[..count])
}

/// `copy_to_user_in_sec`, then the memory section it used ended (OSP4 part 2): a user copy is a section of its own, so the caller's next take of an object's
/// lock, which comes before the memory locks in the order, finds none of them held.
pub fn copy_to_user_in<M: PhysMem>(
    aspace: &mut dyn SpaceAt,
    mem: &mut dyn crate::vmofam::MemAccess<M>,
    va: u64,
    data: &[u8],
) -> Result<(), Status> {
    mem.end(); // (AS before the memory locks: a section the caller left open ends first)
    let r = copy_to_user_in_sec(aspace.space(), mem, va, data);
    mem.end();
    aspace.let_go();
    r
}

/// Check that `len` bytes at `va` could be written (every page mapped or committable, user
/// accessible and writable) without writing anything. A zero length succeeds without
/// looking at `va`. Used before a call that consumes something (a channel read) so a bad
/// destination cannot lose the data.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: check_range proved va + len does not overflow; done < len bounds the sums
pub fn verify_writable<M: PhysMem>(
    aspace: &mut AddressSpace,
    mm: &mut Mm<M>,
    vmos: &mut Vmos,
    jobs: &mut Jobs,
    va: u64,
    len: usize,
) -> Result<(), Status> {
    verify_writable_in(
        aspace,
        &mut crate::vmofam::Single::new(mm, vmos, jobs),
        va,
        len,
    )
}

/// `verify_writable`, each page faulted in under the family of its region's VMO (T305 B).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: check_range proved va + len does not overflow; done < len bounds the sums
fn verify_writable_in_sec<M: PhysMem>(
    aspace: &mut AddressSpace,
    mem: &mut dyn crate::vmofam::MemAccess<M>,
    va: u64,
    len: usize,
) -> Result<(), Status> {
    if len == 0 {
        return Ok(());
    }
    check_range(va, len)?;
    let mut done = 0;
    while done < len {
        let at = va + done as u64;
        resolve(aspace, mem, at, Access::Write)?;
        done += ((PAGE_SIZE - (at & (PAGE_SIZE - 1))) as usize).min(len - done);
    }
    Ok(())
}

/// `verify_writable_in_sec`, then the memory section it used ended (OSP4 part 2): a user copy is a section of its own, so the caller's next take of an object's
/// lock, which comes before the memory locks in the order, finds none of them held.
pub fn verify_writable_in<M: PhysMem>(
    aspace: &mut dyn SpaceAt,
    mem: &mut dyn crate::vmofam::MemAccess<M>,
    va: u64,
    len: usize,
) -> Result<(), Status> {
    mem.end(); // (AS before the memory locks: a section the caller left open ends first)
    let r = verify_writable_in_sec(aspace.space(), mem, va, len);
    mem.end();
    aspace.let_go();
    r
}

/// `copy_to_user_verified` through a caller's space ([`SpaceAt`]): the space taken for the copy (an open section ended first: `AS` before the memory
/// locks) and let go after it, with the frame database's section (OSP4 part 2).
pub fn copy_to_user_verified_in<M: PhysMem>(
    aspace: &mut dyn SpaceAt,
    mem: &mut dyn crate::vmofam::MemAccess<M>,
    va: u64,
    data: &[u8],
) -> Result<(), Status> {
    mem.end();
    let r = copy_to_user_verified(aspace.space(), mem.mm(), va, data);
    mem.end();
    aspace.let_go();
    r
}

/// Write `data` at `va` after `verify_writable` has accepted the same range. It allocates nothing
/// and commits nothing: every page is already mapped, so it cannot fail for lack of memory, and
/// the data a call has already taken (a channel message) is never lost to a late failure. (It
/// still reports an error, rather than ignoring it, for the case that a page is no longer there;
/// with one hart that cannot happen, and with several it is the case the lock must exclude.)
#[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: check_range proved va + len does not overflow; done < data.len() bounds every slice and sum
pub fn copy_to_user_verified<M: PhysMem>(
    aspace: &mut AddressSpace,
    mm: &mut Mm<M>,
    va: u64,
    data: &[u8],
) -> Result<(), Status> {
    if data.is_empty() {
        return Ok(());
    }
    check_range(va, data.len())?;
    let mut done = 0;
    while done < data.len() {
        let at = va + done as u64;
        let n = ((PAGE_SIZE - (at & (PAGE_SIZE - 1))) as usize).min(data.len() - done);
        let t = aspace
            .table()
            .translate(mm, at & !(PAGE_SIZE - 1))
            .ok_or(Status::InvalidArgs)?;
        if !(t.perms.user && t.perms.write) || !mm.db.is_managed(t.pfn) {
            return Err(Status::InvalidArgs);
        }
        mm.mem.write_bytes(
            (t.pfn << 12) | (at & (PAGE_SIZE - 1)),
            &data[done..done + n],
        );
        done += n;
    }
    Ok(())
}
