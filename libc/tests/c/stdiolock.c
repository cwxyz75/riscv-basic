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

// How the handler that changed the `pc` was delivered (`__os_handler_path`).
extern int __os_handler_path(void);
extern void __os_handler_path_reset(void);
static atomic_int left_by;
enum { BY_ITSELF = 1, ON_A_FRAME = 256 };

static void change_pc(int sig, siginfo_t *i, void *c) {
    (void)sig, (void)i;
    atomic_store(&left_by, __os_handler_path());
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
    // (handlers that earlier cases jumped out of are still counted)
    __os_handler_path_reset();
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
    // (by the thread itself, in the flush's wait: no frame is pushed over a stream call)
    CHECK(atomic_load(&left_by) == BY_ITSELF);
    is_free();
    unstick(shared);
}

// The same under a handler on a pushed frame: the thread runs the program's code as the first signal comes, the handler's flush blocks,
// and the second leaves it.
static atomic_int spinning, flushed_on;

static void flush_in_a_handler(int sig) {
    (void)sig;
    atomic_store(&flushed_on, __os_handler_path());
    fflush(shared);
    CHECK(!"the flush was to block");
}

static void *spin_in_the_program(void *arg) {
    (void)arg;
    if (sigsetjmp(out, 1) == 0) {
        atomic_store(&spinning, 1);
        // (no call into the library, for a bounded time)
        for (volatile long i = 0; i < 2000000000L; i++) {
        }
        CHECK(!"no signal came");
    }
    return 0;
}

static void changed_pc_out_of_a_flush_on_a_pushed_frame(void) {
    shared = stuck();
    catch_with(SIGUSR2, flush_in_a_handler);
    catch_with_context(SIGUSR1);
    atomic_store(&spinning, 0);
    pthread_t t = start(spin_in_the_program, 0);
    while (!atomic_load(&spinning))
        nap(1);
    nap(50);
    CHECK(pthread_kill(t, SIGUSR2) == 0);
    nap(200);
    CHECK(pthread_kill(t, SIGUSR1) == 0);
    join(t);
    CHECK(atomic_load(&flushed_on) == ON_A_FRAME);
    CHECK(atomic_load(&left_by) == ON_A_FRAME + BY_ITSELF);
    is_free();
    unstick(shared);
}

// A lock given back as a call is left runs no handler there, even as the kernel's call is interrupted: the signal's handler runs where
// the changed `pc` has arrived, not inside the library's way out.
extern void __os_hand_over_signal(int sig);
static atomic_uintptr_t found_at;

static void just_leave(void) { siglongjmp(out, 1); }

static void change_pc_only(int sig, siginfo_t *i, void *c) {
    (void)sig, (void)i;
    ((ucontext_t *)c)->uc_mcontext.__gregs[0] = (uintptr_t)just_leave;
}

static void note_where(int sig, siginfo_t *i, void *c) {
    (void)sig, (void)i;
    atomic_store(&found_at, ((ucontext_t *)c)->uc_mcontext.__gregs[0]);
}

static void *queue_for_it(void *arg) {
    (void)arg;
    nap(100);
    CHECK(fputs("more\n", shared) >= 0);
    return 0;
}

static void a_release_on_the_way_out_runs_no_handler(void) {
    shared = stuck();
    struct sigaction a;
    memset(&a, 0, sizeof a);
    a.sa_flags = SA_SIGINFO;
    a.sa_sigaction = change_pc_only;
    CHECK(sigaction(SIGALRM, &a, 0) == 0);
    a.sa_sigaction = note_where;
    CHECK(sigaction(SIGUSR2, &a, 0) == 0);
    atomic_store(&found_at, 0);
    pthread_t t = start(queue_for_it, 0);
    if (sigsetjmp(out, 1) == 0) {
        __os_hand_over_signal(SIGUSR2);
        alarm(1);
        fflush(shared);
        CHECK(!"the flush was to block");
    }
    for (int i = 0; i < 1000 && !atomic_load(&found_at); i++)
        nap(1);
    CHECK(atomic_load(&found_at) == (uintptr_t)just_leave);
    // (the other thread has the stream, blocked in the full pipe: read it dry)
    CHECK(fcntl(stuck_pipe[0], F_SETFL, O_NONBLOCK) == 0);
    char b[4096];
    for (int i = 0; i < 2000 && ftrylockfile(shared) != 0; i++) {
        if (read(stuck_pipe[0], b, sizeof b) <= 0)
            nap(1);
    }
    funlockfile(shared);
    join(t);
    unstick(shared);
}

