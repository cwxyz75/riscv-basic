//! What a random service does with a read, by whether its generator has a seed (NR13): the decision, kept out of the driver so that a host test can walk it.
//!
//! The generator is `Seeding` until the device's first answer arrives, then `Seeded` for good, or `Cannot` (there is no device, or it never gave a seed) for
//! good: nothing changes a generator that cannot be seeded, so it keeps saying so. A read that waits for the seed is held while `Seeding`; one that does not
//! is told `Seeding` at once.

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State {
    Seeding,
    Seeded,
    Cannot,
}

/// What to do with a read.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Admit {
    /// Answer it from the generator.
    Serve,
    /// Answer `NOT_SEEDED`: the generator never will be.
    Cannot,
    /// Answer `SEEDING` at once: a read that does not wait, before the seed.
    NotYet,
    /// Hold it until [`Gate::seeded`] or [`Gate::failed`].
    Hold,
}

#[derive(Clone, Copy, Debug)]
pub struct Gate(State);

impl Gate {
    /// A generator whose seed is on its way (`asked`: a read of the device is out) or can never come (no device).
    pub const fn new(asked: bool) -> Gate {
        Gate(if asked { State::Seeding } else { State::Cannot })
    }

    pub fn admit(&self, nowait: bool) -> Admit {
        match (self.0, nowait) {
            (State::Seeded, _) => Admit::Serve,
            (State::Cannot, _) => Admit::Cannot,
            (State::Seeding, true) => Admit::NotYet,
            (State::Seeding, false) => Admit::Hold,
        }
    }

    /// The seed arrived: the held reads are to be served. `false` if the generator was past seeding already (nothing was held).
    pub fn seeded(&mut self) -> bool {
        let was = self.0 == State::Seeding;
        if self.0 != State::Cannot {
            self.0 = State::Seeded;
        }
        was
    }

    /// The device failed to give a seed: the held reads are to be refused, and so is every later one. After a seed it changes nothing (the generator goes on
    /// with what it has): `false`.
    pub fn failed(&mut self) -> bool {
        if self.0 == State::Seeding {
            self.0 = State::Cannot;
            true
        } else {
            false
        }
    }
}
