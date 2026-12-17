/* IOL1 (OD410): paths are Linux's. `PATH_MAX` is 4096 at the C library and nothing else counts: no limit on components, a symlink target of
 * 4095 bytes, a name of 255, `ENAMETOOLONG` for what is longer, `pathconf`. In `dir` (default /tmp) this makes 100 nested directories of 39-byte
 * names (a path of about 4000 bytes) and fifty more below them by relative names (6000 bytes), and works with files and links in them.
 * The same program is built for a Linux host (STANDALONE, `scripts/posix_tests.py --paths-c`) and for the OS (`ctest paths [dir]`): both print the
 * lines of `paths.expected`. One check is the OS's alone and prints nothing unless it fails: an expansion of links past one request (32 KiB) is
 * `ENAMETOOLONG` (Linux bounds only the path given). */
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <unistd.h>

#define NAME 39
#define DEPTH 100
#define MORE 50

static int failures;
static char root[256];
static char nest_name[NAME + 1];

static void check(int ok, const char *what) {
    if (ok)
        printf("ok: %s\n", what);
    else {
        printf("FAIL: %s (errno %d)\n", what, errno);
        failures++;
    }
    fflush(stdout);
}

/* The path of the directory `depth` levels below the root, into `out`; its length. */
static size_t nested(int depth, char *out) {
    size_t n = (size_t)sprintf(out, "%s", root);
    for (int i = 0; i < depth; i++) n += (size_t)sprintf(out + n, "/%s", nest_name);
    return n;
}

/* `levels` names joined by `/`, as a relative symlink target (`levels` x 40 - 1 bytes). */
static void comps(int levels, char *out) {
    size_t n = 0;
    for (int i = 0; i < levels; i++) n += (size_t)sprintf(out + n, "%s%s", i ? "/" : "", nest_name);
}

/* `x/x/x...` of exactly `len` bytes (a valid relative path whose last name is `x` or `xx`). */
static void junk(size_t len, char *out) {
    for (size_t j = 0; j < len; j++) out[j] = (j % 2) ? '/' : 'x';
    if (len > 1 && out[len - 1] == '/') out[len - 1] = 'x';
    out[len] = 0;
}

static int write_file(const char *path, const char *text) {
    int fd = open(path, O_CREAT | O_RDWR | O_TRUNC, 0644);
    if (fd < 0) return -1;
    ssize_t n = write(fd, text, strlen(text));
    close(fd);
    return n == (ssize_t)strlen(text) ? 0 : -1;
}

