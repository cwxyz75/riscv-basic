/* SIO4: a file's data as two processes see it. One side reads and writes a file through its own descriptor while the other writes, appends and cuts it;
 * what each sees is POSIX's: a write at once, appends whole, nothing past a new end. On the OS a read and a write inside the size are system calls on the
 * file's pages (no message to the server), so this is the test that they agree with what the server does. The same program is built and run on the host
 * (STANDALONE, `scripts/posix_tests.py --files-c`) and on the OS (`ctest files [dir]`): both print the lines of `files.expected`.
 *
 * The two processes take turns by pipes: no line of it depends on time, but the one that asks for a newer modification time waits for the clock. */
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#ifdef __APPLE__
#define st_mtim st_mtimespec
#endif

enum { PAGE = 4096, BIG = 5 * PAGE + 123, RECORD = 64, RECORDS = 100, LONG = 17000, LONGS = 8, HUGE_APPEND = 40000 };

static int failures;
static char path[256];
static int down[2], up[2]; /* parent to child, child to parent */

static void check(int ok, const char *what) {
    printf("%s: %s\n", ok ? "ok" : "FAIL", what);
    fflush(stdout);
    if (!ok) failures++;
}

static unsigned char at(size_t i, int seed) { return (unsigned char)(i * 7 + i / PAGE + (size_t)seed); }

static void fill(unsigned char *p, size_t off, size_t n, int seed) {
    for (size_t i = 0; i < n; i++) p[i] = at(off + i, seed);
}

static int holds(const unsigned char *p, size_t off, size_t n, int seed) {
    for (size_t i = 0; i < n; i++)
        if (p[i] != at(off + i, seed)) return 0;
    return 1;
}

static int zeros(const unsigned char *p, size_t n) {
    for (size_t i = 0; i < n; i++)
        if (p[i] != 0) return 0;
    return 1;
}

static unsigned char buf[BIG + 2 * PAGE];
static char longrec[HUGE_APPEND];

/* How much of a very long append goes: all of it, on the host and on the OS (since STR26 the library goes on after a short write, until all is written or a call moves nothing; OD384's pieces of a message's worth are one call's, and the count a program sees is the whole). */
enum { MOST = HUGE_APPEND };

/* `LONGS` records of `LONG` bytes, each one `write` (or one `writev` of two parts): 1 if each went whole. */
static int append_long(int fd, char who, int vectored) {
    int ok = 1;
    for (int i = 0; i < LONGS; i++) {
        memset(longrec, who, LONG);
        longrec[0] = (char)i;
        struct iovec two[2] = {{longrec, LONG / 3}, {longrec + LONG / 3, LONG - LONG / 3}};
        ok &= (vectored ? writev(fd, two, 2) : write(fd, longrec, LONG)) == LONG;
    }
    return ok;
}

/* One turn: tell the other side, or wait for it. A side that has gone ends the test. */
static void tell(int fd) {
    if (write(fd, "x", 1) != 1) exit(3);
}

static void await_turn(int fd) {
    char c;
    if (read(fd, &c, 1) != 1) exit(3);
}

