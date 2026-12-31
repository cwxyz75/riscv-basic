// T52: one `FILE`, many users. `run` prints a transcript that a Linux host prints too (`scripts/posix_tests.py --stdiolock-c`,
// `stdiolock.expected`); what glibc leaves undefined or blocks on for good is checked after it, silently, on this OS only.
#define _GNU_SOURCE
#include <errno.h>
#include <pthread.h>
#include <setjmp.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <fcntl.h>
#include <time.h>
#include <unistd.h>
#include <ucontext.h>
#include <sys/eventfd.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/wait.h>

#define CHECK(x)                                                                \
    do {                                                                        \
        if (!(x)) {                                                             \
            printf("FAIL line %d: %s (errno %d)\n", __LINE__, #x, errno);       \
            fflush(stdout);                                                     \
            _exit(1);                                                           \
        }                                                                       \
    } while (0)

static void nap(int ms) {
    struct timespec t = {ms / 1000, (ms % 1000) * 1000000L};
    while (nanosleep(&t, &t) != 0 && errno == EINTR) {
    }
}

static pthread_t start(void *(*f)(void *), void *arg) {
    pthread_t t;
    CHECK(pthread_create(&t, 0, f, arg) == 0);
    return t;
}

static void join(pthread_t t) { CHECK(pthread_join(t, 0) == 0); }

// A stream on a file of its own (the program is given no file system).
static FILE *scratch(void) {
    int fd = memfd_create("stdiolock", 0);
    CHECK(fd >= 0);
    FILE *f = fdopen(fd, "w+");
    CHECK(f != 0);
    return f;
}

// ---- lines from many threads ----

enum { WRITERS = 8, LINES = 400, FILLER = 40 };

static FILE *shared;

static void *write_lines(void *arg) {
    int who = (int)(long)arg;
    char filler[FILLER + 1];
    memset(filler, 'a' + who, FILLER);
    filler[FILLER] = 0;
    for (int i = 0; i < LINES; i++) {
        if (who % 2 == 0) {
            CHECK(fprintf(shared, "%d %05d %s\n", who, i, filler) > 0);
        } else {
            // (`flockfile` makes one line of many calls, the one-byte ones among them)
            flockfile(shared);
            CHECK(fprintf(shared, "%d %05d ", who, i) > 0);
            for (int k = 0; k < FILLER / 2; k++)
                CHECK(putc_unlocked('a' + who, shared) != EOF);
            for (int k = FILLER / 2; k < FILLER; k++)
                CHECK(putc('a' + who, shared) != EOF);
            CHECK(fputc('\n', shared) != EOF);
            funlockfile(shared);
        }
        if (i % 16 == who)
            CHECK(fflush(shared) == 0);
    }
    return 0;
}

// every line whole, and each writer's in order, each once
static void lines(void) {
    shared = scratch();
    pthread_t t[WRITERS];
    for (int i = 0; i < WRITERS; i++)
        t[i] = start(write_lines, (void *)(long)i);
    for (int i = 0; i < WRITERS; i++)
        join(t[i]);
    CHECK(fflush(shared) == 0 && fseek(shared, 0, SEEK_SET) == 0);
    FILE *in = shared;
    int next[WRITERS] = {0}, torn = 0, total = 0;
    char line[128];
    while (total < WRITERS * LINES + 1 && fgets(line, sizeof line, in)) {
        int who = -1, i = -1, used = 0;
        total++;
        if (sscanf(line, "%d %d %n", &who, &i, &used) < 2 || who < 0 || who >= WRITERS || i != next[who] ||
            strlen(line + used) != FILLER + 1 || (int)strspn(line + used, (char[]){(char)('a' + who), 0}) != FILLER) {
            torn++;
            continue;
        }
        next[who]++;
    }
    CHECK(fclose(in) == 0);
    printf("lines from %d threads: %d of %d, torn or out of order %d\n", WRITERS, total, WRITERS * LINES, torn);
}

// ---- two threads flushing one stream into a pipe that is read a little at a time ----

enum { FLUSHERS = 2, RECORDS = 1500, RECORD = 16 };

static void *write_records(void *arg) {
    int who = (int)(long)arg;
    for (int i = 0; i < RECORDS; i++) {
        char r[RECORD + 1];
        snprintf(r, sizeof r, "%d:%013d\n", who, i);
        CHECK(fputs(r, shared) >= 0);
        if (i % 5 == 0)
            CHECK(fflush(shared) == 0);
    }
    CHECK(fflush(shared) == 0);
    return 0;
}

struct drain {
    int fd, whole, extra;
    int next[FLUSHERS];
};

static void *drain_records(void *arg) {
    struct drain *d = arg;
    char r[RECORD];
    size_t have = 0;
    // (bounded: every record once and a quarter more)
    for (long turn = 0; turn < 4L * FLUSHERS * RECORDS * RECORD; turn++) {
        ssize_t n = read(d->fd, r + have, turn % 7 + 1 < (long)(RECORD - have) ? turn % 7 + 1 : (long)(RECORD - have));
        if (n <= 0)
            break;
        have += (size_t)n;
        if (have < RECORD)
            continue;
        have = 0;
        int who = r[0] - '0';
        if (who < 0 || who >= FLUSHERS || r[1] != ':' || r[RECORD - 1] != '\n' || atoi(r + 2) != d->next[who])
            d->extra++;
        else
            d->next[who]++, d->whole++;
    }
    d->extra += have != 0;
    return 0;
}

static void two_flushers(void) {
    int p[2];
    CHECK(pipe(p) == 0);
    shared = fdopen(p[1], "w");
    CHECK(shared != 0);
    struct drain d = {.fd = p[0]};
    pthread_t r = start(drain_records, &d), t[FLUSHERS];
    for (int i = 0; i < FLUSHERS; i++)
        t[i] = start(write_records, (void *)(long)i);
    for (int i = 0; i < FLUSHERS; i++)
        join(t[i]);
    CHECK(fclose(shared) == 0);
    join(r);
    CHECK(close(p[0]) == 0);
    printf("two threads flushing one stream: %d of %d records, wrong %d\n", d.whole, FLUSHERS * RECORDS, d.extra);
}

// ---- `ftrylockfile` ----

static void *try_it(void *arg) {
    int *got = arg;
    *got = ftrylockfile(shared) == 0;
    if (*got)
        funlockfile(shared);
    return 0;
}

static int other_gets(void) {
    int got = -1;
    join(start(try_it, &got));
    return got;
}

static void trylock(void) {
    shared = scratch();
    CHECK(other_gets() == 1);
    flockfile(shared);
    CHECK(ftrylockfile(shared) == 0);
    int twice = other_gets();
    funlockfile(shared);
    int once = other_gets();
    funlockfile(shared);
    printf("ftrylockfile from another thread: held twice %d, held once %d, free %d\n", twice, once, other_gets());
    CHECK(fclose(shared) == 0);
}

// ---- `fclose` while another thread is inside a write ----

enum { BIG = 200000 };
static char big[BIG];
static atomic_int writing, wrote;

static void *write_big(void *arg) {
    (void)arg;
    atomic_store(&writing, 1);
    atomic_store(&wrote, fwrite(big, 1, BIG, shared) == BIG);
    return 0;
}

static void *drain_later(void *arg) {
    int fd = *(int *)arg;
    static long arrived;
    nap(200);
    char b[4096];
    for (long turn = 0; turn < BIG; turn++) {
        ssize_t n = read(fd, b, sizeof b);
        if (n <= 0)
            break;
        arrived += n;
    }
    return &arrived;
}

static void close_against_use(void) {
    int p[2];
    CHECK(pipe(p) == 0);
    shared = fdopen(p[1], "w");
    CHECK(shared != 0);
    memset(big, 'x', BIG);
    pthread_t r = start(drain_later, &p[0]), w = start(write_big, 0);
    while (!atomic_load(&writing))
        nap(1);
    nap(50);
    // (`fclose` waits for the call under way)
    int closed = fclose(shared);
    void *arrived;
    join(w);
    CHECK(pthread_join(r, &arrived) == 0);
    CHECK(close(p[0]) == 0);
    printf("fclose while another thread writes: closed %d, the write whole %d, arrived %ld\n", closed, atomic_load(&wrote),
           *(long *)arrived);
}

// ---- `exit` while another thread is blocked writing a stream out ----

enum { KEPT = 3000 };

static void *flush_it(void *arg) {
    (void)arg;
    atomic_store(&writing, 1);
    fflush(shared);
    return 0;
}

// Fill a pipe with `.`, so that the next write to it blocks.
static void fill_pipe(int fd) {
    int fl = fcntl(fd, F_GETFL);
    CHECK(fcntl(fd, F_SETFL, fl | O_NONBLOCK) == 0);
    char b[512];
    memset(b, '.', sizeof b);
    for (int i = 0; i < 100000 && write(fd, b, sizeof b) > 0; i++) {
    }
    for (int i = 0; i < 4096 && write(fd, b, 1) > 0; i++) {
    }
    CHECK(fcntl(fd, F_SETFL, fl) == 0);
}

static void exit_while_writing(void) {
    int p[2];
    CHECK(pipe(p) == 0);
    pid_t child = fork();
    CHECK(child >= 0);
    if (child == 0) {
        close(p[0]);
        fill_pipe(p[1]);
        shared = fdopen(p[1], "w");
        CHECK(shared != 0);
        for (int i = 0; i < KEPT; i++)
            CHECK(putc('x', shared) != EOF);
        atomic_store(&writing, 0);
        start(flush_it, 0);
        while (!atomic_load(&writing))
            nap(1);
        nap(100);
        exit(0);
    }
    CHECK(close(p[1]) == 0);
    nap(400);
    long kept = 0;
    char b[512];
    for (long turn = 0; turn < 1000000; turn++) {
        ssize_t n = read(p[0], b, sizeof b);
        if (n <= 0)
            break;
        for (ssize_t i = 0; i < n; i++)
            kept += b[i] == 'x';
    }
    int status = -1;
    CHECK(waitpid(child, &status, 0) == child);
    CHECK(close(p[0]) == 0);
    printf("exit while another thread writes a stream out: ended %d, arrived %ld of %d\n",
           WIFEXITED(status) && WEXITSTATUS(status) == 0, kept, KEPT);
}

// ---- `fork` under `flockfile` ----

static void fork_holding(void) {
    shared = scratch();
    flockfile(shared);
    pid_t child = fork();
    CHECK(child >= 0);
    if (child == 0) {
        int held = other_gets();
        funlockfile(shared);
        _exit((held == 0) * 1 + (other_gets() == 1) * 2);
    }
    int status = -1;
    CHECK(waitpid(child, &status, 0) == child);
    funlockfile(shared);
    printf("fork under flockfile: the child's thread holds it %d, and can give it back %d\n", WEXITSTATUS(status) & 1,
           WEXITSTATUS(status) >> 1 & 1);
    CHECK(fclose(shared) == 0);
}

#ifndef STANDALONE
// ---- this OS only: what glibc does not say, or does not survive ----

static sigjmp_buf out;
static pthread_t main_thread;
static void jump_out(int sig) {
    (void)sig;
    siglongjmp(out, 1);
}

static void exit_thread_from_handler(int sig) {
    (void)sig;
    pthread_exit(0);
}

static void catch_with(int sig, void (*h)(int)) {
    struct sigaction a;
    memset(&a, 0, sizeof a);
    a.sa_handler = h;
    CHECK(sigaction(sig, &a, 0) == 0);
}

// Another thread can take the stream now.
static void is_free(void) { CHECK(other_gets() == 1); }

// A pipe stream whose next flush blocks.
static int stuck_pipe[2];
static FILE *stuck(void) {
    CHECK(pipe(stuck_pipe) == 0);
    fill_pipe(stuck_pipe[1]);
    FILE *f = fdopen(stuck_pipe[1], "w");
    CHECK(f != 0);
    CHECK(fputs("kept\n", f) >= 0);
    return f;
}

static void unstick(FILE *f) {
    CHECK(close(stuck_pipe[0]) == 0);
    // (nobody reads any more: the flush fails, and SIGPIPE is ignored)
    signal(SIGPIPE, SIG_IGN);
    fclose(f);
}

static void jumped_out_of_a_blocked_flush(void) {
    shared = stuck();
    catch_with(SIGALRM, jump_out);
    if (sigsetjmp(out, 1) == 0) {
        alarm(1);
        fflush(shared);
        CHECK(!"the flush was to block");
    }
    is_free();
    unstick(shared);
}

static void *blocked_writer(void *arg) {
    (void)arg;
    atomic_store(&writing, 1);
    fflush(shared);
    return 0;
}

static void thread_ended_in_a_blocked_flush(int cancel) {
    shared = stuck();
    atomic_store(&writing, 0);
    catch_with(SIGUSR1, exit_thread_from_handler);
    pthread_t t = start(blocked_writer, 0);
    while (!atomic_load(&writing))
        nap(1);
    nap(100);
    CHECK((cancel ? pthread_cancel(t) : pthread_kill(t, SIGUSR1)) == 0);
    join(t);
    is_free();
    unstick(shared);
}

// A handler that sends the `pc` elsewhere leaves the blocked call for good, as `siglongjmp` does: the stream is free before anything
// else is done. (The target never returns into the library.)
static void after_the_leave(void) {
    is_free();
    siglongjmp(out, 1);
}

static void change_pc(int sig, siginfo_t *i, void *c) {
    (void)sig, (void)i;
    ((ucontext_t *)c)->uc_mcontext.__gregs[0] = (uintptr_t)after_the_leave;
}

static void catch_with_context(int sig) {
    struct sigaction a;
    memset(&a, 0, sizeof a);
    a.sa_sigaction = change_pc;
    a.sa_flags = SA_SIGINFO;
    CHECK(sigaction(sig, &a, 0) == 0);
}

static void *left_writer(void *arg) {
    (void)arg;
    if (sigsetjmp(out, 0) == 0) {
        atomic_store(&writing, 1);
        fflush(shared);
        CHECK(!"the flush was to block");
    }
    return 0;
}

// Once from the thread's own alarm, once from another thread's signal.
static void changed_pc_out_of_a_blocked_flush(int other) {
    shared = stuck();
    catch_with_context(SIGUSR1);
    catch_with_context(SIGALRM);
    if (other) {
        atomic_store(&writing, 0);
        pthread_t t = start(left_writer, 0);
        while (!atomic_load(&writing))
            nap(1);
        nap(100);
        CHECK(pthread_kill(t, SIGUSR1) == 0);
        join(t);
    } else if (sigsetjmp(out, 1) == 0) {
        alarm(1);
        fflush(shared);
        CHECK(!"the flush was to block");
    }
    is_free();
    unstick(shared);
}

// A handler over a blocked flush of one stream leaves a blocked flush of a second one, back into itself: the second stream is free, and
// the first is still its interrupted call's.
static sigjmp_buf inner;
static FILE *first, *second;
static int first_from, second_from;
static atomic_int nested_done, by_pc;

static void the_second_is_left(void) {
    shared = second;
    CHECK(other_gets() == 1);
    shared = first;
    CHECK(other_gets() == 0);
}

static void after_the_inner_leave(void) {
    the_second_is_left();
    siglongjmp(inner, 1);
}

static void leave_the_inner(int sig, siginfo_t *i, void *c) {
    (void)sig, (void)i;
    if (atomic_load(&by_pc))
        ((ucontext_t *)c)->uc_mcontext.__gregs[0] = (uintptr_t)after_the_inner_leave;
    else
        siglongjmp(inner, 1);
}

static void block_inside(int sig) {
    (void)sig;
    if (sigsetjmp(inner, 1) == 0) {
        fflush(second);
        CHECK(!"the inner flush was to block");
    }
    the_second_is_left();
    atomic_store(&nested_done, 1);
}

// SIGUSR1, and later SIGUSR2, to the main thread.
static void interrupt_twice(void) {
    nap(100);
    CHECK(pthread_kill(main_thread, SIGUSR1) == 0);
    nap(200);
    CHECK(pthread_kill(main_thread, SIGUSR2) == 0);
}

static void *interrupt_twice_then_drain(void *arg) {
    (void)arg;
    interrupt_twice();
    for (int i = 0; i < 1000 && !atomic_load(&nested_done); i++)
        nap(10);
    CHECK(atomic_load(&nested_done));
    char b[4096];
    for (long turn = 0; turn < 100000 && read(first_from, b, sizeof b) > 0; turn++) {
    }
    return 0;
}

static void a_leave_inside_a_handler(int changed_pc) {
    first = stuck();
    first_from = stuck_pipe[0];
    second = stuck();
    second_from = stuck_pipe[0];
    atomic_store(&nested_done, 0);
    atomic_store(&by_pc, changed_pc);
    struct sigaction a;
    memset(&a, 0, sizeof a);
    a.sa_handler = block_inside;
    a.sa_flags = SA_RESTART;
    CHECK(sigaction(SIGUSR1, &a, 0) == 0);
    a.sa_sigaction = leave_the_inner;
    a.sa_flags = SA_SIGINFO;
    CHECK(sigaction(SIGUSR2, &a, 0) == 0);
    main_thread = pthread_self();
    pthread_t t = start(interrupt_twice_then_drain, 0);
    CHECK(fflush(first) == 0);
    CHECK(atomic_load(&nested_done));
    CHECK(fclose(first) == 0);
    join(t);
    CHECK(close(first_from) == 0);
    stuck_pipe[0] = second_from;
    unstick(second);
}

// A stream on one end of a socket pair, read and written; `peer` is the other.
static int peer;
static FILE *talk(void) {
    int s[2];
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, s) == 0);
    peer = s[1];
    FILE *f = fdopen(s[0], "r+");
    CHECK(f != 0);
    return f;
}

