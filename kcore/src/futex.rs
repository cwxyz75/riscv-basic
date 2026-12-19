//! The futex wait table (S7b, S7-SPEC section 4; OF4): who sleeps on which futex, a private one `(process, address)` or a shared one
//! `(VMO, byte offset)`.
//!
//! Pure bookkeeping. The kernel checks the user word and enqueues in one step under the key's bucket lock
//! (so a wake between a user store and the wait is never lost); wakes dequeue in FIFO order under the same
//! lock; a sleeper leaves the table when it is woken, times out, is killed or its process ends. A thread
//! waits on at most one address at a time.
//!
//! L14: the table is a power of two of buckets by hash of the key (`FutexTable`; at least 64 and 16 for each hart, `buckets_for`), each its own lock in
//! the kernel (class `FUTEX`, SCHED-SMP-SPEC 3.3, one at a time except for a requeue, which takes two, the lower first), so `futex_wake` needs no big
//! kernel lock and wakes on different words do not meet. `Futexes` is one bucket and is the unit the model tests check.
//!
//! KSC3: a process's sleepers are found by index. Each bucket keeps its sleepers by process (`by_pid`), and each process has a `ProcIndex`, the set of
//! buckets it has sleepers in, which every sleeper's record shares and the bucket keeps exact under its lock (a wait and a requeue's arrival set a
//! bit, the last departure of the process from a bucket clears it), so the end of a process visits those buckets alone, one at a time.

use crate::aspace::VmoRef;
use crate::chunkvec::ChunkVec;
use crate::fmap::{FMap, FSet, NoMem};
use crate::sync::{AtomicU64, Ordering};
use alloc::sync::Arc;
use alloc::vec::Vec;

/// The fewest buckets a table has.
pub const MIN_BUCKETS: usize = 64;
/// The most harts the bucket count follows (OD279).
pub const MAX_BUCKET_HARTS: usize = 4096;

/// The number of buckets for a machine of `harts` harts (OD298): a power of two, `max(64, next_pow2(16 * harts))`, so that the buckets a hart's wakes
/// and waits meet stay few as the machine grows (16 for each hart), and the hash's mask is one `and`.
pub const fn buckets_for(harts: usize) -> usize {
    let h = if harts > MAX_BUCKET_HARTS {
        MAX_BUCKET_HARTS
    } else {
        harts
    };
    let want = h.saturating_mul(16).next_power_of_two();
    if want < MIN_BUCKETS {
        MIN_BUCKETS
    } else {
        want
    }
}

/// The buckets one process has sleepers in (KSC3): a bit for each bucket, set under the bucket's lock when a sleeper of the process arrives there (a wait,
/// or a requeue moving it in) and cleared under the same lock when the last one of the process leaves it (a wake, a give-up, a requeue moving it out).
/// So it names exactly the buckets that hold a sleeper of the process, at every moment the buckets' locks are not held (the end of a process looks at
/// each bucket named, one at a time, and again if a requeue moved a sleeper meanwhile). Shared by the process's address space and its sleepers' records
/// (an `Arc`: a requeue of a shared futex's sleeper, made by another process, reaches it through the sleeper's record).
pub struct ProcIndex {
    words: Vec<AtomicU64>,
    /// How many times a requeue has moved a sleeper of this process into another bucket (SFU3): counted by the requeue after it set the destination's bit and
    /// before it clears the source's. The end of the process repeats its pass while this moved during it, so that requeues of **other** processes' sleepers
    /// (which touch other indexes) cannot make it go round again, and the passes are bounded by the moves of its own sleepers.
    moves: AtomicU64,
}

impl core::fmt::Debug for ProcIndex {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "ProcIndex({} buckets)",
            self.words.len().saturating_mul(64)
        )
    }
}

impl ProcIndex {
    /// An empty index for a table of `buckets` buckets. The one allocation of the process's futex waits, made at the point where a wait may be refused
    /// (the bits are reserved fallibly; the `Arc`'s own header is the small allocation any shared record of the kernel makes).
    pub fn new(buckets: usize) -> Result<Arc<ProcIndex>, NoMem> {
        let n = buckets.div_ceil(64);
        let mut words = Vec::new();
        words.try_reserve_exact(n).map_err(|_| NoMem)?;
        for _ in 0..n {
            words.push(AtomicU64::new(0));
        }
        Ok(Arc::new(ProcIndex {
            words,
            moves: AtomicU64::new(0),
        }))
    }

    fn mark(&self, b: usize) {
        if let Some(w) = self.words.get(b / 64) {
            w.fetch_or(1u64 << (b % 64), Ordering::SeqCst);
        }
    }

    /// A requeue is moving one of the process's sleepers to another bucket (after `mark`, before `unmark`).
    fn note_move(&self) {
        self.moves.fetch_add(1, Ordering::SeqCst);
    }

    fn unmark(&self, b: usize) {
        if let Some(w) = self.words.get(b / 64) {
            w.fetch_and(!(1u64 << (b % 64)), Ordering::SeqCst);
        }
    }

    /// The first bucket at or after `from` that the process has sleepers in.
    pub fn next_bucket(&self, from: usize) -> Option<usize> {
        let mut i = from / 64;
        let mut mask = !0u64 << (from % 64);
        while let Some(w) = self.words.get(i) {
            let bits = w.load(Ordering::SeqCst) & mask;
            if bits != 0 {
                return Some(
                    i.saturating_mul(64)
                        .saturating_add(bits.trailing_zeros() as usize),
                );
            }
            i = i.saturating_add(1);
            mask = !0;
        }
        None
    }

    /// Does the process have no sleeper in any bucket?
    pub fn is_empty(&self) -> bool {
        self.next_bucket(0).is_none()
    }

    /// How many buckets the process has sleepers in.
    pub fn count(&self) -> usize {
        self.words
            .iter()
            .map(|w| w.load(Ordering::SeqCst).count_ones() as usize)
            .sum()
    }
}

/// A set of bucket numbers for the search of a requeued sleeper: inline for the table sizes of machines up to 16 harts, on the heap above (a failure to
/// get it is the caller's to answer: `FutexTable::search` falls back to a full pass).
struct Bits {
    inline: [u64; Bits::INLINE_WORDS],
    heap: Vec<u64>,
    words: usize,
}

impl Bits {
    const INLINE_WORDS: usize = 4;

    fn new(n: usize) -> Option<Bits> {
        let words = n.div_ceil(64);
        let mut heap = Vec::new();
        if words > Self::INLINE_WORDS {
            heap.try_reserve_exact(words).ok()?;
            heap.resize(words, 0);
        }
        Some(Bits {
            inline: [0; Self::INLINE_WORDS],
            heap,
            words,
        })
    }

    /// Empty the set again (SFU3: one allocation for all the rounds of a search).
    fn clear(&mut self) {
        for w in self.slice() {
            *w = 0;
        }
    }

    /// The lowest bucket of the set at or after `from` (the set is left as it is).
    fn next_set(&mut self, from: usize) -> Option<usize> {
        let mut i = from / 64;
        let mut mask = !0u64 << (from % 64);
        loop {
            let bits = *self.slice().get(i)? & mask;
            if bits != 0 {
                return Some(
                    i.saturating_mul(64)
                        .saturating_add(bits.trailing_zeros() as usize),
                );
            }
            i = i.saturating_add(1);
            mask = !0;
        }
    }

    fn slice(&mut self) -> &mut [u64] {
        if self.words > Self::INLINE_WORDS {
            &mut self.heap
        } else {
            &mut self.inline
        }
    }

    fn set(&mut self, b: usize) {
        if let Some(w) = self.slice().get_mut(b / 64) {
            *w |= 1u64 << (b % 64);
        }
    }

    fn get(&mut self, b: usize) -> bool {
        self.slice()
            .get(b / 64)
            .is_some_and(|w| w & (1u64 << (b % 64)) != 0)
    }

    /// The lowest bucket in the set, taken out of it.
    fn take_first(&mut self) -> Option<usize> {
        for (i, w) in self.slice().iter_mut().enumerate() {
            if *w != 0 {
                let b = w.trailing_zeros() as usize;
                *w &= w.wrapping_sub(1);
                return Some(i.saturating_mul(64).saturating_add(b));
            }
        }
        None
    }
}

