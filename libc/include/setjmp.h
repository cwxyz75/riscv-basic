#ifndef _OS_SETJMP_H
#define _OS_SETJMP_H
/* ra, sp, s0-s11, fs0-fs11; the frame's signal words (parked calls, library depth and the rest); whether the mask was saved, and the mask. One layout for both types, as on Linux:
 * longjmp puts back a mask that sigsetjmp saved. */
typedef unsigned long jmp_buf[35];
typedef jmp_buf sigjmp_buf;
int setjmp(jmp_buf env) __attribute__((returns_twice));
int _setjmp(jmp_buf env) __attribute__((returns_twice));
void longjmp(jmp_buf env, int val) __attribute__((noreturn));
void _longjmp(jmp_buf env, int val) __attribute__((noreturn));
unsigned long *__os_sigsetjmp_mask(sigjmp_buf env, int savemask);
int __os_setjmp_keep(unsigned long *env) __attribute__((returns_twice));
void siglongjmp(sigjmp_buf env, int val) __attribute__((noreturn));
#define sigsetjmp(env, savemask) __os_setjmp_keep(__os_sigsetjmp_mask((env), (savemask)))
#endif
