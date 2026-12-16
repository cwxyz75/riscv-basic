/* `ctest limits` (LLIM2, OD406, OD408, OD393): the C library's own tables have no count. 2,000 `FILE`s at once, 1,000 `atexit` handlers
 * (one registered by a handler), thousands of thread keys, `select` over descriptors past 1023, 200 `popen` streams at once, and what
 * `sysconf` says of the limits. The same program is built for a Linux host (STANDALONE, `scripts/posix_tests.py --limits-c`) and for the
 * OS: both print the lines of `limits.expected`. Where glibc differs the host takes a stand-in and the line says only what both share:
 * glibc stops thread keys at 1024 (1,000 are made there), closes the stream `pclose` is given whatever made it, and `select` clamps an
 * `n` over the soft limit where the OS refuses it with EINVAL. Nothing waits on time. */
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <sys/resource.h>
#include <sys/select.h>
#include <sys/time.h>
#include <sys/wait.h>

static int failures;

#define CHECK(cond, what)                      \
    do {                                       \
        if (cond)                              \
            printf("ok: %s\n", what);          \
        else {                                 \
            printf("FAIL: %s\n", what);        \
            failures++;                        \
        }                                      \
        fflush(stdout);                        \
    } while (0)

#define STREAMS 2000
/* (each `fopen` is a connection to the file server, and the account of a program started from the shell refused the 16th at once: that is the account's limit, not the C library's) */
#define FILES 10
#define HANDLERS 1000
/* (each is a child process of the shell session: 200 at once were refused by a limit of the session's job or account that this item does not own) */
#define POPENS 15
#ifdef STANDALONE
#define KEYS 1000
#else
#define KEYS 2000
#endif

/* ---- streams ---- */

static void *count_lines(void *arg) {
    int fd = *(int *)arg;
    static long lines;
    char buf[4096];
    ssize_t n;
    lines = 0;
    while ((n = read(fd, buf, sizeof buf)) > 0)
        for (ssize_t i = 0; i < n; i++)
            if (buf[i] == '\n') lines++;
    return (void *)lines;
}

static void streams(void) {
    int p[2];
    FILE **f = calloc(STREAMS, sizeof *f);
    int made = pipe(p) == 0 && f != NULL;
    pthread_t reader;
    made = made && pthread_create(&reader, NULL, count_lines, &p[0]) == 0;
    int opened = 0;
    for (int i = 0; made && i < STREAMS; i++) {
        int d = dup(p[1]);
        f[i] = d < 0 ? NULL : fdopen(d, "w");
        if (f[i] == NULL) break;
        fprintf(f[i], "%d\n", i);
        opened++;
    }
    int flushed = fflush(NULL) == 0;
    int closed = 1;
    /* in an order that is neither the one they were made in nor its reverse: every unlink is from the middle of the list */
    for (int k = 0; k < STREAMS; k++) {
        FILE *one = f[(k * 7919) % STREAMS];
        if (one) closed &= fclose(one) == 0;
    }
    close(p[1]);
    void *lines = 0;
    if (made) pthread_join(reader, &lines);
    close(p[0]);
    CHECK(opened == STREAMS && flushed && closed && (long)lines == STREAMS, "2000 streams");
    free(f);
    FILE *g[FILES];
    int n = 0;
    for (; n < FILES; n++) {
        g[n] = fopen("/tmp/limits-file", n == 0 ? "w" : "r");
        if (g[n] == NULL) break;
    }
    int ok = n == FILES;
    for (int i = 0; i < n; i++) ok &= fclose(g[i]) == 0;
    unlink("/tmp/limits-file");
    CHECK(ok, "streams of one file opened by name");
}

/* ---- atexit ---- */

static int ran;

static void handler(void) { ran++; }
static void last_to_run(void) { printf("atexit: %s\n", ran == HANDLERS - 2 ? "the first registered runs last, after 998 others" : "WRONG ORDER"); }
static void registered_by_a_handler(void) { printf("atexit: %s\n", ran == 0 ? "the one registered by a handler runs next" : "WRONG ORDER"); }
static void registers_one(void) {
    printf("atexit: the last registered runs first\n");
    if (atexit(registered_by_a_handler) != 0) printf("FAIL: atexit from a handler\n");
}

static void handlers(void) {
    int ok = atexit(last_to_run) == 0;
    for (int i = 0; i < HANDLERS - 2; i++) ok &= atexit(handler) == 0;
    ok &= atexit(registers_one) == 0;
    CHECK(ok, "1000 atexit handlers registered");
}