/// A futex (OF4): a **private** one is a process and an address in its address space; a **shared** one is a VMO and a byte offset in it, so that two
/// processes that map one VMO at different addresses name the same futex, and a private and a shared futex never meet whatever their numbers (a tuple of
/// two numbers for both would let process 7 at address X meet VMO 7 at offset X).
///
/// A shared key **is** the VMO's uid and the offset (OD415, F3 (b)): the uid is never used for another VMO (CNT1), so a key never comes to name another VMO,
/// and a sleeper that outlives its mapping stays queued under a key no later VMO can have. The `VmoRef` goes along for the paths that must find the word
/// *in* the VMO (the priority-inheritance owner-died path: `ksys::futex_pi_word_of_owner` resolves it through `MemAccess::fam`, which checks the uid), and
/// is **not** part of the key's identity: equality, order and hash are on `(vmo.uid, offset)` alone, by hand, so two keys are equal exactly when their uid
/// and offset are.
#[derive(Clone, Copy, Debug)]
pub enum Key {
    Private { pid: u64, addr: u64 },
    Shared { vmo: VmoRef, offset: u64 },
}

impl Key {
    /// The key's identity: its kind, and the two numbers that name the futex (a private key's process and address; a shared key's uid and offset).
    const fn ident(&self) -> (u8, u64, u64) {
        match *self {
            Key::Private { pid, addr } => (0, pid, addr),
            Key::Shared { vmo, offset } => (1, vmo.uid, offset),
        }
    }
}

impl PartialEq for Key {
    fn eq(&self, other: &Key) -> bool {
        self.ident() == other.ident()
    }
}

impl Eq for Key {}

impl PartialOrd for Key {
    fn partial_cmp(&self, other: &Key) -> Option<core::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Key {
    fn cmp(&self, other: &Key) -> core::cmp::Ordering {
        self.ident().cmp(&other.ident())
    }
}

impl core::hash::Hash for Key {
    fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
        self.ident().hash(state);
    }
}

impl Key {
    pub const fn private(pid: u64, addr: u64) -> Key {
        Key::Private { pid, addr }
    }

    pub const fn shared(vmo: VmoRef, offset: u64) -> Key {
        Key::Shared { vmo, offset }
    }

    pub const fn is_shared(self) -> bool {
        matches!(self, Key::Shared { .. })
    }

    /// The process of a private key.
    pub const fn pid(self) -> Option<u64> {
        match self {
            Key::Private { pid, .. } => Some(pid),
            Key::Shared { .. } => None,
        }
    }
}

/// A private futex, written as the pair it was before the shared kind (a convenience of the tests and the PI futexes).
impl From<(u64, u64)> for Key {
    fn from((pid, addr): (u64, u64)) -> Key {
        Key::Private { pid, addr }
    }
}

/// The bitset of a plain wait or wake: every bit.
pub const ALL_BITS: u32 = u32::MAX;

/// The part of a mapping the key of a futex word needs (OF4): the VMO, the first page of it the region maps, and the region's start address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mapped {
    pub vmo: VmoRef,
    pub vmo_page: u64,
    pub start: u64,
}

/// The key of the futex word at `va`, in process `pid`, which lies in the region `m`: a private futex is the process and the address; a **shared**
/// one is the VMO and the byte offset of the word in it, and nothing of the process or the address, so that every process that maps the word
/// names it alike.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: `va` lies in the region, so `va - start` is below the region's size and the page offset sum is below the VMO's size
pub fn key_of(shared: bool, pid: u64, va: u64, m: &Mapped) -> Key {
    if !shared {
        return Key::private(pid, va);
    }
    let offset = m.vmo_page * crate::frame::PAGE_SIZE + (va - m.start);
    if cfg!(feature = "fault-futex-key-pid") {
        // (the negative control: the key includes the process, so two processes never meet)
        return Key::shared(m.vmo, offset | (pid << 48));
    }
    Key::shared(m.vmo, offset)
}
/// A sleeper (a kernel thread id).
pub type Waiter = u64;

/// One futex's sleepers, oldest first: a vector in blocks of at most the stated order (every thread can wait on one word: OD227 point 7) read
/// from `head`, which is moved down once it is half the length (so a pop is O(1) amortised and the vector stays within twice the sleepers).
#[derive(Default)]
struct Queue {
    items: ChunkVec<Waiter>,
    head: usize,
}

impl Queue {
    fn len(&self) -> usize {
        self.items.len().saturating_sub(self.head)
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Move the sleepers down to the front (nothing allocated: the length only falls).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: head <= len
    fn compact(&mut self) {
        if self.head == 0 {
            return;
        }
        let len = self.items.len();
        for i in self.head..len {
            if let Some(&w) = self.items.get(i) {
                if let Some(to) = self.items.get_mut(i - self.head) {
                    *to = w;
                }
            }
        }
        self.items.truncate(len - self.head);
        self.head = 0;
    }

    /// Room for one more; the push after it allocates nothing.
    fn try_reserve(&mut self, n: usize) -> Result<(), NoMem> {
        if self.head > 0 && self.head.saturating_mul(2) >= self.items.len() {
            self.compact();
        }
        self.items.try_reserve(n).map_err(|_| NoMem)
    }

    /// The oldest sleeper.
    fn front(&self) -> Option<Waiter> {
        self.items.get(self.head).copied()
    }

    /// After `try_reserve`.
    fn push_back(&mut self, w: Waiter) {
        self.items.push(w);
    }

    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: head < len before the step
    fn pop_front(&mut self) -> Option<Waiter> {
        let w = *self.items.get(self.head)?;
        self.head += 1;
        if self.head == self.items.len() {
            self.items.clear();
            self.head = 0;
        }
        Some(w)
    }

    fn retain(&mut self, f: impl FnMut(&Waiter) -> bool) {
        self.compact();
        self.items.retain(f);
    }

    /// Take up to `count` sleepers `take` says yes to, oldest first (`take` does what leaving the table needs: it is called once for each sleeper
    /// it is asked about, and a sleeper it refuses stays, in its place). A wake for every bit takes from the front, one pop each; one with a bitset
    /// that leaves some sleepers behind goes through the rest of the queue once, closing the gaps in place. Allocates nothing.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: head <= read <= len, and write <= read, so every index is in range and the subtractions do not wrap
    fn drain_matching(&mut self, count: u64, take: &mut dyn FnMut(Waiter) -> bool) {
        let mut taken = 0u64;
        let mut refused_front = false;
        while taken < count {
            let Some(&w) = self.items.get(self.head) else {
                break;
            };
            if !take(w) {
                refused_front = true;
                break;
            }
            self.head += 1;
            taken += 1;
        }
        if self.head == self.items.len() {
            self.items.clear();
            self.head = 0;
            return;
        }
        if taken >= count {
            return;
        }
        // (the front sleeper was refused: the rest of the queue, once)
        let len = self.items.len();
        let mut write = self.head;
        for read in self.head..len {
            let Some(&w) = self.items.get(read) else {
                break;
            };
            let asked_already = refused_front && read == self.head;
            if taken < count && !asked_already && take(w) {
                taken += 1;
                continue;
            }
            if write != read {
                if let Some(to) = self.items.get_mut(write) {
                    *to = w;
                }
            }
            write += 1;
        }
        self.items.truncate(write);
        if write == self.head {
            self.items.clear();
            self.head = 0;
        }
    }
}

/// A sleeper: the futex it sleeps on, its process (a shared key does not name one), the bits it waits for (a wake with a bitset that shares none with
/// them leaves it asleep) and its process's index of buckets, if the waiter has one (every sleeper of the kernel does; the host tests' plain waits do not).
#[derive(Clone, Debug)]
struct Sleep {
    key: Key,
    pid: u64,
    mask: u32,
    index: Option<Arc<ProcIndex>>,
}

#[derive(Default)]
pub struct Futexes {
    queues: FMap<Key, Queue>,
    sleeping_on: FMap<Waiter, Sleep>,
    /// The sleepers of every kind by process: a dying process's are found by a search of this set, and the process's index of buckets is kept exact by
    /// it (the last sleeper of a process to leave clears the bucket's bit).
    by_pid: FSet<(u64, Waiter)>,
    /// How many requeues have moved a sleeper out of this bucket: a sleeper that did not find itself where it queued asks whether this changed since it
    /// did (`FutexTable::still_queued`), and only then looks in the other buckets.
    moved_out: u64,
    /// How many sleepers requeues have moved **into** this bucket (SFU3): a search for a requeued sleeper that looked here, and finds this changed when it
    /// has looked everywhere it was led to, went wrong: the sleeper may have come in after the look (`FutexTable::search`). Counted under the lock, by the
    /// requeue, as the sleeper is attached.
    arrived: u64,
    /// The buckets a requeue has moved a sleeper of this one to (never cleared: a superset of where a sleeper that queued here may be). The search for a
    /// requeued sleeper follows these from its own bucket, so that it looks in the few buckets the sleepers went to and not in all of them, and one
    /// requeue between two words costs the sleepers of other buckets nothing. A set with fallible growth, so no number of buckets caps it (KSC3).
    moved_to: FSet<u32>,
    /// This bucket's number (its lock's instance): the bit a sleeper's arrival sets in its process's index.
    bucket: u32,
    /// The priority-inheritance futexes of this bucket (L23): a different protocol on the same keys, under the same lock.
    pub pi: crate::pifutex::PiFutexes,
}

/// Wakes handed to the caller a few at a time, from the stack: a wake allocates nothing (OF4).
struct Batch<'a> {
    buf: [Waiter; 16],
    n: usize,
    total: usize,
    then: &'a mut dyn FnMut(&[Waiter]),
}