// A handler over a blocked flush closes the stream and forks: the child's thread holds the closed record, and gives it to the next
// opening as the flush is over.
static int closed_from, forked_as;

static void close_and_fork(int sig) {
    (void)sig;
    CHECK(fcntl(closed_from, F_SETFL, O_NONBLOCK) == 0);
    char b[4096];
    while (read(closed_from, b, sizeof b) > 0) {
    }
    CHECK(fclose(shared) == 0);
    forked_as = fork();
}

static void a_fork_under_a_closed_stream(void) {
    FILE *f = stuck();
    shared = f;
    closed_from = stuck_pipe[0];
    forked_as = -2;
    struct sigaction a;
    memset(&a, 0, sizeof a);
    a.sa_handler = close_and_fork;
    a.sa_flags = SA_RESTART;
    CHECK(sigaction(SIGALRM, &a, 0) == 0);
    alarm(1);
    fflush(f);
    CHECK(forked_as >= 0);
    int again = scratch() == f;
    if (forked_as == 0)
        _exit(again ? 0 : 1);
    int status = -1;
    CHECK(waitpid(forked_as, &status, 0) == forked_as);
    CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0);
    CHECK(again);
    CHECK(close(closed_from) == 0);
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

static int handler_unlocked;

static void write_from_a_handler(int sig) {
    (void)sig;
    CHECK((handler_unlocked ? fputs_unlocked("x", shared) : fputs("x", shared)) >= 0);
    atomic_store(&handler_wrote, 1);
}

static void *wait_for_a_line(void *arg) {
    (void)arg;
    char b[16];
    atomic_store(&reader_in, 1);
    CHECK(fgets(b, sizeof b, shared) != 0);
    return 0;
}

