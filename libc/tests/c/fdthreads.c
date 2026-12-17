/* LSC2: the descriptor table under threads. A thread inside a file read must not stop another thread's `open`, `stat`, `dup`,
 * `close`, `poll`, `pread` or `fstat`; descriptors made by `dup` share one open file description (offset included) across threads and
 * across `fork`; the table grows to the soft limit of RLIMIT_NOFILE; and a steady file read or write takes no lock the whole process
 * shares in the allocator. The same program is built and run on the host (STANDALONE, `scripts/posix_tests.py --fdthreads-c`) and on
 * the OS (`ctest fdthreads`): both print the lines of `fdthreads.expected`.
 *
 * "Inside a read" is shown by a handshake, not by time: on the OS the library calls a probe from inside `read`, while it holds
 * whatever a read holds, and the probe waits there for the other thread to finish its operations. The host has no probe: the
 * handshake is made after the first read returns. */
#ifdef __APPLE__
#define _DARWIN_UNLIMITED_SELECT 1 /* (a macOS host's select refuses n over FD_SETSIZE otherwise) */
#endif
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <spawn.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/resource.h>
#include <sys/select.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>

#ifdef STANDALONE
static unsigned long heap_takes(void) { return 0; }
static void set_probe(void (*f)(void)) { (void)f; }
#else
unsigned long __os_heap_central_takes(void);
void __os_fd_read_probe(void (*f)(void));
static unsigned long heap_takes(void) { return __os_heap_central_takes(); }
static void set_probe(void (*f)(void)) { __os_fd_read_probe(f); }
#endif

enum { CHUNK = 16384, CHUNKS = 32, SIZE = CHUNK * CHUNKS, RECORD = 16, RECORDS = 100 };

static int failures;

static void check(int ok, const char *what) {
    printf("%s: %s\n", ok ? "ok" : "FAIL", what);
    fflush(stdout);
    if (!ok) failures++;
}

static unsigned char at(size_t i) { return (unsigned char)(i * 7 + i / CHUNK); }

static int intact(const unsigned char *p, size_t off, size_t n) {
    for (size_t i = 0; i < n; i++)
        if (p[i] != at(off + i)) return 0;
    return 1;
}

/* ---- the handshake ---- */

static int to_b[2], from_b[2], ready_pipe[2];
static int a_fd, new_fd = -1;
static int shaken;

/* A, inside its read: tell B, and wait for B to have done its operations (it sends the duplicate it made of A's descriptor). */
static void handshake(void) {
    if (shaken) return;
    shaken = 1;
    set_probe(NULL);
    char c = 'a';
    if (write(to_b[1], &c, 1) != 1) return;
    int got = -1;
    if (read(from_b[0], &got, sizeof got) == (ssize_t)sizeof got) new_fd = got;
}

struct b_result {
    int small, info, dups, made, polled, pread_same, fstat_same, closed_under;
};

static void *thread_b(void *arg) {
    struct b_result *r = arg;
    char c;
    if (read(to_b[0], &c, 1) != 1) return NULL; /* A is inside a read now */
    int small = open("fdt-small", O_RDONLY);
    r->small = small >= 0;
    struct stat st;
    r->info = stat("fdt-small", &st) == 0 && st.st_size == 64;
    int d = dup(small);
    r->dups = d >= 0 && d != small && close(d) == 0 && close(small) == 0;
    int f = open("fdt-new", O_WRONLY | O_CREAT | O_TRUNC, 0644);
    r->made = f >= 0 && write(f, "new", 3) == 3 && close(f) == 0 && unlink("fdt-new") == 0;
    struct pollfd p = {ready_pipe[0], POLLIN, 0};
    r->polled = poll(&p, 1, -1) == 1 && (p.revents & POLLIN);
    unsigned char b[64];
    r->pread_same = pread(a_fd, b, sizeof b, 0) == (ssize_t)sizeof b && intact(b, 0, sizeof b);
    r->fstat_same = fstat(a_fd, &st) == 0 && st.st_size == SIZE;
    int n = dup(a_fd);
    r->closed_under = n >= 0 && close(a_fd) == 0;
    if (write(from_b[1], &n, sizeof n) != (ssize_t)sizeof n) return NULL;
    return NULL;
}

