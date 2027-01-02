/* `dyntest` (DL1): what the dynamic loader's suite tests need of a program beside `cdyn`'s transcript, one mode a test (`argv[1]`). It is a dynamic program
 * with one library, `libdyna.so`. It is the OS's alone: no host builds it (`__os_test_mapping_handles` is a test hook of `libos.so`, `os_panic` its own). */
#include <errno.h>
#include <os.h>
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <unistd.h>

#include "dyn.h"

int __os_test_mapping_handles(const void *addr, unsigned long *max_perms);

/* ---- relro: a relocated word of the program's and of a library's cannot be written, made writable, or reached through a handle ---- */

/* (not static: kept, and read through memory) */
int *const ro_words[] = {&a_data};

static int relro(const char *who, int *const *words) {
    volatile int *const *at = (volatile int *const *)words;
    if (*at != &a_data) {
        printf("%s: not relocated\n", who);
        return 1;
    }
    unsigned long page = (unsigned long)words & ~4095UL, max = 0;
    int handles = __os_test_mapping_handles(words, &max);
    errno = 0;
    int raised = mprotect((void *)page, 4096, PROT_READ | PROT_WRITE);
    int refused = errno == EACCES;
    fflush(stdout);
    pid_t child = fork();
    if (child == 0) {
        *(int *volatile *)words = 0;
        _exit(0);
    }
    int status = 0;
    if (child < 0 || waitpid(child, &status, 0) != child) return 1;
    printf("%s: writable-at-most=%lu handles=%d protect=%d EACCES=%d store=%s\n", who, max & 2, handles, raised, refused,
           WIFSIGNALED(status) && WTERMSIG(status) == SIGSEGV ? "SIGSEGV" : "made");
    return 0;
}

/* ---- tls: a library's thread-local is each thread's own, from its initial value, in threads made one after another and side by side ---- */

static pthread_barrier_t together;

static void *bumps(void *arg) {
    long n = (long)arg;
    int first = a_bump();
    pthread_barrier_wait(&together);
    int last = first;
    for (long i = 0; i < n; i++) last = a_bump();
    return (void *)(long)(first * 1000 + last);
}

/* (the library's word and the program's are one) */
__attribute__((noinline)) static int tls_is_one(void) {
    int before = a_tls;
    return a_bump() == before + 1 && a_tls == before + 1;
}

static int tls(void) {
    pthread_t t[3];
    printf("main: %d\n", a_bump());
    if (pthread_barrier_init(&together, NULL, 3) != 0) return 1;
    for (long i = 0; i < 3; i++)
        if (pthread_create(&t[i], NULL, bumps, (void *)(i + 1)) != 0) return 1;
    for (int i = 0; i < 3; i++) {
        void *r;
        if (pthread_join(t[i], &r) != 0) return 1;
        printf("thread %d: %ld then %ld\n", i, (long)r / 1000, (long)r % 1000);
    }
    printf("main: %d\n", a_bump());
    printf("same: %d\n", tls_is_one());
    return 0;
}

/* ---- fork and exec ---- */

static int forks(char **argv) {
    a_data = 8;
    printf("parent: %d\n", a_bump());
    fflush(stdout);
    pid_t child = fork();
    if (child == 0) {
        a_data = 9;
        printf("child: data=%d tls=%d\n", *ro_words[0], a_bump());
        fflush(stdout);
        char *next[] = {argv[0], "execed", NULL};
        execv("/bin/dyntest", next);
        printf("child: no exec: %s\n", strerror(errno));
        _exit(1);
    }
    int status = 0;
    if (child < 0 || waitpid(child, &status, 0) != child) return 1;
    printf("parent: data=%d tls=%d child exited %d\n", *ro_words[0], a_bump(), WIFEXITED(status) ? WEXITSTATUS(status) : -1);
    return 0;
}

/* ---- trace: a panic under a call that goes through a library ---- */

__attribute__((noinline)) static void trace_leaf(void) { os_panic("on purpose", 10); }
__attribute__((noinline)) static void trace_mid(void) {
    a_call(trace_leaf);
    printf("unreached\n");
}

/* ---- exit: from a library's constructor (`early`, `liba.c`), and from the program's destructor (`dtor-exit`) ---- */

static int exit_in_fini;

__attribute__((destructor)) static void program_fini(void) {
    printf("program fini\n");
    if (exit_in_fini) exit(5);
}

int main(int argc, char **argv) {
    const char *mode = argc > 1 ? argv[1] : "";
    if (strcmp(mode, "hello") == 0) {
        printf("hello from a dynamic C program, data %d\n", a_data);
        return 0;
    }
    /* (DL9: stay, so that many instances are alive at once and what each holds can be read: say so, then read to the end of input) */
    if (strcmp(mode, "hold") == 0) {
        puts("ready");
        fflush(stdout);
        char c;
        while (read(0, &c, 1) > 0) {
        }
        return 0;
    }
    if (strcmp(mode, "relro") == 0) return relro("program", ro_words) | relro("library", a_ro);
    if (strcmp(mode, "tls") == 0) return tls();
    if (strcmp(mode, "fork") == 0) return forks(argv);
    if (strcmp(mode, "execed") == 0) {
        printf("execed: data=%d tls=%d\n", a_data, a_bump());
        return 7;
    }
    if (strcmp(mode, "trace") == 0) trace_mid();
    if (strcmp(mode, "dtor-exit") == 0) {
        exit_in_fini = 1;
        return 0;
    }
    return 2;
}