static void a_walk_passes_a_waiting_reader(int unlocked) {
    handler_unlocked = unlocked;
    atomic_store(&handler_wrote, 0);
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
    // (what the handler wrote does not wait for the input)
    char x = 0;
    CHECK(recv(peer, &x, 1, MSG_DONTWAIT) == 1 && x == 'x');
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

// A handler over an input wait reads the same stream by a locking call, which lifts the wait's mark, and a second handler jumps out of
// that read, back into the first. The jump is seen and the read left nothing buffered: the mark is back, so what the first handler then
// writes goes out at once, as over any input wait, and no walk is left to wait for the input. (A walk alone shows nothing: it does not
// look at a stream with nothing buffered.)
static sigjmp_buf back_over_the_wait;
static atomic_int in_the_handler, jumped_back;

static void read_and_be_left(int sig) {
    (void)sig;
    if (sigsetjmp(back_over_the_wait, 1) == 0) {
        atomic_store(&in_the_handler, 1);
        getc(shared);
        CHECK(!"the read was to block");
    }
    CHECK(fputs("x", shared) >= 0);
    atomic_store(&jumped_back, 1);
}

static void jump_back(int sig) {
    (void)sig;
    siglongjmp(back_over_the_wait, 1);
}

static void a_jump_back_over_a_wait_gives_the_mark_back(void) {
    shared = talk();
    struct sigaction a;
    memset(&a, 0, sizeof a);
    a.sa_handler = read_and_be_left;
    a.sa_flags = SA_RESTART;
    CHECK(sigaction(SIGUSR1, &a, 0) == 0);
    catch_with(SIGUSR2, jump_back);
    atomic_store(&reader_in, 0);
    atomic_store(&in_the_handler, 0);
    atomic_store(&jumped_back, 0);
    pthread_t t = start(wait_for_a_line, 0);
    while (!atomic_load(&reader_in))
        nap(1);
    nap(100);
    CHECK(pthread_kill(t, SIGUSR1) == 0);
    while (!atomic_load(&in_the_handler))
        nap(1);
    nap(100);
    CHECK(pthread_kill(t, SIGUSR2) == 0);
    while (!atomic_load(&jumped_back))
        nap(1);
    nap(100);
    char x = 0;
    CHECK(recv(peer, &x, 1, MSG_DONTWAIT) == 1 && x == 'x');
    // (bounded: a walk that waits here would wait for ever)
    signal(SIGALRM, SIG_DFL);
    alarm(10);
    CHECK(fflush(0) == 0);
    alarm(0);
    CHECK(write(peer, "go\n", 3) == 3);
    join(t);
    CHECK(fclose(shared) == 0 && close(peer) == 0);
}

// ---- a walk that found the stream busy before its holder waited for input ----

extern void __os_walk_hold(int *entered, const int *go, int queued);
extern void __os_drain_signal(int sig);
extern int __os_take_interrupt(void);

static atomic_int read_now, drain_caught;

static void count_it(int sig) {
    (void)sig;
    atomic_fetch_add(&drain_caught, 1);
}

// Holds the stream by `flockfile` and writes to it, and only later waits for a line: by `fgets`, or by `getc_unlocked`.
static void *hold_then_read(void *arg) {
    int unlocked = (int)(long)arg;
    flockfile(shared);
    CHECK(fputs("o", shared) >= 0);
    atomic_store(&reader_in, 1);
    for (int i = 0; i < 3000 && !atomic_load(&read_now); i++)
        nap(1);
    char b[16];
    if (unlocked)
        CHECK(getc_unlocked(shared) == 'g');
    else
        CHECK(fgets(b, sizeof b, shared) != 0);
    funlockfile(shared);
    return 0;
}

static pthread_t start_holder(int unlocked) {
    shared = talk();
    atomic_store(&reader_in, 0);
    atomic_store(&read_now, 0);
    pthread_t t = start(hold_then_read, (void *)(long)unlocked);
    while (!atomic_load(&reader_in))
        nap(1);
    return t;
}

// The walk has passed the stream: what its holder wrote is out, and the holder still waits.
static void passed_then_end(pthread_t t) {
    char o = 0;
    CHECK(recv(peer, &o, 1, MSG_DONTWAIT) == 1 && o == 'o');
    CHECK(write(peer, "go\n", 3) == 3);
    join(t);
    CHECK(fclose(shared) == 0 && close(peer) == 0);
}

static void *let_it_read(void *arg) {
    (void)arg;
    // (the walk is asleep on the stream by now)
    nap(200);
    atomic_store(&read_now, 1);
    return 0;
}

static void a_queued_walk_is_woken(int unlocked) {
    pthread_t t = start_holder(unlocked), l = start(let_it_read, 0);
    signal(SIGALRM, SIG_DFL);
    alarm(10);
    CHECK(fflush(0) == 0);
    alarm(0);
    join(l);
    passed_then_end(t);
}

static int walk_entered, walk_go, walk_left_interrupted;

static void *walk_it(void *arg) {
    (void)arg;
    CHECK(fflush(0) == 0);
    walk_left_interrupted = __os_take_interrupt();
    return 0;
}

// The holder starts to wait while the walk is stopped, before it has queued or just after. With `sig`, a signal reaches the walk's
// thread as the walk takes off the interrupt the holder sent it.
static void the_holder_waits_under_a_walk(int queued, int sig) {
    pthread_t t = start_holder(0);
    walk_entered = walk_go = 0;
    atomic_store(&drain_caught, 0);
    catch_with(SIGUSR2, count_it);
    __os_walk_hold(&walk_entered, &walk_go, queued);
    signal(SIGALRM, SIG_DFL);
    alarm(10);
    __os_drain_signal(sig);
    pthread_t w = start(walk_it, 0);
    while (!*(volatile int *)&walk_entered)
        nap(1);
    atomic_store(&read_now, 1);
    nap(200);
    *(volatile int *)&walk_go = 1;
    join(w);
    alarm(0);
    CHECK(walk_left_interrupted == 0);
    CHECK(atomic_load(&drain_caught) == (sig != 0));
    __os_drain_signal(0);
    passed_then_end(t);
}

// A handler over an input wait takes the stream by `flockfile` and writes: a walk waits for it to give the stream back.
static void hold_in_a_handler(int sig) {
    (void)sig;
    flockfile(shared);
    CHECK(fputs("h", shared) >= 0);
    atomic_store(&handler_wrote, 1);
    nap(300);
    funlockfile(shared);
}

static void a_walk_waits_for_a_handler_that_holds(void) {
    shared = talk();
    struct sigaction a;
    memset(&a, 0, sizeof a);
    a.sa_handler = hold_in_a_handler;
    a.sa_flags = SA_RESTART;
    CHECK(sigaction(SIGUSR1, &a, 0) == 0);
    atomic_store(&reader_in, 0);
    atomic_store(&handler_wrote, 0);
    pthread_t t = start(wait_for_a_line, 0);
    while (!atomic_load(&reader_in))
        nap(1);
    nap(100);
    CHECK(pthread_kill(t, SIGUSR1) == 0);
    while (!atomic_load(&handler_wrote))
        nap(1);
    signal(SIGALRM, SIG_DFL);
    alarm(10);
    CHECK(fflush(0) == 0);
    alarm(0);
    char h = 0;
    CHECK(recv(peer, &h, 1, MSG_DONTWAIT) == 1 && h == 'h');
    CHECK(write(peer, "go\n", 3) == 3);
    join(t);
    CHECK(fclose(shared) == 0 && close(peer) == 0);
}

// `exit` queued for a stream whose holder only then waits for input: the process ends.
static void exit_before_the_read(void) {
    pid_t child = fork();
    CHECK(child >= 0);
    if (child == 0) {
        // (nobody writes to the other end)
        int both[2];
        CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, both) == 0);
        shared = fdopen(both[0], "r+");
        CHECK(shared != 0);
        atomic_store(&reader_in, 0);
        atomic_store(&read_now, 0);
        start(hold_then_read, 0);
        while (!atomic_load(&reader_in))
            nap(1);
        start(let_it_read, 0);
        signal(SIGALRM, SIG_DFL);
        alarm(10);
        exit(7);
    }
    int status = -1;
    CHECK(waitpid(child, &status, 0) == child);
    CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 7);
}