static unsigned char buf[CHUNK];

static void *thread_a(void *arg) {
    int *ok = arg;
    set_probe(handshake);
    ssize_t n = read(a_fd, buf, CHUNK);
#ifdef STANDALONE
    handshake();
#endif
    int first = n == CHUNK && intact(buf, 0, CHUNK);
    /* B closed the descriptor the first read was made on: the duplicate goes on where that read ended */
    size_t off = CHUNK;
    while (first && new_fd >= 0 && (n = read(new_fd, buf, CHUNK)) > 0) {
        if (!intact(buf, off, (size_t)n)) break;
        off += (size_t)n;
    }
    errno = 0;
    ok[0] = first;
    ok[1] = off == SIZE;
    ok[2] = read(a_fd, buf, 1) == -1 && errno == EBADF;
    return NULL;
}

/* ---- writers on one description ---- */

static void write_records(int fd, char tag) {
    char rec[RECORD];
    memset(rec, tag, sizeof rec);
    for (int i = 0; i < RECORDS; i++)
        if (write(fd, rec, sizeof rec) != (ssize_t)sizeof rec) return;
}

struct writer {
    int fd;
    char tag;
};

static void *thread_writer(void *arg) {
    struct writer *w = arg;
    write_records(w->fd, w->tag);
    return NULL;
}

/* every record whole, and as many of each tag as it wrote */
static int records_whole(const char *path, const char *tags) {
    int fd = open(path, O_RDONLY);
    if (fd < 0) return 0;
    int count[256] = {0}, ok = 1;
    char rec[RECORD];
    ssize_t n;
    while ((n = read(fd, rec, sizeof rec)) > 0) {
        if (n != RECORD) ok = 0;
        for (int i = 1; i < n; i++)
            if (rec[i] != rec[0]) ok = 0;
        count[(unsigned char)rec[0]]++;
    }
    close(fd);
    for (const char *t = tags; *t; t++)
        if (count[(unsigned char)*t] != RECORDS) ok = 0;
    return ok;
}

static void make_files(void) {
    int fd = open("fdt-big", O_WRONLY | O_CREAT | O_TRUNC, 0644);
    int ok = fd >= 0;
    for (int c = 0; ok && c < CHUNKS; c++) {
        for (size_t i = 0; i < CHUNK; i++) buf[i] = at((size_t)c * CHUNK + i);
        ok = write(fd, buf, CHUNK) == CHUNK;
    }
    ok = ok && close(fd) == 0;
    int s = open("fdt-small", O_WRONLY | O_CREAT | O_TRUNC, 0644);
    unsigned char small[64];
    for (size_t i = 0; i < sizeof small; i++) small[i] = (unsigned char)i;
    ok = ok && s >= 0 && write(s, small, sizeof small) == (ssize_t)sizeof small && close(s) == 0;
    check(ok, "the files are made");
}

/* one round of each of the four calls, on the same 32 KiB */
static int round_trip(int f) {
    return lseek(f, 0, SEEK_SET) == 0 && read(f, buf, CHUNK) == CHUNK && lseek(f, 0, SEEK_SET) == 0 && write(f, buf, CHUNK) == CHUNK &&
           pread(f, buf, CHUNK, CHUNK) == CHUNK && pwrite(f, buf, CHUNK, CHUNK) == CHUNK;
}

static void steady_path(void) {
    int f = open("fdt-big", O_RDWR);
    int ok = f >= 0 && round_trip(f) && round_trip(f);
    unsigned long before = heap_takes();
    for (int i = 0; ok && i < 50; i++) ok = round_trip(f);
    unsigned long took = heap_takes() - before;
    check(ok, "reads and writes at and from an offset");
    check(took == 0, "a steady read or write takes no lock of the allocator that the process shares");
    close(f);
}

