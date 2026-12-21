//! The user-space ring of OD278 D4 (SIO1): the pure half of `rt::ring`. Records of a fixed number of 32-bit words go through shared memory from one
//! producer (or several: [`Kind::Mpsc`]) to one consumer, with head and tail indices read with acquire and written with release, and two doorbells:
//! the consumer's (data) and the producers' (room). The memory is the [`Mem`] trait (the processes' mapping in `rt`, atomics in the tests), so loom and
//! shuttle run this code (`kshared/tests/ring_concurrency.rs`).
//!
//! **The doorbell.** A side that is about to sleep says so in its waiting flag, fences, looks again, and only then sleeps ([`announce`]). The other side
//! publishes, fences, and reads the flag ([`rung`]): one of the two sees the other. A busy ring finds the flag clear and makes no system call. The generic
//! ring's ringer also clears the flag ([`claim`]), so a sleeper is rung once, and bumps a **bell word** before it wakes: a futex sleeps on the bell word
//! (not on an index: a producer of an MPSC ring moves the tail when it claims a slot, before it publishes, and a netring flag covers two rings).
//!
//! **The other side is not trusted.** Every offset comes from a [`Shape`] the caller states, never from shared memory; an index is used modulo the
//! capacity; a side keeps its own index to itself (the peer can only lie about the peer's); what cannot be so is a [`Violation`]; and no loop here
//! goes round without bound ([`SPINS`]) or panics on what it read.

/// Shared memory as the ring sees it: aligned 32-bit words. Offsets are bytes.
pub trait Mem {
    /// An acquire load of the word at `off` (a multiple of 4).
    fn load(&self, off: usize) -> u32;
    /// A release store.
    fn store(&self, off: usize, v: u32);
    /// A sequentially consistent fence: the doorbell handshake is a store-then-load pattern on both sides.
    fn fence(&self);
}

/// What the generic ring needs beyond [`Mem`].
pub trait AtomicMem: Mem {
    /// An acquire-release compare-and-swap; true if the word held `old` and now holds `new`.
    fn cas(&self, off: usize, old: u32, new: u32) -> bool;
    /// An acquire-release add.
    fn add(&self, off: usize, n: u32);
    /// The bytes of the region: a ring is made over it only if its [`Shape`] fits.
    fn bytes(&self) -> usize;
}

impl<M: Mem + ?Sized> Mem for &M {
    fn load(&self, off: usize) -> u32 {
        (**self).load(off)
    }
    fn store(&self, off: usize, v: u32) {
        (**self).store(off, v)
    }
    fn fence(&self) {
        (**self).fence()
    }
}

impl<M: AtomicMem + ?Sized> AtomicMem for &M {
    fn cas(&self, off: usize, old: u32, new: u32) -> bool {
        (**self).cas(off, old, new)
    }
    fn add(&self, off: usize, n: u32) {
        (**self).add(off, n)
    }
    fn bytes(&self) -> usize {
        (**self).bytes()
    }
}

// ------------------------------------------------------------------------------------------------------------ the flag protocol

/// The sleeper's half, after it found nothing to do: set the flag, fence, and look again. True: `blocked` still holds, so it may sleep on its
/// doorbell (which the other side rings, having seen the flag).
pub fn announce<M: Mem>(mem: &M, flag: usize, blocked: impl FnOnce() -> bool) -> bool {
    mem.store(flag, 1);
    mem.fence();
    // (`fault-ring-no-recheck` is a negative control: the sleeper trusts its look from before the flag)
    cfg!(feature = "fault-ring-no-recheck") || blocked()
}

/// A sole sleeper takes its flag back (it found work, or it woke). Never for a flag several sleepers share: it would hide the others.
pub fn withdraw<M: Mem>(mem: &M, flag: usize) {
    mem.store(flag, 0);
}

/// The ringer's half, **after** it published: does anybody say it sleeps? The fence orders the publish before the flag read.
pub fn rung<M: Mem>(mem: &M, flag: usize) -> bool {
    mem.fence();
    mem.load(flag) == 1
}

/// [`rung`], clearing the flag so that the sleeper is rung once. Only with a doorbell the sleeper cannot miss: a bumped bell word, or a queued packet.
pub fn claim<M: AtomicMem>(mem: &M, flag: usize) -> bool {
    rung(mem, flag) && mem.cas(flag, 1, 0)
}