impl<'a> Batch<'a> {
    fn new(then: &'a mut dyn FnMut(&[Waiter])) -> Self {
        Batch {
            buf: [0; 16],
            n: 0,
            total: 0,
            then,
        }
    }

    #[allow(clippy::indexing_slicing, clippy::arithmetic_side_effects)] // INVARIANT: n < 16 before the store, and the buffer is flushed at 16
    fn push(&mut self, w: Waiter) {
        self.buf[self.n] = w;
        self.n += 1;
        self.total += 1;
        if self.n == self.buf.len() {
            self.flush();
        }
    }

    fn flush(&mut self) {
        if let Some(part) = self.buf.get(..self.n).filter(|p| !p.is_empty()) {
            (self.then)(part);
        }
        self.n = 0;
    }
}

impl Futexes {
    pub const fn new() -> Futexes {
        Futexes::at(0)
    }

    /// Bucket number `bucket` of a table.
    pub const fn at(bucket: u32) -> Futexes {
        Futexes {
            queues: FMap::new(),
            sleeping_on: FMap::new(),
            by_pid: FSet::new(),
            moved_out: 0,
            arrived: 0,
            moved_to: FSet::new(),
            bucket,
            pi: crate::pifutex::PiFutexes::new(),
        }
    }

    /// Put `who` to sleep on `key`, for every bit. (See `wait_masked`; the sleeper's process is the key's, or 0 for a shared key.)
    pub fn wait(&mut self, key: impl Into<Key>, who: Waiter) -> Result<bool, NoMem> {
        let key = key.into();
        self.wait_masked(key, key.pid().unwrap_or(0), ALL_BITS, who, None)
    }

    /// Put `who`, of process `pid`, to sleep on `key`, to be woken by a wake whose bitset shares a bit with `mask`. A thread already sleeping is moved (it
    /// can only wait once); `Ok(false)` in that case, which the kernel treats as a bug (and asserts in debug builds). Every allocation is made first and
    /// the table changes only when all of them have worked (KT9, T177: running out is `Err`, with the thread not queued).
    pub fn wait_masked(
        &mut self,
        key: Key,
        pid: u64,
        mask: u32,
        who: Waiter,
        index: Option<&Arc<ProcIndex>>,
    ) -> Result<bool, NoMem> {
        // (the sleeper of a private futex is a thread of the key's own process)
        let pid = key.pid().unwrap_or(pid);
        let fresh = !self.forget(who);
        self.reserve_arrival(key)?;
        if let Some(q) = self.queues.get_mut(&key) {
            q.push_back(who);
        }
        self.arrived(
            who,
            Sleep {
                key,
                pid,
                mask,
                index: index.cloned(),
            },
        );
        Ok(fresh)
    }

    /// Room for one more sleeper on `key`: its record, its queue (made empty if there is none) and its place in the index of its process.
    #[inline(never)]
    fn reserve_arrival(&mut self, key: Key) -> Result<(), NoMem> {
        self.sleeping_on.reserve(1)?;
        self.by_pid.reserve(1)?;
        match self.queues.get_mut(&key) {
            Some(q) => q.try_reserve(1),
            None => {
                self.queues.reserve(1)?;
                let mut q = Queue::default();
                q.try_reserve(1)?;
                self.queues.insert_reserved(key, q);
                Ok(())
            }
        }
    }

    /// The record of a sleeper that has been put on its queue (after `reserve_arrival`).
    fn arrived(&mut self, who: Waiter, s: Sleep) {
        self.by_pid.insert_reserved((s.pid, who));
        if let Some(i) = &s.index {
            i.mark(self.bucket as usize);
        }
        self.sleeping_on.insert_reserved(who, s);
    }

    /// A sleeper's record has left `sleeping_on` (a wake, a give-up, a requeue's detach): out of the by-process set, and when it was its process's last
    /// sleeper in this bucket, out of the process's index. (A free function over the parts: a wake drains a queue while it holds them.)
    fn departed(by_pid: &mut FSet<(u64, Waiter)>, bucket: u32, who: Waiter, s: &Sleep) {
        by_pid.remove(&(s.pid, who));
        if let Some(i) = &s.index {
            if by_pid
                .range((s.pid, 0)..=(s.pid, Waiter::MAX))
                .next()
                .is_none()
            {
                i.unmark(bucket as usize);
            }
        }
    }

    /// Wake up to `count` sleepers on `key` whose bits share one with `mask`, oldest first; they leave the table, and `then` is run on them (a few at a
    /// time, in order, **with the table still held**: the caller issues each wake before it lets the lock go). Allocates nothing (OF4: a wake is not refused
    /// for want of memory, and does not stand on the heap's room); returns how many.
    #[inline(never)] // (its batch of wakes is a frame of its own: a caller that also moves sleepers stays within the frame budget)
    pub fn wake_into(
        &mut self,
        key: impl Into<Key>,
        count: u64,
        mask: u32,
        then: &mut dyn FnMut(&[Waiter]),
    ) -> usize {
        let key = key.into();
        // (the negative control `fault-futex-bitset-ignored`: the mask is not looked at)
        let mask = if cfg!(feature = "fault-futex-bitset-ignored") {
            ALL_BITS
        } else {
            mask
        };
        let Futexes {
            queues,
            sleeping_on,
            by_pid,
            bucket,
            ..
        } = self;
        let Some(q) = queues.get_mut(&key) else {
            return 0; // (no sleeper, the common wake: no walk, KT5)
        };
        let mut batch = Batch::new(then);
        q.drain_matching(count, &mut |w| {
            if sleeping_on.get(&w).is_none_or(|s| s.mask & mask == 0) {
                return false;
            }
            let Some(s) = sleeping_on.remove(&w) else {
                return false;
            };
            Self::departed(by_pid, *bucket, w, &s);
            batch.push(w);
            true
        });
        batch.flush();
        let n = batch.total;
        if q.is_empty() {
            queues.remove(&key);
        }
        n
    }

    /// Wake up to `count` sleepers on `key` for `mask`, oldest first, as a list (the host tests and the models; the kernel uses `wake_into`).
    pub fn wake_masked(
        &mut self,
        key: impl Into<Key>,
        count: u64,
        mask: u32,
    ) -> Result<ChunkVec<Waiter>, NoMem> {
        let mut woken = ChunkVec::new();
        let mut failed = false;
        self.wake_into(key, count, mask, &mut |part| {
            if woken.try_reserve(part.len()).is_err() {
                failed = true;
                return;
            }
            for &w in part {
                woken.push(w);
            }
        });
        if failed {
            return Err(NoMem);
        }
        Ok(woken)
    }

    /// Wake up to `count` sleepers on `key`, oldest first, for every bit; they leave the table.
    pub fn wake(&mut self, key: impl Into<Key>, count: u64) -> Result<ChunkVec<Waiter>, NoMem> {
        self.wake_masked(key, count, ALL_BITS)
    }