// A key made again with a deleted one's number shows no thread its value, inline or past the inline ones, and its destructor is not given it.
enum { KEYS_HERE = 40 };
static pthread_key_t key_of[KEYS_HERE];
static atomic_int key_step, destroyed;

static void destroy_it(void *v) {
    (void)v;
    atomic_fetch_add(&destroyed, 1);
}

static void *hold_values(void *arg) {
    (void)arg;
    for (int i = 0; i < KEYS_HERE; i++)
        CHECK(pthread_setspecific(key_of[i], "old") == 0);
    atomic_store(&key_step, 1);
    for (int i = 0; i < 3000 && atomic_load(&key_step) != 2; i++)
        nap(1);
    for (int i = 0; i < KEYS_HERE; i++)
        CHECK(pthread_getspecific(key_of[i]) == 0);
    return 0;
}

static void a_key_made_again(void) {
    for (int i = 0; i < KEYS_HERE; i++)
        CHECK(pthread_key_create(&key_of[i], 0) == 0);
    atomic_store(&key_step, 0);
    pthread_t t = start(hold_values, 0);
    while (atomic_load(&key_step) != 1)
        nap(1);
    for (int i = 0; i < KEYS_HERE; i++)
        CHECK(pthread_key_delete(key_of[i]) == 0);
    for (int i = 0; i < KEYS_HERE; i++)
        CHECK(pthread_key_create(&key_of[i], destroy_it) == 0);
    atomic_store(&key_step, 2);
    join(t);
    CHECK(atomic_load(&destroyed) == 0);
    for (int i = 0; i < KEYS_HERE; i++)
        CHECK(pthread_key_delete(key_of[i]) == 0);
}

// A walk queued for one stream, woken, gets a signal as it takes off the holder's interrupt: the next stream it sleeps for is not slept
// for past the signal, whose handler its holder waits for.
static FILE *older;