/* The other process: its own open file description, and a descriptor it got by `fork`. */
static int child(int inherited) {
    int fd = open(path, O_RDWR);
    int app = open(path, O_WRONLY | O_APPEND);
    if (fd < 0 || app < 0) return 2;
    /* turn 1: the parent has written the file */
    await_turn(down[0]);
    check(pread(fd, buf, BIG, 0) == BIG && holds(buf, 0, BIG, 1), "the other process reads what was written");
    tell(up[1]);
    /* turn 2: the parent has written inside it */
    await_turn(down[0]);
    check(pread(fd, buf, 200, PAGE - 100) == 200 && holds(buf, PAGE - 100, 200, 2), "a pwrite is seen by the other's read at once");
    check(pread(inherited, buf, 200, PAGE - 100) == 200 && holds(buf, PAGE - 100, 200, 2), "and through a descriptor made before the write");
    fill(buf, 3 * PAGE, 10, 3);
    check(pwrite(fd, buf, 10, 3 * PAGE) == 10, "the other writes inside");
    tell(up[1]);
    /* turn 3: the parent has made it longer */
    await_turn(down[0]);
    check(pread(fd, buf, 1000, BIG) == 100 && holds(buf, BIG, 100, 4), "a write past the end is seen: the file is longer");
    tell(up[1]);
    /* the appends: both at once */
    await_turn(down[0]);
    char rec[RECORD];
    int ok = 1;
    for (int i = 0; i < RECORDS; i++) {
        memset(rec, 'c', RECORD);
        rec[0] = (char)i;
        ok &= write(app, rec, RECORD) == RECORD;
    }
    check(ok, "the other appends its records");
    tell(up[1]);
    /* the long appends: both at once */
    await_turn(down[0]);
    check(append_long(app, 'c', 1), "the other appends its long records");
    tell(up[1]);
    /* turn 4: the parent has cut it to 10 bytes */
    await_turn(down[0]);
    check(pread(fd, buf, 100, PAGE) == 0, "after a truncate a read past the end returns 0");
    check(pread(fd, buf, 100, 0) == 10 && holds(buf, 0, 10, 1), "and a read across it stops at it");
    check(lseek(fd, 0, SEEK_END) == 10, "the size is 10");
    tell(up[1]);
    /* turn 5: the parent has grown it again */
    await_turn(down[0]);
    check(pread(fd, buf, 2 * PAGE, 0) == 2 * PAGE && holds(buf, 0, 10, 1) && zeros(buf + 10, 2 * PAGE - 10), "grown again it reads zeros where it was cut");
    tell(up[1]);
    /* turn 6: the parent has emptied it by O_TRUNC */
    await_turn(down[0]);
    check(read(fd, buf, 100) == 0, "after O_TRUNC by the other a read returns 0");
    close(app);
    close(fd);
    return failures ? 1 : 0;
}

/* SIO4's acceptance, through the C library: `ONECALL_READS` calls of `read`, 4 KiB each, of a cached file. The suite counts the machine's
 * system calls between the first line of output and the second, with this process waiting on its input on both sides of them.
 * (`a_cached_read_of_a_file_by_the_c_library_is_one_system_call` counts the machine's `stream_readv` entries: one a read.) */
enum { ONECALL_READS = 256 };

int onecall_test(const char *dir) {
    snprintf(path, sizeof path, "%s/onecall", dir);
    int fd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0644);
    fill(buf, 0, 4 * PAGE, 6);
    if (fd < 0 || write(fd, buf, 4 * PAGE) != 4 * PAGE) return 2;
    /* (the first read gets the file's data) */
    if (pread(fd, buf, 4 * PAGE, 0) != 4 * PAGE || !holds(buf, 0, 4 * PAGE, 6)) return 3;
    tell(1);
    await_turn(0);
    for (int i = 0; i < ONECALL_READS; i++) {
        if (i % 4 == 0 && lseek(fd, 0, SEEK_SET) != 0) return 4;
        if (read(fd, buf, PAGE) != PAGE || buf[1] != at((size_t)(i % 4) * PAGE + 1, 6)) return 5;
    }
    tell(1);
    await_turn(0);
    close(fd);
    unlink(path);
    return 0;
}

