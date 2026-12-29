#ifndef _OS_SETJMP_H
#define _OS_SETJMP_H
/* ra, sp, s0-s11 */
typedef unsigned long jmp_buf[28]; /* ra, sp, s0-s11, fs0-fs11, then the frame's parked calls and library depth */
int setjmp(jmp_buf env) __attribute__((returns_twice));
int _setjmp(jmp_buf env) __attribute__((returns_twice));
void longjmp(jmp_buf env, int val) __attribute__((noreturn));
/* sigsetjmp saves the mask if asked (words 28 and 29), and siglongjmp puts it back (SGN3). */
typedef unsigned long sigjmp_buf[30];
void __os_sigsetjmp_mask(sigjmp_buf env, int savemask);
void siglongjmp(sigjmp_buf env, int val) __attribute__((noreturn));
#define sigsetjmp(env, savemask) (__os_sigsetjmp_mask((env), (savemask)), setjmp(env))
#endif