static void *hold_until_caught(void *arg) {
    (void)arg;
    flockfile(older);
    CHECK(fputs("o", older) >= 0);
    atomic_store(&holding, 1);
    for (int i = 0; i < 1000 && !atomic_load(&drain_caught); i++)
        nap(10);
    CHECK(atomic_load(&drain_caught));
    funlockfile(older);
    return 0;
}

static void a_woken_walk_loses_no_signal(void) {
    // (the walk takes the newest stream first)
    older = scratch();
    pthread_t t = start_holder(0);
    atomic_store(&holding, 0);
    atomic_store(&drain_caught, 0);
    pthread_t o = start(hold_until_caught, 0);
    while (!atomic_load(&holding))
        nap(1);
    catch_with(SIGUSR2, count_it);
    walk_entered = walk_go = 0;
    __os_walk_hold(&walk_entered, &walk_go, 1);
    __os_drain_signal(SIGUSR2);
    signal(SIGALRM, SIG_DFL);
    alarm(20);
    pthread_t w = start(walk_it, 0);
    while (!*(volatile int *)&walk_entered)
        nap(1);
    atomic_store(&read_now, 1);
    nap(200);
    *(volatile int *)&walk_go = 1;
    join(w);
    alarm(0);
    join(o);
    __os_drain_signal(0);
    passed_then_end(t);
    CHECK(fclose(older) == 0);
}

// A handler over an input wait holds the stream, reads more (waiting inside) and writes: the walk passes once the handler has given the
// stream back and only the input wait is left.
static atomic_int nested_read_in;

static void read_and_write_in_a_handler(int sig) {
    (void)sig;
    flockfile(shared);
    char b[16];
    atomic_store(&nested_read_in, 1);
    CHECK(fgets(b, sizeof b, shared) != 0);
    CHECK(fputs("reply", shared) >= 0);
    atomic_store(&handler_wrote, 1);
    funlockfile(shared);
}

static void a_walk_passes_after_a_handler_that_read(void) {
    shared = talk();
    struct sigaction a;
    memset(&a, 0, sizeof a);
    a.sa_handler = read_and_write_in_a_handler;
    a.sa_flags = SA_RESTART;
    CHECK(sigaction(SIGUSR1, &a, 0) == 0);
    atomic_store(&reader_in, 0);
    atomic_store(&nested_read_in, 0);
    atomic_store(&handler_wrote, 0);
    pthread_t t = start(wait_for_a_line, 0);
    while (!atomic_load(&reader_in))
        nap(1);
    nap(100);
    CHECK(pthread_kill(t, SIGUSR1) == 0);
    while (!atomic_load(&nested_read_in))
        nap(1);
    nap(100);
    CHECK(write(peer, "1\n", 2) == 2);
    while (!atomic_load(&handler_wrote))
        nap(1);
    nap(100);
    signal(SIGALRM, SIG_DFL);
    alarm(10);
    CHECK(fflush(0) == 0);
    alarm(0);
    char b[8];
    CHECK(recv(peer, b, sizeof b, MSG_DONTWAIT) == 5 && memcmp(b, "reply", 5) == 0);
    CHECK(write(peer, "go\n", 3) == 3);
    join(t);
    CHECK(fclose(shared) == 0 && close(peer) == 0);
}

// A handler's write to the stream its thread reads is blocked as it is given back: a walk waits for it, and passes the reader once it is
// out.
static int reader_end;

static void write_a_z(int sig) {
    (void)sig;
    CHECK(fputs("z", shared) >= 0);
}

static void *drain_to_z(void *arg) {
    (void)arg;
    nap(200);
    char b[512];
    for (long turn = 0; turn < 1000000; turn++) {
        ssize_t n = read(peer, b, sizeof b);
        CHECK(n > 0);
        if (b[n - 1] == 'z')
            break;
    }
    return 0;
}