// ------------------------------------------------------------------------------------------------------------ indices and records

/// Why something read from shared memory was refused.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Violation {
    /// An index claims more records than the capacity.
    BadIndices,
    /// A slot's sequence number is one no honest peer writes.
    BadSequence,
    /// The header does not describe the ring the caller asked for, or the region is too small for it.
    BadHeader,
    /// [`SPINS`] rounds without progress: the peer keeps changing what was just read.
    Contended,
}

/// Where a single-producer ring's two indices and records are: any layout over shared memory (`netring`'s, or a [`Shape`]'s).
#[derive(Clone, Copy, Debug)]
pub struct Indices {
    /// The producer's index: it only grows (wrapping), and is reduced modulo the capacity when used.
    pub tail: usize,
    /// The consumer's index.
    pub head: usize,
    pub records: usize,
    /// A power of two.
    pub capacity: u32,
    /// The words of one record.
    pub words: usize,
}

impl Indices {
    fn record(&self, index: u32) -> usize {
        at(
            self.records,
            index & self.capacity.wrapping_sub(1),
            self.words.wrapping_mul(4),
        )
    }

    /// The records between `head` and `tail`.
    pub fn used(&self, tail: u32, head: u32) -> Result<u32, Violation> {
        let n = tail.wrapping_sub(head);
        if n > self.capacity {
            Err(Violation::BadIndices)
        } else {
            Ok(n)
        }
    }

    /// Publish a record at `tail` (the producer's index; the consumer's is read from shared memory). The words are written before the index.
    /// `Ok(false)`: the ring is full. `rec` is `words` long (a shorter one leaves the rest of the slot as it was).
    pub fn put<M: Mem>(&self, mem: &M, tail: u32, rec: &[u32]) -> Result<bool, Violation> {
        if self.used(tail, mem.load(self.head))? >= self.capacity {
            return Ok(false);
        }
        write(mem, self.record(tail), self.words, rec);
        mem.store(self.tail, tail.wrapping_add(1));
        Ok(true)
    }

    /// Take the record at `head` (the consumer's index; the producer's is read from shared memory), copied out once. `Ok(false)`: empty.
    pub fn take<M: Mem>(&self, mem: &M, head: u32, out: &mut [u32]) -> Result<bool, Violation> {
        if self.used(mem.load(self.tail), head)? == 0 {
            return Ok(false);
        }
        read(mem, self.record(head), self.words, out);
        mem.store(self.head, head.wrapping_add(1));
        Ok(true)
    }
}

/// The offset of item `i` of `stride` bytes each from `base`. (A [`Shape`]'s sizes are far below any overflow, and a region checks every offset.)
fn at(base: usize, i: u32, stride: usize) -> usize {
    base.wrapping_add((i as usize).wrapping_mul(stride))
}

/// At most `words` words of `rec`, to `from`.
fn write<M: Mem>(mem: &M, from: usize, words: usize, rec: &[u32]) {
    for (i, w) in (0u32..).zip(rec.iter().take(words)) {
        mem.store(at(from, i, 4), *w);
    }
}

fn read<M: Mem>(mem: &M, from: usize, words: usize, out: &mut [u32]) {
    for (i, w) in (0u32..).zip(out.iter_mut().take(words)) {
        *w = mem.load(at(from, i, 4));
    }
}

// ------------------------------------------------------------------------------------------------------------ the ring of `rt::ring`

/// One producer, or several. (Several consumers have no use yet.)
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Spsc = 1,
    Mpsc = 2,
}

/// The header of a ring's region: what the creator writes, and the words both sides move, each on a 64-byte line of its own.
pub mod header {
    pub const MAGIC: usize = 0;
    pub const KIND: usize = 4;
    pub const CAPACITY: usize = 8;
    pub const WORDS: usize = 12;
    pub const TAIL: usize = 64;
    pub const HEAD: usize = 128;
    /// The consumer is about to sleep.
    pub const DATA_WAITING: usize = 192;
    /// A producer is about to sleep.
    pub const ROOM_WAITING: usize = 256;
    /// The consumer's bell word: bumped before it is woken.
    pub const DATA_BELL: usize = 320;
    /// The producers' bell word.
    pub const ROOM_BELL: usize = 384;
    /// The slots start here.
    pub const SLOTS: usize = 512;
    pub const MAGIC_VALUE: u32 = 0x3147_4e52; // "RNG1"
}