static void inside_a_read(void) {
    struct b_result r;
    memset(&r, 0, sizeof r);
    int a_ok[3] = {0};
    int ok = pipe(to_b) == 0 && pipe(from_b) == 0 && pipe(ready_pipe) == 0 && write(ready_pipe[1], "x", 1) == 1;
    a_fd = open("fdt-big", O_RDONLY);
    pthread_t a, b;
    ok = ok && a_fd >= 0 && pthread_create(&b, NULL, thread_b, &r) == 0 && pthread_create(&a, NULL, thread_a, a_ok) == 0;
    if (!ok) {
        check(0, "the two threads start");
        return;
    }
    pthread_join(a, NULL);
    pthread_join(b, NULL);
    check(r.small && r.info && r.dups, "open, stat, dup and close while another thread is inside a read");
    check(r.made, "a file is made, written and removed meanwhile");
    check(r.polled, "a pipe is polled meanwhile");
    check(r.pread_same && r.fstat_same, "pread and fstat of the file being read");
    check(r.closed_under, "the descriptor being read is duplicated and closed");
    check(a_ok[0], "the read it was inside got its bytes");
    check(a_ok[1], "the duplicate shares the offset and reads the rest");
    check(a_ok[2], "the closed descriptor is EBADF");
    close(new_fd);
    for (int i = 0; i < 2; i++) close(to_b[i]), close(from_b[i]), close(ready_pipe[i]);
}

static void descriptions(void) {
    int a = open("fdt-small", O_RDONLY);
    int b = dup(a);
    unsigned char x[3], y[3];
    check(read(a, x, 3) == 3 && read(b, y, 3) == 3 && x[0] == 0 && y[0] == 3, "dup shares the offset");
    int c = dup2(a, 100);
    check(c == 100 && lseek(c, 0, SEEK_CUR) == 6 && lseek(c, 20, SEEK_SET) == 20 && lseek(b, 0, SEEK_CUR) == 20, "dup2 shares it too");
    check(dup2(a, a) == a && dup2(200, a) == -1 && errno == EBADF && lseek(a, 0, SEEK_CUR) == 20, "dup2 onto itself and from a closed descriptor");
    check(close(a) == 0 && read(b, x, 1) == 1 && x[0] == 20 && close(b) == 0 && close(c) == 0, "the description lives while one descriptor holds it");
    int p[2];
    char ch = 0;
    int ok = pipe(p) == 0;
    int w = ok ? dup(p[1]) : -1;
    ok = ok && close(p[1]) == 0 && write(w, "z", 1) == 1 && read(p[0], &ch, 1) == 1 && ch == 'z' && close(w) == 0 && read(p[0], &ch, 1) == 0;
    check(ok && close(p[0]) == 0, "a pipe ends when the last descriptor of its write end is closed");
}

static void many(void) {
    static int fds[2000];
    struct rlimit saved, rl;
    int ok = getrlimit(RLIMIT_NOFILE, &saved) == 0;
    rl = saved;
    rl.rlim_cur = 4096;
    ok = ok && setrlimit(RLIMIT_NOFILE, &rl) == 0 && getrlimit(RLIMIT_NOFILE, &rl) == 0 && rl.rlim_cur == 4096 && sysconf(_SC_OPEN_MAX) == 4096;
    check(ok, "the soft limit on descriptors is raised");
    int a = open("fdt-small", O_RDONLY);
    ok = a >= 0;
    for (int i = 0; ok && i < 2000; i++) {
        fds[i] = dup(a);
        ok = fds[i] >= 0 && (i == 0 || fds[i] == fds[i - 1] + 1);
    }
    check(ok, "2000 descriptors are open at once");
    unsigned char x;
    ok = ok && lseek(fds[0], 5, SEEK_SET) == 5 && lseek(fds[1999], 0, SEEK_CUR) == 5 && read(fds[1000], &x, 1) == 1 && x == 5;
    check(ok, "and they are one description");
    int lowest = fds[0];
    for (int i = 0; i < 2000; i++)
        if (fds[i] >= 0) close(fds[i]);
    int again = dup(a);
    check(again == lowest && close(again) == 0, "closing them frees the lowest numbers again");

    rl.rlim_cur = 64;
    ok = setrlimit(RLIMIT_NOFILE, &rl) == 0;
    int n = 0, last = -1;
    while (n < 2000) {
        int d = dup(a);
        if (d < 0) break;
        fds[n++] = last = d;
    }
    ok = ok && errno == EMFILE && last == 63;
    check(ok, "at the soft limit dup is EMFILE");
    errno = 0;
    ok = open("fdt-over", O_WRONLY | O_CREAT, 0644) == -1 && errno == EMFILE && access("fdt-over", F_OK) != 0;
    check(ok, "and open is EMFILE and creates nothing");
    errno = 0;
    ok = fcntl(a, F_DUPFD, 100) == -1 && errno == EINVAL;
    errno = 0;
    ok = ok && dup2(a, 100) == -1 && errno == EBADF;
    check(ok, "nothing is made above it");
    for (int i = 0; i < n; i++) close(fds[i]);
    close(a);
    check(setrlimit(RLIMIT_NOFILE, &saved) == 0, "the limit is put back");
}