// A walk passes a stream that has output (a handler's) while its owner waits for input, which may never come.
static atomic_int reader_in, handler_wrote;

static void write_from_a_handler(int sig) {
    (void)sig;
    CHECK(fputs("x", shared) >= 0);
    atomic_store(&handler_wrote, 1);
}

static void *wait_for_a_line(void *arg) {
    (void)arg;
    char b[16];
    atomic_store(&reader_in, 1);
    CHECK(fgets(b, sizeof b, shared) != 0);
    return 0;
}

static void a_walk_passes_a_waiting_reader(void) {
    shared = talk();
    struct sigaction a;
    memset(&a, 0, sizeof a);
    a.sa_handler = write_from_a_handler;
    a.sa_flags = SA_RESTART;
    CHECK(sigaction(SIGUSR1, &a, 0) == 0);
    atomic_store(&reader_in, 0);
    pthread_t t = start(wait_for_a_line, 0);
    while (!atomic_load(&reader_in))
        nap(1);
    nap(100);
    CHECK(pthread_kill(t, SIGUSR1) == 0);
    while (!atomic_load(&handler_wrote))
        nap(1);
    nap(50);
    // (bounded: a walk that waits here would wait for ever)
    signal(SIGALRM, SIG_DFL);
    alarm(10);
    CHECK(fflush(0) == 0);
    alarm(0);
    CHECK(write(peer, "go\n", 3) == 3);
    join(t);
    CHECK(fclose(shared) == 0 && close(peer) == 0);
}