int files_test(const char *dir) {
    failures = 0;
    snprintf(path, sizeof path, "%s/sio4-file", dir);
    unlink(path);
    int fd = open(path, O_RDWR | O_CREAT | O_EXCL, 0644);
    check(fd >= 0, "create the file");
    fill(buf, 0, BIG, 1);
    check(write(fd, buf, BIG) == BIG, "write it");
    check(pread(fd, buf, BIG, 0) == BIG && holds(buf, 0, BIG, 1), "read it back");
    if (pipe(down) || pipe(up)) return 1;
    fflush(stdout);
    pid_t pid = fork();
    if (pid == 0) {
        close(down[1]);
        close(up[0]);
        _exit(child(fd));
    }
    close(down[0]);
    close(up[1]);
    check(pid > 0, "a second process");
    tell(down[1]);
    await_turn(up[0]);
    fill(buf, PAGE - 100, 200, 2);
    check(pwrite(fd, buf, 200, PAGE - 100) == 200, "a write inside the size, across a page");
    tell(down[1]);
    await_turn(up[0]);
    check(pread(fd, buf, 10, 3 * PAGE) == 10 && holds(buf, 3 * PAGE, 10, 3), "and this side sees the other's");
    fill(buf, BIG, 100, 4);
    check(pwrite(fd, buf, 100, BIG) == 100, "a write at the end");
    tell(down[1]);
    await_turn(up[0]);

    /* appends from each, at once */
    check(ftruncate(fd, 0) == 0, "empty it");
    int app = open(path, O_WRONLY | O_APPEND);
    check(app >= 0, "open for appending");
    fflush(stdout);
    tell(down[1]);
    char rec[RECORD];
    int ok = 1;
    for (int i = 0; i < RECORDS; i++) {
        memset(rec, 'p', RECORD);
        rec[0] = (char)i;
        ok &= write(app, rec, RECORD) == RECORD;
    }
    await_turn(up[0]);
    check(ok, "this side appends its records");
    struct stat st;
    check(fstat(fd, &st) == 0 && st.st_size == 2 * RECORDS * RECORD, "no append was written over another");
    int next_p = 0, next_c = 0, whole = 1;
    for (int i = 0; i < 2 * RECORDS; i++) {
        if (pread(fd, rec, RECORD, (off_t)i * RECORD) != RECORD) {
            whole = 0;
            break;
        }
        char who = rec[1];
        int *next = who == 'p' ? &next_p : &next_c;
        whole &= (who == 'p' || who == 'c') && rec[0] == (char)(*next);
        for (int k = 1; k < RECORD; k++) whole &= rec[k] == who;
        (*next)++;
    }
    check(whole && next_p == RECORDS && next_c == RECORDS, "each record is whole, and each process's are in its order");
    check(lseek(app, 0, SEEK_CUR) > 0 && lseek(app, 0, SEEK_CUR) % RECORD == 0, "an append leaves the offset after it");

    /* long appends from each, at once: one call lands as one piece */
    check(ftruncate(fd, 0) == 0, "empty it for the long records");
    fflush(stdout);
    tell(down[1]);
    int mine = append_long(app, 'p', 0);
    await_turn(up[0]);
    check(mine, "this side appends its long records");
    next_p = next_c = 0;
    whole = fstat(fd, &st) == 0 && st.st_size == 2 * LONGS * LONG;
    for (int i = 0; whole && i < 2 * LONGS; i++) {
        if (pread(fd, longrec, LONG, (off_t)i * LONG) != LONG) {
            whole = 0;
            break;
        }
        char who = longrec[1];
        int *next = who == 'p' ? &next_p : &next_c;
        whole &= (who == 'p' || who == 'c') && longrec[0] == (char)(*next);
        for (int k = 1; k < LONG; k++) whole &= longrec[k] == who;
        (*next)++;
    }
    check(whole && next_p == LONGS && next_c == LONGS, "each long record is whole");
    /* one longer than a system takes at once says how much went */
    memset(longrec, 'h', HUGE_APPEND);
    ssize_t went = write(app, longrec, HUGE_APPEND);
    struct stat after_huge;
    check(went == MOST && fstat(fd, &after_huge) == 0 && after_huge.st_size == st.st_size + went, "a very long append says how much of it went");
    close(app);

    check(ftruncate(fd, 0) == 0, "empty it again");
    fill(buf, 0, 2 * PAGE, 1);
    check(pwrite(fd, buf, 2 * PAGE, 0) == 2 * PAGE, "two pages");
    check(ftruncate(fd, 10) == 0, "cut to 10 bytes");
    tell(down[1]);
    await_turn(up[0]);
    check(ftruncate(fd, 2 * PAGE) == 0, "grow it again");
    tell(down[1]);
    await_turn(up[0]);
    int t = open(path, O_WRONLY | O_TRUNC);
    check(t >= 0, "open with O_TRUNC");
    close(t);
    tell(down[1]);
    int status = -1;
    check(waitpid(pid, &status, 0) == pid && WIFEXITED(status) && WEXITSTATUS(status) == 0, "the other process found nothing wrong");

    /* rights follow the open mode */
    check(ftruncate(fd, 100) == 0, "a file of 100 bytes");
    int w = open(path, O_WRONLY), r = open(path, O_RDONLY);
    check(w >= 0 && r >= 0, "open it write-only and read-only");
    check(write(w, "abc", 3) == 3, "a write-only descriptor writes inside");
    errno = 0;
    check(read(w, buf, 3) == -1 && errno == EBADF, "and does not read");
    check(read(r, buf, 3) == 3 && memcmp(buf, "abc", 3) == 0, "a read-only one reads it");
    errno = 0;
    check(write(r, "x", 1) == -1 && errno == EBADF, "and does not write");

    /* the modification time */
    struct stat before, after;
    check(stat(path, &before) == 0, "stat");
    struct timespec nap = {0, 50 * 1000 * 1000};
    nanosleep(&nap, NULL);
    check(pwrite(fd, "new", 3, 10) == 3, "write inside");
    check(stat(path, &after) == 0, "stat again");
    /* (the OS's `/tmp` keeps no file times, T144: there the line says nothing. On a pager-backed file it is checked.) */
    int timeless = strcmp(dir, "/tmp") == 0 && after.st_mtim.tv_sec == 0 && after.st_mtim.tv_nsec == 0;
    check(timeless || after.st_mtim.tv_sec > before.st_mtim.tv_sec || (after.st_mtim.tv_sec == before.st_mtim.tv_sec && after.st_mtim.tv_nsec > before.st_mtim.tv_nsec),
          "stat after a write shows a newer mtime");
    check(fsync(fd) == 0, "fsync");

    /* a file that has no name still has its bytes */
    check(unlink(path) == 0, "unlink it");
    check(pwrite(fd, "still", 5, 50) == 5 && pread(r, buf, 5, 50) == 5 && memcmp(buf, "still", 5) == 0, "an unlinked file is written and read");
    close(w);
    close(r);
    close(fd);

    /* files that come and go */
    ok = 1;
    for (int i = 0; i < 40; i++) {
        int f = open(path, O_RDWR | O_CREAT | O_TRUNC, 0644);
        int e1 = errno;
        int a = f >= 0 && write(f, &i, sizeof i) == sizeof i;
        int e2 = errno;
        int got = -1;
        int b = pread(f, &got, sizeof got, 0) == sizeof got && got == i;
        int e3 = errno;
        int c = close(f) == 0;
        int e4 = errno;
        int d = unlink(path) == 0;
        /* (a failure says which call failed and with what errno: the line is on the machine's transcript only when a call failed, where the host's has none) */
        if (!(a && b && c && d)) printf("DIAG i=%d f=%d a=%d b=%d c=%d d=%d got=%d errno %d %d %d %d %d\n", i, f, a, b, c, d, got, e1, e2, e3, e4, errno);
        ok &= a && b && c && d;
    }
    check(ok, "forty files made, read, closed and removed");

    /* STR9: the offset and the append mode belong to the description (on the OS, to the file's stream): switched by fcntl, moved by lseek, shared by dup, left alone by pread and pwrite */
    {
        char b[64];
        struct stat st9;
        int f = open(path, O_RDWR | O_CREAT | O_TRUNC, 0644);
        check(f >= 0 && write(f, "0123456789", 10) == 10, "a file of ten bytes");
        check((fcntl(f, F_GETFL) & O_APPEND) == 0 && (fcntl(f, F_GETFL) & O_ACCMODE) == O_RDWR, "F_GETFL says read-write and no append");
        check(fcntl(f, F_SETFL, fcntl(f, F_GETFL) | O_APPEND) == 0 && (fcntl(f, F_GETFL) & O_APPEND) != 0, "F_SETFL turns O_APPEND on and F_GETFL says so");
        check(lseek(f, 2, SEEK_SET) == 2 && write(f, "AB", 2) == 2, "a write with O_APPEND on, the offset elsewhere");
        check(lseek(f, 0, SEEK_CUR) == 12 && fstat(f, &st9) == 0 && st9.st_size == 12, "went to the end and left the offset after it");
        check(fcntl(f, F_SETFL, fcntl(f, F_GETFL) & ~O_APPEND) == 0 && (fcntl(f, F_GETFL) & O_APPEND) == 0, "F_SETFL turns it off");
        check(lseek(f, 1, SEEK_SET) == 1 && write(f, "x", 1) == 1 && lseek(f, 0, SEEK_CUR) == 2, "and a write goes where the offset is");
        check(pread(f, b, 12, 0) == 12 && memcmp(b, "0x23456789AB", 12) == 0, "the bytes are where they were put");
        check(lseek(f, 0, SEEK_END) == 12 && lseek(f, -2, SEEK_END) == 10, "SEEK_END counts from the end");
        check(read(f, b, 8) == 2 && memcmp(b, "AB", 2) == 0, "and a read there gives what is left");
        errno = 0;
        check(lseek(f, -100, SEEK_END) == -1 && errno == EINVAL, "a seek before the start is EINVAL");
        check(lseek(f, 20, SEEK_SET) == 20 && write(f, "Z", 1) == 1, "a write past the end");
        memset(b, 'q', sizeof b);
        check(pread(f, b, 10, 12) == 9 && memcmp(b, "\0\0\0\0\0\0\0\0Z", 9) == 0, "the gap reads as zeros");
        check(lseek(f, 5, SEEK_SET) == 5 && pread(f, b, 3, 0) == 3 && lseek(f, 0, SEEK_CUR) == 5, "pread does not move the offset");
        check(pwrite(f, "q", 1, 0) == 1 && lseek(f, 0, SEEK_CUR) == 5 && pread(f, b, 1, 0) == 1 && b[0] == 'q', "pwrite does not move it either");
        struct iovec iov[2] = {{"ab", 2}, {"cd", 2}};
        check(lseek(f, 0, SEEK_SET) == 0 && writev(f, iov, 2) == 4 && lseek(f, 0, SEEK_CUR) == 4, "writev writes both parts and moves the offset by both");
        check(pread(f, b, 4, 0) == 4 && memcmp(b, "abcd", 4) == 0, "in order");
        int g = dup(f);
        check(g >= 0 && lseek(f, 3, SEEK_SET) == 3 && write(g, "M", 1) == 1, "a dup writes where the other was put");
        check(lseek(f, 0, SEEK_CUR) == 4 && lseek(g, 0, SEEK_CUR) == 4, "and they share the offset");
        close(g);
        close(f);
        check(unlink(path) == 0, "removed");
    }
    printf("files: %d failures\n", failures);
    fflush(stdout);
    return failures != 0;
}