    /// The sleepers on `key` (a test and the model's view).
    pub fn queued_on(&self, key: impl Into<Key>) -> usize {
        self.queues.get(&key.into()).map_or(0, Queue::len)
    }

    /// `futex_requeue`'s step within one pair of buckets (OF4, Linux's `FUTEX_CMP_REQUEUE` without the compare, which the table makes under the locks):
    /// wake up to `wake` sleepers of `k1` (every bit), then move up to `requeue` of the rest to the end of `k2`'s queue, in order, each keeping its bits
    /// and its process. `src` is the bucket of `k1` and `dst` the bucket of `k2`, or `None` when they are the one bucket. Returns `(woken, moved)`.
    ///
    /// A sleeper moves only when the room for its record at the destination has been made (KT9), so running out is `Err` only when nothing was
    /// moved and nobody woken; after that it ends early with the count moved, which the caller reports and may ask for the rest. The wakes allocate nothing.
    #[inline(never)]
    pub fn requeue(
        src: &mut Futexes,
        mut dst: Option<&mut Futexes>,
        (k1, k2): (Key, Key),
        (wake, requeue): (u64, u64),
        then: &mut dyn FnMut(&[Waiter]),
        bump: &dyn Fn(),
    ) -> Result<(usize, usize), NoMem> {
        let ks = (k1, k2);
        let have = src.queued_on(k1);
        if have == 0 {
            return Ok((0, 0));
        }
        let n_wake = usize::try_from(wake).unwrap_or(usize::MAX).min(have);
        let n_move = usize::try_from(requeue)
            .unwrap_or(usize::MAX)
            .min(have.saturating_sub(n_wake));
        // (the first room before anything is moved: when it cannot be made nothing moves, the wakes still happen (they need no memory), and the call
        // is an error only if it did nothing at all)
        let n_move = Self::room_for_moves(src, &mut dst, k2, (n_wake, n_move))?;
        let woken = src.wake_into(k1, n_wake as u64, ALL_BITS, then);
        let moved = Self::move_front(src, &mut dst, &ks, n_move, bump);
        if moved > 0 {
            Self::note_moved(src, dst.as_deref());
        }
        Self::drop_both(src, dst, &ks);
        Ok((woken, moved))
    }

    /// The room `requeue` needs before it moves anything: how many of the `n_move` sleepers it may move (`n_move`, or 0 when the room could not be made but
    /// the wakes can still happen), or `NoMem` when nothing at all can be done. A frame of its own (KT13).
    #[inline(never)]
    fn room_for_moves(
        src: &mut Futexes,
        dst: &mut Option<&mut Futexes>,
        k2: Key,
        (n_wake, n_move): (usize, usize),
    ) -> Result<usize, NoMem> {
        if n_move == 0 {
            return Ok(0);
        }
        // (the arrival's room at the destination, and the room for the note of where the sleepers went: both before anything is moved)
        let room = match dst.as_deref_mut() {
            Some(d) => src.moved_to.reserve(1).and_then(|()| d.reserve_arrival(k2)),
            None => src.reserve_arrival(k2),
        };
        if room.is_err() {
            if n_wake == 0 {
                return Err(NoMem);
            }
            return Ok(0);
        }
        Ok(n_move)
    }

    /// The two futexes of a requeue end with no sleeper: their queues go. A frame of its own (KT13).
    #[inline(never)]
    fn drop_both(src: &mut Futexes, dst: Option<&mut Futexes>, &(k1, k2): &(Key, Key)) {
        src.drop_if_empty(k1);
        match dst {
            Some(d) => d.drop_if_empty(k2),
            None => src.drop_if_empty(k2),
        }
    }

    /// `requeue` moved sleepers: the source remembers it and where they went (`dst`, none when the buckets are one). A frame of its own (KT13).
    #[inline(never)]
    fn note_moved(src: &mut Futexes, dst: Option<&Futexes>) {
        src.moved_out = src.moved_out.wrapping_add(1);
        // (the negative control `fault-futex-requeue-no-mask`: where the sleepers went is not recorded, so a search that follows the record misses them)
        if !cfg!(feature = "fault-futex-requeue-no-mask") {
            if let Some(d) = dst {
                // (the negative control `fault-futex-moved-to-drops`: only the first destination of a bucket is kept, the later ones are dropped)
                if !cfg!(feature = "fault-futex-moved-to-drops") || src.moved_to.is_empty() {
                    src.moved_to.insert_reserved(d.bucket);
                }
            }
        }
    }

    /// Before a sleeper of `k1` moves to `dst`'s bucket: the destination's bit is set in the sleeper's process's index. A frame of its own (KT13).
    #[inline(never)]
    fn mark_destination(src: &Futexes, dst: &Option<&mut Futexes>, k1: Key) {
        // (the destination's bit is set in the sleeper's process's index before the source's can be cleared: a reader of the index that holds no
        // bucket lock, the end of a process, never sees the sleeper in neither, and the epoch that the requeue bumps after the moves then says it moved)
        if let (Some(d), Some(w)) = (dst.as_deref(), src.queues.get(&k1).and_then(Queue::front)) {
            if let Some(i) = src.sleeping_on.get(&w).and_then(|s| s.index.as_ref()) {
                i.mark(d.bucket as usize);
                // (SFU3: counted in the sleeper's own process's index, after the destination's bit is set and before any bit is cleared, as the epoch below is)
                i.note_move();
            }
        }
    }

    /// Move up to `n` of the oldest sleepers of `k1` (in `src`) to the end of `k2`'s queue (in `dst`, or in `src` when `dst` is `None`), each after the room for
    /// it has been made, so that none is lost; returns how many moved (fewer than `n` when the room could not be made).
    #[inline(never)]
    fn move_front(
        src: &mut Futexes,
        dst: &mut Option<&mut Futexes>,
        &(k1, k2): &(Key, Key),
        n: usize,
        bump: &dyn Fn(),
    ) -> usize {
        let mut moved = 0usize;
        while moved < n {
            let reserved = match dst.as_deref_mut() {
                Some(d) => d.reserve_arrival(k2),
                None => src.reserve_arrival(k2),
            };
            if reserved.is_err() {
                break; // (the rest stay where they are: the caller is told how many moved)
            }
            Self::mark_destination(src, dst, k1);
            // (and the requeue is counted in the epoch after that bit is set and before any bit is cleared: a reader of the index that read it word by word,
            // and saw neither bucket's bit, read the epoch before it began and reads it again after the clearing it saw: the count has changed)
            // (before every sleeper's detach, not the first's alone: a reader that began after an earlier bump must still see the count change)
            bump();
            let Some((w, s)) = src.detach_front(k1, dst.is_none()) else {
                break;
            };
            moved = moved.saturating_add(1);
            // (the negative control `fault-futex-requeue-loses`: the first sleeper moved is dropped, queued nowhere)
            if cfg!(feature = "fault-futex-requeue-loses") && moved == 1 {
                continue;
            }
            let s = Sleep { key: k2, ..s };
            match dst.as_deref_mut() {
                Some(d) => d.attach_requeued(k2, w, s),
                None => src.attach_requeued(k2, w, s),
            }
        }
        moved
    }

    /// A requeued sleeper arrives here (SFU3: counted in `arrived`, under the lock, as it is queued: a search that looked at this bucket before it came goes round).
    #[inline(never)]
    fn attach_requeued(&mut self, key: Key, w: Waiter, s: Sleep) {
        self.arrived = self.arrived.wrapping_add(1);
        self.attach(key, w, s);
    }

    /// The oldest sleeper of `key` leaves the table, with its record (for a requeue, which puts it back with `attach`).
    #[inline(never)]
    fn detach_front(&mut self, key: Key, stays_here: bool) -> Option<(Waiter, Sleep)> {
        let w = self.queues.get_mut(&key)?.pop_front()?;
        let s = self.sleeping_on.remove(&w)?;
        if stays_here {
            // (a move within one bucket: the sleeper is back in the bucket at once, so the process's bit is never cleared)
            self.by_pid.remove(&(s.pid, w));
        } else {
            Self::departed(&mut self.by_pid, self.bucket, w, &s);
        }
        Some((w, s))
    }