static void a_walk_passes_once_a_handlers_write_is_out(void) {
    shared = talk();
    reader_end = fileno(shared);
    struct sigaction a;
    memset(&a, 0, sizeof a);
    a.sa_handler = write_a_z;
    a.sa_flags = SA_RESTART;
    CHECK(sigaction(SIGUSR1, &a, 0) == 0);
    atomic_store(&reader_in, 0);
    pthread_t t = start(wait_for_a_line, 0);
    while (!atomic_load(&reader_in))
        nap(1);
    nap(100);
    fill_pipe(reader_end);
    CHECK(pthread_kill(t, SIGUSR1) == 0);
    nap(100);
    pthread_t d = start(drain_to_z, 0);
    signal(SIGALRM, SIG_DFL);
    alarm(10);
    CHECK(fflush(0) == 0);
    alarm(0);
    join(d);
    CHECK(write(peer, "go\n", 3) == 3);
    join(t);
    CHECK(fclose(shared) == 0 && close(peer) == 0);
}

// A handler over a wait for a stream forks once the holder has given it back and ended: the child's call takes the stream as the child's.
static atomic_int let_go;
static pthread_t the_holder;

// (`alarm`'s signal is the process's: a thread that holds something for its handler to wait for keeps it off itself)
static void leave_the_alarm_to_main(void) {
    sigset_t s;
    CHECK(sigemptyset(&s) == 0 && sigaddset(&s, SIGALRM) == 0);
    CHECK(pthread_sigmask(SIG_BLOCK, &s, 0) == 0);
}

static void *hold_until_told(void *arg) {
    (void)arg;
    leave_the_alarm_to_main();
    flockfile(shared);
    atomic_store(&holding, 1);
    for (int i = 0; i < 1000 && !atomic_load(&let_go); i++)
        nap(10);
    funlockfile(shared);
    return 0;
}

static void end_the_holder_and_fork(int sig) {
    (void)sig;
    atomic_store(&let_go, 1);
    join(the_holder);
    forked_as = fork();
}

extern uint64_t __os_stream_owner(FILE *f);

static void a_fork_under_a_wait_for_a_stream(void) {
    shared = scratch();
    atomic_store(&holding, 0);
    atomic_store(&let_go, 0);
    forked_as = -2;
    struct sigaction a;
    memset(&a, 0, sizeof a);
    a.sa_handler = end_the_holder_and_fork;
    a.sa_flags = SA_RESTART;
    CHECK(sigaction(SIGALRM, &a, 0) == 0);
    the_holder = start(hold_until_told, 0);
    while (!atomic_load(&holding))
        nap(1);
    alarm(1);
    CHECK(fputs("after", shared) >= 0);
    CHECK(forked_as >= 0);
    // (a lock taken in the parent's thread's name would still be held)
    int free_now = __os_stream_owner(shared) == 0 && other_gets() == 1;
    if (forked_as == 0)
        _exit(free_now ? 0 : 1);
    int status = -1;
    CHECK(waitpid(forked_as, &status, 0) == forked_as);
    CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0);
    CHECK(free_now && fclose(shared) == 0);
}

// A handler run in a wait for a stream takes it, waiting itself, and returns holding it: the wait ends with one take more.
static void take_it_in_a_handler(int sig) {
    (void)sig;
    atomic_store(&let_go, 1);
    flockfile(shared);
}