/// The most records a ring may hold.
pub const MAX_CAPACITY: u32 = 1 << 16;
/// The most words in one record.
pub const MAX_WORDS: usize = 1024;
/// Rounds a loop here may go without progress before it gives up ([`Violation::Contended`]).
pub const SPINS: u32 = 1 << 20;

/// The ring both sides agree on. An MPSC slot is a sequence word followed by the record: `pos` free for the producer that claims `pos`,
/// `pos + 1` published, `pos + capacity` taken (Vyukov's bounded queue).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Shape {
    kind: Kind,
    capacity: u32,
    words: usize,
}

impl Shape {
    /// `capacity` is a power of two up to [`MAX_CAPACITY`] (at least 2 for MPSC), `words` 1 to [`MAX_WORDS`].
    pub const fn new(kind: Kind, capacity: u32, words: usize) -> Option<Shape> {
        if !capacity.is_power_of_two()
            || capacity > MAX_CAPACITY
            || (capacity < 2 && matches!(kind, Kind::Mpsc))
            || words == 0
            || words > MAX_WORDS
        {
            return None;
        }
        Some(Shape {
            kind,
            capacity,
            words,
        })
    }

    pub const fn words(&self) -> usize {
        self.words
    }

    pub const fn capacity(&self) -> u32 {
        self.capacity
    }

    /// The bytes of one slot.
    const fn stride(&self) -> usize {
        self.words
            .wrapping_add(matches!(self.kind, Kind::Mpsc) as usize)
            .wrapping_mul(4)
    }

    /// The bytes of the region the ring needs.
    pub const fn bytes(&self) -> usize {
        (self.capacity as usize)
            .wrapping_mul(self.stride())
            .wrapping_add(header::SLOTS)
    }

    fn indices(&self) -> Indices {
        Indices {
            tail: header::TAIL,
            head: header::HEAD,
            records: header::SLOTS,
            capacity: self.capacity,
            words: self.words,
        }
    }

    fn slot(&self, pos: u32) -> usize {
        at(
            header::SLOTS,
            pos & self.capacity.wrapping_sub(1),
            self.stride(),
        )
    }

    /// Write an empty ring's header into `mem`. Only before anybody else uses it.
    pub fn create<M: AtomicMem>(&self, mem: &M) -> Result<(), Violation> {
        if mem.bytes() < self.bytes() {
            return Err(Violation::BadHeader);
        }
        for off in [
            header::TAIL,
            header::HEAD,
            header::DATA_WAITING,
            header::ROOM_WAITING,
            header::DATA_BELL,
            header::ROOM_BELL,
        ] {
            mem.store(off, 0);
        }
        if self.kind == Kind::Mpsc {
            for i in 0..self.capacity {
                mem.store(self.slot(i), i);
            }
        }
        mem.store(header::KIND, self.kind as u32);
        mem.store(header::CAPACITY, self.capacity);
        mem.store(header::WORDS, self.words as u32);
        mem.store(header::MAGIC, header::MAGIC_VALUE);
        Ok(())
    }

    fn check<M: AtomicMem>(&self, mem: &M) -> Result<(), Violation> {
        let ok = mem.bytes() >= self.bytes()
            && mem.load(header::MAGIC) == header::MAGIC_VALUE
            && mem.load(header::KIND) == self.kind as u32
            && mem.load(header::CAPACITY) == self.capacity
            && mem.load(header::WORDS) == self.words as u32;
        if ok {
            Ok(())
        } else {
            Err(Violation::BadHeader)
        }
    }
}

// ------------------------------------------------------------------------------------------------------------ doorbells

/// Why a wait returned.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Wait {
    /// The doorbell rang, or the bell word had already moved (spurious wakes are allowed: the caller looks again).
    Woken,
    /// The deadline passed.
    TimedOut,
}

/// One side's doorbells: how it wakes the other side and how it sleeps. A futex on the bell word, or a packet on a port.
pub trait Bell {
    type Error;
    /// A wake reaches one sleeper only (a packet on one port): such a doorbell cannot be what several producers sleep behind, so the blocking
    /// send of an MPSC ring refuses it.
    const ONE_SLEEPER: bool = false;
    /// Wake whoever sleeps on the bell word at `word` (the bump has been made).
    fn wake(&self, word: usize) -> Result<(), Self::Error>;
    /// Sleep while the bell word at `word` still reads `seen` (a port's waits for its packet), until `deadline` (the implementation's
    /// units; `u64::MAX`: none).
    fn wait(&self, word: usize, seen: u32, deadline: u64) -> Result<Wait, Self::Error>;
}