    /// A sleeper detached from another bucket joins the end of `key`'s queue (after `reserve_arrival`: nothing is allocated).
    #[inline(never)]
    fn attach(&mut self, key: Key, w: Waiter, s: Sleep) {
        if let Some(q) = self.queues.get_mut(&key) {
            q.push_back(w);
        }
        self.arrived(w, s);
    }

    fn drop_if_empty(&mut self, key: Key) {
        if self.queues.get(&key).is_some_and(Queue::is_empty) {
            self.queues.remove(&key);
        }
    }

    /// `who` stops sleeping (timed out, killed): true if it was in the table.
    pub fn forget(&mut self, who: Waiter) -> bool {
        self.forget_key(who).is_some()
    }

    /// `forget`, saying which futex the sleeper was on.
    fn forget_key(&mut self, who: Waiter) -> Option<Key> {
        let s = self.sleeping_on.remove(&who)?;
        Self::departed(&mut self.by_pid, self.bucket, who, &s);
        if let Some(q) = self.queues.get_mut(&s.key) {
            q.retain(|&w| w != who);
            if q.is_empty() {
                self.queues.remove(&s.key);
            }
        }
        Some(s.key)
    }

    /// Everyone sleeping in process `pid` leaves (the process is gone); returns them. Found by the bucket's set of sleepers by process.
    pub fn forget_process(&mut self, pid: u64) -> Vec<Waiter> {
        let gone: Vec<Waiter> = self
            .by_pid
            .range((pid, 0)..=(pid, Waiter::MAX))
            .map(|&(_, w)| w)
            .collect();
        for &w in &gone {
            self.forget(w);
        }
        gone
    }

    /// `forget_process` without the list: nothing allocated (a teardown's backstop must not fail for want of memory), and work in proportion to the
    /// process's own sleepers here: they are taken from the by-process set, and all of one queue's in one pass of it (a futex a thousand of the process's
    /// threads sleep on costs one pass, not a thousand).
    pub fn forget_process_quiet(&mut self, pid: u64) {
        loop {
            let first = self
                .by_pid
                .range((pid, 0)..=(pid, Waiter::MAX))
                .next()
                .map(|&(_, w)| w);
            let Some(w) = first else { break };
            let Some(key) = self.sleeping_on.get(&w).map(|s| s.key) else {
                self.by_pid.remove(&(pid, w)); // (cannot be: the set and the records agree)
                continue;
            };
            let Futexes {
                queues,
                sleeping_on,
                by_pid,
                bucket,
                ..
            } = self;
            if let Some(q) = queues.get_mut(&key) {
                q.retain(|&x| {
                    let mine = sleeping_on.get(&x).is_some_and(|s| s.pid == pid);
                    if mine {
                        if let Some(s) = sleeping_on.remove(&x) {
                            Self::departed(by_pid, *bucket, x, &s);
                        }
                    }
                    !mine
                });
                if q.is_empty() {
                    queues.remove(&key);
                }
            }
            // (a sleeper on no queue, which cannot be: it would be listed for ever)
            if let Some(s) = sleeping_on.remove(&w) {
                Self::departed(by_pid, *bucket, w, &s);
            }
        }
    }

    /// Is `who` still asleep?
    pub fn contains(&self, who: Waiter) -> bool {
        self.sleeping_on.contains_key(&who)
    }

    /// How many sleepers there are (a leak counter for tests).
    pub fn len(&self) -> usize {
        self.sleeping_on.len()
    }

    pub fn is_empty(&self) -> bool {
        self.sleeping_on.is_empty()
    }

    /// The sleepers of process `pid` the by-process set holds (the model's check that the set and the table agree).
    pub fn indexed(&self, pid: u64) -> usize {
        self.by_pid.range((pid, 0)..=(pid, Waiter::MAX)).count()
    }

    /// The sleepers the by-process set holds (a check that it is no larger than the table).
    pub fn indexed_total(&self) -> usize {
        self.by_pid.len()
    }
}

/// The bucket of a key in a table of `buckets` buckets (a power of two: `buckets_for`): a hash of the process (or VMO) and the address (or offset), and of
/// which kind it is, so that the words of one process spread (a word is 4-aligned: its low two bits carry nothing) and a private and a shared key with
/// the same numbers do not pile into one bucket.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: wrapping multiplication and a shift of a u64; `buckets` is a power of two, at least 1
pub fn bucket_of(key: impl Into<Key>, buckets: usize) -> usize {
    debug_assert!(buckets.is_power_of_two());
    let (tag, id, at) = match key.into() {
        Key::Private { pid, addr } => (0u64, pid, addr),
        Key::Shared { vmo, offset } => (1u64, vmo.uid, offset),
    };
    let h = (at >> 2)
        .wrapping_add(id.wrapping_mul(0x9e37_79b9_7f4a_7c15))
        .wrapping_add(tag.wrapping_mul(0xc2b2_ae3d_27d4_eb4f))
        .wrapping_mul(0xff51_afd7_ed55_8ccd);
    ((h >> 32) as usize) & (buckets - 1)
}

/// What the table needs from its locks: run `f` on bucket `b` (`b < count()`) with that bucket's lock held. The kernel implements it with one
/// spinlock per bucket; the host tests with plain cells.
pub trait Buckets {
    /// How many buckets there are: a power of two, the same for as long as the table lives.
    fn count(&self) -> usize;

    /// Run `f` with bucket `b` locked. A requeue takes two buckets, the lower first, by nesting two calls: the implementation allows that
    /// (the kernel's checker takes the bucket's index as the lock's instance, and two of the class only in ascending order).
    fn with<R>(&self, b: usize, f: impl FnOnce(&mut Futexes) -> R) -> R;

    /// The count of requeues that moved a sleeper, kept by the requeue **inside its locked section** (the sweep of a process's end, which looks in every bucket
    /// one after another, is sure of what it found when the count did not change during the sweep).
    fn requeue_epoch(&self) -> &crate::sync::AtomicU64;
}

/// The futex table: a power of two of buckets behind `Buckets`. Every operation takes the one bucket its key hashes to, except `requeue`, which takes two in
/// ascending order, and the ones that look at everything (`forget_process`, `len`, and a sleeper's search for itself after a requeue), which take
/// them one after another.
pub struct FutexTable<B: Buckets> {
    buckets: B,
}

impl<B: Buckets> FutexTable<B> {
    pub const fn new(buckets: B) -> Self {
        FutexTable { buckets }
    }

    /// The locks behind the table (the host tests read what their own `Buckets` counted).
    pub fn buckets_ref(&self) -> &B {
        &self.buckets
    }

    /// How many buckets the table has.
    pub fn bucket_count(&self) -> usize {
        self.buckets.count()
    }

    /// The bucket of `key`.
    pub fn bucket_of(&self, key: impl Into<Key>) -> usize {
        bucket_of(key, self.buckets.count())
    }

    /// The futex wait's one step: under the key's lock, `check` (the kernel reads the user word and compares it) and, if it says yes, `who`,
    /// of process `pid`, is queued for `mask`. Returns `None` when the check said no, else the **mark** the sleeper keeps for `still_queued` and
    /// `leave`. A wake that follows a user store takes the same lock, so it finds the sleeper or the sleeper finds the store.
    pub fn enqueue_if(
        &self,
        key: Key,
        (pid, mask): (u64, u32),
        who: Waiter,
        check: impl FnOnce() -> bool,
    ) -> Result<Option<u64>, NoMem> {
        self.enqueue_indexed(key, (pid, mask), who, None, check)
    }

    /// `enqueue_if` for a sleeper whose process has an index of buckets (`ProcIndex`): the bucket is in it while the sleeper is there. The kernel's
    /// waits all come this way.
    pub fn enqueue_indexed(
        &self,
        key: Key,
        (pid, mask): (u64, u32),
        who: Waiter,
        index: Option<&Arc<ProcIndex>>,
        check: impl FnOnce() -> bool,
    ) -> Result<Option<u64>, NoMem> {
        self.buckets.with(self.bucket_of(key), |f| {
            if !check() {
                return Ok(None);
            }
            let fresh = f.wait_masked(key, pid, mask, who, index)?;
            debug_assert!(fresh, "a thread sleeps on one futex at a time");
            Ok(Some(f.moved_out))
        })
    }