static void a_handler_returns_holding_the_stream_waited_for(void) {
    shared = scratch();
    atomic_store(&holding, 0);
    atomic_store(&let_go, 0);
    struct sigaction a;
    memset(&a, 0, sizeof a);
    a.sa_handler = take_it_in_a_handler;
    a.sa_flags = SA_RESTART;
    CHECK(sigaction(SIGALRM, &a, 0) == 0);
    pthread_t t = start(hold_until_told, 0);
    while (!atomic_load(&holding))
        nap(1);
    alarm(1);
    CHECK(fputs("after", shared) >= 0);
    join(t);
    CHECK(atomic_load(&let_go) && other_gets() == 0);
    funlockfile(shared);
    CHECK(other_gets() == 1);
    CHECK(fclose(shared) == 0);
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

/* The end of the main thread alone: the others go on, and the last one to end ends the process as `exit(0)` does. Each case is a
 * child that says what happened down a pipe. */
static int told[2];
static pthread_t first_thread;
static atomic_int usr1_seen;
static FILE *told_stream;

static void tell(const char *s) { CHECK(write(told[1], s, strlen(s)) == (ssize_t)strlen(s)); }
static void on_usr1(int sig) {
    (void)sig;
    atomic_fetch_add(&usr1_seen, 1);
}
static void at_the_end(void) { tell("x"); }
static void main_cleanup(void *arg) {
    (void)arg;
    tell("c");
}
static void main_specific(void *arg) {
    (void)arg;
    tell("d");
}

static void *outlives_main(void *arg) {
    (void)arg;
    void *ret = 0;
    CHECK(pthread_join(first_thread, &ret) == 0);
    CHECK(ret == (void *)42);
#ifndef STANDALONE
    /* the stream it held passed on as it ended (glibc keeps it locked) */
    CHECK(ftrylockfile(told_stream) == 0);
    funlockfile(told_stream);
#endif
#ifndef STANDALONE
    CHECK(pthread_join(first_thread, &ret) == EINVAL);
#endif
    /* a signal from another process is for a thread that is left: this one, in one long sleep */
    tell("r");
    struct timespec long_sleep = {5, 0};
    int slept = nanosleep(&long_sleep, 0);
    CHECK(slept == -1 && errno == EINTR && atomic_load(&usr1_seen) == 1);
    /* left in the stream for the end of the process to write out */
    CHECK(fputs("f", told_stream) >= 0);
    tell("w");
    return 0;
}

static void *outlives_longer(void *arg) {
    nap((long)(intptr_t)arg);
    tell("t");
    return 0;
}

static void *says(void *arg) {
    tell(arg);
    return 0;
}

#ifndef STANDALONE
/* An `atexit` function of the last thread's `exit` may make a thread and join it. This OS only: glibc (2.43) never returns from the
 * join, as the joined thread, the last one to end, calls `exit` again and waits for the exit that joins it. */
static void a_thread_at_the_end(void) {
    pthread_t t;
    CHECK(pthread_create(&t, 0, says, "t") == 0);
    CHECK(pthread_join(t, 0) == 0);
    tell("j");
}
#endif

static void main_leaves(int how) {
    pthread_key_t key;
    pthread_t t;
    signal(SIGUSR1, on_usr1);
    told_stream = fdopen(dup(told[1]), "w");
    CHECK(told_stream != 0);
    CHECK(atexit(at_the_end) == 0);
    CHECK(pthread_key_create(&key, main_specific) == 0);
    CHECK(pthread_setspecific(key, &key) == 0);
    first_thread = pthread_self();
    if (how == 0) {
        CHECK(pthread_create(&t, 0, outlives_main, 0) == 0);
#ifndef STANDALONE
        flockfile(told_stream);
#endif
    } else if (how == 1) {
        for (int i = 0; i < 2; i++) {
            CHECK(pthread_create(&t, 0, outlives_longer, (void *)(intptr_t)(50 + 100 * i)) == 0);
            CHECK(pthread_detach(t) == 0);
        }
    }
#ifndef STANDALONE
    else {
        CHECK(atexit(a_thread_at_the_end) == 0);
    }
#endif
    pthread_cleanup_push(main_cleanup, 0);
    pthread_exit((void *)42);
    pthread_cleanup_pop(0);
}

static void the_main_thread_ends(int how, const char *want) {
    CHECK(pipe(told) == 0);
    pid_t child = fork();
    CHECK(child >= 0);
    if (child == 0) {
        close(told[0]);
        main_leaves(how);
        _exit(2);
    }
    close(told[1]);
    char got[32] = {0};
    size_t n = 0;
    ssize_t r;
    int signalled = 0;
    while (n < sizeof got - 1 && (r = read(told[0], got + n, sizeof got - 1 - n)) > 0) {
        n += (size_t)r;
        if (!signalled && strchr(got, 'r')) {
            nap(200);
            CHECK(kill(child, SIGUSR1) == 0);
            signalled = 1;
        }
    }
    int status = -1;
    CHECK(waitpid(child, &status, 0) == child);
    CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0);
    if (strcmp(got, want) != 0)
        printf("got %s, not %s\n", got, want);
    CHECK(strcmp(got, want) == 0);
    close(told[0]);
}