static void writers(void) {
    int fd = open("fdt-log", O_WRONLY | O_CREAT | O_TRUNC, 0644);
    static struct writer w[4] = {{0, 'a'}, {0, 'b'}, {0, 'c'}, {0, 'd'}};
    pthread_t t[4];
    int ok = fd >= 0;
    for (int i = 0; i < 4; i++) {
        w[i].fd = fd;
        ok = ok && pthread_create(&t[i], NULL, thread_writer, &w[i]) == 0;
    }
    for (int i = 0; ok && i < 4; i++) pthread_join(t[i], NULL);
    ok = ok && close(fd) == 0 && records_whole("fdt-log", "abcd");
    check(ok, "threads writing to one description lose nothing");
}

/* ---- many calls at once on one description ---- */

enum { MANY = 24, OWN = 12, ROUNDS = 8 };

struct positional {
    int fd, me, ok;
};

static void *thread_positional(void *arg) {
    struct positional *w = arg;
    unsigned char *mine = malloc(CHUNK), *back = malloc(CHUNK);
    w->ok = mine != NULL && back != NULL;
    if (w->ok) memset(mine, 'A' + w->me, CHUNK);
    for (int r = 0; w->ok && r < ROUNDS; r++)
        w->ok = pwrite(w->fd, mine, CHUNK, (off_t)w->me * CHUNK) == CHUNK && pread(w->fd, back, CHUNK, (off_t)w->me * CHUNK) == CHUNK &&
                memcmp(mine, back, CHUNK) == 0;
    free(mine);
    free(back);
    return NULL;
}

/* More 16 KiB calls at once than the program's job may have queued: none of them is refused, or short. On one descriptor (one
 * connection), then on descriptors of their own (as many as a program's account on a file server has connections for). */
static void at_once(int threads, int own, const char *what) {
    int fd = open("fdt-many", O_RDWR | O_CREAT | O_TRUNC, 0644);
    static struct positional w[MANY];
    pthread_t t[MANY];
    int ok = fd >= 0, made = 0;
    for (; ok && made < threads; made++) {
        w[made].fd = own ? open("fdt-many", O_RDWR) : fd;
        w[made].me = made;
        ok = pthread_create(&t[made], NULL, thread_positional, &w[made]) == 0;
    }
    for (int i = 0; i < made; i++) {
        pthread_join(t[i], NULL);
        ok = ok && w[i].ok;
        if (own) close(w[i].fd);
    }
    check(ok, what);
    close(fd);
    unlink("fdt-many");
}

/* ---- forked processes with threads of their own, and listings ---- */

enum { WORKERS = 4, THREADS = 5, LISTERS = 12, NAMES = 100 };

struct worker {
    int fd, block, ok;
};

/* writes, which stay queued until the server takes them, and reads of what was written */
static void *thread_works(void *arg) {
    struct worker *w = arg;
    unsigned char *mine = malloc(CHUNK), *back = malloc(CHUNK);
    off_t off = (off_t)w->block * CHUNK;
    w->ok = mine != NULL && back != NULL;
    if (w->ok) memset(mine, 'A' + w->block, CHUNK);
    for (int r = 0; w->ok && r < 4 * ROUNDS; r++)
        w->ok = pwrite(w->fd, mine, CHUNK, off) == CHUNK && pread(w->fd, back, CHUNK, off) == CHUNK && memcmp(mine, back, CHUNK) == 0;
    free(mine);
    free(back);
    return NULL;
}

