//! `setjmp` / `longjmp`: save and restore `ra`, `sp`, `s0`-`s11` and the callee-saved floating-point
//! registers `fs0`-`fs11` (the user ABI is lp64d since slice A: the compiler may keep a value in one
//! across the call). `jmp_buf` is 35 doublewords in the header: after the registers, the signal state of the frame (`sig::__os_setjmp_mark`: the parked
//! calls and the library depth, SGN2), which `longjmp` puts back, and whether `sigsetjmp` saved the mask, and the mask (SGN3).

/// The words of a `jmp_buf` (`setjmp.h` says the same): every buffer of the library's that `setjmp` writes is a [`JmpBuf`].
pub(crate) const JMP_BUF_WORDS: usize = 35;
pub(crate) type JmpBuf = [u64; JMP_BUF_WORDS];
/// The words that follow the registers: the signal words of the frame (`words::pack`), then the mask.
pub(crate) const WORDS_AT: usize = 26;
pub(crate) const MASK_SAVED_WORD: usize = WORDS_AT + crate::words::PACKED;
pub(crate) const MASK_WORD: usize = MASK_SAVED_WORD + 1;
const _: () = assert!(MASK_WORD + 1 == JMP_BUF_WORDS);

core::arch::global_asm!(
    r#"
    .section .text.setjmp,"ax",@progbits
    .globl setjmp
    .globl _setjmp
    .globl __os_setjmp_keep
    .globl siglongjmp
    .type setjmp,@function
    .type _setjmp,@function
    .type __os_setjmp_keep,@function
    .hidden __os_setjmp_mark
    .hidden __os_longjmp_mark
setjmp:
_setjmp:
    sd zero, {mask_saved}(a0)
__os_setjmp_keep:
    sd ra,   0(a0)
    sd sp,   8(a0)
    sd s0,  16(a0)
    sd s1,  24(a0)
    sd s2,  32(a0)
    sd s3,  40(a0)
    sd s4,  48(a0)
    sd s5,  56(a0)
    sd s6,  64(a0)
    sd s7,  72(a0)
    sd s8,  80(a0)
    sd s9,  88(a0)
    sd s10, 96(a0)
    sd s11, 104(a0)
    fsd fs0,  112(a0)
    fsd fs1,  120(a0)
    fsd fs2,  128(a0)
    fsd fs3,  136(a0)
    fsd fs4,  144(a0)
    fsd fs5,  152(a0)
    fsd fs6,  160(a0)
    fsd fs7,  168(a0)
    fsd fs8,  176(a0)
    fsd fs9,  184(a0)
    fsd fs10, 192(a0)
    fsd fs11, 200(a0)
    tail __os_setjmp_mark
    .size setjmp, .-setjmp
    .size _setjmp, .-_setjmp
    .size __os_setjmp_keep, .-__os_setjmp_keep

    .globl longjmp
    .globl _longjmp
    .type siglongjmp,@function
    .type longjmp,@function
    .type _longjmp,@function
siglongjmp:
longjmp:
_longjmp:
    mv s0, a0
    mv s1, a1
    call __os_longjmp_mark
    mv a0, s0
    mv a1, s1
    ld ra,   0(a0)
    ld sp,   8(a0)
    ld s0,  16(a0)
    ld s1,  24(a0)
    ld s2,  32(a0)
    ld s3,  40(a0)
    ld s4,  48(a0)
    ld s5,  56(a0)
    ld s6,  64(a0)
    ld s7,  72(a0)
    ld s8,  80(a0)
    ld s9,  88(a0)
    ld s10, 96(a0)
    ld s11, 104(a0)
    fld fs0,  112(a0)
    fld fs1,  120(a0)
    fld fs2,  128(a0)
    fld fs3,  136(a0)
    fld fs4,  144(a0)
    fld fs5,  152(a0)
    fld fs6,  160(a0)
    fld fs7,  168(a0)
    fld fs8,  176(a0)
    fld fs9,  184(a0)
    fld fs10, 192(a0)
    fld fs11, 200(a0)
    mv a0, a1
    bnez a0, 1f
    li a0, 1
1:
    ret
    .size siglongjmp, .-siglongjmp
    .size longjmp, .-longjmp
    .size _longjmp, .-_longjmp
"#,
    mask_saved = const MASK_SAVED_WORD * 8,
);