/// Why a send or a receive did not (wholly) happen.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Error<E> {
    /// `try_send`: no room.
    Full,
    TimedOut,
    /// A blocking send of an MPSC ring with a doorbell that wakes one sleeper ([`Bell::ONE_SLEEPER`]): one of two sleeping producers would
    /// never be rung. Nothing was sent.
    OneSleeper,
    Violation(Violation),
    /// The doorbell's wait failed; nothing was sent or received.
    Bell(E),
    /// **The record was sent (or received)**, but the peer could not be woken. Its flag is set again, so the next operation rings again.
    Unrung(E),
}

impl<E> From<Violation> for Error<E> {
    fn from(v: Violation) -> Error<E> {
        Error::Violation(v)
    }
}

/// Ring the peer if it says it sleeps.
fn ring<M: AtomicMem, B: Bell>(
    mem: &M,
    bell: &B,
    flag: usize,
    word: usize,
) -> Result<(), Error<B::Error>> {
    if !claim(mem, flag) {
        return Ok(());
    }
    mem.add(word, 1);
    bell.wake(word).map_err(|e| {
        mem.store(flag, 1);
        Error::Unrung(e)
    })
}

/// A producer. An SPSC ring has one, which keeps the tail to itself; an MPSC ring any number.
pub struct Producer<M: AtomicMem> {
    mem: M,
    shape: Shape,
    tail: u32,
}

impl<M: AtomicMem> Producer<M> {
    /// Over a ring [`Shape::create`] made (by this side or the other).
    pub fn attach(mem: M, shape: Shape) -> Result<Producer<M>, Violation> {
        shape.check(&mem)?;
        let tail = mem.load(header::TAIL);
        Ok(Producer { mem, shape, tail })
    }

    fn push(&mut self, rec: &[u32]) -> Result<bool, Violation> {
        match self.shape.kind {
            Kind::Spsc => {
                let sent = self.shape.indices().put(&self.mem, self.tail, rec)?;
                self.tail = self.tail.wrapping_add(u32::from(sent));
                Ok(sent)
            }
            Kind::Mpsc => {
                for _ in 0..SPINS {
                    let pos = self.mem.load(header::TAIL);
                    let slot = self.shape.slot(pos);
                    let ahead = self.mem.load(slot).wrapping_sub(pos) as i32;
                    if ahead == 0 {
                        if self.mem.cas(header::TAIL, pos, pos.wrapping_add(1)) {
                            write(&self.mem, slot.wrapping_add(4), self.shape.words, rec);
                            self.mem.store(slot, pos.wrapping_add(1));
                            return Ok(true);
                        }
                    } else if ahead < 0 {
                        return Ok(false);
                    } else if self.mem.load(header::TAIL) == pos {
                        // (a slot moves past `pos` only after the tail did)
                        return Err(Violation::BadSequence);
                    }
                }
                Err(Violation::Contended)
            }
        }
    }

    fn full(&self) -> bool {
        match self.shape.kind {
            Kind::Spsc => {
                self.shape
                    .indices()
                    .used(self.tail, self.mem.load(header::HEAD))
                    == Ok(self.shape.capacity)
            }
            Kind::Mpsc => {
                let pos = self.mem.load(header::TAIL);
                (self.mem.load(self.shape.slot(pos)).wrapping_sub(pos) as i32) < 0
            }
        }
    }

    /// Publish `rec` (`words` long) if there is room, and ring the consumer if it says it sleeps.
    pub fn try_send<B: Bell>(&mut self, rec: &[u32], bell: &B) -> Result<(), Error<B::Error>> {
        // (`fault-ring-flag-early` is a negative control: the flag is read before the publish)
        let early =
            cfg!(feature = "fault-ring-flag-early") && rung(&self.mem, header::DATA_WAITING);
        if !self.push(rec)? {
            return Err(Error::Full);
        }
        if cfg!(feature = "fault-ring-flag-early") {
            if early {
                self.mem.add(header::DATA_BELL, 1);
                bell.wake(header::DATA_BELL).map_err(Error::Unrung)?;
            }
            return Ok(());
        }
        ring(&self.mem, bell, header::DATA_WAITING, header::DATA_BELL)
    }