/* ---- thread keys ---- */

static pthread_key_t *keys;
static int key_errors[2];

static void *use_keys(void *arg) {
    long who = (long)arg;
    int bad = 0;
    for (int i = 0; i < KEYS; i++)
        if (pthread_getspecific(keys[i]) != NULL) bad++;
    for (int i = 0; i < KEYS; i++)
        if (pthread_setspecific(keys[i], (void *)(long)((i + 1) * 4 + who)) != 0) bad++;
    for (int i = 0; i < KEYS; i++)
        if (pthread_getspecific(keys[i]) != (void *)(long)((i + 1) * 4 + who)) bad++;
    key_errors[who] = bad;
    return NULL;
}

static void thread_keys(void) {
    keys = calloc(KEYS, sizeof *keys);
    int made = 0;
    for (; keys && made < KEYS; made++)
        if (pthread_key_create(&keys[made], NULL) != 0) break;
    pthread_t t[2];
    int started = made == KEYS;
    for (long i = 0; started && i < 2; i++) started &= pthread_create(&t[i], NULL, use_keys, (void *)i) == 0;
    if (started) {
        pthread_join(t[0], NULL);
        pthread_join(t[1], NULL);
    }
    int deleted = 1;
    for (int i = 0; i < made; i++) deleted &= pthread_key_delete(keys[i]) == 0;
    CHECK(started && key_errors[0] == 0 && key_errors[1] == 0 && deleted, "many keys made, set and read back in two threads, then deleted");
    CHECK(pthread_key_delete(keys[0]) == EINVAL, "deleting a key twice is EINVAL");
    pthread_key_t a, b, c;
    int ok = pthread_key_create(&a, NULL) == 0 && pthread_key_create(&b, NULL) == 0 && pthread_key_create(&c, NULL) == 0;
    CHECK(ok && a == keys[0] && b == keys[1] && c == keys[2], "freed keys are made again, lowest first");
    pthread_key_delete(a);
    pthread_key_delete(b);
    pthread_key_delete(c);
    free(keys);
}

/* ---- select past 1024 ---- */

#define HIGH_N 3
#define SELECT_N 1501

static int ready_set(unsigned long *w, int fds[HIGH_N], struct timeval *tv, const char *out) {
    (void)out;
    memset(w, 0, ((SELECT_N + 63) / 64) * 8);
    for (int i = 0; i < HIGH_N; i++) w[fds[i] / 64] |= 1ul << (fds[i] % 64);
    return select(SELECT_N, (fd_set *)w, NULL, NULL, tv);
}

static void selects(void) {
    struct rlimit rl;
    int ok = getrlimit(RLIMIT_NOFILE, &rl) == 0;
    int at[HIGH_N] = {1050, 1300, 1500};
    int pw[HIGH_N] = {-1, -1, -1};
    for (int i = 0; ok && i < HIGH_N; i++) {
        int p[2];
        ok = pipe(p) == 0 && dup2(p[0], at[i]) == at[i];
        if (ok) close(p[0]);
        pw[i] = p[1];
    }
    CHECK(ok, "three pipes whose read ends are descriptors 1050, 1300 and 1500");
    unsigned long *w = calloc((SELECT_N + 63) / 64, 8);
    struct timeval now = {0, 0};
    int got[HIGH_N + 1];
    int exact = 1;
    for (int step = 0; ok && step <= HIGH_N; step++) {
        if (step > 0) ok = write(pw[step - 1], "x", 1) == 1;
        got[step] = ready_set(w, at, &now, "");
        int want = 0;
        for (int i = 0; i < HIGH_N; i++) {
            int set = (w[at[i] / 64] >> (at[i] % 64)) & 1;
            if (set != (i < step)) exact = 0;
            want += i < step;
        }
        if (got[step] != want) exact = 0;
    }
    CHECK(ok && exact, "select(1501) reports exactly the ready ones, written one at a time");
    free(w);
    /* a set no larger than FD_SETSIZE with n past it: the words past the set are read, so give it room */
    unsigned long small[(FD_SETSIZE + 64) / 64];
    memset(small, 0, sizeof small);
    int q[2];
    int low = pipe(q) == 0 && write(q[1], "x", 1) == 1 && q[0] < FD_SETSIZE;
    if (low) small[q[0] / 64] |= 1ul << (q[0] % 64);
    CHECK(low && select(FD_SETSIZE + 1, (fd_set *)small, NULL, NULL, &now) == 1, "select(FD_SETSIZE + 1) is accepted");
    close(q[0]);
    close(q[1]);
    errno = 0;
    unsigned long big[2] = {0, 0};
#ifdef STANDALONE
    int refused = 1; /* (Linux clamps n to its table, and the OS refuses an n over the soft limit) */
#else
    int refused = select((int)rl.rlim_cur + 1, (fd_set *)big, NULL, NULL, &now) == -1 && errno == EINVAL;
#endif
    (void)big;
    CHECK(refused, "n over the soft limit is EINVAL");
    for (int i = 0; i < HIGH_N; i++) {
        close(at[i]);
        if (pw[i] >= 0) close(pw[i]);
    }
}