int paths_test(int argc, char **argv) {
    const char *dir = argc > 2 ? argv[2] : "/tmp";
    static char p[8192], q[8192], target[8192], text[64], got_small[8];
    memset(nest_name, 'd', NAME);
    snprintf(root, sizeof root, "%s/pt%d", dir, (int)getpid());
    if (mkdir(root, 0755) != 0) {
        printf("FAIL: cannot make %s (errno %d)\n", root, errno);
        return 1;
    }

    /* 100 nested directories, each made by its full path */
    int made = 0;
    for (int d = 1; d <= DEPTH; d++) {
        nested(d, p);
        if (mkdir(p, 0755) != 0) break;
        made++;
    }
    check(made == DEPTH, "100 nested directories of 39-byte names, each made by its full path");
    size_t bottom = nested(DEPTH, p);
    check(bottom > 4000 && bottom < 4090, "the bottom directory's path is about 4000 bytes");

    /* a file at the bottom, by its full path */
    snprintf(q, sizeof q, "%s/file", p);
    struct stat st;
    check(write_file(q, "bottom\n") == 0, "create and write a file by a path of 4000 bytes");
    check(stat(q, &st) == 0 && st.st_size == 7, "stat it");
    int fd = open(q, O_RDONLY);
    ssize_t n = fd >= 0 ? read(fd, text, sizeof text) : -1;
    check(n == 7 && memcmp(text, "bottom\n", 7) == 0, "read it back");
    if (fd >= 0) close(fd);
    check(unlink(q) == 0 && stat(q, &st) != 0 && errno == ENOENT, "unlink it");

    /* 4095 bytes name a missing file, 4096 are too long */
    size_t room = 4095 - bottom - 1;
    int sized = room >= 1 && room + 1 <= 255;
    check(sized, "the path has room for names that make 4095 and 4096 bytes");
    if (sized) {
        p[bottom] = '/';
        memset(p + bottom + 1, 'q', room);
        p[bottom + 1 + room] = 0;
        check(strlen(p) == 4095 && stat(p, &st) != 0 && errno == ENOENT, "a path of 4095 bytes names ENOENT");
        p[bottom + 1 + room] = 'q';
        p[bottom + 2 + room] = 0;
        check(strlen(p) == 4096 && stat(p, &st) != 0 && errno == ENAMETOOLONG, "a path of 4096 bytes is ENAMETOOLONG");
        check(open(p, O_RDONLY) < 0 && errno == ENAMETOOLONG, "and so is opening it");
        check(open(p, O_CREAT | O_RDWR, 0644) < 0 && errno == ENAMETOOLONG, "and creating it");
        check(mkdir(p, 0755) != 0 && errno == ENAMETOOLONG, "and making a directory of that path");
        check(opendir(p) == NULL && errno == ENAMETOOLONG, "and opening it as a directory");
    }

    /* names: 255 work, 256 do not */
    memset(target, 'n', 255);
    target[255] = 0;
    snprintf(q, sizeof q, "%s/%s", root, target);
    check(write_file(q, "x") == 0 && stat(q, &st) == 0, "a name of 255 bytes works");
    check(unlink(q) == 0, "and is removed");
    memset(target, 'n', 256);
    target[256] = 0;
    snprintf(q, sizeof q, "%s/%s", root, target);
    check(open(q, O_CREAT | O_RDWR, 0644) < 0 && errno == ENAMETOOLONG, "a name of 256 bytes is ENAMETOOLONG");
    check(mkdir(q, 0755) != 0 && errno == ENAMETOOLONG, "also for a directory");

    /* symlink targets: 4095 bytes work, 4096 do not */
    char *want = malloc(4200), *got = malloc(5000);
    junk(4095, want);
    snprintf(q, sizeof q, "%s/lnk", root);
    check(symlink(want, q) == 0, "a symlink with a 4095-byte target");
    ssize_t rl = readlink(q, got, 5000);
    check(rl == 4095 && memcmp(got, want, 4095) == 0, "readlink returns all 4095 bytes");
    check(unlink(q) == 0, "the link is removed");
    junk(4096, want);
    check(symlink(want, q) != 0 && errno == ENAMETOOLONG, "a 4096-byte target is ENAMETOOLONG");

    /* fifty more levels, by relative names from the bottom: 6000 bytes in all (no path of that length is ever given) */
    nested(DEPTH, p);
    int deeper = chdir(p) == 0;
    for (int i = 0; deeper && i < MORE; i++) deeper = mkdir(nest_name, 0755) == 0 && chdir(nest_name) == 0;
    check(deeper, "fifty more directories, made by relative names below the bottom");
    check(write_file("f", "deep") == 0, "a file at the 150th level");

    /* the `*at` calls from a descriptor whose remembered path is about 6000 bytes: only the name given is bounded, not the join (Linux) */
    int dfd = open(".", O_RDONLY | O_DIRECTORY);
    check(dfd >= 0, "a directory descriptor at the 150th level");
    check(fstatat(dfd, "f", &st, 0) == 0 && st.st_size == 4, "fstatat of a short name under a descriptor of about 6000 bytes");
    check(faccessat(dfd, "f", F_OK, 0) == 0, "faccessat");
    int ffd = openat(dfd, "f", O_RDONLY);
    n = ffd >= 0 ? read(ffd, text, sizeof text) : -1;
    check(n == 4 && memcmp(text, "deep", 4) == 0, "openat reads the file");
    if (ffd >= 0) close(ffd);
    check(renameat(dfd, "f", dfd, "g") == 0 && fstatat(dfd, "g", &st, 0) == 0, "renameat");
    check(renameat(dfd, "g", dfd, "f") == 0, "and back");
    check(symlinkat("f", dfd, "sl") == 0 && readlinkat(dfd, "sl", got_small, sizeof got_small) == 1, "symlinkat and readlinkat");
    check(unlinkat(dfd, "sl", 0) == 0 && fstatat(dfd, "sl", &st, AT_SYMLINK_NOFOLLOW) != 0 && errno == ENOENT, "unlinkat");
    check(mkdirat(dfd, "sub", 0755) == 0 && unlinkat(dfd, "sub", AT_REMOVEDIR) == 0, "mkdirat and unlinkat of a directory");
    memset(q, 'x', 4096);
    q[4096] = 0;
    errno = 0;
    check(fstatat(dfd, q, &st, 0) != 0 && errno == ENAMETOOLONG, "but a name of PATH_MAX bytes is still ENAMETOOLONG");
    if (dfd >= 0) close(dfd);
    check(chdir(root) == 0, "back to the root by its path");

    /* two chained links: an expansion of about 6000 bytes opens the file at the bottom */
    comps(75, target);
    snprintf(q, sizeof q, "%s/L1", root);
    int l1 = symlink(target, q) == 0;
    snprintf(want, 4200, "L1/");
    comps(75, want + 3);
    snprintf(q, sizeof q, "%s/L2", root);
    int l2 = symlink(want, q) == 0;
    check(l1 && l2, "two links of 3000 bytes each");
    snprintf(q, sizeof q, "%s/L2/f", root);
    fd = open(q, O_RDONLY);
    n = fd >= 0 ? read(fd, text, sizeof text) : -1;
    check(n == 4 && memcmp(text, "deep", 4) == 0, "an expansion of about 6000 bytes opens the file at the bottom of the tree");
    if (fd >= 0) close(fd);
    check(stat(q, &st) == 0 && st.st_size == 4, "and stat follows it");

#ifndef STANDALONE
    /* the OS's alone: ten chained links whose targets are 4095 bytes expand past one request (32 KiB) */
    {
        char name[16], prev[16];
        int chained = 1;
        for (int i = 1; i <= 10; i++) {
            int k = 0;
            if (i > 1) {
                snprintf(prev, sizeof prev, "M%d/", i - 1);
                k = (int)strlen(prev);
                memcpy(target, prev, (size_t)k);
            }
            junk(4095 - (size_t)k, target + k);
            snprintf(name, sizeof name, "M%d", i);
            snprintf(q, sizeof q, "%s/%s", root, name);
            if (symlink(target, q) != 0) chained = 0;
        }
        snprintf(q, sizeof q, "%s/M10/f", root);
        if (!chained || !(open(q, O_RDONLY) < 0 && errno == ENAMETOOLONG)) {
            printf("FAIL: an expansion past 32 KiB is ENAMETOOLONG (errno %d)\n", errno);
            failures++;
        }
        for (int i = 1; i <= 10; i++) {
            snprintf(q, sizeof q, "%s/M%d", root, i);
            unlink(q);
        }
    }
#endif

    /* pathconf */
    check(pathconf(root, _PC_PATH_MAX) == 4096, "pathconf _PC_PATH_MAX is 4096");
    check(pathconf(root, _PC_NAME_MAX) == 255, "pathconf _PC_NAME_MAX is 255");
    fd = open(root, O_RDONLY | O_DIRECTORY);
    check(fd >= 0 && fpathconf(fd, _PC_PATH_MAX) == 4096 && fpathconf(fd, _PC_NAME_MAX) == 255, "fpathconf of a directory descriptor says the same");
    if (fd >= 0) close(fd);
    errno = 0;
    check(fpathconf(-1, _PC_PATH_MAX) == -1 && errno == EBADF, "fpathconf of a closed descriptor is EBADF");
    errno = 0;
    check(pathconf(root, 9999) == -1 && errno == EINVAL, "an unknown name is EINVAL");
    check(FILENAME_MAX == 4096 && PATH_MAX == 4096, "FILENAME_MAX and PATH_MAX are 4096");

    /* clean up: the file and the fifty levels by relative names, then the hundred by their paths */
    int clean = 1;
    snprintf(q, sizeof q, "%s/L1", root);
    clean &= unlink(q) == 0;
    snprintf(q, sizeof q, "%s/L2", root);
    clean &= unlink(q) == 0;
    nested(DEPTH, p);
    clean &= chdir(p) == 0;
    for (int i = 0; i < MORE; i++) clean &= chdir(nest_name) == 0;
    clean &= unlink("f") == 0;
    for (int i = 0; i < MORE; i++) clean &= chdir("..") == 0 && rmdir(nest_name) == 0;
    clean &= chdir(root) == 0;
    for (int d = DEPTH; d >= 1; d--) {
        nested(d, p);
        clean &= rmdir(p) == 0;
    }
    clean &= rmdir(root) == 0;
    check(clean, "everything is removed again");

    printf("paths: %d failures\n", failures);
    fflush(stdout);
    free(want);
    free(got);
    return failures != 0;
}

#ifdef STANDALONE
int main(int argc, char **argv) { return paths_test(argc, argv); }
#endif
