/* DSC5: `memfd_create`, `F_ADD_SEALS` and `F_GET_SEALS`, `ftruncate`, and mappings of a memfd, shared and private. The transcript of `memfd run` is a Linux host's
 * (`memfd.expected`; `scripts/posix_tests.py --memfd-c`): this machine has no `memfd_create` (macOS), so it was written from the program and the man pages and is held to the host by the
 * epic gate's `--wait-self-test` on a Linux runner (Linux 6.7 or later: a read-only shared mapping of a write-sealed memfd was `EPERM` before), which builds this program there and requires the same lines. The OS's run must print them too.
 *
 *   memfd run              the transcript
 *   memfd sealed           a memfd sealed against change, passed to a started program, cannot be changed by the parent or the child (the suite's
 *                          `a_sealed_memfd_passed_to_a_child_cannot_be_changed_by_the_parent`); ends 0 or the number of the step
 *   memfd child            (the program `sealed` starts: the memfd is descriptor 3)
 *   memfd busy             descriptor 3 is a memfd of another job's, three pages of a pattern, handed over by the suite (`a_memfd_mapped_by_another_job_is_not_shrunk`): a
 *                          shrink of what is mapped is EBUSY and every byte is still there. Not Linux's: Linux cuts it. */
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <spawn.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>

#ifndef MFD_ALLOW_SEALING
#define MFD_ALLOW_SEALING 2U
#define MFD_CLOEXEC 1U
#endif
#ifndef F_ADD_SEALS
#define F_ADD_SEALS 1033
#define F_GET_SEALS 1034
#define F_SEAL_SEAL 1
#define F_SEAL_SHRINK 2
#define F_SEAL_GROW 4
#define F_SEAL_WRITE 8
#endif

extern char **environ;

static int failures;

#define CHECK(cond, what)                                                                                             \
    do {                                                                                                              \
        if (cond)                                                                                                     \
            printf("ok: %s\n", what);                                                                                 \
        else {                                                                                                        \
            printf("FAIL: %s (errno %d)\n", what, errno);                                                             \
            failures++;                                                                                               \
        }                                                                                                             \
        fflush(stdout);                                                                                               \
    } while (0)

#ifdef STANDALONE
static int make(const char *name, unsigned flags) { return (int)syscall(SYS_memfd_create, name, flags); }
#else
static int make(const char *name, unsigned flags) { return memfd_create(name, flags); }
#endif

static char *self_path;

static off_t size_of(int fd) {
    struct stat st;
    return fstat(fd, &st) ? -1 : st.st_size;
}

static int seals(int fd) { return fcntl(fd, F_GET_SEALS); }

static int read_back(int fd, off_t at, const char *want) {
    char b[64];
    size_t n = strlen(want);
    return pread(fd, b, n, at) == (ssize_t)n && memcmp(b, want, n) == 0;
}