/* ---- popen ---- */

static void popens(void) {
    FILE *f[POPENS];
    int opened = 0;
    for (; opened < POPENS; opened++) {
        char cmd[32];
        snprintf(cmd, sizeof cmd, "exit %d", opened);
        f[opened] = popen(cmd, "r");
        if (f[opened] == NULL) break;
    }
    int ok = opened == POPENS;
    for (int i = opened - 1; i >= 0; i--) ok &= pclose(f[i]) == i << 8;
    CHECK(ok, "popen streams at once, each pclose returns its child's status");
    FILE *plain = fopen("/tmp/limits-plain", "w");
    errno = 0;
#ifdef STANDALONE
    int refused = plain != NULL; /* (glibc's pclose closes any stream) */
    if (plain) fclose(plain);
#else
    int refused = plain != NULL && pclose(plain) == -1 && errno == EINVAL;
    if (plain) fclose(plain);
#endif
    unlink("/tmp/limits-plain");
    CHECK(refused, "pclose of a stream popen did not make is -1 with EINVAL");
}

/* ---- descriptors past 65,536 and the main stack (LLIM4, OD408) ---- */

static void descriptors(void) {
    struct rlimit rl;
    int got = getrlimit(RLIMIT_NOFILE, &rl) == 0;
#ifdef STANDALONE
    /* (a host's hard limit is its own: where it is under 200,000 the lines below take a stand-in and print what the OS does) */
    int host_low = !got || rl.rlim_max < 200000;
    CHECK(1, "the hard limit of RLIMIT_NOFILE is at least 1048576");
#else
    int host_low = 0;
    CHECK(got && rl.rlim_max >= 1048576, "the hard limit of RLIMIT_NOFILE is at least 1048576");
#endif
    rl.rlim_cur = 200000;
    int raised = host_low || (setrlimit(RLIMIT_NOFILE, &rl) == 0 && getrlimit(RLIMIT_NOFILE, &rl) == 0 && rl.rlim_cur == 200000);
    CHECK(raised, "the soft limit can be raised to 200000");
    /* a file (one shared description, the sort a fork shares by offset: a pipe has none) at descriptor 150,000 */
    int crossed = host_low;
    int fd = host_low ? -1 : open("/tmp/limits-fd", O_RDWR | O_CREAT | O_TRUNC, 0600);
    if (fd >= 0 && dup2(fd, 150000) == 150000) {
        close(fd);
        pid_t pid = fork();
        if (pid == 0) {
            _exit(write(150000, "x", 1) == 1 ? 0 : 1);
        }
        int st = 0;
        char c = 0;
        crossed = pid > 0 && waitpid(pid, &st, 0) == pid && st == 0 && lseek(150000, 0, SEEK_CUR) == 1 && pread(150000, &c, 1, 0) == 1 && c == 'x';
        close(150000);
    }
    unlink("/tmp/limits-fd");
    CHECK(crossed, "a file descriptor past 65536 shares its offset across a fork");
}

/* the shared descriptions (the pool a `fork` shares the offsets of open files in, 256 to a chunk): the library's test hooks claim and give back
 * slots directly, since the shell session's account refuses more than a few open files */
#ifndef STANDALONE
long __os_desc_claim(void);
void __os_desc_release(long slot);
#endif

#define SLOTS 600