// A handler over an input wait reads the same stream without the lock, waits there too, and is jumped out of: the stream is not left
// marked as waiting for input, and a walk waits for its next user.
static void read_more(int sig) {
    (void)sig;
    getc_unlocked(shared);
}

static atomic_int holding;

static void *hold_with_output(void *arg) {
    (void)arg;
    flockfile(shared);
    CHECK(fputs("y", shared) >= 0);
    atomic_store(&holding, 1);
    nap(300);
    funlockfile(shared);
    return 0;
}

static void *interrupt_twice_thread(void *arg) {
    (void)arg;
    interrupt_twice();
    return 0;
}

static void a_reader_left_from_a_nested_read(void) {
    shared = talk();
    catch_with(SIGUSR1, read_more);
    catch_with(SIGUSR2, jump_out);
    main_thread = pthread_self();
    pthread_t t = start(interrupt_twice_thread, 0);
    if (sigsetjmp(out, 1) == 0) {
        char b[16];
        fgets(b, sizeof b, shared);
        CHECK(!"the read was to block");
    }
    join(t);
    atomic_store(&holding, 0);
    pthread_t h = start(hold_with_output, 0);
    while (!atomic_load(&holding))
        nap(1);
    CHECK(fflush(0) == 0);
    char got = 0;
    CHECK(recv(peer, &got, 1, MSG_DONTWAIT) == 1 && got == 'y');
    join(h);
    CHECK(fclose(shared) == 0 && close(peer) == 0);
}