static int run_test(void) {
    char name[300], b[64];

    /* ---- what memfd_create takes ---- */
    int fd = make("a", MFD_CLOEXEC | MFD_ALLOW_SEALING);
    CHECK(fd >= 0, "memfd_create");
    CHECK((fcntl(fd, F_GETFD) & FD_CLOEXEC) == FD_CLOEXEC, "MFD_CLOEXEC sets the close-on-exec bit");
    CHECK(seals(fd) == 0, "a memfd that allows sealing starts with no seal");
    struct stat st;
    CHECK(fstat(fd, &st) == 0 && S_ISREG(st.st_mode) && st.st_size == 0, "it is a regular file of size 0");
    int fixed = make("b", 0);
    CHECK(fixed >= 0 && (fcntl(fixed, F_GETFD) & FD_CLOEXEC) == 0, "without MFD_CLOEXEC the bit is clear");
    CHECK(seals(fixed) == F_SEAL_SEAL, "a memfd that does not allow sealing starts with F_SEAL_SEAL");
    CHECK(fcntl(fixed, F_ADD_SEALS, F_SEAL_WRITE) == -1 && errno == EPERM, "and takes no seal: EPERM");
    close(fixed);
    CHECK(make("x", 0x40000000U) == -1 && errno == EINVAL, "an unknown flag is EINVAL");
    memset(name, 'n', 249);
    name[249] = 0;
    int longest = make(name, 0);
    CHECK(longest >= 0, "a name of 249 bytes is accepted");
    close(longest);
    name[249] = 'n';
    name[250] = 0;
    CHECK(make(name, 0) == -1 && errno == EINVAL, "a name of 250 bytes is EINVAL");

    /* ---- reading, writing and the size ---- */
    CHECK(write(fd, "hello world", 11) == 11 && lseek(fd, 0, SEEK_CUR) == 11, "write moves the offset");
    CHECK(size_of(fd) == 11, "and the size");
    CHECK(lseek(fd, 0, SEEK_SET) == 0 && read(fd, b, 11) == 11 && memcmp(b, "hello world", 11) == 0, "read gives it back");
    CHECK(pwrite(fd, "HELLO", 5, 0) == 5 && read_back(fd, 0, "HELLO") && lseek(fd, 0, SEEK_CUR) == 11, "pwrite and pread leave the offset");
    int d = dup(fd);
    CHECK(lseek(fd, 5, SEEK_SET) == 5 && lseek(d, 0, SEEK_CUR) == 5, "a dup shares the offset");
    CHECK(lseek(fd, 0, SEEK_END) == 11, "SEEK_END is the size");
    close(d);
    CHECK(pwrite(fd, "Z", 1, 15000) == 1 && size_of(fd) == 15001, "a write past the end grows it");
    CHECK(pread(fd, b, 1, 14999) == 1 && b[0] == 0 && read_back(fd, 6, "world"), "with zeros between");
    CHECK(ftruncate(fd, 11) == 0 && size_of(fd) == 11, "ftruncate shrinks it");
    CHECK(ftruncate(fd, 20000) == 0 && size_of(fd) == 20000, "and grows it");
    CHECK(pread(fd, b, 1, 15000) == 1 && b[0] == 0 && read_back(fd, 0, "HELLO world"), "what was cut reads as zeros and the rest is there");
    CHECK(ftruncate(fd, -1) == -1 && errno == EINVAL, "a negative size is EINVAL");
    CHECK(pread(fd, b, 4, 20000) == 0, "a read at the end is 0");

    /* ---- mappings ---- */
    int m = make("m", MFD_ALLOW_SEALING);
    CHECK(m >= 0 && ftruncate(m, 8192) == 0, "a memfd of two pages");
    char *p = mmap(NULL, 8192, PROT_READ | PROT_WRITE, MAP_SHARED, m, 0);
    CHECK(p != MAP_FAILED, "mmap(MAP_SHARED)");
    strcpy(p, "through the map");
    CHECK(read_back(m, 0, "through the map"), "a store through the mapping is read from the descriptor");
    CHECK(pwrite(m, "XY", 2, 0) == 2 && p[0] == 'X' && p[1] == 'Y', "and a write is seen through it");
    char *q = mmap(NULL, 8192, PROT_READ | PROT_WRITE, MAP_PRIVATE, m, 0);
    CHECK(q != MAP_FAILED && q[0] == 'X', "mmap(MAP_PRIVATE) sees the memfd");
    q[0] = 'Q';
    CHECK(q[0] == 'Q' && p[0] == 'X' && read_back(m, 0, "XY"), "a store through the private mapping stays in it");
    CHECK(munmap(q, 8192) == 0 && munmap(p, 8192) == 0, "munmap");
    close(m);

    /* ---- seals ---- */
    int s = make("s", MFD_ALLOW_SEALING);
    CHECK(ftruncate(s, 8192) == 0 && pwrite(s, "0123456789", 10, 0) == 10, "a memfd to seal");
    CHECK(fcntl(s, F_ADD_SEALS, 0x100) == -1 && errno == EINVAL, "an unknown seal is EINVAL");
    CHECK(fcntl(s, F_ADD_SEALS, F_SEAL_SHRINK) == 0 && seals(s) == F_SEAL_SHRINK, "F_SEAL_SHRINK");
    CHECK(ftruncate(s, 4096) == -1 && errno == EPERM, "a shrink is EPERM");
    CHECK(ftruncate(s, 16384) == 0 && size_of(s) == 16384, "a growth is not");
    CHECK(ftruncate(s, 16384) == 0, "a size that is the same is not a change");
    CHECK(fcntl(s, F_ADD_SEALS, F_SEAL_GROW) == 0 && seals(s) == (F_SEAL_SHRINK | F_SEAL_GROW), "F_SEAL_GROW adds to it");
    CHECK(ftruncate(s, 20000) == -1 && errno == EPERM, "a growth is EPERM");
    CHECK(lseek(s, 0, SEEK_END) == 16384 && write(s, "!", 1) == -1 && errno == EPERM, "so is a write past the end");
    CHECK(pwrite(s, "ab", 2, 100) == 2 && read_back(s, 100, "ab"), "a write inside is not");
    char *w = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, s, 0);
    CHECK(w != MAP_FAILED, "a writable shared mapping");
    CHECK(fcntl(s, F_ADD_SEALS, F_SEAL_WRITE) == -1 && errno == EBUSY, "F_SEAL_WRITE with it mapped is EBUSY");
    CHECK(seals(s) == (F_SEAL_SHRINK | F_SEAL_GROW), "and adds nothing");
    CHECK(munmap(w, 4096) == 0 && fcntl(s, F_ADD_SEALS, F_SEAL_WRITE) == 0, "F_SEAL_WRITE once it is not");
    CHECK(seals(s) == (F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE), "the three seals");
    CHECK(pwrite(s, "ab", 2, 100) == -1 && errno == EPERM, "pwrite is EPERM");
    CHECK(lseek(s, 0, SEEK_SET) == 0 && write(s, "ab", 2) == -1 && errno == EPERM, "write is EPERM");
    CHECK(ftruncate(s, 16384) == 0, "ftruncate to the same size is not a write");
    CHECK(mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, s, 0) == MAP_FAILED && errno == EPERM, "a writable shared mapping is EPERM");
    char *r = mmap(NULL, 4096, PROT_READ, MAP_SHARED, s, 0);
    CHECK(r != MAP_FAILED && memcmp(r, "0123456789", 10) == 0, "a read-only shared mapping is not");
    char *pv = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE, s, 0);
    CHECK(pv != MAP_FAILED, "nor is a private writable one");
    pv[0] = '#';
    CHECK(pv[0] == '#' && r[0] == '0' && read_back(s, 0, "0123456789"), "which changes nothing the memfd holds");
    munmap(r, 4096);
    munmap(pv, 4096);
    int e = dup(s);
    CHECK(seals(e) == (F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE), "a dup has the same seals");
    close(e);
    CHECK(fcntl(s, F_ADD_SEALS, F_SEAL_SEAL) == 0 && seals(s) == (F_SEAL_SEAL | F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE), "F_SEAL_SEAL");
    CHECK(fcntl(s, F_ADD_SEALS, 0) == -1 && errno == EPERM, "after which every F_ADD_SEALS is EPERM");
    close(s);

    /* ---- what is not a memfd ---- */
    int pp[2];
    if (pipe(pp)) return 10;
    CHECK(fcntl(pp[1], F_GET_SEALS) == -1 && errno == EINVAL, "F_GET_SEALS of a pipe is EINVAL");
    CHECK(fcntl(pp[1], F_ADD_SEALS, F_SEAL_SEAL) == -1 && errno == EINVAL, "F_ADD_SEALS of a pipe is EINVAL");
    close(pp[0]);
    close(pp[1]);
    close(fd);
    printf("memfd run: %d failures\n", failures);
    return failures ? 1 : 0;
}

