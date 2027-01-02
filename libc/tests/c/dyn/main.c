/* `cdyn` (DL1): a dynamically linked C program with two libraries of its own (`dyn.h`). It is built for the OS with `libc/crt/crt1.S` against `libos.so`
 * (`scripts/build_dynamic.py`) and for a host with its own C library and loader, and both print `cdyn.expected`: data of another module reached through the
 * GOT (no copy relocation: `environ` and `stdout` are one variable each), calls through the PLT, relocated pointers, thread-locals of the program and of a
 * library in two threads, and constructors and destructors in dependency order. Nothing is ordered by time. */
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

/* (the program reaches `a_tls` by the initial-exec model, so a static TLS offset of another module is relocated, `R_RISCV_TLS_TPREL64`) */
#define A_TLS_MODEL __attribute__((tls_model("initial-exec")))
#include "dyn.h"

extern char **environ;

static _Thread_local int own = 5;
/* (neither static nor const, so that the compiler keeps the words and reads them) */
int *words[] = {&a_data};          /* a word of the program relocated against a library */
const char *names[] = {"one", "two"}; /* and against itself */

__attribute__((constructor)) static void main_init(void) {
    printf("main init\n");
    fflush(stdout);
    a_note('m');
}
__attribute__((destructor)) static void main_fini(void) {
    printf("main fini\n");
    fflush(stdout);
}

static void at_exit(void) { printf("atexit\n"); }

static void *run(void *arg) {
    (void)arg;
    own += 1;
    int bumped = a_bump();
    printf("thread: own=%d lib=%d same=%d\n", own, bumped, b_tls_address() == &a_tls);
    return NULL;
}

/* (arithmetic the compiler calls its builtins for on RISC-V: `long double` is quad precision in software, and a 128-bit division is a call) */
static volatile long double quarter = 0.25L;
static volatile __int128 wide = 1000000, by = 7;

int main(void) {
    printf("init order: %s\n", a_order());
    printf("data: %d self=%d word=%d\n", a_data, a_self == &a_data, words[0] == &a_data);
    printf("sum: %d\n", b_sum());
    printf("strlen: %zu same=%d\n", b_len(names[1]), b_len == strlen);
    char set[] = "DYN_MARK=here";
    int added = putenv(set) == 0, seen = 0;
    for (char **e = environ; *e; e++)
        if (strcmp(*e, "DYN_MARK=here") == 0) seen = 1;
    printf("environ: put=%d seen=%d\n", added, seen);
    fprintf(stdout, "stdout: one stream\n");
    char copy[16] = {0};
    volatile size_t len = 6;
    memcpy(copy, "copied", len);
    printf("builtins: %d %d %s\n", (int)(quarter * 28), (int)(wide / by), copy);
    pthread_t t;
    if (pthread_create(&t, NULL, run, NULL) != 0 || pthread_join(t, NULL) != 0) {
        printf("no thread\n");
        return 1;
    }
    printf("main: own=%d lib=%d same=%d\n", own, a_bump(), b_tls_address() == &a_tls);
    atexit(at_exit);
    return 0;
}