/* STR9: a program started with standard streams that are files of a server that stores by stream (the standard streams are records of the descriptor bundle):
   stdin is read from its offset, stdout and stderr are written through the streams, and the offset of stdout is the stream's (an lseek says where the writes are). */
int stdstreams_test(void) {
    char in[32];
    ssize_t n = read(0, in, sizeof in - 1);
    if (n < 0) return 2;
    while (n > 0 && in[n - 1] == '\n') n--;
    in[n > 0 ? n : 0] = 0;
    if (write(1, "A\n", 2) != 2) return 3;
    printf("off %ld\n", (long)lseek(1, 0, SEEK_CUR));
    printf("in %s\n", in);
    printf("B\n");
    fprintf(stderr, "C\n");
    return 0;
}

/* SC4 (OD467): a read of a terminal takes nothing past the end-of-file byte (0x04). The suite types "a\n", 0x04, "b\nc\n" and starts this program twice on the same terminal.
   `first` reads "a\n", then end of file, and exits; `second` must then read "b\nc\n": the bytes after the 0x04 were never this process's to keep. Exit 2: wrong bytes,
   3: no end of file, 4: nothing to read. */
int ttyeof_test(const char *which) {
    char b[64];
    if (strcmp(which, "first") == 0) {
        if (read(0, b, 1) != 1 || b[0] != 'a') return 2; /* n shorter than the data before the boundary */
        if (read(0, b, sizeof b) != 1 || b[0] != '\n') return 2;
        struct pollfd q = {.fd = 0, .events = POLLIN};
        if (poll(&q, 1, 0) != 1 || !(q.revents & POLLIN)) return 4; /* the boundary alone at the front is readable */
        if (read(0, b, sizeof b) != 0) return 3;
        return 0;
    }
    struct pollfd p = {.fd = 0, .events = POLLIN};
    if (poll(&p, 1, 3000) != 1) return 4;
    ssize_t n = read(0, b, sizeof b);
    if (n != 4 || memcmp(b, "b\nc\n", 4) != 0) return 2;
    return 0;
}

#ifdef STANDALONE
int main(int argc, char **argv) { return files_test(argc > 2 ? argv[2] : "."); }
#endif
