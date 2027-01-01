//! A thread's signal words and what a handler's ways out do to them (`levels`), and the tables in the thread block of its
//! handlers, waits and stream holds (`table`, OD513). Apart from `waitcore` so that `rt`, which the daemons link, needs no
//! `alloc` for them; `waitcore` holds their tests.

#![no_std]
#![forbid(unsafe_code)]

pub mod levels;
pub mod table;