#define PATTERN(i) ((unsigned char)(((i) * 7 + 1) & 0xff))

/* the memfd a parent sealed and passed: descriptor 3 */
static int child_test(void) {
    char b[16];
    alarm(30);
    if (seals(3) != (F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE | F_SEAL_SEAL)) return 2;
    if (pread(3, b, 12, 0) != 12 || memcmp(b, "sealed-bytes", 12) != 0) return 3;
    if (pwrite(3, "X", 1, 0) != -1 || errno != EPERM) return 4;
    if (lseek(3, 0, SEEK_SET) != 0 || write(3, "X", 1) != -1 || errno != EPERM) return 5;
    if (ftruncate(3, 100) != -1 || errno != EPERM) return 6;
    if (ftruncate(3, 4) != -1 || errno != EPERM) return 7;
    if (fcntl(3, F_ADD_SEALS, 0) != -1 || errno != EPERM) return 8;
    if (mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, 3, 0) != MAP_FAILED || errno != EPERM) return 9;
    char *r = mmap(NULL, 4096, PROT_READ, MAP_SHARED, 3, 0);
    if (r == MAP_FAILED || memcmp(r, "sealed-bytes", 12) != 0) return 10;
    if (size_of(3) != 12) return 11;
    return 0;
}

static int sealed_test(void) {
    alarm(30);
    int fd = make("sealed", MFD_ALLOW_SEALING);
    if (fd < 0 || write(fd, "sealed-bytes", 12) != 12) return 10;
    if (fcntl(fd, F_ADD_SEALS, F_SEAL_WRITE | F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_SEAL) != 0) return 11;
    posix_spawn_file_actions_t fa;
    posix_spawn_file_actions_init(&fa);
    posix_spawn_file_actions_adddup2(&fa, fd, 3);
    char *av[] = {self_path, "memfd", "child", NULL};
    pid_t c;
    if (posix_spawn(&c, self_path, &fa, NULL, av, environ)) return 12;
    int st = 0;
    if (waitpid(c, &st, 0) != c) return 13;
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 0) return 20 + (WIFEXITED(st) ? WEXITSTATUS(st) : 50);
    /* the parent holds the writable handle and cannot use it: the seal binds every holder */
    if (pwrite(fd, "X", 1, 0) != -1 || errno != EPERM) return 14;
    if (ftruncate(fd, 100) != -1 || errno != EPERM) return 15;
    if (ftruncate(fd, 4) != -1 || errno != EPERM) return 16;
    if (mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0) != MAP_FAILED || errno != EPERM) return 17;
    char b[16];
    if (pread(fd, b, 12, 0) != 12 || memcmp(b, "sealed-bytes", 12) != 0) return 18;
    return 0;
}