static void *take_and_end(void *arg) {
    (void)arg;
    flockfile(shared);
    flockfile(shared);
    CHECK(fputs("held\n", shared) >= 0);
    return 0;
}

static void a_thread_ends_holding(void) {
    shared = scratch();
    join(start(take_and_end, 0));
    CHECK(fputs("passed on\n", shared) >= 0);
    CHECK(ftrylockfile(shared) == 0);
    funlockfile(shared);
    is_free();
    CHECK(fclose(shared) == 0);
}

// Two threads, each holding a stream and writing the other's: the second wait would close a cycle, and fails.
static FILE *cross[2];
static atomic_int hold_one, refused;

static void *crosswise(void *arg) {
    int who = (int)(long)arg;
    flockfile(cross[who]);
    atomic_fetch_add(&hold_one, 1);
    while (atomic_load(&hold_one) < 2)
        nap(1);
    errno = 0;
    if (fputs("over", cross[!who]) == EOF) {
        CHECK(errno == EDEADLK);
        atomic_fetch_add(&refused, 1);
    }
    funlockfile(cross[who]);
    return 0;
}

static void a_cycle(void) {
    cross[0] = scratch();
    cross[1] = scratch();
    pthread_t a = start(crosswise, (void *)0), b = start(crosswise, (void *)1);
    join(a);
    join(b);
    CHECK(atomic_load(&refused) == 1);
    CHECK(fclose(cross[0]) == 0 && fclose(cross[1]) == 0);
}

