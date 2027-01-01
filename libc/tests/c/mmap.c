/* mmap of files (S11-MMAP): private and shared mappings, `mprotect`, `msync`, MAP_FIXED over a mapping, the errors, and two processes that
 * map one file. The same program is built and run on the host (`-DSTANDALONE`, as `mmap_host mmap`) and its output must equal what the OS prints
 * (`mmap.expected`, the host's): the host is the oracle for the semantics. Every line says only whether something held, so the transcript does not
 * depend on the machine's addresses or its page size beyond the 4096 this system has. */
#include <errno.h>
#include <fcntl.h>
#include <spawn.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

extern char **environ;

/* the page size of the machine the program runs on: 4096 here, 16384 on an Apple host (the transcript says nothing of it) */
static long PG;
#define FILE_LEN (3 * PG + 100)

static void chk(const char *what, int ok) {
    printf("%s: %s\n", what, ok ? "ok" : "FAIL");
}

static unsigned char pat(long i) { return (unsigned char)((i * 7 + 3) % 251); }

/* a file of FILE_LEN bytes of the pattern, at `path`, closed */
static int make_file(const char *path) {
    unlink(path);
    int fd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0600);
    if (fd < 0) return -1;
    unsigned char *buf = malloc(FILE_LEN);
    for (long i = 0; i < FILE_LEN; i++) buf[i] = pat(i);
    long n = write(fd, buf, FILE_LEN);
    free(buf);
    close(fd);
    return n == FILE_LEN ? 0 : -1;
}

static int matches(const unsigned char *p, long from, long n) {
    for (long i = 0; i < n; i++) if (p[i] != pat(from + i)) return 0;
    return 1;
}