/* `pthread_exit` in a `vfork` child ends the child alone. */
static void a_vfork_child_ends_its_thread(void) {
    pid_t child = fork();
    CHECK(child >= 0);
    if (child == 0) {
        pid_t v = vfork();
        if (v == 0)
            pthread_exit(0);
        int status = -1;
        _exit(v > 0 && waitpid(v, &status, 0) == v && WIFEXITED(status) && WEXITSTATUS(status) == 0 ? 3 : 4);
    }
    int status = -1;
    CHECK(waitpid(child, &status, 0) == child);
    if (status != 3 << 8) printf("vfork child's parent ended %#x\n", status);
    CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 3);
}

/* A thread on a stack of the program's own, which is the program's again once it is joined. */
static void *where_am_i(void *arg) {
    volatile char here[2000];
    here[0] = here[1999] = 1;
    *(uintptr_t *)arg = (uintptr_t)&here[0];
    return 0;
}

static void a_stack_of_the_programs(void) {
    size_t size = 256 * 1024, got_size = 0;
    void *stack = 0, *got = 0;
    pthread_attr_t a;
    CHECK(posix_memalign(&stack, 65536, size) == 0);
    CHECK(pthread_attr_init(&a) == 0);
    CHECK(pthread_attr_setstack(&a, stack, 100) == EINVAL);
    CHECK(pthread_attr_setstack(&a, stack, size) == 0);
    CHECK(pthread_attr_getstack(&a, &got, &got_size) == 0);
    CHECK(got == stack && got_size == size);
    for (int i = 0; i < 3; i++) {
        uintptr_t at = 0;
        pthread_t t;
        memset(stack, 0, size);
        CHECK(pthread_create(&t, &a, where_am_i, &at) == 0);
        CHECK(pthread_join(t, 0) == 0);
        CHECK(at >= (uintptr_t)stack && at < (uintptr_t)stack + size);
    }
    CHECK(pthread_attr_destroy(&a) == 0);
    free(stack);
}

static int stdiolock_test(void) {
    setvbuf(stdout, 0, _IOLBF, 0);
    // (the forks first: this OS refuses one while a second thread lives)
    fork_holding();
    exit_while_writing();
    the_main_thread_ends(0, "cdrwxf");
    the_main_thread_ends(1, "cdttx");
#ifdef STANDALONE
    the_main_thread_ends(2, "cdx");
#else
    the_main_thread_ends(2, "cdtjx");
#endif
#ifndef STANDALONE
    a_vfork_child_ends_its_thread();
#endif
    a_stack_of_the_programs();
#ifndef STANDALONE
    fork_under_an_eventfd_write(1);
    fork_under_an_eventfd_write(0);
    a_fork_under_a_closed_stream();
    exit_while_reading();
    exit_before_the_read();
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
    changed_pc_out_of_a_flush_on_a_pushed_frame();
    a_release_on_the_way_out_runs_no_handler();
    a_fork_under_a_wait_for_a_stream();
    a_handler_returns_holding_the_stream_waited_for();
    a_leave_inside_a_handler(0);
    a_leave_inside_a_handler(1);
    a_walk_passes_a_waiting_reader(0);
    a_walk_passes_a_waiting_reader(1);
    a_queued_walk_is_woken(0);
    a_queued_walk_is_woken(1);
    a_walk_waits_for_a_handler_that_holds();
    the_holder_waits_under_a_walk(0, 0);
    the_holder_waits_under_a_walk(1, 0);
    the_holder_waits_under_a_walk(1, SIGUSR2);
    a_woken_walk_loses_no_signal();
    a_walk_passes_after_a_handler_that_read();
    a_walk_passes_once_a_handlers_write_is_out();
    a_reader_left_from_a_nested_read();
    a_jump_back_over_a_wait_gives_the_mark_back();
    thread_ended_in_a_blocked_flush(0);
    thread_ended_in_a_blocked_flush(1);
    a_cycle();
    a_key_made_again();
#endif
    return 0;
}

#ifdef STANDALONE
int main(void) { return stdiolock_test(); }
#else
int stdiolock_run(void) { return stdiolock_test(); }
#endif
