//! The C library's formatting and parsing cores (S7c): the `printf` family's engine, `strtod`,
//! `strtol` and `strtoul`. Pure functions over bytes (`no_std` + `alloc`, `forbid(unsafe_code)`);
//! the C-ABI layer in `libc/` feeds them from `va_list`s and C strings. They are tested on the host
//! by differential comparison against the host's own libc (`tests/differential.rs`).
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod getopt;
pub mod getopt_long;
pub mod glob;
pub mod mb;
mod parse;
mod printf;
pub mod scan;
pub mod sigrt;
pub mod sigtab;
pub mod sigwait;
pub mod time;

pub use parse::{strtod, strtol, strtoul, ParsedFloat, ParsedInt, ParsedUInt};
pub use printf::{format, Args, FmtError, Len};