// A handler uses, and closes, the stream its thread holds: the record is not given to the next opening while it is held.
static void close_from_the_holder(void) {
    FILE *f = scratch();
    flockfile(f);
    CHECK(fclose(f) == 0);
    FILE *g = scratch();
    CHECK(g != f);
    funlockfile(f);
    FILE *h = scratch();
    CHECK(h == f);
    CHECK(fclose(g) == 0 && fclose(h) == 0);
}

// ---- an eventfd with no room, and a handler that changes what is waited on ----

#define FULL (UINT64_MAX - 1)

static atomic_int swapped_done;
static int efd_a, efd_b, efd_fd;

static void swap_in(int sig) {
    (void)sig;
    CHECK(dup2(efd_b, efd_fd) == efd_fd);
}

static void *swap_then_drain(void *arg) {
    (void)arg;
    uint64_t v;
    nap(200);
    CHECK(pthread_kill(main_thread, SIGUSR1) == 0);
    nap(200);
    CHECK(read(efd_b, &v, sizeof v) == (ssize_t)sizeof v);
    // (bounded: a write still waiting on the descriptor's old event is found, not slept beside)
    for (int i = 0; i < 300 && !atomic_load(&swapped_done); i++)
        nap(10);
    CHECK(atomic_load(&swapped_done));
    return 0;
}