static int workers(int process) {
    pthread_t t[THREADS];
    struct worker w[THREADS];
    /* one connection a process: a program's account has few */
    int fd = open("fdt-shared", O_RDWR), all = fd >= 0, made = 0;
    for (; all && made < THREADS; made++) {
        w[made].fd = fd;
        w[made].block = process * THREADS + made;
        all = pthread_create(&t[made], NULL, thread_works, &w[made]) == 0;
    }
    for (int i = 0; i < made; i++) {
        pthread_join(t[i], NULL);
        all = all && w[i].ok;
    }
    if (fd >= 0) close(fd);
    return all;
}

/* the processes a fork made are in one job: their calls together stay within what it may have queued */
static void forked_workers(void) {
    int made = 0, go[2];
    int fd = open("fdt-shared", O_WRONLY | O_CREAT | O_TRUNC, 0644);
    int ok = fd >= 0 && close(fd) == 0 && pipe(go) == 0;
    pid_t p[WORKERS];
    char g = 'g';
    for (; ok && made < WORKERS; made++) {
        p[made] = fork();
        if (p[made] == 0) _exit(read(go[0], &g, 1) == 1 && workers(made) ? 0 : 1);
        ok = p[made] > 0;
    }
    for (int i = 0; i < made; i++) ok = write(go[1], "g", 1) == 1 && ok;
    for (int i = 0; i < made; i++) {
        int st = -1;
        ok = waitpid(p[i], &st, 0) == p[i] && WIFEXITED(st) && WEXITSTATUS(st) == 0 && ok;
    }
    check(ok, "forked processes write and read from several threads at once");
    close(go[0]), close(go[1]);
    unlink("fdt-shared");
}

static void *thread_lists(void *arg) {
    int *ok = arg;
    *ok = 1;
    for (int r = 0; *ok && r < 3; r++) {
        DIR *d = opendir("fdt-dir");
        int n = 0;
        for (struct dirent *e; d != NULL && (e = readdir(d)) != NULL;) n += e->d_name[0] == 'n';
        *ok = d != NULL && n == NAMES && closedir(d) == 0;
    }
    return NULL;
}

static void listings(void) {
    char name[220];
    int ok = mkdir("fdt-dir", 0755) == 0;
    for (int i = 0; ok && i < NAMES; i++) {
        snprintf(name, sizeof name, "fdt-dir/n%03d%0190d", i, 0);
        int fd = open(name, O_WRONLY | O_CREAT, 0644);
        ok = fd >= 0 && close(fd) == 0;
    }
    pthread_t t[LISTERS];
    int each[LISTERS], made = 0;
    for (; ok && made < LISTERS; made++) ok = pthread_create(&t[made], NULL, thread_lists, &each[made]) == 0;
    for (int i = 0; i < made; i++) {
        pthread_join(t[i], NULL);
        ok = ok && each[i];
    }
    check(ok, "12 threads list a large directory at once");
    for (int i = 0; i < NAMES; i++) {
        snprintf(name, sizeof name, "fdt-dir/n%03d%0190d", i, 0);
        unlink(name);
    }
    rmdir("fdt-dir");
}

/* ---- vfork beside another thread ---- */

static void *thread_opener(void *arg) {
    int *ok = arg;
    *ok = 1;
    for (int i = 0; *ok && i < 100; i++) {
        unsigned char b = 1;
        int fd = open("fdt-small", O_RDONLY);
        *ok = fd >= 0 && read(fd, &b, 1) == 1 && b == 0 && close(fd) == 0;
    }
    return NULL;
}