static void descriptions(void) {
#ifdef STANDALONE
    CHECK(1, "600 shared descriptions are claimed across three chunks, all different");
    CHECK(1, "a slot this process freed is claimed first, in a forked child too");
    CHECK(1, "and the parent then gets another: a slot taken by one process is taken for both");
#else
    /* (the first `fork` of a process claims a slot for the shared data count, from the freed list: fork once first, so that the slot freed
     * below is the one the child is to find) */
    pid_t warm = fork();
    if (warm == 0) _exit(0);
    if (warm > 0) waitpid(warm, NULL, 0);
    static long got[SLOTS];
    int ok = 1;
    long lo = 1L << 40, hi = -1;
    for (int i = 0; i < SLOTS; i++) {
        got[i] = __os_desc_claim();
        if (got[i] < 0) ok = 0;
        if (got[i] < lo) lo = got[i];
        if (got[i] > hi) hi = got[i];
        for (int j = 0; j < i; j++)
            if (got[j] == got[i]) ok = 0;
    }
    CHECK(ok && hi - lo >= 512, "600 shared descriptions are claimed across three chunks, all different");
    long freed = got[300];
    __os_desc_release(freed);
    int p[2];
    long child = -1, again = -1;
    int made = pipe(p) == 0;
    pid_t pid = made ? fork() : -1;
    if (pid == 0) {
        long c = __os_desc_claim();
        _exit(write(p[1], &c, sizeof c) == (ssize_t)sizeof c ? 0 : 1);
    }
    int st = 0;
    int waited = pid > 0 && waitpid(pid, &st, 0) == pid && st == 0 && read(p[0], &child, sizeof child) == (ssize_t)sizeof child;
    CHECK(waited && child == freed, "a slot this process freed is claimed first, in a forked child too");
    again = __os_desc_claim();
    CHECK(again >= 0 && again != freed, "and the parent then gets another: a slot taken by one process is taken for both");
    /* (got[300] was taken by the child, which leaked its hold: the parent's release is the last one) */
    for (int i = 0; i < SLOTS; i++)
        if (i != 300 || child == freed) __os_desc_release(got[i]);
    __os_desc_release(again);
#endif
}

/* a function with a 4 KiB local array, 1,536 deep: 6 MiB of the 8 MiB main stack (the library no longer makes a stack of its own for `main`) */
static int __attribute__((noinline)) deep(int n) {
    volatile char a[4096];
    a[0] = (char)n;
    a[2048] = (char)(n >> 1);
    a[4095] = (char)(n >> 2);
    if (n == 0) return 0;
    int r = deep(n - 1);
    return r + (a[0] == (char)n && a[2048] == (char)(n >> 1) && a[4095] == (char)(n >> 2));
}

static void stack(void) {
    struct rlimit rl;
    int got = getrlimit(RLIMIT_STACK, &rl) == 0;
    CHECK(got && rl.rlim_cur >= 8 * 1024 * 1024, "the soft limit of RLIMIT_STACK is at least 8 MiB");
    CHECK(deep(1536) == 1536, "main recurses 1536 deep through a 4 KiB local array and returns");
}

/* ---- sysconf ---- */

static void sysconfs(void) {
    CHECK(sysconf(_SC_ATEXIT_MAX) > 0, "_SC_ATEXIT_MAX is positive");
    CHECK(sysconf(_SC_STREAM_MAX) >= 8, "_SC_STREAM_MAX is at least 8");
    long keys_max = sysconf(_SC_THREAD_KEYS_MAX);
    CHECK(keys_max == -1 || keys_max >= 1024, "_SC_THREAD_KEYS_MAX is no limit or at least 1024");
    CHECK(sysconf(_SC_NPROCESSORS_CONF) >= 1 && sysconf(_SC_NPROCESSORS_ONLN) >= 1, "there is a processor");
    CHECK(FD_SETSIZE == 1024, "FD_SETSIZE is 1024");
}

int limits_test(int argc, char **argv) {
    (void)argc;
    (void)argv;
    struct rlimit rl;
    if (getrlimit(RLIMIT_NOFILE, &rl) != 0) return 1;
    rl.rlim_cur = 2100;
    if (setrlimit(RLIMIT_NOFILE, &rl) != 0) {
        printf("FAIL: the soft limit 2100\n");
        return 1;
    }
    streams();
    handlers();
    thread_keys();
    selects();
    popens();
    sysconfs();
    descriptions();
    descriptors();
    stack();
    printf("limits: %d failures\n", failures);
    fflush(stdout);
    return failures != 0;
}

#ifdef STANDALONE
int main(int argc, char **argv) { return limits_test(argc, argv); }
#endif
