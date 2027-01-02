// `crt1` of a dynamically linked C program (DL1): its entry, which the loader in `libos.so` jumps to once every module is loaded, relocated and initialised.
// It hands `main` to the library's one start, `__libos_start_main`, which does not return. A static program links the same start as Rust (`libos`'s rlibs).
    .section .text._start, "ax", @progbits
    .globl _start
    .type _start, @function
_start:
    li s0, 0            // (the end of every walk of frame records, `rt/src/trace.rs`)
    li ra, 0
    lla a0, main
    tail __libos_start_main
    .size _start, . - _start