static void beside_a_vfork(void) {
    pthread_t t;
    int opened = 0, ok = pthread_create(&t, NULL, thread_opener, &opened) == 0;
    for (int i = 0; ok && i < 20; i++) {
        pid_t p = vfork();
        if (p == 0) _exit(0);
        int st;
        ok = p > 0 && waitpid(p, &st, 0) == p;
    }
    pthread_join(t, NULL);
    check(ok && opened, "another thread opens and reads while children are vforked");
}

/* what another thread does while a child is vforked is that thread's: its signal handler stays, it is not the child, and
 * its descriptor is the process's */
static int to_thread[2], to_child[2];

static void on_usr1(int sig) { (void)sig; }

static void *thread_beside(void *arg) {
    int *ok = arg;
    char c;
    struct sigaction sa, old;
    pid_t parent = getppid();
    *ok = read(to_thread[0], &c, 1) == 1;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = on_usr1;
    int fd = open("fdt-small", O_RDONLY);
    *ok = *ok && sigaction(SIGUSR1, &sa, &old) == 0 && getppid() == parent && fd >= 0;
    *ok = write(to_child[1], &fd, sizeof fd) == sizeof fd && *ok;
    return NULL;
}

static void exit_child(int sig) {
    (void)sig;
    _exit(0);
}

/* a handler that ends the child leaves the parent's mask as it was */
static void handler_ends_the_child(void) {
    signal(SIGUSR2, exit_child);
    pid_t p = vfork();
    if (p == 0) {
        raise(SIGUSR2);
        _exit(1);
    }
    int st = -1;
    sigset_t now;
    int ok = p > 0 && waitpid(p, &st, 0) == p && WIFEXITED(st) && WEXITSTATUS(st) == 0;
    ok = ok && sigprocmask(SIG_BLOCK, NULL, &now) == 0 && !sigismember(&now, SIGUSR2);
    check(ok, "a handler that ends a vforked child does not leave the signal blocked");
    signal(SIGUSR2, SIG_DFL);
}

static void during_a_vfork(void) {
    pthread_t t;
    int did = 0, fd = -1;
    int ok = pipe(to_thread) == 0 && pipe(to_child) == 0 && pthread_create(&t, NULL, thread_beside, &did) == 0;
    pid_t p = ok ? vfork() : -1;
    if (p == 0) {
        static int got;
        if (write(to_thread[1], "g", 1) != 1 || read(to_child[0], &got, sizeof got) != sizeof got) _exit(1);
        _exit(0);
    }
    int st = -1;
    ok = ok && p > 0 && waitpid(p, &st, 0) == p && WIFEXITED(st) && WEXITSTATUS(st) == 0;
    pthread_join(t, NULL);
    struct sigaction now;
    ok = ok && did && sigaction(SIGUSR1, NULL, &now) == 0 && now.sa_handler == on_usr1;
    check(ok, "a handler another thread sets while a child is vforked stays");
    /* the other thread opened the lowest free number while the child was running: it is open here */
    fd = open("fdt-small", O_RDONLY);
    unsigned char b = 1;
    check(fd >= 0 && read(fd - 1, &b, 1) == 1 && b == 0, "and so does a descriptor it opens");
    close(fd);
    close(fd - 1);
    close(to_thread[0]), close(to_thread[1]), close(to_child[0]), close(to_child[1]);
    signal(SIGUSR1, SIG_DFL);
}

/* after the threads are joined: a process with a second thread is not forked */
static void forked(void) {
    int fd = open("fdt-log", O_WRONLY | O_CREAT | O_TRUNC, 0644);
    int ok = fd >= 0;
    int go[2];
    ok = ok && pipe(go) == 0;
    pid_t p = ok ? fork() : -1;
    char g = 'g';
    if (p == 0) {
        if (write(go[1], &g, 1) == 1) write_records(fd, 'c'); /* the two write at the same time */
        _exit(0);
    }
    int st = -1;
    if (p > 0 && read(go[0], &g, 1) == 1) write_records(fd, 'p');
    if (ok) close(go[0]), close(go[1]);
    ok = p > 0 && waitpid(p, &st, 0) == p && WIFEXITED(st) && WEXITSTATUS(st) == 0;
    ok = ok && lseek(fd, 0, SEEK_CUR) == 2 * RECORD * RECORDS && close(fd) == 0 && records_whole("fdt-log", "cp");
    check(ok, "a parent and its forked child writing to one description lose nothing");
}