    /// `enqueue_if` for a plain private wait (every bit): whether it was queued.
    pub fn wait_if(
        &self,
        key: impl Into<Key>,
        who: Waiter,
        check: impl FnOnce() -> bool,
    ) -> Result<bool, NoMem> {
        let key = key.into();
        Ok(self
            .enqueue_if(key, (key.pid().unwrap_or(0), ALL_BITS), who, check)?
            .is_some())
    }

    /// Run `f` on the bucket of `key` with its lock held (the PI futexes and anything else that works on a bucket as a whole).
    pub fn with_key<R>(&self, key: impl Into<Key>, f: impl FnOnce(&mut Futexes) -> R) -> R {
        self.buckets.with(self.bucket_of(key), f)
    }

    /// Run `f` on every bucket, one after another (never two at once).
    pub fn for_each_bucket(&self, mut f: impl FnMut(&mut Futexes)) {
        for b in 0..self.buckets.count() {
            self.buckets.with(b, &mut f);
        }
    }

    /// Queue `who` on `key` unconditionally (a test hook and the models).
    pub fn wait(&self, key: impl Into<Key>, who: Waiter) -> Result<bool, NoMem> {
        let key = key.into();
        self.buckets.with(self.bucket_of(key), |f| f.wait(key, who))
    }

    /// Wake up to `count` sleepers on `key` whose bits share one with `mask`, oldest first, and run `then` on them (a few at a time, in order) **with
    /// the lock still held**, so that the wake of a sleeper that has left the queue is issued before the lock is let go (SCHED-SMP-SPEC 3.8:
    /// `FUTEX` is before the run-queue locks). Allocates nothing; returns how many.
    pub fn wake_with(
        &self,
        key: impl Into<Key>,
        count: u64,
        mask: u32,
        mut then: impl FnMut(&[Waiter]),
    ) -> usize {
        let key = key.into();
        self.buckets.with(self.bucket_of(key), |f| {
            f.wake_into(key, count, mask, &mut then)
        })
    }

    /// Wake up to `count` sleepers on `key`, oldest first; they leave the table.
    pub fn wake(&self, key: impl Into<Key>, count: u64) -> Result<ChunkVec<Waiter>, NoMem> {
        let key = key.into();
        self.buckets
            .with(self.bucket_of(key), |f| f.wake(key, count))
    }

    /// `futex_requeue` (OF4): with both buckets locked (the lower first), `check` reads the first word and compares it; if it says no, nothing is done
    /// (`None`). Otherwise up to `wake` sleepers of `k1` are woken (`then`, with the locks held) and up to `requeue` of the rest move to `k2`: the
    /// result is `(woken, moved)`. A requeue that moved a sleeper counts in the epoch before the locks are let go.
    pub fn requeue(
        &self,
        keys: (Key, Key),
        counts: (u64, u64),
        check: impl FnOnce() -> bool,
        mut then: impl FnMut(&[Waiter]),
    ) -> Result<Option<(usize, usize)>, NoMem> {
        let (k1, k2) = keys;
        let (b1, b2) = (self.bucket_of(k1), self.bucket_of(k2));
        let bump = || {
            self.buckets
                .requeue_epoch()
                .fetch_add(1, crate::sync::Ordering::SeqCst);
        };
        let finish = |r: Result<(usize, usize), NoMem>| -> Result<Option<(usize, usize)>, NoMem> {
            let (woken, moved) = r?;
            if moved > 0 {
                bump();
            }
            Ok(Some((woken, moved)))
        };
        if b1 == b2 {
            return self.buckets.with(b1, |f| {
                if !check() {
                    return Ok(None);
                }
                finish(Futexes::requeue(f, None, keys, counts, &mut then, &bump))
            });
        }
        if cfg!(feature = "fault-futex-requeue-two-phase") {
            // (the negative control: the sleepers leave the first bucket, its lock is let go, and they join the second under its own lock: for a moment
            // they are in neither queue, and a wake of the destination in that moment finds nobody)
            let taken = self.buckets.with(b1, |f| {
                if !check() {
                    return None;
                }
                let n_wake = (counts.0 as usize).min(f.queued_on(k1));
                let woken = f.wake_into(k1, n_wake as u64, ALL_BITS, &mut then);
                let mut out = Vec::new();
                while out.len() < counts.1 as usize {
                    let Some(x) = f.detach_front(k1, false) else {
                        break;
                    };
                    out.push(x);
                }
                f.drop_if_empty(k1);
                Some((woken, out))
            });
            let Some((woken, out)) = taken else {
                return Ok(None);
            };
            let moved = out.len();
            self.buckets.with(b2, |f| {
                for (w, s) in out {
                    if f.reserve_arrival(k2).is_ok() {
                        f.attach(k2, w, Sleep { key: k2, ..s });
                    }
                }
            });
            return finish(Ok((woken, moved)));
        }
        let (lo, hi) = (b1.min(b2), b1.max(b2));
        self.buckets.with(lo, |flo| {
            self.buckets.with(hi, |fhi| {
                if !check() {
                    return Ok(None);
                }
                let (src, dst) = if b1 < b2 { (flo, fhi) } else { (fhi, flo) };
                finish(Futexes::requeue(
                    src,
                    Some(dst),
                    keys,
                    counts,
                    &mut then,
                    &bump,
                ))
            })
        })
    }

    /// Is the sleeper `who`, which queued on `key` and got `mark` from `enqueue_if`, still asleep? (A requeue may have moved it to another bucket: when
    /// its own no longer holds it, and a requeue has moved a sleeper out of that bucket since it queued, it is looked for where the requeues sent sleepers.)
    pub fn still_queued(&self, key: Key, mark: u64, who: Waiter) -> bool {
        let (here, moved) = self.buckets.with(self.bucket_of(key), |f| {
            (f.contains(who), f.moved_out != mark)
        });
        here || (moved && self.search(self.bucket_of(key), who, false).is_some())
    }

    /// `who`, which queued on `key` and got `mark`, stops sleeping (timed out, killed, interrupted): true if it was in the table (it was not if a wake had
    /// taken it out). Looks where a requeue may have sent it, as `still_queued`.
    pub fn leave(&self, key: Key, mark: u64, who: Waiter) -> bool {
        self.leave_at(key, mark, who) != Left::Gone
    }

    /// `leave`, saying where the sleeper was: on the futex it queued on, on another (a requeue moved it: its wait was never about the word it now
    /// sleeps on, and a caller that would start the wait again must not), or nowhere (a wake had taken it out).
    pub fn leave_at(&self, key: Key, mark: u64, who: Waiter) -> Left {
        // (the negative control `fault-futex-leave-walks-all`, of the counts row `futex_sleepers_elsewhere`: a sleeper that leaves looks at every
        // sleeper of every bucket, a walk that grows with the other processes' sleepers)
        if cfg!(feature = "fault-futex-leave-walks-all") {
            let mut seen = 0u64;
            for b in 0..self.buckets.count() {
                self.buckets.with(b, |f| {
                    for (w, _) in f.sleeping_on.iter() {
                        seen = seen.wrapping_add(*w);
                    }
                });
            }
            core::hint::black_box(seen);
        }
        let (gone, moved) = self.buckets.with(self.bucket_of(key), |f| {
            let g = f.forget_key(who);
            (g, f.moved_out != mark)
        });
        // (the negative control `fault-futex-leave-no-search`: a requeued sleeper is looked for under its old key only)
        let found = gone.or_else(|| {
            if moved && !cfg!(feature = "fault-futex-leave-no-search") {
                self.search(self.bucket_of(key), who, true)
            } else {
                None
            }
        });
        match found {
            // (a sleeper in its own bucket may have been moved within it: its record says which futex it was on)
            Some(k) if k == key => Left::Home,
            Some(_) => Left::Moved,
            None => Left::Gone,
        }
    }

