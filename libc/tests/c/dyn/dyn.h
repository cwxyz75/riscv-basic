/* The two test libraries of the dynamic C program `cdyn` (DL1): `libdyna.so` needs `libos.so`, `libdynb.so` needs `libdyna.so` and `libos.so`, and the
 * program needs all three (the diamond). See `main.c`. */
#include <stddef.h>

extern int a_data;                /* in `libdyna.so`: the program and `libdynb.so` reach it through their GOTs */
extern int *a_self;               /* `&a_data`, a relocated word in `libdyna.so`'s data */
#ifndef A_TLS_MODEL
#define A_TLS_MODEL
#endif
extern _Thread_local int a_tls A_TLS_MODEL; /* in `libdyna.so`, reached by all three modules */
int a_bump(void);                 /* `++a_tls` */
void a_note(char c);              /* a constructor's mark */
const char *a_order(void);        /* the marks, in the order the constructors ran */

extern size_t (*b_len)(const char *); /* in `libdynb.so`: `strlen`, a word relocated against `libos.so` */
int b_sum(void);                  /* `a_data + a_bump()`: a call and two data references from one library into another */
int *b_tls_address(void);         /* where `libdynb.so` finds `a_tls` for the calling thread */
extern int *const a_ro[];         /* `&a_data` in `libdyna.so`'s RELRO */
void a_call(void (*f)(void));     /* calls `f` from `libdyna.so` */