// The write goes on to the eventfd a handler's `dup2` put there, and is woken by its readers.
static void dup2_under_an_eventfd_write(void) {
    uint64_t full = FULL, one = 1;
    efd_a = eventfd(0, 0);
    efd_b = eventfd(0, 0);
    efd_fd = dup(efd_a);
    CHECK(efd_a >= 0 && efd_b >= 0 && efd_fd >= 0);
    CHECK(write(efd_a, &full, 8) == 8 && write(efd_b, &full, 8) == 8);
    FILE *f = fdopen(efd_fd, "w");
    CHECK(f != 0 && setvbuf(f, 0, _IONBF, 0) == 0);
    struct sigaction a;
    memset(&a, 0, sizeof a);
    a.sa_handler = swap_in;
    a.sa_flags = SA_RESTART;
    CHECK(sigaction(SIGUSR1, &a, 0) == 0);
    main_thread = pthread_self();
    pthread_t t = start(swap_then_drain, 0);
    CHECK(fwrite(&one, 1, 8, f) == 8);
    atomic_store(&swapped_done, 1);
    join(t);
    CHECK(fclose(f) == 0 && close(efd_a) == 0 && close(efd_b) == 0);
}

// A handler forks while its thread waits for room: parent and child both write when there is room, and the count of waiting writers,
// which the two share, is right afterwards (the next writer to wait is woken).
static volatile sig_atomic_t forked_child = -2;

static void fork_in_the_wait(int sig) {
    (void)sig;
    uint64_t v;
    forked_child = fork();
    if (forked_child > 0) {
        nap(200);
        CHECK(read(efd_a, &v, sizeof v) == (ssize_t)sizeof v);
    }
}