    /// Look for `who` from the bucket `home` it queued in, through the buckets the requeues sent sleepers to (each bucket's `moved_to`, followed until no new
    /// bucket is named); with `remove` it is taken out where it is found. Returns the futex it sleeps on, if it was found.
    ///
    /// One look finds a sleeper that moves forward, whatever requeues run meanwhile: a requeue records the destination in the source's `moved_to` in the
    /// same locked section that moves the sleeper there (both buckets held), so a look that finds a bucket the sleeper has left has read the next bucket
    /// from it, and that bucket's lock is not free before the move has been made; by induction along the sleeper's path it is found where it is. A sleeper
    /// requeued **back** to a bucket the look has left (a path that returns to a bucket) is not: each bucket counts the sleepers requeues have moved into it
    /// (`arrived`), the look adds up the counts of the buckets it looked at as it looked, and repeats when the same buckets, looked at again at its end, add
    /// up to more (SFU3: the look is bounded by the arrivals into the buckets it looked at; a requeue of other sleepers elsewhere does not make it repeat, which the global epoch did; `search_all`, the answer when the sets cannot
    /// be had, still uses the epoch). (No cap on the number of buckets: the buckets named are a set, `Bits`, made once for the search; when that cannot be had for
    /// want of memory the look is a full pass.)
    fn search(&self, home: usize, who: Waiter, remove: bool) -> Option<Key> {
        let n = self.buckets.count();
        // (SFU3: the two sets are made once, for every round, and cleared between them; a failure to get them is the full pass)
        let (Some(mut seen), Some(mut todo)) = (Bits::new(n), Bits::new(n)) else {
            return self.search_all(who, remove);
        };
        loop {
            // (the arrivals the buckets of this round had when they were looked at, added up: a counter only rises, so the sum of the same buckets, looked at again
            // after the round, is the same only if no requeue has moved a sleeper into any of them since. A requeue of sleepers into other buckets, whoever's they
            // are, changes nothing here: the rounds are bounded by the arrivals into the buckets this search was led to)
            let mut looked = 0u64;
            todo.set(home);
            while let Some(b) = todo.take_first() {
                seen.set(b);
                let found = self.buckets.with(b, |f| {
                    looked = looked.wrapping_add(f.arrived);
                    let found = if remove {
                        f.forget_key(who)
                    } else {
                        f.sleeping_on.get(&who).map(|s| s.key)
                    };
                    if found.is_none() {
                        for &d in f.moved_to.iter() {
                            if !seen.get(d as usize) {
                                todo.set(d as usize);
                            }
                        }
                    }
                    found
                });
                if found.is_some() {
                    return found;
                }
            }
            // (the negative control `fault-futex-search-no-recheck`: one round, whatever moved into the buckets meanwhile)
            if cfg!(feature = "fault-futex-search-no-recheck") {
                return None;
            }
            let mut again = 0u64;
            let mut from = 0;
            while let Some(b) = seen.next_set(from) {
                again = again.wrapping_add(self.buckets.with(b, |f| f.arrived));
                from = b.saturating_add(1);
            }
            if again == looked {
                return None;
            }
            seen.clear();
            todo.clear();
        }
    }

    /// `search` by a pass over every bucket, one after another, again if a requeue moved a sleeper meanwhile (the requeue counts in the epoch inside its
    /// locks, so a sleeper that moved from a bucket not yet looked at into one already looked at is not missed).
    #[inline(never)]
    fn search_all(&self, who: Waiter, remove: bool) -> Option<Key> {
        loop {
            let e = self.epoch();
            for b in 0..self.buckets.count() {
                let found = self.buckets.with(b, |f| {
                    if remove {
                        f.forget_key(who)
                    } else {
                        f.sleeping_on.get(&who).map(|s| s.key)
                    }
                });
                if found.is_some() {
                    return found;
                }
            }
            if self.epoch() == e {
                return None;
            }
        }
    }

    fn epoch(&self) -> u64 {
        self.buckets
            .requeue_epoch()
            .load(crate::sync::Ordering::SeqCst)
    }

    /// `who`, which sleeps on `key` and has never been requeued, stops sleeping (a test hook and the models of the plain table).
    pub fn forget(&self, key: impl Into<Key>, who: Waiter) -> bool {
        self.buckets.with(self.bucket_of(key), |f| f.forget(who))
    }

    /// Is `who` still asleep on `key` (it has never been requeued)?
    pub fn contains(&self, key: impl Into<Key>, who: Waiter) -> bool {
        self.buckets.with(self.bucket_of(key), |f| f.contains(who))
    }

    /// Everyone sleeping in process `pid` leaves (the process is gone); returns them. Every bucket, one at a time, and again if a requeue moved a sleeper
    /// meanwhile (so that none is left in a bucket already looked at). The reference form of the tests; the kernel's is `forget_process_quiet`.
    pub fn forget_process(&self, pid: u64) -> Vec<Waiter> {
        let mut gone = Vec::new();
        loop {
            let e = self.epoch();
            for b in 0..self.buckets.count() {
                gone.extend(self.buckets.with(b, |f| f.forget_process(pid)));
            }
            // (the negative control `fault-futex-destroy-one-pass`: one look, whatever a requeue moved meanwhile)
            if self.epoch() == e || cfg!(feature = "fault-futex-destroy-one-pass") {
                return gone;
            }
        }
    }

    /// The end of process `pid`: its sleepers leave the table, found by the process's index (`ProcIndex`), so that the buckets visited are those it has
    /// sleepers in and nothing in proportion to the other processes' sleepers or the number of buckets is done; allocates nothing. A requeue that moves
    /// one of its sleepers meanwhile (a shared futex: another process's call) is met by a second look at the buckets the index names now.
    pub fn forget_process_quiet(&self, pid: u64, index: &ProcIndex) {
        let _ = self.forget_process_quiet_passes(pid, index);
    }

    /// `forget_process_quiet`, saying how many passes over the index it made (SFU3: one, and one more for each requeue that moved a sleeper **of this process**
    /// while it ran; the models check that a requeue of other processes' sleepers adds none).
    pub fn forget_process_quiet_passes(&self, pid: u64, index: &ProcIndex) -> usize {
        let mut passes = 0usize;
        loop {
            passes = passes.saturating_add(1);
            // (the process's own count of moves, not the table's: a requeue of another process's sleepers cannot make this pass go round again)
            // (the negative control `fault-futex-pass-on-any-requeue`: the table's epoch, which every requeue of every process moves)
            let moved = || {
                if cfg!(feature = "fault-futex-pass-on-any-requeue") {
                    self.epoch()
                } else {
                    index.moves.load(Ordering::SeqCst)
                }
            };
            let e = moved();
            let mut from = 0;
            while let Some(b) = index.next_bucket(from) {
                self.buckets.with(b, |f| f.forget_process_quiet(pid));
                from = b.saturating_add(1);
            }
            if moved() == e || cfg!(feature = "fault-futex-destroy-one-pass") {
                return passes;
            }
        }
    }

