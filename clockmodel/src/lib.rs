//! The wall-clock model (FS-SPEC section 7). `clockd` reads a hardware RTC and the kernel's monotonic clock together and publishes the result as
//! the clock page ([`page`]), from which every program computes the time. Between steps the time never goes backwards; a correction is a **step**,
//! a new generation of the page, which the programs are told of (SGN5: no slewing). A reading that differs from the page by less than
//! [`STEP_MIN`] is left alone.
#![no_std]
#![forbid(unsafe_code)]

pub mod page;

use page::Params;

/// A reading of the source closer to the clock than this changes nothing: the RTC and the monotonic clock are read one after the other.
pub const STEP_MIN: u64 = 100_000_000;

/// How far to trust the time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quality {
    /// No source: the time counts from the epoch at boot.
    Unset,
    /// Read from a hardware clock.
    FromRtc,
    /// Set by a client that may, or by a time-synchronisation one.
    Synced,
}

#[derive(Debug, Clone, Copy)]
pub struct ClockModel {
    params: Params,
    quality: Quality,
}

impl ClockModel {
    /// A clock with no source: the wall time is the monotonic time.
    pub fn unset() -> ClockModel {
        ClockModel {
            params: Params {
                generation: 0,
                offset: 0,
                ppb: 0,
            },
            quality: Quality::Unset,
        }
    }

    pub fn quality(&self) -> Quality {
        self.quality
    }

    /// What the page is to say.
    pub fn params(&self) -> Params {
        self.params
    }

    /// The wall time at monotonic time `mono`.
    pub fn now(&self, mono: u64) -> u64 {
        self.params.wall(mono)
    }

    fn step(&mut self, wall: u64, mono: u64) {
        self.params.offset = self.params.offset_for(wall, mono);
        self.params.generation = self.params.generation.wrapping_add(1);
    }

    /// The hardware clock says it is `wall` at monotonic time `mono`: a step if it is [`STEP_MIN`] or more away, and nothing once the time has
    /// been set by a client ([`set`](Self::set) outranks the device). True if the clock stepped.
    pub fn sync(&mut self, wall: u64, mono: u64) -> bool {
        if self.quality == Quality::Synced {
            return false;
        }
        let first = self.quality == Quality::Unset;
        self.quality = Quality::FromRtc;
        if !first && self.now(mono).abs_diff(wall) < STEP_MIN {
            return false;
        }
        self.step(wall, mono);
        true
    }

    /// `clock_settime`: it is `wall` at monotonic time `mono`. Always a step.
    pub fn set(&mut self, wall: u64, mono: u64) {
        self.quality = Quality::Synced;
        self.step(wall, mono);
    }
}