static atomic_int woken;
static void *read_then_watch(void *arg) {
    (void)arg;
    uint64_t v;
    nap(200);
    CHECK(read(efd_a, &v, sizeof v) == (ssize_t)sizeof v);
    for (int i = 0; i < 300 && !atomic_load(&woken); i++)
        nap(10);
    CHECK(atomic_load(&woken));
    return 0;
}

static void fork_under_an_eventfd_write(int stream) {
    uint64_t full = FULL, one = 1, v;
    efd_a = eventfd(0, 0);
    CHECK(efd_a >= 0 && write(efd_a, &full, 8) == 8);
    FILE *f = fdopen(dup(efd_a), "w");
    CHECK(f != 0 && setvbuf(f, 0, _IONBF, 0) == 0);
    struct sigaction a;
    memset(&a, 0, sizeof a);
    a.sa_handler = fork_in_the_wait;
    a.sa_flags = SA_RESTART;
    CHECK(sigaction(SIGALRM, &a, 0) == 0);
    forked_child = -2;
    alarm(1);
    CHECK(stream ? fwrite(&one, 1, 8, f) == 8 : write(efd_a, &one, 8) == 8);
    if (forked_child == 0)
        _exit(0);
    CHECK(forked_child > 0);
    int status = -1;
    pid_t got;
    do
        got = waitpid(forked_child, &status, 0);
    while (got < 0 && errno == EINTR);
    CHECK(got == forked_child && WIFEXITED(status) && WEXITSTATUS(status) == 0);
    CHECK(read(efd_a, &v, sizeof v) == (ssize_t)sizeof v && v == 2);
    CHECK(write(efd_a, &full, 8) == 8);
    atomic_store(&woken, 0);
    pthread_t t = start(read_then_watch, 0);
    CHECK(stream ? fwrite(&one, 1, 8, f) == 8 : write(efd_a, &one, 8) == 8);
    atomic_store(&woken, 1);
    join(t);
    CHECK(fclose(f) == 0 && close(efd_a) == 0);
}

// `exit` while a thread waits for input on a stream: the process ends, and what was written elsewhere arrives.
static int never[2];
static void *read_for_ever(void *arg) {
    char line[16];
    atomic_store(&writing, 1);
    fgets(line, sizeof line, arg);
    return 0;
}

static void exit_while_reading(void) {
    CHECK(pipe(never) == 0);
    pid_t child = fork();
    CHECK(child >= 0);
    if (child == 0) {
        FILE *in = fdopen(never[0], "r");
        CHECK(in != 0);
        atomic_store(&writing, 0);
        start(read_for_ever, in);
        while (!atomic_load(&writing))
            nap(1);
        nap(100);
        CHECK(fflush(0) == 0);
        exit(7);
    }
    int status = -1;
    CHECK(waitpid(child, &status, 0) == child);
    CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 7);
    CHECK(close(never[0]) == 0 && close(never[1]) == 0);
}
#endif

static int stdiolock_test(void) {
    setvbuf(stdout, 0, _IOLBF, 0);
    // (the forks first: this OS refuses one while a second thread lives)
    fork_holding();
    exit_while_writing();
#ifndef STANDALONE
    fork_under_an_eventfd_write(1);
    fork_under_an_eventfd_write(0);
    exit_while_reading();
#endif
    lines();
    two_flushers();
    trylock();
    close_against_use();
#ifndef STANDALONE
    dup2_under_an_eventfd_write();
    close_from_the_holder();
    a_thread_ends_holding();
    jumped_out_of_a_blocked_flush();
    changed_pc_out_of_a_blocked_flush(0);
    changed_pc_out_of_a_blocked_flush(1);
    a_leave_inside_a_handler(0);
    a_leave_inside_a_handler(1);
    a_walk_passes_a_waiting_reader();
    a_reader_left_from_a_nested_read();
    thread_ended_in_a_blocked_flush(0);
    thread_ended_in_a_blocked_flush(1);
    a_cycle();
#endif
    return 0;
}

#ifdef STANDALONE
int main(void) { return stdiolock_test(); }
#else
int stdiolock_run(void) { return stdiolock_test(); }
#endif