    /// [`Self::try_send`], sleeping while the ring is full.
    pub fn send<B: Bell>(
        &mut self,
        rec: &[u32],
        bell: &B,
        deadline: u64,
    ) -> Result<(), Error<B::Error>> {
        if B::ONE_SLEEPER && self.shape.kind == Kind::Mpsc {
            return Err(Error::OneSleeper);
        }
        for _ in 0..SPINS {
            match self.try_send(rec, bell) {
                Err(Error::Full) => {}
                r => return r,
            }
            let seen = self.mem.load(header::ROOM_BELL);
            if announce(&self.mem, header::ROOM_WAITING, || self.full()) {
                let woke = bell
                    .wait(header::ROOM_BELL, seen, deadline)
                    .map_err(Error::Bell)?;
                if woke == Wait::TimedOut {
                    return Err(Error::TimedOut);
                }
            } else if self.shape.kind == Kind::Spsc {
                withdraw(&self.mem, header::ROOM_WAITING);
            }
        }
        Err(Violation::Contended.into())
    }
}

/// The consumer: one.
pub struct Consumer<M: AtomicMem> {
    mem: M,
    shape: Shape,
    head: u32,
}

impl<M: AtomicMem> Consumer<M> {
    pub fn attach(mem: M, shape: Shape) -> Result<Consumer<M>, Violation> {
        shape.check(&mem)?;
        let head = mem.load(header::HEAD);
        Ok(Consumer { mem, shape, head })
    }

    fn pop(&mut self, out: &mut [u32]) -> Result<bool, Violation> {
        let got = match self.shape.kind {
            Kind::Spsc => self.shape.indices().take(&self.mem, self.head, out)?,
            Kind::Mpsc => {
                let slot = self.shape.slot(self.head);
                match self.mem.load(slot).wrapping_sub(self.head) {
                    0 => false,
                    1 => {
                        read(&self.mem, slot.wrapping_add(4), self.shape.words, out);
                        self.mem
                            .store(slot, self.head.wrapping_add(self.shape.capacity));
                        self.mem.store(header::HEAD, self.head.wrapping_add(1));
                        true
                    }
                    _ => return Err(Violation::BadSequence),
                }
            }
        };
        self.head = self.head.wrapping_add(u32::from(got));
        Ok(got)
    }

    /// Nothing to take (what is nonsense counts as something: the next receive reports it).
    pub fn is_empty(&self) -> bool {
        match self.shape.kind {
            Kind::Spsc => self.mem.load(header::TAIL) == self.head,
            Kind::Mpsc => self.mem.load(self.shape.slot(self.head)) == self.head,
        }
    }

    /// Take the next record into `out` if there is one, and ring a producer that says it sleeps for room. On [`Error::Unrung`] the record is in `out`.
    pub fn try_recv<B: Bell>(
        &mut self,
        out: &mut [u32],
        bell: &B,
    ) -> Result<bool, Error<B::Error>> {
        if !self.pop(out)? {
            return Ok(false);
        }
        ring(&self.mem, bell, header::ROOM_WAITING, header::ROOM_BELL)?;
        Ok(true)
    }

    /// For a consumer that sleeps in a wait of its own (its port): say that it is about to. True: the ring is empty and a producer will ring;
    /// false: there is something to take. Call [`Self::awake`] when the wait returns.
    pub fn announce(&self) -> bool {
        let sleep = announce(&self.mem, header::DATA_WAITING, || self.is_empty());
        if !sleep {
            self.awake();
        }
        sleep
    }

    pub fn awake(&self) {
        withdraw(&self.mem, header::DATA_WAITING);
    }

    /// [`Self::try_recv`], sleeping while the ring is empty.
    pub fn recv<B: Bell>(
        &mut self,
        out: &mut [u32],
        bell: &B,
        deadline: u64,
    ) -> Result<(), Error<B::Error>> {
        for _ in 0..SPINS {
            if self.try_recv(out, bell)? {
                return Ok(());
            }
            let seen = self.mem.load(header::DATA_BELL);
            if self.announce() {
                let woke = bell.wait(header::DATA_BELL, seen, deadline);
                self.awake();
                if woke.map_err(Error::Bell)? == Wait::TimedOut {
                    return Err(Error::TimedOut);
                }
            }
        }
        Err(Violation::Contended.into())
    }
}
