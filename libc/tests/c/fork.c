/* S11-FORK: `fork` as the C library gives it, run by the suite (`ctest fork <case>`) in jobs the suite can look at afterwards. The return value says
 * which check failed (0: none); the suite names the cases. A child's own failures are its exit code, 1 to 99, which the parent passes up as 100 plus it. */
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <semaphore.h>
#include <signal.h>
#include <spawn.h>
#include <setjmp.h>
#include <stdio.h>
#include <stdlib.h>
#include <time.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

extern char **environ;

static int global = 7;
static char big[3 * 4096] = "in the image";
static int pre = 0, par = 0, chi = 0;
static void on_prepare(void) { pre++; }
static void on_parent(void) { par++; }
static void on_child(void) { chi++; }

static int wait_code(pid_t p) {
    int st = 0;
    if (waitpid(p, &st, 0) != p) return -1;
    if (!WIFEXITED(st)) return -2;
    return WEXITSTATUS(st);
}

/* Copy-on-write: the child sees what the parent had at the call (the data, the heap, the stack, a private mapping) and what it writes is its own;
 * what the parent writes after the call is not the child's. The handlers run once each in their process. */
static int snapshot(void) {
    int local = 11;
    char *heap = malloc(10000);
    char *map = mmap(NULL, 8 * 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (!heap || map == MAP_FAILED) return 1;
    memset(heap, 'h', 10000);
    memset(map, 'm', 8 * 4096);
    int toc[2], top[2];
    if (pipe(toc) || pipe(top)) return 2;
    if (pthread_atfork(on_prepare, on_parent, on_child)) return 3;
    pid_t p = fork();
    if (p < 0) return 4;
    if (p == 0) {
        int bad = 0;
        if (chi != 1 || pre != 1 || par != 0) bad = 1;
        if (global != 7 || local != 11 || heap[9999] != 'h' || map[8 * 4096 - 1] != 'm' || strcmp(big, "in the image")) bad = 2;
        global = 70; local = 110; heap[0] = 'C'; map[0] = 'C'; big[0] = 'C';
        char *more = malloc(50000); /* the child's allocator works */
        if (!more) bad = 3; else { memset(more, 1, 50000); free(more); }
        char c = 'r';
        write(top[1], &c, 1);
        read(toc[0], &c, 1); /* the parent has now written its own */
        if (global != 70) bad = 4;
        else if (heap[1] != 'h') bad = 5;
        else if (map[1] != 'm') bad = 6;
        else if (big[1] != 'n') bad = 7;
        _exit(bad);
    }
    char c;
    read(top[0], &c, 1);
    if (pre != 1 || par != 1 || chi != 0) return 5;
    if (global != 7 || local != 11 || heap[0] != 'h' || map[0] != 'm' || big[0] != 'i') return 6; /* the child's writes were not ours */
    global = 8; heap[1] = 'P'; map[1] = 'P'; big[1] = 'P';
    write(toc[1], &c, 1);
    int code = wait_code(p);
    if (code != 0) return 100 + code;
    if (global != 8) return 7;
    /* a second fork from the same process, and the child's child */
    p = fork();
    if (p < 0) return 8;
    if (p == 0) {
        pid_t q = fork();
        if (q < 0) _exit(1);
        if (q == 0) _exit(map[0] == 'm' ? 0 : 2);
        _exit(wait_code(q) == 0 ? 0 : 3);
    }
    if (wait_code(p) != 0) return 9;
    return 0;
}

/* MAP_SHARED|MAP_ANONYMOUS is one memory for the parent and the child. */
static int shared(void) {
    volatile int *m = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    if (m == MAP_FAILED) return 1;
    m[0] = 1;
    pid_t p = fork();
    if (p < 0) return 2;
    if (p == 0) {
        if (m[0] != 1) _exit(1);
        m[0] = 2; m[1] = 3;
        _exit(0);
    }
    int code = wait_code(p);
    if (code != 0) return 100 + code;
    if (m[0] != 2 || m[1] != 3) return 3;
    /* and what the parent writes after is the child's to see */
    int toc[2];
    if (pipe(toc)) return 4;
    p = fork();
    if (p == 0) {
        char c;
        read(toc[0], &c, 1);
        _exit(m[2] == 9 ? 0 : 1);
    }
    m[2] = 9;
    write(toc[1], "x", 1);
    if (wait_code(p) != 0) return 5;
    /* a cut of a shared mapping in one process gives nothing back that the other may be using */
    volatile char *two = mmap(NULL, 2 * 4096, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    if (two == MAP_FAILED) return 6;
    two[4096] = 42;
    p = fork();
    if (p == 0) _exit(munmap((void *)(two + 4096), 4096) == 0 ? 0 : 1);
    if (wait_code(p) != 0) return 7;
    return two[4096] == 42 ? 0 : 8;
}

/* A descriptor's offset is one for the parent and the child (an open file description). */
static int offsets(void) {
    int fd = open("fork-offsets.txt", O_RDWR | O_CREAT | O_TRUNC, 0644);
    if (fd < 0) return 1;
    if (write(fd, "abcdefghijklmnop", 16) != 16 || lseek(fd, 0, SEEK_SET) != 0) return 2;
    pid_t p = fork();
    if (p < 0) return 3;
    if (p == 0) {
        char b[2];
        if (read(fd, b, 2) != 2 || memcmp(b, "ab", 2)) _exit(1);
        _exit(0);
    }
    if (wait_code(p) != 0) return 4;
    char b[2];
    if (read(fd, b, 2) != 2 || memcmp(b, "cd", 2)) return 5; /* the child's read moved our offset */
    if (lseek(fd, 10, SEEK_SET) != 10) return 6;
    p = fork();
    if (p == 0) {
        char c;
        if (read(fd, &c, 1) != 1 || c != 'k') _exit(1); /* and our seek moved the child's */
        if (lseek(fd, 1, SEEK_SET) != 1) _exit(2);
        _exit(0);
    }
    if (wait_code(p) != 0) return 7;
    if (read(fd, b, 2) != 2 || memcmp(b, "bc", 2)) return 8; /* the child's seek moved ours */
    /* the descriptor table is the child's own: a close there is not ours */
    p = fork();
    if (p == 0) { close(fd); _exit(0); }
    if (wait_code(p) != 0) return 9;
    if (read(fd, b, 2) != 2) return 10;
    close(fd);
    unlink("fork-offsets.txt");
    return 0;
}

/* STR11: a program started with a descriptor as its standard output (`posix_spawn`; the suite serves the start and runs this program again as `fork spawnchild`) shares
 * the open file description: its output continues the parent's offset, and the parent's goes on from where the child's ended. `self` is this program's name. */
static int spawnoffset(const char *self) {
    int fd = open("spawn-offset.txt", O_RDWR | O_CREAT | O_TRUNC, 0644);
    if (fd < 0) return 1;
    if (write(fd, "abc", 3) != 3) return 2;
    int was_in = dup(0), was_out = dup(1); /* (the suite gives no standard streams: these are the library's dead ends) */
    if (dup2(fd, 0) != 0 || dup2(fd, 1) != 1) return 3;
    char *av[] = {(char *)self, "fork", "spawnchild", NULL};
    pid_t p = -1;
    int r = posix_spawn(&p, self, NULL, NULL, av, environ);
    if (was_in >= 0) { dup2(was_in, 0); close(was_in); } else close(0);
    if (was_out >= 0) { dup2(was_out, 1); close(was_out); } else close(1);
    if (r) return 4;
    if (wait_code(p) != 0) return 5;
    if (lseek(fd, 0, SEEK_CUR) != 6) return 6; /* the child's three bytes moved our offset */
    if (write(fd, "ghi", 3) != 3) return 7;
    char b[9];
    if (pread(fd, b, 9, 0) != 9 || memcmp(b, "abcdefghi", 9)) return 8;
    close(fd);
    unlink("spawn-offset.txt");
    return 0;
}

/* (the started program of `spawnoffset`: its standard output is the parent's file) */
static int spawnchild(void) {
    return write(1, "def", 3) == 3 ? 0 : 1;
}

/* STR11: a process killed while it writes leaves the description it shares with its parent whole: every byte it wrote moved the one offset, the parent's next write
 * follows the last of them, and nothing is left for the suite to find in the job (the offset is the stream's, not a page the processes keep). */
static int killedwriting(void) {
    int fd = open("killed-writing.txt", O_RDWR | O_CREAT | O_TRUNC, 0644);
    int up[2];
    if (fd < 0 || pipe(up)) return 1;
    pid_t p = fork();
    if (p < 0) return 2;
    if (p == 0) {
        char buf[100];
        memset(buf, 'x', sizeof buf);
        if (write(fd, buf, sizeof buf) != (ssize_t)sizeof buf || write(up[1], "r", 1) != 1) _exit(1);
        for (;;) {
            if (write(fd, "x", 1) != 1) _exit(2);
        }
    }
    char c;
    if (read(up[0], &c, 1) != 1) return 3; /* it is writing */
    if (kill(p, SIGKILL)) return 4;
    int st;
    if (waitpid(p, &st, 0) != p || !WIFSIGNALED(st) || WTERMSIG(st) != SIGKILL) return 5;
    struct stat sb;
    off_t at = lseek(fd, 0, SEEK_CUR);
    if (fstat(fd, &sb) || at < 101 || sb.st_size != at) return 6; /* every byte it wrote moved the one offset, none past it */
    if (write(fd, "Z", 1) != 1) return 7;
    if (lseek(fd, 0, SEEK_CUR) != at + 1) return 8;
    char z;
    if (pread(fd, &z, 1, at) != 1 || z != 'Z') return 9;
    if (pread(fd, &z, 1, at - 1) != 1 || z != 'x') return 10;
    close(fd);
    unlink("killed-writing.txt");
    return 0;
}

/* A child that is killed (blocked in a read, or running) goes without a trace: the suite looks at the job afterwards. */
static int killed(void) {
    int fds[2];
    if (pipe(fds)) return 1;
    char *m = mmap(NULL, 64 * 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (m == MAP_FAILED) return 2;
    memset(m, 1, 64 * 4096);
    pid_t blocked = fork();
    if (blocked == 0) { char c; memset(m, 2, 64 * 4096); read(fds[0], &c, 1); _exit(0); }
    pid_t spinning = fork();
    if (spinning == 0) { for (volatile unsigned long i = 0;; i++) m[i % (64 * 4096)] = 3; }
    if (blocked < 0 || spinning < 0) return 3;
    usleep(100000);
    if (kill(blocked, SIGKILL) || kill(spinning, SIGKILL)) return 4;
    int st;
    if (waitpid(blocked, &st, 0) != blocked || !WIFSIGNALED(st) || WTERMSIG(st) != SIGKILL) return 5;
    if (waitpid(spinning, &st, 0) != spinning || !WIFSIGNALED(st) || WTERMSIG(st) != SIGKILL) return 6;
    if (m[0] != 1) return 7;
    /* a child left behind when the parent ends ends with it: this one is the suite's to find gone */
    pid_t orphan = fork();
    if (orphan == 0) { for (;;) usleep(1000); }
    if (orphan < 0) return 8;
    return 0;
}

static void *idle(void *a) { usleep(300000); return a; }

/* A process with a second thread cannot be forked (SCHED-SMP-SPEC 5.9): ENOSYS, and nothing is left. */
static int threaded(void) {
    pthread_t t;
    if (pthread_create(&t, NULL, idle, NULL)) return 1;
    errno = 0;
    pid_t p = fork();
    if (p != -1 || errno != ENOSYS) return 2;
    pthread_join(t, NULL);
    p = fork(); /* the thread is gone: a fork works again */
    if (p == 0) _exit(0);
    if (p < 0 || wait_code(p) != 0) return 3;
    return 0;
}

/* At the job's page limit a fork fails with nothing left behind (NR13: the job's QUOTA is EAGAIN, as POSIX says of a resource limit; NO_MEMORY is ENOMEM), and works again once the memory is given back. The suite runs it in a job of the
 * program's own pages (not what it shares), as many again (the child's copy) and 1024 more. */
static int limit(void) {
    enum { PAGES = 1300 };
    char *m = mmap(NULL, PAGES * 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (m == MAP_FAILED) return 1;
    for (int i = 0; i < PAGES; i++) m[i * 4096] = (char)(i + 1);
    for (int round = 0; round < 3; round++) {
        errno = 0;
        pid_t p = fork();
        if (p == 0) _exit(0);
        if (p != -1 || (errno != EAGAIN && errno != ENOMEM)) return 2;
    }
    for (int i = 0; i < PAGES; i++)
        if (m[i * 4096] != (char)(i + 1)) return 3;
    if (munmap(m, PAGES * 4096)) return 4;
    pid_t p = fork();
    if (p < 0) return 5;
    if (p == 0) _exit(0);
    return wait_code(p) == 0 ? 0 : 6;
}

/* A fork that is refused leaves nothing behind, at whichever step it is refused (the suite runs this with a process server, which holds a handle on a child
 * once it is bound: closing ours does not end it). The job is filled, and each try is made with two pages less in it, so that each fork is refused further
 * along; the child of a refused one holds every descriptor, the write end of the pipe among them, until it is ended. */
static int abandoned(void) {
    enum { STEP = 2, MOST = 4096 };
    int end[2], refusals = 0;
    if (pipe(end) || fcntl(end[0], F_SETFL, O_NONBLOCK)) return 1;
    for (long n = MOST; n >= 0; n -= STEP) {
        char *m = n ? mmap(NULL, n * 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0) : NULL;
        if (m == MAP_FAILED) continue;
        errno = 0;
        pid_t p = fork();
        if (p == 0) _exit(0);
        int refused = p < 0 && (errno == EAGAIN || errno == ENOMEM);
        if (n && munmap(m, n * 4096)) return 2;
        if (p > 0) {
            if (wait_code(p) != 0) return 3;
            break;
        }
        if (!refused) return 4;
        if (waitpid(-1, NULL, WNOHANG) != -1 || errno != ECHILD) return 5;
        refusals++;
        if (!n) return 6;
    }
    close(end[1]);
    char c;
    ssize_t got = -1;
    for (int i = 0; i < 500 && (got = read(end[0], &c, 1)) != 0; i++) usleep(10000);
    if (got != 0) return 8;
    return refusals >= 3 ? 0 : 9;
}

/* A `posix_spawn` that is told its start failed (the suite binds the program first): it returns an error. */
static int lostspawn(void) {
    char *av[] = {"lost", NULL};
    pid_t p;
    return posix_spawn(&p, "lost", NULL, NULL, av, environ) ? 0 : 1;
}

/* A program whose job allows one process (OD247: a profile entry lowered it) gets EAGAIN from fork, every time, and keeps its memory. */
static int refused(void) {
    static char mark = 5;
    for (int i = 0; i < 3; i++) {
        errno = 0;
        pid_t p = fork();
        if (p == 0) _exit(0);
        if (p != -1 || errno != EAGAIN) return 1;
    }
    return mark == 5 ? 0 : 2;
}

/* A thread bomb (QDEF1): make threads, each waiting for the gate, until `pthread_create` is refused, say how many worked and why the next did not, then
 * open the gate and join them all. In a job that allows N threads the main thread is one of them, so N - 1 are made and the next is EAGAIN. */
static pthread_mutex_t gate = PTHREAD_MUTEX_INITIALIZER;
static void *gate_thread(void *arg) {
    pthread_mutex_lock(&gate);
    pthread_mutex_unlock(&gate);
    return arg;
}
static int threadbomb(void) {
    static pthread_t t[2048];
    int n = 0, err = 0;
    pthread_mutex_lock(&gate);
    for (; n < 2048; n++) {
        err = pthread_create(&t[n], NULL, gate_thread, NULL);
        if (err) break;
    }
    printf("threads %d errno %d\n", n, err);
    fflush(stdout);
    pthread_mutex_unlock(&gate);
    for (int i = 0; i < n; i++)
        if (pthread_join(t[i], NULL)) return 3;
    if (err != EAGAIN) return 2;
    /* with them gone, a thread can be made again */
    pthread_t x;
    if (pthread_create(&x, NULL, gate_thread, NULL) || pthread_join(x, NULL)) return 4;
    return 0;
}

/* `ctest spawnmany N SECS` (QDEF1): start up to N copies of `busybox sleep SECS` with `posix_spawn`, say `spawned K`, and wait for the K that started: many live
 * descendants of one program, which the shell serves without a cap of its own and without slowing down. A spawn that is refused (a session's quota)
 * stops the starting and not the program: the ones that started are kept, as a program would keep them. */
int spawnmany_test(int argc, char **argv) {
    int n = argc > 2 ? atoi(argv[2]) : 100;
    const char *secs = argc > 3 ? argv[3] : "30";
    static pid_t pids[4096];
    if (n < 1 || n > 4096) return 1;
    int k = 0, r = 0;
    for (; k < n; k++) {
        char *av[] = {"busybox", "sleep", (char *)secs, NULL};
        r = posix_spawn(&pids[k], "busybox", NULL, NULL, av, environ);
        if (r) break;
    }
    /* (a refusal says which spawn and why on standard error, which the shell test does not discard, and in the exit status: the errno) */
    if (r) fprintf(stderr, "spawnmany: spawn %d of %d refused: errno %d\n", k, n, r);
    printf("spawned %d\n", k);
    fflush(stdout);
    for (int i = 0; i < k; i++) {
        int st;
        waitpid(pids[i], &st, 0);
    }
    return k == n ? 0 : (r > 0 && r < 256 ? r : 3);
}

/* CALL4 (OD421): a parent and its forked child call one server over the connection they share (the working directory's), at the same time, with no scheme
 * of ids between them: each call is answered by the reply id the kernel gave it, so each gets its own file's size back, a thousand times each. */
static int calls(void) {
    struct stat sa, sb;
    int fa = open("fork-calls-a.txt", O_WRONLY | O_CREAT | O_TRUNC, 0644);
    int fb = open("fork-calls-b.txt", O_WRONLY | O_CREAT | O_TRUNC, 0644);
    if (fa < 0 || fb < 0) return 1;
    if (write(fa, "aaaaa", 5) != 5 || write(fb, "bbbbbbbbb", 9) != 9) return 2;
    close(fa);
    close(fb);
    int go[2];
    if (pipe(go)) return 3;
    pid_t p = fork();
    if (p < 0) return 4;
    if (p == 0) {
        char c;
        if (read(go[0], &c, 1) != 1) _exit(1);
        for (int i = 0; i < 1000; i++)
            if (stat("fork-calls-b.txt", &sb) || sb.st_size != 9) _exit(2);
        _exit(0);
    }
    write(go[1], "g", 1);
    int bad = 0;
    for (int i = 0; i < 1000; i++)
        if (stat("fork-calls-a.txt", &sa) || sa.st_size != 5) { bad = 1; break; }
    int code = wait_code(p);
    unlink("fork-calls-a.txt");
    unlink("fork-calls-b.txt");
    if (code != 0) return 10 + code;
    return bad ? 5 : 0;
}

/* NR13 (1): a fork made as soon as a thread has ended works at the first call. A detached thread (or one detached after it was made) is not joined, so
 * nothing but `fork` itself says when the kernel has finished with it: a process that counts a second thread is ENOSYS, and once none is counted the
 * regions of the process must not name that thread's stack. (The loop on ENOSYS is the test's wait for the thread count: it is bounded.)
 * The window between the count reaching 0 and the kernel freeing the stack is a few instructions wide: a mutation check (fork without waiting for the ended
 * threads' handles) did not fail this test in one boot, so it is a regression smoke for the path, not proof of the ordering. */
static volatile int quick_done;
static void *quick(void *a) { quick_done = 1; return a; }
static int forkrace(void) {
    for (int i = 0; i < 100; i++) {
        pthread_attr_t at;
        pthread_t t;
        pthread_attr_init(&at);
        if (i % 2 == 0) pthread_attr_setdetachstate(&at, PTHREAD_CREATE_DETACHED);
        quick_done = 0;
        if (pthread_create(&t, &at, quick, NULL)) return 1;
        if (i % 2 == 1) pthread_detach(t);
        for (long spin = 0; !quick_done; spin++)
            if (spin > 100000000L) return 4;
        pid_t p = -1;
        long tries = 0;
        while ((p = fork()) < 0 && errno == ENOSYS)
            if (++tries > 100000000L) return 4;
        if (p < 0) return 2;
        if (p == 0) _exit(0);
        if (wait_code(p) != 0) return 3;
    }
    return 0;
}

/* NR13 (2): both processes open one new named semaphore at the same moment (a gate in shared memory), each takes one of its two units: both found it
 * whole, and the value is 0 at the end. */
static int semrace(void) {
    volatile int *gate = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    if (gate == MAP_FAILED) return 4;
    for (int i = 0; i < 30; i++) {
        char name[32];
        snprintf(name, sizeof name, "/nr13_race_%d", i);
        gate[0] = gate[1] = 0;
        pid_t p = fork();
        if (p < 0) return 4;
        if (p == 0) {
            gate[1] = 1;
            for (long s = 0; !gate[0]; s++) if (s > 100000000L) _exit(9);
            sem_t *c = sem_open(name, O_CREAT, 0600, 2);
            if (c == SEM_FAILED) _exit(1);
            if (sem_trywait(c)) _exit(2);
            _exit(0);
        }
        for (long s = 0; !gate[1]; s++) if (s > 100000000L) return 4;
        gate[0] = 1;
        sem_t *s = sem_open(name, O_CREAT, 0600, 2);
        if (s == SEM_FAILED) return 1;
        if (sem_trywait(s)) {
            int c = wait_code(p);
            return c ? 100 + c : 2;
        }
        int c = wait_code(p);
        if (c) return 100 + c;
        int v = -1;
        sem_getvalue(s, &v);
        if (v != 0) return 3;
        sem_close(s);
        sem_unlink(name);
    }
    return 0;
}

/* NR13 (3): `waitpid(WCONTINUED)` for a stopped child waits for the child's going on and polls nothing: a thread made after the fork continues the child
 * after a long sleep, and the wait costs a handful of system calls, where a 10 ms tick would cost some for each tick (the sleep is 300 ms). */
extern unsigned long long __os_syscall_count(void);
static pid_t cont_child;
static void *continuer(void *a) {
    struct timespec ts = {0, 300000000};
    nanosleep(&ts, NULL);
    kill(cont_child, SIGCONT);
    return a;
}
static int contwait(void) {
    pid_t p = fork();
    if (p < 0) return 1;
    if (p == 0) {
        for (;;) pause();
    }
    cont_child = p;
    int st = 0;
    if (kill(p, SIGSTOP)) return 2;
    if (waitpid(p, &st, WUNTRACED) != p || !WIFSTOPPED(st)) return 3;
    pthread_t t;
    (void)__os_syscall_count(); /* (the first call starts the count) */
    if (pthread_create(&t, NULL, continuer, NULL)) return 4;
    unsigned long long before = __os_syscall_count();
    if (waitpid(p, &st, WCONTINUED) != p || !WIFCONTINUED(st)) return 5;
    unsigned long long used = __os_syscall_count() - before;
    pthread_join(t, NULL);
    kill(p, SIGKILL);
    waitpid(p, &st, 0);
    /* the other thread's calls are in the count: the sleep, the continue and the shell's answer; a tick every 10 ms for 300 ms is far above this */
    return used < 60 ? 0 : 6;
}

/* IPK2: a pipe holds 64 KiB, its writes are pages of its maker's kernel bytes, and `QUOTA` is no answer of a write: a non-blocking pipe filled with 4 KiB writes takes
 * exactly 65536 bytes and then says EAGAIN; a read of less than a page gives no page back (still EAGAIN); a read that finishes a page does (a byte goes in). */
static int pipefill(void) {
    int fds[2];
    if (pipe(fds)) return 1;
    char buf[4096], rd[4096];
    memset(buf, 'q', sizeof buf);
    long total = 0;
    int filled = 0;
    if (fcntl(fds[1], F_SETFL, O_NONBLOCK)) return 1;
    for (int i = 0; i < 64; i++) {
        ssize_t n = write(fds[1], buf, sizeof buf);
        if (n > 0) { total += n; continue; }
        if (errno != EAGAIN) return 3;
        filled = 1;
        break;
    }
    if (!filled) return 4;
    if (total != 65536) return 5;
    if (read(fds[0], rd, 100) != 100) return 6;
    if (write(fds[1], buf, 1) != -1 || errno != EAGAIN) return 7;
    if (read(fds[0], rd, 4096) != 4096) return 8;
    if (write(fds[1], buf, 1) != 1) return 9;
    return 0;
}

/* NR13 (4): `sigwait` returns on a `kill` of the process from another thread, and waits for it with no 10 ms tick: the other thread raises after 300 ms, and the wait costs a
 * handful of system calls, where a tick would cost some for each of thirty. */
static void *raiser(void *a) {
    struct timespec ts = {0, 300000000};
    nanosleep(&ts, NULL);
    kill(getpid(), SIGUSR1); // (the process's: a raise is the raising thread's own, SGN2)
    return a;
}
/* NR13: a blocked SIGALRM from `alarm` is what `sigwait` waits for, with nothing else to wake it; and a raise before the program's first wait is not lost. */
static int alarmwait(void) {
    sigset_t set;
    int sig = 0;
    sigemptyset(&set);
    sigaddset(&set, SIGALRM);
    if (sigprocmask(SIG_BLOCK, &set, NULL)) return 1;
    alarm(1);
    if (sigwait(&set, &sig) != 0 || sig != SIGALRM) return 2;
    return 0;
}

static int sigwaitevent(void) {
    sigset_t set;
    sigemptyset(&set);
    sigaddset(&set, SIGUSR1);
    pthread_sigmask(SIG_BLOCK, &set, NULL);
    pthread_t t;
    (void)__os_syscall_count();
    if (pthread_create(&t, NULL, raiser, NULL)) return 1;
    unsigned long long before = __os_syscall_count();
    int got = 0;
    if (sigwait(&set, &got) != 0 || got != SIGUSR1) return 2;
    unsigned long long used = __os_syscall_count() - before;
    pthread_join(t, NULL);
    return used < 60 ? 0 : 3;
}

/* NR13 (8): a call to the shell has no deadline. The suite answers a start request after 31 s, past the 30 s the library used to give up at (ETIMEDOUT):
 * the call waits for its reply, which says there is no such program. */
static int shellwait(void) {
    char *av[] = {(char *)"nothing", NULL};
    pid_t p;
    return posix_spawn(&p, "/bin/nothing", NULL, NULL, av, NULL) == ENOENT ? 0 : 1;
}

/* STR23 (OD446): `fork` of a process with a writable private mapping of a file, over a disk file and over a /tmp file alike (the suite runs it on both): it worked over /tmp and was ENOMEM over a
 * disk file. The child is a SNAPSHOT of the private copy: the pages the copy has written are fixed for both, a page neither has written is still the file's and follows it for both. */
static int privfile_make(const char *dir, const char *name, char *path, size_t n) {
    snprintf(path, n, "%s/%s", dir, name);
    int fd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0644);
    if (fd < 0) return -1;
    char page[4096];
    for (int k = 0; k < 4; k++) {
        memset(page, 'A' + k, sizeof page);
        if (write(fd, page, sizeof page) != (ssize_t)sizeof page) return -1;
    }
    return fd;
}

/* Map, write, fork; neither side sees the other's later writes; a page nobody wrote follows the file for both (the parent writes the file after the fork); the parent lets go of its copy first and the
 * child still reads, and writes, every page; and the file is unlinked at the end. (What the file's maker hears of its holders, with the parent first and with the child first, is `a_forked_private_mapping_over_a_pagers_file_lets_it_go`, which runs the same fork by `process_clone_region`.) */
static int privatefile(const char *dir) {
    char path[256];
    int fd = privfile_make(dir, "forkpriv.dat", path, sizeof path);
    if (fd < 0) return 1;
    char *m = mmap(NULL, 4 * 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
    if (m == MAP_FAILED) return 2;
    m[0] = 'P'; /* page 0 is the copy's own now; the file's says 'A' */
    if (m[2 * 4096] != 'C') return 3; /* page 2 is the file's: read */
    int toc[2], top[2];
    if (pipe(toc) || pipe(top)) return 4;
    pid_t p = fork();
    if (p < 0) return 5; /* ENOMEM over a disk file before STR23 */
    if (p == 0) {
        int bad = 0;
        if (m[0] != 'P' || m[4096] != 'B' || m[2 * 4096] != 'C' || m[3 * 4096] != 'D') bad = 1; /* as at the fork */
        m[1] = 'c';
        m[4096 + 1] = 'd'; /* the child's own writes: pages 0 and 1 */
        char c = 'r';
        write(top[1], &c, 1);
        read(toc[0], &c, 1); /* the parent has written its own, and the file; and has let go of its copy */
        if (m[1] != 'c' || m[2] != 'A' || m[4096 + 1] != 'd' || m[4096 + 2] != 'B') bad = 2; /* the parent's writes are not the child's */
        if (m[3 * 4096] != 'Z') bad = 3; /* a page nobody wrote follows the file: the parent's write to the file */
        if (m[2 * 4096] != 'C') bad = 4;
        m[2 * 4096 + 5] = 'k'; /* a page the child had not written, written now: its own, and the rest of the page is the file's */
        if (m[2 * 4096] != 'C' || m[2 * 4096 + 5] != 'k') bad = 5;
        _exit(bad);
    }
    char c;
    read(top[0], &c, 1);
    if (m[1] != 'A' || m[4096 + 1] != 'B') return 6; /* the child's writes are not ours */
    m[2] = 'p';
    m[4096 + 2] = 'q';
    if (pwrite(fd, "Z", 1, 3 * 4096) != 1) return 7;
    if (m[2] != 'p' || m[4096 + 2] != 'q' || m[3 * 4096] != 'Z') return 8; /* ours, and the file's page 3 as the file has it now */
    if (munmap(m, 4 * 4096) != 0) return 9; /* the parent lets go of its copy first: the child holds the file */
    write(toc[1], &c, 1);
    int code = wait_code(p);
    if (code != 0) return 100 + code;
    /* a second fork of a mapping, and the one after: no layer is lost or added by what is read */
    char *n = mmap(NULL, 4 * 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
    if (n == MAP_FAILED) return 10;
    n[4096] = 'N';
    for (int i = 0; i < 3; i++) {
        p = fork();
        if (p < 0) return 11;
        if (p == 0) _exit(n[4096] == 'N' && n[0] == 'A' && n[3 * 4096] == 'Z' ? 0 : 1);
        n[4096 + 1] = (char)('1' + i);
        if (wait_code(p) != 0) return 12;
    }
    close(fd);
    if (unlink(path) != 0) return 13;
    return n[4096] == 'N' && n[4096 + 1] == '3' ? 0 : 14;
}

/* A cut under the pair: the file is cut to one page and grown again while a private copy of it is mapped by the parent and a SNAPSHOT of it by the child (every page read before: the translations are the file's
 * frames). What each wrote stays its own; what neither wrote reads zeros after the growth, in both, whatever the pages held before. */
static int privatecut(const char *dir) {
    char path[256];
    int fd = privfile_make(dir, "forkcut.dat", path, sizeof path);
    if (fd < 0) return 1;
    char *m = mmap(NULL, 4 * 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
    if (m == MAP_FAILED) return 2;
    m[4096] = 'P'; /* page 1 is the copy's own */
    if (m[0] != 'A' || m[2 * 4096] != 'C' || m[3 * 4096] != 'D') return 3; /* read: the translations are the file's frames */
    int toc[2], top[2];
    if (pipe(toc) || pipe(top)) return 4;
    pid_t p = fork();
    if (p < 0) return 5;
    if (p == 0) {
        char c = 'r';
        if (m[0] != 'A' || m[2 * 4096] != 'C' || m[3 * 4096] != 'D') _exit(10); /* the pages the cut will take, read first: translations of the file's frames */
        write(top[1], &c, 1);
        read(toc[0], &c, 1); /* the file was cut to a page and grown again */
        int bad = 0;
        if (m[0] != 'A') bad = 1; /* the page inside the cut: the file's */
        if (m[4096] != 'P') bad = 2; /* the copy's own page, as at the fork */
        if (m[2 * 4096] != 0 || m[3 * 4096 + 77] != 0) bad = 3; /* gone with the cut, zeros after the growth */
        m[2 * 4096] = 'k';
        if (m[2 * 4096] != 'k') bad = 4;
        _exit(bad);
    }
    char c;
    read(top[0], &c, 1);
    if (ftruncate(fd, 4096) != 0) return 6; /* STR24: a file is cut under any mapping, on /tmp as on a disk */
    if (ftruncate(fd, 4 * 4096) != 0) return 7;
    if (m[0] != 'A' || m[4096] != 'P') return 8;
    if (m[2 * 4096] != 0 || m[3 * 4096 + 77] != 0) return 9;
    write(toc[1], &c, 1);
    int code = wait_code(p);
    if (code != 0) return 100 + code;
    if (m[2 * 4096] != 0) return 10; /* the child's write was its own */
    close(fd);
    unlink(path);
    return 0;
}

/* STR24: ftruncate under a MAP_SHARED mapping in another process works (it was EBUSY on a memory file); the page the mapping holds that lies wholly past the new end is a SIGBUS for its toucher
 * (SIGBUS with BUS_ADRERR, caught or not: SGN3), the page inside reads the file, and a growth afterwards reads zeros over everything cut. */
static sigjmp_buf cutback;
static volatile sig_atomic_t cut_code;
static void *volatile cut_addr;
static void cut_bus(int sig, siginfo_t *si, void *uc) {
    (void)sig;
    (void)uc;
    cut_code = si->si_code;
    cut_addr = si->si_addr;
    siglongjmp(cutback, 1);
}

static int truncmapped(const char *dir) {
    char path[256];
    int fd = privfile_make(dir, "forktrunc.dat", path, sizeof path);
    if (fd < 0) return 1;
    int toc[2], top[2];
    if (pipe(toc) || pipe(top)) return 4;
    pid_t p = fork();
    if (p < 0) return 5;
    if (p == 0) {
        char *m = mmap(NULL, 4 * 4096, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
        if (m == MAP_FAILED) _exit(2);
        if (m[0] != 'A' || m[2 * 4096] != 'C' || m[3 * 4096] != 'D') _exit(3); /* every page read first: translations of the file's frames */
        char c = 'r';
        write(top[1], &c, 1);
        read(toc[0], &c, 1); /* the file was cut to a page */
        if (m[0] != 'A') _exit(4); /* the page that holds the end: the file's */
        c = 'k';
        write(top[1], &c, 1);
        read(toc[0], &c, 1);
        struct sigaction sa;
        memset(&sa, 0, sizeof sa);
        sa.sa_sigaction = cut_bus;
        sa.sa_flags = SA_SIGINFO;
        if (sigaction(SIGBUS, &sa, NULL)) _exit(5);
        volatile char sink;
        if (sigsetjmp(cutback, 1) == 0) {
            sink = m[2 * 4096 + 9]; /* a page wholly past the end: SIGBUS */
            _exit(6);
        }
        if (cut_code != BUS_ADRERR || cut_addr != (void *)(m + 2 * 4096 + 9)) _exit(7);
        signal(SIGBUS, SIG_DFL);
        sink = m[2 * 4096]; /* uncaught: ends us */
        (void)sink;
        _exit(0);
    }
    char c;
    read(top[0], &c, 1);
    if (ftruncate(fd, 4096) != 0) return 6;
    write(toc[1], &c, 1);
    read(top[0], &c, 1);
    if (c != 'k') return 7;
    write(toc[1], &c, 1);
    int st = 0;
    if (waitpid(p, &st, 0) != p) return 8;
    if (!WIFSIGNALED(st) || WTERMSIG(st) != SIGBUS) return 9;
    if (ftruncate(fd, 4 * 4096) != 0) return 10;
    char back[4096];
    if (pread(fd, back, sizeof back, 2 * 4096) != (ssize_t)sizeof back) return 11;
    for (int i = 0; i < 4096; i++)
        if (back[i] != 0) return 12; /* zeros over everything cut */
    close(fd);
    unlink(path);
    return 0;
}

int fork_test(const char *which, const char *dir) {
    if (!strcmp(which, "spawnoffset")) return spawnoffset("ctest");
    if (!strcmp(which, "spawnchild")) return spawnchild();
    if (!strcmp(which, "killedwriting")) return killedwriting();
    if (!strcmp(which, "privatefile")) return privatefile(dir);
    if (!strcmp(which, "privatecut")) return privatecut(dir);
    if (!strcmp(which, "truncmapped")) return truncmapped(dir);
    if (!strcmp(which, "threads")) return threadbomb();
    if (!strcmp(which, "refused")) return refused();
    if (!strcmp(which, "snapshot")) return snapshot();
    if (!strcmp(which, "shared")) return shared();
    if (!strcmp(which, "offsets")) return offsets();
    if (!strcmp(which, "calls")) return calls();
    if (!strcmp(which, "killed")) return killed();
    if (!strcmp(which, "threaded")) return threaded();
    if (!strcmp(which, "limit")) return limit();
    if (!strcmp(which, "abandoned")) return abandoned();
    if (!strcmp(which, "lostspawn")) return lostspawn();
    if (!strcmp(which, "forkrace")) return forkrace();
    if (!strcmp(which, "semrace")) return semrace();
    if (!strcmp(which, "contwait")) return contwait();
    if (!strcmp(which, "shellwait")) return shellwait();
    if (!strcmp(which, "sigwaitevent")) return sigwaitevent();
    if (!strcmp(which, "alarmwait")) return alarmwait();
    if (!strcmp(which, "pipefill")) return pipefill();
    return 90;
}

/* `ctest chaintmp` (D39): a program's private /tmp lasts as long as anything it started. This one writes a file there, leaves three programs running
 * (a `fork` child, a spawned program, and a spawned one that `exec`s another) and ends; each of them, seconds later, reads that file and writes and
 * reads one of its own. */
static int chaintmp_file(const char *path, const char *text, int make) {
    int fd = open(path, make ? O_RDWR | O_CREAT | O_TRUNC : O_RDONLY, 0644);
    if (fd < 0) return errno ? errno : -1;
    char got[32] = {0};
    int bad = 0;
    if (make && (write(fd, text, strlen(text)) != (ssize_t)strlen(text) || lseek(fd, 0, SEEK_SET) != 0)) bad = errno ? errno : -1;
    if (!bad && (read(fd, got, sizeof got - 1) != (ssize_t)strlen(text) || strcmp(got, text) != 0)) bad = -1;
    close(fd);
    return bad;
}
static int chaintmp_later(const char *who, unsigned secs) {
    sleep(secs);
    char mine[64];
    snprintf(mine, sizeof mine, "/tmp/%s", who);
    int e = chaintmp_file("/tmp/first", "from the first", 0);
    if (!e) e = chaintmp_file(mine, who, 1);
    if (e)
        printf("chaintmp %s: no /tmp (%d)\n", who, e);
    else
        printf("chaintmp %s: /tmp is there\n", who);
    fflush(stdout);
    return 0;
}
static int chaintmp_spawn(const char *what) {
    char *av[] = {"ctest", "chaintmp", (char *)what, NULL};
    pid_t p;
    return posix_spawn(&p, "/bin/ctest", NULL, NULL, av, environ);
}
int chaintmp_test(int argc, char **argv) {
    const char *what = argc > 2 ? argv[2] : "";
    if (!strcmp(what, "spawned")) return chaintmp_later("spawned", 3);
    if (!strcmp(what, "execd")) return chaintmp_later("execd", 4);
    if (!strcmp(what, "exec")) {
        char *av[] = {"ctest", "chaintmp", "execd", NULL};
        execv("/bin/ctest", av);
        return 1;
    }
    if (chaintmp_file("/tmp/first", "from the first", 1)) return 2;
    fflush(stdout);
    pid_t p = fork();
    if (p < 0) return 3;
    if (p == 0) _exit(chaintmp_later("forked", 2));
    if (chaintmp_spawn("spawned") || chaintmp_spawn("exec")) return 4;
    printf("chaintmp: left three running\n");
    return 0;
}