/* ---- select's bound, and the limit a started program gets ---- */

static void selects(void) {
    int a = open("fdt-small", O_RDONLY), high = a < 0 ? -1 : dup2(a, 255);
    struct timeval now = {0, 0};
    fd_set r;
    FD_ZERO(&r);
    if (high == 255) FD_SET(high, &r);
    check(high == 255 && select(256, &r, NULL, NULL, &now) == 1 && FD_ISSET(255, &r), "select sees the highest descriptor a set can name");
    FD_ZERO(&r);
    /* (a set of FD_SETSIZE descriptors with n past it is read as the words n reaches: accepted up to the soft limit, OD393) */
    unsigned long wide[FD_SETSIZE / 64 + 1] = {0};
    struct rlimit saved, raised;
    int raise_ok = getrlimit(RLIMIT_NOFILE, &saved) == 0;
    raised = saved;
    raised.rlim_cur = 2048;
    raise_ok = raise_ok && setrlimit(RLIMIT_NOFILE, &raised) == 0;
    int ready = raise_ok ? select(FD_SETSIZE + 1, (fd_set *)wide, NULL, NULL, &now) : -1;
    if (raise_ok) setrlimit(RLIMIT_NOFILE, &saved);
    check(ready == 0, "and accepts more than a set holds, up to the soft limit");
    close(a);
    close(high);
}

extern char **environ;

/* what the started program sees: the limit its parent set, room for a descriptor under it, and no trace of how it was told */
static int child_limits(void) {
    struct rlimit rl;
    if (getrlimit(RLIMIT_NOFILE, &rl) != 0 || rl.rlim_cur != 1500) return 2;
    if (dup2(1, 1400) != 1400) return 3;
    if (getenv("__OS_RLIMIT_NOFILE") != NULL) return 4;
    return 0;
}

static void limits_inherited(const char *self) {
    struct rlimit saved, rl;
    int ok = getrlimit(RLIMIT_NOFILE, &saved) == 0;
    rl = saved;
    rl.rlim_cur = 1500;
    ok = ok && setrlimit(RLIMIT_NOFILE, &rl) == 0;
    char *argv[] = {(char *)self, "fdthreads", "limits", NULL};
    pid_t p;
    int st = -1;
    ok = ok && posix_spawn(&p, self, NULL, NULL, argv, environ) == 0 && waitpid(p, &st, 0) == p;
    check(ok && WIFEXITED(st) && WEXITSTATUS(st) == 0, "a spawned program gets the limit on descriptors");
    st = -1;
    p = ok ? vfork() : -1;
    if (p == 0) {
        execv(self, argv);
        _exit(9);
    }
    ok = ok && p > 0 && waitpid(p, &st, 0) == p;
    check(ok && WIFEXITED(st) && WEXITSTATUS(st) == 0, "and so does one that is exec'd");
    setrlimit(RLIMIT_NOFILE, &saved);
}

int fdthreads_test(int argc, char **argv) {
    if (argc > 1 && strcmp(argv[argc - 1], "limits") == 0) return child_limits();
    failures = 0;
#ifndef STANDALONE
    if (chdir("/tmp") != 0) return 1; /* the program's writable place (the host works in a directory of its own) */
#endif
    make_files();
    steady_path();
    inside_a_read();
    descriptions();
    many();
    writers();
    at_once(MANY, 0, "24 threads read and write one descriptor at once");
    at_once(OWN, 1, "and 12, each through a descriptor of its own");
    listings();
    beside_a_vfork();
    during_a_vfork();
    handler_ends_the_child();
    forked();
    forked_workers();
    selects();
    limits_inherited(argv[0]);
    unlink("fdt-big");
    unlink("fdt-small");
    unlink("fdt-log");
    printf("fdthreads: %d failures\n", failures);
    return failures != 0;
}

#ifdef STANDALONE
int main(int argc, char **argv) { return fdthreads_test(argc, argv); }
#endif