    /// How many sleepers there are (a leak counter for tests). Not one instant: the buckets are counted one after another.
    pub fn len(&self) -> usize {
        (0..self.buckets.count())
            .map(|b| self.buckets.with(b, |f| f.len()))
            .sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Where `FutexTable::leave_at` found a sleeper.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Left {
    /// In the bucket of the futex it queued on.
    Home,
    /// In another bucket: a requeue moved it.
    Moved,
    /// Nowhere: a wake had taken it out.
    Gone,
}

/// Buckets for a single thread of control (the host tests): plain cells, no locks.
pub struct LocalBuckets(Vec<core::cell::RefCell<Futexes>>, crate::sync::AtomicU64);

impl LocalBuckets {
    /// The least a table has: `MIN_BUCKETS`.
    pub fn new() -> Self {
        Self::with_buckets(MIN_BUCKETS)
    }

    /// `n` buckets (a power of two).
    pub fn with_buckets(n: usize) -> Self {
        assert!(n.is_power_of_two(), "the bucket count is a power of two");
        LocalBuckets(
            (0..n)
                .map(|b| core::cell::RefCell::new(Futexes::at(b as u32)))
                .collect(),
            crate::sync::AtomicU64::new(0),
        )
    }
}

impl Default for LocalBuckets {
    fn default() -> Self {
        Self::new()
    }
}

impl Buckets for LocalBuckets {
    fn count(&self) -> usize {
        self.0.len()
    }

    #[allow(clippy::indexing_slicing)] // INVARIANT: b < count(), the length of the vector
    fn with<R>(&self, b: usize, f: impl FnOnce(&mut Futexes) -> R) -> R {
        f(&mut self.0[b].borrow_mut())
    }

    fn requeue_epoch(&self) -> &crate::sync::AtomicU64 {
        &self.1
    }
}

#[cfg(all(test, not(any(loom, shuttle))))]
mod tests {
    use super::*;

    #[test]
    fn wake_is_fifo_counted_and_keyed() {
        let mut f = Futexes::new();
        for w in 1..=3 {
            assert!(f.wait((7, 0x1000), w).unwrap());
        }
        assert!(
            f.wait((8, 0x1000), 9).unwrap(),
            "another process, same address"
        );
        assert_eq!(
            f.wake((7, 0x2000), 5).unwrap().to_vec(),
            Vec::<u64>::new(),
            "another address"
        );
        assert_eq!(
            f.wake((9, 0x1000), 5).unwrap().to_vec(),
            Vec::<u64>::new(),
            "another process"
        );
        assert_eq!(
            f.wake((7, 0x1000), 2).unwrap().to_vec(),
            [1, 2],
            "oldest first, only as many as asked"
        );
        assert!(f.contains(3) && !f.contains(1));
        assert_eq!(f.wake((7, 0x1000), 0).unwrap().to_vec(), Vec::<u64>::new());
        assert_eq!(f.wake((7, 0x1000), 9).unwrap().to_vec(), [3]);
        assert_eq!(f.len(), 1);
        assert_eq!(f.wake((8, 0x1000), 1).unwrap().to_vec(), [9]);
        assert!(f.is_empty());
    }

    #[test]
    fn forget_removes_exactly_one_sleeper() {
        let mut f = Futexes::new();
        f.wait((1, 4), 10).unwrap();
        f.wait((1, 4), 11).unwrap();
        f.wait((1, 4), 12).unwrap();
        assert!(f.forget(11));
        assert!(!f.forget(11), "already gone");
        assert_eq!(f.wake((1, 4), 9).unwrap().to_vec(), [10, 12]);
    }

    #[test]
    fn a_process_ending_takes_its_sleepers_with_it() {
        let mut f = Futexes::new();
        f.wait((1, 4), 10).unwrap();
        f.wait((2, 4), 20).unwrap();
        f.wait((1, 8), 11).unwrap();
        let mut gone = f.forget_process(1);
        gone.sort();
        assert_eq!(gone, [10, 11]);
        assert_eq!(f.len(), 1);
        assert!(f.contains(20));
    }

    #[test]
    fn a_thread_waits_on_one_address_at_a_time() {
        let mut f = Futexes::new();
        assert!(f.wait((1, 4), 5).unwrap());
        assert!(
            !f.wait((1, 8), 5).unwrap(),
            "a second wait by the same thread is reported"
        );
        assert_eq!(
            f.wake((1, 4), 9).unwrap().to_vec(),
            Vec::<u64>::new(),
            "it moved"
        );
        assert_eq!(f.wake((1, 8), 9).unwrap().to_vec(), [5]);
    }

    #[test]
    fn the_table_keys_every_operation_to_its_bucket() {
        let t = FutexTable::new(LocalBuckets::new());
        // words that hash apart and words that collide behave the same: a key is a (process, address), never a bucket
        let keys: Vec<Key> = (0..300u64)
            .map(|i| Key::private(1 + i % 3, 0x1000 + 4 * i))
            .collect();
        for (i, &k) in keys.iter().enumerate() {
            assert!(t.wait_if(k, i as u64, || true).unwrap());
        }
        assert_eq!(t.len(), keys.len());
        let used: alloc::collections::BTreeSet<usize> =
            keys.iter().map(|&k| t.bucket_of(k)).collect();
        assert!(
            used.len() > MIN_BUCKETS / 2,
            "the hash spreads: {}",
            used.len()
        );
        assert!(
            !t.wait_if((1, 8), 999, || false).unwrap(),
            "a refused check queues nothing"
        );
        for (i, &k) in keys.iter().enumerate() {
            assert!(t.contains(k, i as u64));
            assert_eq!(
                t.wake(k, 5).unwrap().to_vec(),
                [i as u64],
                "only its own word's sleeper"
            );
        }
        assert!(t.is_empty());
    }

    #[test]
    fn a_process_ending_leaves_no_sleeper_in_any_bucket() {
        let t = FutexTable::new(LocalBuckets::new());
        for i in 0..100u64 {
            t.wait((1 + i % 2, 0x1000 + 4 * i), i).unwrap();
        }
        let mut gone = t.forget_process(1);
        gone.sort();
        assert_eq!(gone, (0..100u64).filter(|i| i % 2 == 0).collect::<Vec<_>>());
        assert_eq!(t.len(), 50);
    }

    #[test]
    fn a_wake_runs_its_action_with_the_sleepers_it_took() {
        let t = FutexTable::new(LocalBuckets::new());
        t.wait((1, 4), 7).unwrap();
        t.wait((1, 4), 8).unwrap();
        let mut seen: Vec<u64> = Vec::new();
        assert_eq!(
            t.wake_with((1, 4), 1, ALL_BITS, |w| seen.extend_from_slice(w)),
            1
        );
        assert_eq!(seen, [7]);
        assert_eq!(
            t.wake_with((1, 4), 5, ALL_BITS, |w| seen.extend_from_slice(w)),
            1
        );
        assert_eq!(seen, [7, 8]);
        assert_eq!(
            t.wake_with((1, 4), 5, ALL_BITS, |_| panic!("nobody left")),
            0
        );
    }

    /// OD227 point 7: a queue longer than a block (every thread waits on one word) keeps its order through wakes of one, removals and new
    /// sleepers, and hands a wake of all of them out a block at a time.
    #[test]
    fn a_queue_longer_than_a_block_stays_in_order() {
        let mut f = Futexes::new();
        let key = Key::private(1, 0x40);
        let n = 3 * crate::chunkvec::ChunkVec::<Waiter>::LEAF as u64 + 5;
        let mut model: alloc::collections::VecDeque<u64> = alloc::collections::VecDeque::new();
        for w in 0..n {
            f.wait(key, w).unwrap();
            model.push_back(w);
        }
        for round in 0..n / 2 {
            assert_eq!(
                f.wake(key, 1).unwrap().to_vec(),
                [model.pop_front().unwrap()]
            );
            if round % 7 == 0 {
                let gone = model[model.len() / 2];
                assert!(f.forget(gone));
                model.retain(|&w| w != gone);
            }
            if round % 3 == 0 {
                let w = n + round;
                f.wait(key, w).unwrap();
                model.push_back(w);
            }
        }
        let mut seen = Vec::new();
        let woken = f.wake(key, u64::MAX).unwrap();
        assert!(woken.slices().count() > 1, "handed out a block at a time");
        woken.slices().for_each(|s| seen.extend_from_slice(s));
        assert_eq!(seen, model.into_iter().collect::<Vec<_>>());
        assert!(f.is_empty());
    }

    /// `search_all`, the full pass that answers when the set of buckets cannot be had: finds a requeued sleeper, takes it out when asked, and says no for
    /// a thread that sleeps nowhere.
    #[test]
    fn a_full_pass_finds_a_requeued_sleeper() {
        let t = FutexTable::new(LocalBuckets::with_buckets(256));
        let (a, b) = (Key::private(1, 0x1000), Key::private(1, 0x2040));
        t.enqueue_if(a, (1, ALL_BITS), 7, || true).unwrap().unwrap();
        assert_eq!(t.requeue((a, b), (0, 1), || true, |_| {}), Ok(Some((0, 1))));
        assert_eq!(t.search_all(7, false), Some(b));
        assert_eq!(t.search_all(8, false), None);
        assert_eq!(t.search_all(7, true), Some(b));
        assert!(t.is_empty());
    }

    #[test]
    fn the_bucket_count_follows_the_harts_in_powers_of_two() {
        assert_eq!(buckets_for(0), 64);
        assert_eq!(buckets_for(1), 64);
        assert_eq!(buckets_for(4), 64);
        assert_eq!(buckets_for(5), 128);
        assert_eq!(buckets_for(16), 256);
        assert_eq!(buckets_for(64), 1024);
        assert_eq!(buckets_for(4096), 65536);
        assert_eq!(buckets_for(1 << 40), 65536, "capped at OD279's 4096 harts");
        for h in 0..=300 {
            let n = buckets_for(h);
            assert!(n.is_power_of_two() && n >= 64 && n >= 16 * h);
        }
    }
}