static void shared_maps(const char *path) {
    int fd = open(path, O_RDWR);
    unsigned char *m = mmap(NULL, FILE_LEN, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    chk("shared: maps", m != MAP_FAILED);
    if (m == MAP_FAILED) { close(fd); return; }
    chk("shared: holds the file", matches(m, 0, FILE_LEN));
    m[5000] = 0xa5;
    unsigned char b = 0;
    chk("shared: a store is seen by pread", pread(fd, &b, 1, 5000) == 1 && b == 0xa5);
    unsigned char w = 0x5a;
    chk("shared: pwrite", pwrite(fd, &w, 1, 9000) == 1);
    chk("shared: a write is seen through the map", m[9000] == 0x5a);
    chk("shared: msync MS_SYNC", msync(m, FILE_LEN, MS_SYNC) == 0);
    chk("shared: msync MS_ASYNC", msync(m, FILE_LEN, MS_ASYNC) == 0);
    chk("shared: msync with both flags is EINVAL", msync(m, FILE_LEN, MS_SYNC | MS_ASYNC) == -1 && errno == EINVAL);
    chk("shared: msync of an unaligned address is EINVAL", msync(m + 1, PG, MS_SYNC) == -1 && errno == EINVAL);
    chk("shared: munmap", munmap(m, FILE_LEN) == 0);
    chk("shared: msync of what is no longer mapped is ENOMEM", msync(m, PG, MS_SYNC) == -1 && errno == ENOMEM);
    /* the file keeps the stores */
    unsigned char *r = mmap(NULL, FILE_LEN, PROT_READ, MAP_SHARED, fd, 0);
    chk("shared: a new mapping sees the stores", r != MAP_FAILED && r[5000] == 0xa5 && r[9000] == 0x5a);
    if (r != MAP_FAILED) munmap(r, FILE_LEN);
    /* an offset */
    unsigned char *o = mmap(NULL, 2 * PG, PROT_READ, MAP_SHARED, fd, PG);
    chk("shared: maps at an offset", o != MAP_FAILED && matches(o, PG, 100));
    if (o != MAP_FAILED) munmap(o, 2 * PG);
    /* a mapping outlives its descriptor, and the file's name */
    unsigned char *k = mmap(NULL, PG, PROT_READ, MAP_SHARED, fd, 0);
    close(fd);
    unlink(path);
    chk("shared: a mapping reads on after close and unlink", k != MAP_FAILED && matches(k, 0, 100));
    if (k != MAP_FAILED) munmap(k, PG);
}

static void private_maps(const char *path) {
    make_file(path);
    int fd = open(path, O_RDWR);
    unsigned char *m = mmap(NULL, FILE_LEN, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
    chk("private: maps", m != MAP_FAILED);
    if (m == MAP_FAILED) { close(fd); return; }
    chk("private: holds the file", matches(m, 0, FILE_LEN));
    m[PG + 10] = 0xee;
    unsigned char b = 0;
    chk("private: a store is not seen by pread", pread(fd, &b, 1, PG + 10) == 1 && b == pat(PG + 10));
    chk("private: and is in the map", m[PG + 10] == 0xee);
    /* the page written does not follow the file (a page not written does on Linux and here, not on Apple's host: not asked) */
    unsigned char w = 0x77;
    pwrite(fd, &w, 1, PG + 11);
    chk("private: a page written does not", m[PG + 11] == pat(PG + 11));
    chk("private: msync is fine", msync(m, FILE_LEN, MS_SYNC) == 0);
    munmap(m, FILE_LEN);
    unsigned char *r = mmap(NULL, FILE_LEN, PROT_READ, MAP_SHARED, fd, 0);
    chk("private: the file never saw the store", r != MAP_FAILED && r[PG + 10] == pat(PG + 10));
    if (r != MAP_FAILED) munmap(r, FILE_LEN);
    close(fd);
    /* a writable private mapping of a file opened for reading only */
    make_file(path);
    int ro = open(path, O_RDONLY);
    unsigned char *p = mmap(NULL, FILE_LEN, PROT_READ | PROT_WRITE, MAP_PRIVATE, ro, 0);
    chk("private: a writable mapping of a read-only descriptor", p != MAP_FAILED);
    if (p != MAP_FAILED) {
        p[0] = 0x11;
        p[FILE_LEN - 1] = 0x22;
        chk("private: its stores are there", p[0] == 0x11 && p[FILE_LEN - 1] == 0x22 && matches(p + 1, 1, 100));
        munmap(p, FILE_LEN);
    }
    /* a private read-only mapping that is made writable later */
    unsigned char *q = mmap(NULL, 2 * PG, PROT_READ, MAP_PRIVATE, ro, 0);
    chk("private: a read-only mapping", q != MAP_FAILED && matches(q, 0, 2 * PG));
    if (q != MAP_FAILED) {
        chk("private: mprotect gives it write access", mprotect(q, 2 * PG, PROT_READ | PROT_WRITE) == 0);
        q[PG + 1] = 0x33;
        chk("private: and a store lands", q[PG + 1] == 0x33 && q[PG] == pat(PG) && q[2] == pat(2));
        munmap(q, 2 * PG);
    }
    unsigned char *s = mmap(NULL, PG, PROT_READ, MAP_SHARED, ro, 0);
    chk("shared: a read-only mapping of a read-only descriptor", s != MAP_FAILED);
    if (s != MAP_FAILED) {
        chk("shared: mprotect for write is EACCES", mprotect(s, PG, PROT_READ | PROT_WRITE) == -1 && errno == EACCES);
        munmap(s, PG);
    }
    close(ro);
}

static void errors(const char *path) {
    make_file(path);
    int ro = open(path, O_RDONLY);
    int wo = open(path, O_WRONLY);
    int rw = open(path, O_RDWR);
    chk("error: a shared writable mapping of a read-only descriptor is EACCES",
        mmap(NULL, PG, PROT_READ | PROT_WRITE, MAP_SHARED, ro, 0) == MAP_FAILED && errno == EACCES);
    chk("error: a mapping of a write-only descriptor is EACCES", mmap(NULL, PG, PROT_READ, MAP_SHARED, wo, 0) == MAP_FAILED && errno == EACCES);
    chk("error: a bad descriptor is EBADF", mmap(NULL, PG, PROT_READ, MAP_SHARED, 999, 0) == MAP_FAILED && errno == EBADF);
    chk("error: an unaligned offset is EINVAL", mmap(NULL, PG, PROT_READ, MAP_SHARED, rw, 100) == MAP_FAILED && errno == EINVAL);
    chk("error: a negative offset is EOVERFLOW", mmap(NULL, PG, PROT_READ, MAP_SHARED, rw, -PG) == MAP_FAILED && errno == EOVERFLOW);
    chk("error: a zero length is EINVAL", mmap(NULL, 0, PROT_READ, MAP_SHARED, rw, 0) == MAP_FAILED && errno == EINVAL);
    chk("error: neither is EINVAL", mmap(NULL, PG, PROT_READ, 0, rw, 0) == MAP_FAILED && errno == EINVAL);
    close(ro);
    close(wo);
    close(rw);
}

static void fixed_and_partial(const char *path) {
    make_file(path);
    int fd = open(path, O_RDWR);
    unsigned char *a = mmap(NULL, 4 * PG, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    chk("fixed: an anonymous range", a != MAP_FAILED);
    if (a == MAP_FAILED) { close(fd); return; }
    memset(a, 0xcc, 4 * PG);
    /* a file mapping over its middle */
    unsigned char *f = mmap(a + PG, 2 * PG, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_FIXED, fd, PG);
    chk("fixed: a shared file over the middle", f == a + PG);
    chk("fixed: it shows the file, the edges stay anonymous", matches(a + PG, PG, 2 * PG) && a[0] == 0xcc && a[3 * PG] == 0xcc);
    /* a private file mapping over the first page */
    unsigned char *g = mmap(a, PG, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_FIXED, fd, 0);
    chk("fixed: a private file over the first", g == a && matches(a, 0, PG));
    /* anonymous memory over the shared part's first page */
    unsigned char *z = mmap(a + PG, PG, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
    chk("fixed: anonymous over a file's page is zeros", z == a + PG && a[PG] == 0 && a[PG + PG - 1] == 0 && matches(a + 2 * PG, 2 * PG, 100));
    /* a hole in the middle of a file mapping */
    chk("partial: munmap of the file's second page", munmap(a + 2 * PG, PG) == 0);
    chk("partial: the pages around it stay", a[PG] == 0 && matches(a, 0, 100) && a[3 * PG] == 0xcc);
    chk("partial: munmap of everything", munmap(a, 4 * PG) == 0);
    /* the file is still whole */
    struct stat st;
    chk("partial: the file is not changed by unmapping", fstat(fd, &st) == 0 && st.st_size == FILE_LEN);
    /* a mapping that reaches past the end of the file: the part inside is the file */
    unsigned char *e = mmap(NULL, 8 * PG, PROT_READ, MAP_SHARED, fd, 0);
    chk("eof: a mapping longer than the file", e != MAP_FAILED && matches(e, 0, FILE_LEN) && e[FILE_LEN] == 0 && e[4 * PG - 1] == 0);
    if (e != MAP_FAILED) chk("eof: and can be unmapped", munmap(e, 8 * PG) == 0);
    /* an empty file */
    int ef = open("/tmp/s11mmap_empty", O_RDWR | O_CREAT | O_TRUNC, 0600);
    unsigned char *n = mmap(NULL, PG, PROT_READ, MAP_SHARED, ef, 0);
    chk("eof: a mapping of an empty file", n != MAP_FAILED);
    if (n != MAP_FAILED) munmap(n, PG);
    close(ef);
    unlink("/tmp/s11mmap_empty");
    close(fd);
}

static int child(const char *mode, const char *path) {
    int fd = open(path, O_RDWR);
    if (fd < 0) return 2;
    if (strcmp(mode, "touch") == 0) {
        /* a store to a page that lies wholly past the end of the file: SIGBUS, here as on a host */
        volatile unsigned char *m = mmap(NULL, 5 * PG, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
        if (m == (void *)MAP_FAILED) return 3;
        m[4 * PG] = 1;
        return 0;
    }
    int shared = strcmp(mode, "shared") == 0;
    unsigned char *m = mmap(NULL, 2 * PG, PROT_READ | PROT_WRITE, shared ? MAP_SHARED : MAP_PRIVATE, fd, 0);
    if (m == MAP_FAILED) return 3;
    if (m[20] != 0x42) return 4; /* what the parent stored before it started us */
    m[30] = 0x99;
    m[PG + 40] = 0x98;
    munmap(m, 2 * PG);
    close(fd);
    return 0;
}

static int run(const char *self, const char *mode, const char *path) {
    char *argv[] = {(char *)self, "mmap", "child", (char *)mode, (char *)path, NULL};
    pid_t pid;
    if (posix_spawn(&pid, self, NULL, NULL, argv, environ) != 0) return -1;
    int st = 0;
    if (waitpid(pid, &st, 0) != pid) return -1;
    return WIFEXITED(st) ? WEXITSTATUS(st) : 100;
}

static void two_processes(const char *self, const char *path) {
    make_file(path);
    int fd = open(path, O_RDWR);
    unsigned char *m = mmap(NULL, 2 * PG, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    chk("two: the parent maps shared", m != MAP_FAILED);
    if (m == MAP_FAILED) { close(fd); return; }
    m[20] = 0x42;
    chk("two: a shared child's run", run(self, "shared", path) == 0);
    unsigned char b = 0;
    chk("two: the child's store is in the parent's map", m[30] == 0x99 && m[PG + 40] == 0x98);
    chk("two: and is read", pread(fd, &b, 1, 30) == 1 && b == 0x99 && pread(fd, &b, 1, PG + 40) == 1 && b == 0x98);
    m[30] = pat(30);
    m[PG + 40] = pat(PG + 40);
    chk("two: a private child's run", run(self, "private", path) == 0);
    chk("two: its stores are never seen", m[30] == pat(30) && m[PG + 40] == pat(PG + 40));
    chk("two: nor by read", pread(fd, &b, 1, 30) == 1 && b == pat(30));
    munmap(m, 2 * PG);
    close(fd);
}

static void more(const char *self, const char *path) {
    make_file(path);
    int fd = open(path, O_RDWR);
    /* PROT_NONE, then access */
    unsigned char *n = mmap(NULL, 2 * PG, PROT_NONE, MAP_PRIVATE, fd, 0);
    chk("none: a PROT_NONE private mapping", n != MAP_FAILED);
    if (n != MAP_FAILED) {
        chk("none: mprotect to read shows the file", mprotect(n, 2 * PG, PROT_READ) == 0 && matches(n, 0, 2 * PG));
        chk("none: mprotect to write", mprotect(n, 2 * PG, PROT_READ | PROT_WRITE) == 0);
        n[5] ^= 0xff;
        unsigned char b = 0;
        chk("none: the store is private", pread(fd, &b, 1, 5) == 1 && b == pat(5) && n[5] == (unsigned char)(pat(5) ^ 0xff));
        munmap(n, 2 * PG);
    }
    unsigned char *s = mmap(NULL, 2 * PG, PROT_NONE, MAP_SHARED, fd, 0);
    chk("none: a PROT_NONE shared mapping", s != MAP_FAILED);
    if (s != MAP_FAILED) {
        chk("none: mprotect to read", mprotect(s, 2 * PG, PROT_READ) == 0 && matches(s, 0, 2 * PG));
        munmap(s, 2 * PG);
    }
    /* mprotect over a range that is not all mapped changes nothing */
    unsigned char *r = mmap(NULL, 2 * PG, PROT_READ, MAP_PRIVATE, fd, 0);
    if (r != MAP_FAILED) {
        munmap(r + PG, PG);
        chk("range: mprotect over an unmapped page is ENOMEM", mprotect(r, 2 * PG, PROT_READ | PROT_WRITE) == -1 && errno == ENOMEM);
        chk("range: the mapped page still works", mprotect(r, PG, PROT_READ | PROT_WRITE) == 0 && matches(r, 0, PG));
        munmap(r, PG);
    }
    /* a fixed mapping longer than the file: the file, then zeros, over what was there */
    unsigned char *a = mmap(NULL, 5 * PG, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (a != MAP_FAILED) {
        memset(a, 0xcc, 5 * PG);
        /* (the last page that has file in it is readable to its end; the page after it is past the end: a touch is the `touch` case) */
        unsigned char *f = mmap(a, 5 * PG, PROT_READ, MAP_SHARED | MAP_FIXED, fd, 0);
        chk("tail: a fixed mapping longer than the file", f == a && matches(a, 0, FILE_LEN) && a[FILE_LEN] == 0 && a[4 * PG - 1] == 0);
        munmap(a, 5 * PG);
    }
    /* a page past the end of the file ends the program that touches it */
    /* (not 2 or 3: the child could not open or map the file at all) */
    int tr = run(self, "touch", path);
    chk("touch: a store past the end of the file ends the program", tr != 0 && tr != 2 && tr != 3);
    /* only the middle page of a private mapping gets write access: the pages around it stay the file's and read-only, the mapping unmaps piece by piece */
    unsigned char *m3 = mmap(NULL, 3 * PG, PROT_READ, MAP_PRIVATE, fd, 0);
    if (m3 != MAP_FAILED) {
        chk("middle: mprotect of the middle page", mprotect(m3 + PG, PG, PROT_READ | PROT_WRITE) == 0);
        m3[PG + 5] ^= 0xff;
        unsigned char b = 0;
        chk("middle: the store is there and private", m3[PG + 5] == (unsigned char)(pat(PG + 5) ^ 0xff) && pread(fd, &b, 1, PG + 5) == 1 && b == pat(PG + 5));
        chk("middle: the outer pages are the file", matches(m3, 0, PG) && matches(m3 + 2 * PG, 2 * PG, PG));
        chk("middle: munmap of the first page", munmap(m3, PG) == 0);
        chk("middle: and the rest", munmap(m3 + PG, 2 * PG) == 0);
    }
    /* what is mapped and unmapped again leaves nothing behind (a leaked handle runs the quota out) */
    int ro = open(path, O_RDONLY);
    int leaks = 0;
    for (int i = 0; i < 1500; i++) {
        unsigned char *x = mmap(NULL, PG, PROT_READ, MAP_PRIVATE, fd, 0);
        if (x == MAP_FAILED) { leaks = 1; break; }
        munmap(x, PG);
        x = mmap(NULL, PG, PROT_READ, MAP_PRIVATE, fd, 0);
        if (x == MAP_FAILED || mprotect(x, PG, PROT_READ | PROT_WRITE) != 0) { leaks = 2; break; }
        munmap(x, PG);
        if (mmap(NULL, PG, PROT_READ | PROT_WRITE, MAP_SHARED, ro, 0) != MAP_FAILED || errno != EACCES) { leaks = 3; break; }
    }
    chk("loop: 1500 rounds of mapping, writing, unmapping and refusing leave nothing behind", leaks == 0);
    close(ro);
    close(fd);
}

/* What a mapping does to the file that is mapped (`ctest mmap resize`; not part of the host transcript, the host has no such limit): neither a shared
 * nor a PRIVATE mapping stops the file from growing (the kernel lets a VMO with children grow: a child's window is fixed when it is made; T326), a
 * PRIVATE one does not stop it from shrinking either (STR24: a cut is the content size's alone, the copy keeps the pages it owns), and the file shrinks once
 * it is unmapped. The shell test pins what is printed. */
static int resize_test(void) {
    PG = sysconf(_SC_PAGESIZE);
    const char *path = "/tmp/s11mmap_r";
    unlink(path);
    int fd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0600);
    if (fd < 0 || ftruncate(fd, 2 * PG) != 0) { printf("could not make the file\n"); return 1; }
    unsigned char b = 7;
    unsigned char *m = mmap(NULL, 2 * PG, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (m == MAP_FAILED) { printf("shared mapping failed\n"); return 1; }
    long r = pwrite(fd, &b, 1, 3 * PG);
    printf("grow under a shared mapping: %s\n", r == 1 ? "ok" : errno == EBUSY ? "EBUSY" : "other");
    munmap(m, 2 * PG);
    unsigned char *p = mmap(NULL, 2 * PG, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
    if (p == MAP_FAILED) { printf("private mapping failed\n"); return 1; }
    r = pwrite(fd, &b, 1, 6 * PG);
    printf("grow under a private mapping: %s\n", r == 1 ? "ok" : errno == EBUSY ? "EBUSY" : "other");
    r = ftruncate(fd, 4 * PG);
    printf("shrink under a private mapping: %s\n", r == 0 ? "ok" : errno == EBUSY ? "EBUSY" : "other");
    /* a file is never executable (OS only: Linux allows it), by mmap or by mprotect */
    /* a directory has no pages (the file server says EISDIR; Linux says ENODEV); an offset that cannot be added to the length is EOVERFLOW (the host's errors differ: Apple's) */
    int dd = open("/tmp", O_RDONLY);
    void *dm = dd >= 0 ? mmap(NULL, PG, PROT_READ, MAP_SHARED, dd, 0) : MAP_FAILED;
    printf("errors: a directory %s, ", dd < 0 ? "not opened" : dm != MAP_FAILED ? "mapped" : errno == EISDIR ? "EISDIR" : "other");
    printf("an offset that overflows %s\n",
           mmap(NULL, 2 * PG, PROT_READ, MAP_SHARED, fd, (long)((0x7fffffffffffffffL / PG) * PG)) == MAP_FAILED && errno == EOVERFLOW ? "EOVERFLOW" : "other");
    close(dd);
    printf("exec: mmap %s, ", mmap(NULL, PG, PROT_READ | PROT_EXEC, MAP_PRIVATE, fd, 0) == MAP_FAILED && errno == ENOTSUP ? "ENOTSUP" : "other");
    printf("mprotect of a private mapping %s, ", mprotect(p, PG, PROT_READ | PROT_EXEC) == -1 && errno == EACCES ? "EACCES" : (printf("[%d] ", errno), "other"));
    unsigned char *q = mmap(NULL, PG, PROT_READ, MAP_PRIVATE, fd, 0);
    printf("of a read-only private one %s\n", q != MAP_FAILED && mprotect(q, PG, PROT_READ | PROT_EXEC) == -1 && errno == EACCES ? "EACCES" : (printf("[%d] ", errno), "other"));
    if (q != MAP_FAILED) munmap(q, PG);
    munmap(p, 2 * PG);
    r = pwrite(fd, &b, 1, 8 * PG);
    printf("grow after it is unmapped: %s\n", r == 1 ? "ok" : errno == EBUSY ? "EBUSY" : "other");
    r = ftruncate(fd, 4 * PG);
    printf("shrink after it is unmapped: %s\n", r == 0 ? "ok" : errno == EBUSY ? "EBUSY" : "other");
    close(fd);
    unlink(path);
    return 0;
}

/* a file on a disk volume (T316, T317): what a read-only, private or shared writable mapping of it shows, kept coherent with `read` and `write` (the
 * file server's cache writes a store through a shared mapping to the file on `msync(MS_SYNC)`, on `fsync`, before it answers a `read` and on its
 * commit interval, and drops the pages a write touched) */
static int disk_test(const char *dir) {
    char path[256];
    snprintf(path, sizeof path, "%s/s316mmap", dir);
    if (make_file(path) != 0) { printf("disk: could not make the file\n"); return 1; }
    int fd = open(path, O_RDWR);
    unsigned char *m = mmap(NULL, FILE_LEN, PROT_READ, MAP_SHARED, fd, 0);
    chk("disk: a read-only shared mapping", m != MAP_FAILED);
    if (m == MAP_FAILED) { close(fd); return 1; }
    chk("disk: it holds the file", matches(m, 0, FILE_LEN));
    unsigned char w = 0x5a;
    chk("disk: pwrite", pwrite(fd, &w, 1, 5000) == 1);
    chk("disk: a write is seen through the map", m[5000] == 0x5a);
    chk("disk: and the rest of the page is as it was", matches(m, 0, 4000) && matches(m + 5001, 5001, 1000));
    chk("disk: msync", msync(m, FILE_LEN, MS_SYNC) == 0);
    unsigned char b = 0;
    chk("disk: pread agrees", pread(fd, &b, 1, 5000) == 1 && b == 0x5a);
    munmap(m, FILE_LEN);
    /* a private mapping: its stores stay in it */
    unsigned char *p = mmap(NULL, FILE_LEN, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
    chk("disk: a private writable mapping", p != MAP_FAILED);
    if (p != MAP_FAILED) {
        chk("disk: it holds the file", p[5000] == 0x5a && matches(p, 0, 100));
        p[10] = 0xee;
        chk("disk: a store is in the map", p[10] == 0xee);
        chk("disk: and the file never sees it", pread(fd, &b, 1, 10) == 1 && b == pat(10));
        munmap(p, FILE_LEN);
    }
    /* growth reads on, and a mapping longer than the file reads zeros past its end */
    unsigned char *e = mmap(NULL, 6 * PG, PROT_READ, MAP_SHARED, fd, 0);
    chk("disk: a mapping longer than the file", e != MAP_FAILED && matches(e + PG, PG, 100) && e[FILE_LEN] == 0);
    if (e != MAP_FAILED) munmap(e, 6 * PG);
    w = pat(5000);
    pwrite(fd, &w, 1, 5000);
    /* truncate to inside a page and grow again: the old bytes are gone */
    chk("disk: ftruncate smaller", ftruncate(fd, PG + 10) == 0);
    unsigned char *t = mmap(NULL, 2 * PG, PROT_READ, MAP_SHARED, fd, 0);
    chk("disk: a mapping after the truncate", t != MAP_FAILED && matches(t, 0, PG + 10));
    chk("disk: ftruncate larger", ftruncate(fd, 3 * PG) == 0);
    unsigned char *g = mmap(NULL, 3 * PG, PROT_READ, MAP_SHARED, fd, 0);
    chk("disk: the grown part reads as zeros", g != MAP_FAILED && matches(g, 0, PG + 10) && g[PG + 10] == 0 && g[2 * PG + 5] == 0);
    if (g != MAP_FAILED) munmap(g, 3 * PG);
    if (t != MAP_FAILED) munmap(t, 2 * PG);
    /* a shared writable mapping (T317): the server keeps the stores as dirty pages; `read` sees them at once, `msync(MS_SYNC)` has the server write
     * them to the file and commit, and a store after the sync is seen too; what is stored past the end of the file is not the file's */
    unsigned char *sw = mmap(NULL, 3 * PG, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    chk("disk: a shared writable mapping", sw != MAP_FAILED);
    if (sw != MAP_FAILED) {
        sw[300] = 0xc4;
        sw[PG + 30] = 0xd5;
        chk("disk: a store is in the map", sw[300] == 0xc4 && sw[PG + 30] == 0xd5);
        chk("disk: pread sees a store at once", pread(fd, &b, 1, 300) == 1 && b == 0xc4);
        chk("disk: msync(MS_SYNC)", msync(sw, 3 * PG, MS_SYNC) == 0);
        chk("disk: pread sees both stores", pread(fd, &b, 1, 300) == 1 && b == 0xc4 && pread(fd, &b, 1, PG + 30) == 1 && b == 0xd5);
        sw[301] = 0xe6;
        chk("disk: a store after the sync is seen too", pread(fd, &b, 1, 301) == 1 && b == 0xe6);
        chk("disk: msync(MS_SYNC) of a part of it", msync(sw + PG, PG, MS_SYNC) == 0);
        chk("disk: msync(MS_ASYNC)", msync(sw, 3 * PG, MS_ASYNC) == 0);
        chk("disk: the file is as long as it was", lseek(fd, 0, SEEK_END) == 3 * PG);
        munmap(sw, 3 * PG);
    }
    /* a mapping outlives its descriptor and the file's name */
    unsigned char *k = mmap(NULL, PG, PROT_READ, MAP_SHARED, fd, 0);
    close(fd);
    unlink(path);
    chk("disk: a mapping reads on after close and unlink", k != MAP_FAILED && matches(k, 0, 100));
    if (k != MAP_FAILED) munmap(k, PG);
    printf("disk: done\n");
    return 0;
}

/* QDEF1: the loop of `more` as a program of its own (`ctest mmap leak`): a program has no limit of its own, so a leaked handle or VMO per round shows only in a job
 * that has one. The suite runs it in a job of 256 objects (`a_c_programs_mmap_rounds_leak_no_objects`); the return value says which round failed (0: none). */
static int leak_test(void) {
    PG = sysconf(_SC_PAGESIZE);
    const char *path = "s11mmap_l"; /* relative: the suite gives the program a read-only "/" and a scratch "." */
    if (make_file(path) != 0) return 10;
    int fd = open(path, O_RDWR), ro = open(path, O_RDONLY);
    if (fd < 0 || ro < 0) return 11;
    int leaks = 0;
    for (int i = 0; i < 1500 && !leaks; i++) {
        unsigned char *x = mmap(NULL, PG, PROT_READ, MAP_PRIVATE, fd, 0);
        if (x == MAP_FAILED) { leaks = 1; break; }
        munmap(x, PG);
        x = mmap(NULL, PG, PROT_READ, MAP_PRIVATE, fd, 0);
        if (x == MAP_FAILED || mprotect(x, PG, PROT_READ | PROT_WRITE) != 0) { leaks = 2; break; }
        munmap(x, PG);
        if (mmap(NULL, PG, PROT_READ | PROT_WRITE, MAP_SHARED, ro, 0) != MAP_FAILED || errno != EACCES) { leaks = 3; break; }
        /* (a heartbeat, every 50 rounds: the suite reads this program's output with a wait of 10 s for each line, and gives up on a silent one, "the program stopped
         * talking". The lines say only that the program is alive; nothing reads them. The 1500 rounds take 5 s on a developer's machine and over 10 on a loaded
         * one, so the wait is for silence and not for the length of the run) */
        if (i % 50 == 49) {
            printf("round %d\n", i + 1);
            fflush(stdout);
        }
    }
    close(ro);
    close(fd);
    unlink(path);
    return leaks;
}

int mmap_test(int argc, char **argv) {
    if (argc > 2 && strcmp(argv[2], "leak") == 0) return leak_test();
    if (argc > 2 && strcmp(argv[2], "resize") == 0) return resize_test();
    PG = sysconf(_SC_PAGESIZE);
    if (argc > 3 && strcmp(argv[2], "disk") == 0) return disk_test(argv[3]);
    if (argc > 4 && strcmp(argv[2], "child") == 0) return child(argv[3], argv[4]);
    const char *path = "/tmp/s11mmap_a";
    if (make_file(path) != 0) { printf("could not make the file\n"); return 1; }
    shared_maps(path);
    private_maps(path);
    errors(path);
    fixed_and_partial(path);
    two_processes(argv[0], path);
    more(argv[0], path);
    unlink(path);
    printf("mmap: done\n");
    return 0;
}

#ifdef STANDALONE
int main(int argc, char **argv) {
    setvbuf(stdout, NULL, _IONBF, 0); /* (a crash must not lose the lines before it) */
    return mmap_test(argc, argv);
}
#endif