/* descriptor 3: three pages of a pattern, the memory another job's */
static int busy_test(void) {
    enum { PAGE3 = 3 * 4096 };
    alarm(30);
    if (size_of(3) != PAGE3) return 2;
    unsigned char *m = mmap(NULL, PAGE3, PROT_READ, MAP_SHARED, 3, 0);
    if (m == MAP_FAILED) return 3;
    if (ftruncate(3, 4096) != -1 || errno != EBUSY) return 4;
    if (size_of(3) != PAGE3) return 5;
    for (int i = 0; i < PAGE3; i++) {
        unsigned char b;
        if (m[i] != PATTERN(i) || pread(3, &b, 1, i) != 1 || b != PATTERN(i)) return 6;
    }
    /* a growth is never refused, and what nobody maps can be cut */
    if (ftruncate(3, PAGE3 + 4096) != 0 || size_of(3) != PAGE3 + 4096) return 7;
    if (ftruncate(3, PAGE3) != 0 || size_of(3) != PAGE3) return 8;
    for (int i = 0; i < PAGE3; i++)
        if (m[i] != PATTERN(i)) return 9;
    if (munmap(m, PAGE3) != 0) return 10;
    /* the part nobody maps any longer can go, and what stays is the first page */
    if (ftruncate(3, 4096) != 0 || size_of(3) != 4096) return 11;
    for (int i = 0; i < 4096; i++) {
        unsigned char b;
        if (pread(3, &b, 1, i) != 1 || b != PATTERN(i)) return 12;
    }
    return 0;
}

int memfd_test(int argc, char **argv) {
    self_path = argv[0];
    const char *mode = argc > 2 ? argv[2] : "run";
    alarm(30);
    if (strcmp(mode, "sealed") == 0) return sealed_test();
    if (strcmp(mode, "child") == 0) return child_test();
    if (strcmp(mode, "busy") == 0) return busy_test();
    return run_test();
}

#ifdef STANDALONE
int main(int argc, char **argv) {
    char *a[8] = {argv[0], "memfd", NULL};
    int n = 2;
    for (int i = 1; i < argc && n < 7; i++) a[n++] = argv[i];
    a[n] = NULL;
    return memfd_test(n, a);
}
#endif
