/* The POSIX additions of the gap survey (LIBC-GAPS.md): the `*at` family, `error`, `exec*` with a list, `strings.h`, `creat`,
 * `ftello`, `mkostemp`. Run on the OS only: `ctest posix2`. Every check prints `ok: <what>` or `FAIL: <what>`; the return value
 * is the number of failures. */
#include <errno.h>
#include <error.h>
#include <fcntl.h>
#include <getopt.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <strings.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <signal.h>
#include <time.h>
#include <setjmp.h>
#include <unistd.h>
#include <wchar.h>
#include <wctype.h>
#include <spawn.h>
#include <semaphore.h>
#include <pthread.h>
#include <threads.h>
extern char **environ;
#include <locale.h>
#include <fnmatch.h>
#include <termios.h>

static int failures;

static mtx_t t_mtx;
static cnd_t t_cnd;
static int t_ready, t_once_count, t_sum;
static once_flag t_once = ONCE_FLAG_INIT;
static tss_t t_key;
static sem_t t_sem;
static void t_once_fn(void) { t_once_count++; }
static int t_worker(void *arg) {
    call_once(&t_once, t_once_fn);
    tss_set(t_key, arg);
    mtx_lock(&t_mtx);
    t_sum += (int)(long)tss_get(t_key);
    t_ready++;
    cnd_signal(&t_cnd);
    mtx_unlock(&t_mtx);
    sem_post(&t_sem);
    return (int)(long)arg + 100;
}

#define CHECK(cond, what) do { if (cond) printf("ok: %s\n", what); else { printf("FAIL: %s (errno %d)\n", what, errno); failures++; } fflush(stdout); } while (0)

int posix2_test(void) {
    struct stat st;
    /* the *at calls, against a directory descriptor and AT_FDCWD */
    mkdir("/tmp/at", 0755);
    int d = open("/tmp/at", O_RDONLY | O_DIRECTORY);
    CHECK(d >= 0, "open a directory descriptor");
    int f = openat(d, "a.txt", O_WRONLY | O_CREAT, 0644);
    CHECK(f >= 0 && write(f, "hello", 5) == 5 && close(f) == 0, "openat makes a file below the descriptor");
    CHECK(fstatat(d, "a.txt", &st, 0) == 0 && st.st_size == 5 && S_ISREG(st.st_mode), "fstatat sees it");
    CHECK(fstatat(AT_FDCWD, "/tmp/at/a.txt", &st, 0) == 0 && st.st_size == 5, "fstatat with AT_FDCWD and an absolute path");
    CHECK(fstatat(d, "missing", &st, 0) != 0 && errno == ENOENT, "fstatat of a missing name is ENOENT");
    CHECK(faccessat(d, "a.txt", R_OK, 0) == 0 && faccessat(d, "missing", F_OK, 0) != 0, "faccessat");
    CHECK(fchmodat(d, "a.txt", 0600, 0) == 0 && fstatat(d, "a.txt", &st, 0) == 0 && (st.st_mode & 0777) == 0600, "fchmodat");
    CHECK(mkdirat(d, "sub", 0755) == 0 && fstatat(d, "sub", &st, 0) == 0 && S_ISDIR(st.st_mode), "mkdirat");
    /* (symlinks live on the volume, not in /tmp: `symlinkat` and `readlinkat` are checked in the mount test) */
    CHECK(renameat(d, "a.txt", d, "b.txt") == 0 && fstatat(d, "a.txt", &st, 0) != 0 && fstatat(d, "b.txt", &st, 0) == 0, "renameat");
    CHECK(linkat(d, "b.txt", d, "hard", 0) != 0 && errno == EPERM, "linkat is refused");
    CHECK(mkfifoat(d, "fifo", 0644) != 0 && errno == ENOSYS, "mkfifoat is not supported");
    CHECK(unlinkat(d, "b.txt", 0) == 0, "unlinkat removes a file");
    CHECK(unlinkat(d, "sub", AT_REMOVEDIR) == 0, "unlinkat with AT_REMOVEDIR removes a directory");
    CHECK(unlinkat(d, "sub", 0) != 0, "and a missing name fails");
    CHECK(faccessat(99, "x", F_OK, 0) != 0 && errno == EBADF, "a bad descriptor is EBADF");
    close(d);
    rmdir("/tmp/at");
    /* strings.h, creat, ftello, mkostemp */
    CHECK(bcmp("abc", "abd", 3) != 0 && bcmp("abc", "abc", 3) == 0, "bcmp");
    char b[8] = "abcdef";
    bcopy(b, b + 2, 4);
    CHECK(memcmp(b, "ababcd", 6) == 0, "bcopy overlaps like memmove");
    CHECK(index("a/b/c", '/') != NULL && *(index("a/b/c", '/') + 1) == 'b' && *(rindex("a/b/c", '/') + 1) == 'c', "index and rindex");
    int c = creat("/tmp/creat.txt", 0644);
    CHECK(c >= 0 && write(c, "xy", 2) == 2 && close(c) == 0 && stat("/tmp/creat.txt", &st) == 0 && st.st_size == 2, "creat");
    c = creat("/tmp/creat.txt", 0644);
    CHECK(c >= 0 && close(c) == 0 && stat("/tmp/creat.txt", &st) == 0 && st.st_size == 0, "creat truncates");
    FILE *fp = fopen("/tmp/creat.txt", "w");
    fputs("12345", fp);
    CHECK(ftello(fp) == 5, "ftello");
    fclose(fp);
    unlink("/tmp/creat.txt");
    char tmpl[] = "/tmp/xXXXXXX";
    int t = mkostemp(tmpl, 0);
    CHECK(t >= 0 && close(t) == 0 && unlink(tmpl) == 0, "mkostemp");
    char x[8];
    CHECK(strxfrm(x, "abc", sizeof x) == 3 && strcmp(x, "abc") == 0, "strxfrm in the C locale is a copy");
    /* getopt_long: options after operands are found, and the vector is permuted so that the operands come last */
    {
        char *av[] = {"prog", "x", "-a", "--beta=1", "y", "--gamma", "-c", "z", "--", "-q", NULL};
        static struct option lo[] = {{"alpha", no_argument, 0, 'A'}, {"beta", required_argument, 0, 'B'}, {"gamma", optional_argument, 0, 'G'}, {0, 0, 0, 0}};
        int ac = 9, r, got[8], n = 0, li = -1;
        char *bval = NULL;
        optind = 0;
        while ((r = getopt_long(ac, av, "ac:", lo, &li)) != -1 && n < 8) {
            got[n++] = r;
            if (r == 'B') bval = optarg;
        }
        CHECK(n == 4 && got[0] == 'a' && got[1] == 'B' && got[2] == 'G' && got[3] == 'c' && bval && strcmp(bval, "1") == 0, "getopt_long returns short and long options in order");
        CHECK(optind == 7 && strcmp(av[7], "x") == 0 && strcmp(av[8], "y") == 0, "and the operands are moved behind them (`--` ends the options)");
        char *av2[] = {"prog", "--al", "q", NULL};
        optind = 0;
        r = getopt_long(3, av2, "a", lo, &li);
        CHECK(r == 'A' && li == 0 && getopt_long(3, av2, "a", lo, &li) == -1 && optind == 2, "an abbreviated long option and its index");
        optind = 0;
        opterr = 0;
        char *av3[] = {"prog", "--nope", NULL};
        CHECK(getopt_long(2, av3, "a", lo, &li) == '?', "an unknown long option is '?'");
    }
    /* wide characters: UTF-8 is the one encoding */
    {
        wchar_t w = 0;
        mbstate_t ps;
        memset(&ps, 0, sizeof ps);
        CHECK(mbrtowc(&w, "\xc3\xa9", 2, &ps) == 2 && w == 0xe9 && mbsinit(&ps), "mbrtowc decodes a two-byte character");
        errno = 0;
        CHECK(mbrtowc(&w, "\xff", 1, &ps) == (size_t)-1 && errno == EILSEQ, "mbrtowc refuses bytes that are not UTF-8 with EILSEQ");
        memset(&ps, 0, sizeof ps);
        size_t r1 = mbrtowc(&w, "\xe6\x97", 2, &ps);
        CHECK(r1 == (size_t)-2 && !mbsinit(&ps) && mbrtowc(&w, "\xa5", 1, &ps) == 1 && w == 0x65e5, "a character split across two calls (-2, then the rest)");
        char out[4];
        CHECK(wcrtomb(out, 0x65e5, NULL) == 3 && (unsigned char)out[0] == 0xe6 && (unsigned char)out[2] == 0xa5, "wcrtomb encodes three bytes");
        CHECK(wcrtomb(out, 0xd800, NULL) == (size_t)-1 && errno == EILSEQ, "and refuses a surrogate");
        wchar_t ws[8];
        CHECK(mbstowcs(ws, "a\xc3\xb1" "b", 8) == 3 && ws[1] == 0xf1 && ws[3] == 0 && wcslen(ws) == 3, "mbstowcs and wcslen");
        CHECK(wcwidth(0x65e5) == 2 && wcwidth('a') == 1 && wcwidth(0x301) == 0 && wcswidth(ws, 3) == 3, "wcwidth: wide, narrow, combining");
        CHECK(iswalpha(0xe9) && !iswalpha('1') && iswspace(0x3000) && iswupper(0xc9) && towupper(0xe9) == 0xc9 && towlower(0xc9) == 0xe9, "the wide classes and case");
        CHECK(iswctype('x', wctype("alpha")) && !iswctype('x', wctype("digit")) && wctype("nope") == 0, "wctype and iswctype");
    }
    /* fscanf reads fields in turn and leaves the rest of the stream */
    {
        FILE *sf = fopen("/tmp/scan.txt", "w");
        fputs("12 abc 3.5\nline two 7\n", sf);
        fclose(sf);
        sf = fopen("/tmp/scan.txt", "r");
        int a = 0, b = 0;
        char w[16];
        double dv = 0;
        int n1 = fscanf(sf, "%d %15s %lf", &a, w, &dv);
        CHECK(n1 == 3 && a == 12 && strcmp(w, "abc") == 0 && dv == 3.5, "fscanf reads three fields");
        char l2[32];
        CHECK(fgets(l2, sizeof l2, sf) != NULL && strcmp(l2, "\n") == 0 && fgets(l2, sizeof l2, sf) != NULL && strcmp(l2, "line two 7\n") == 0, "the rest of the stream is where the format stopped");
        rewind(sf);
        n1 = fscanf(sf, "%d", &a);
        int n2 = fscanf(sf, "%s", w);
        int n3 = fscanf(sf, "%lf", &dv);
        CHECK(n1 == 1 && n2 == 1 && n3 == 1 && a == 12 && strcmp(w, "abc") == 0 && dv == 3.5, "repeated fscanf calls continue where the last one ended");
        CHECK(fscanf(sf, "%d", &b) == 0, "a field that is not a number fails with no conversions");
        fclose(sf);
        unlink("/tmp/scan.txt");
    }
    /* sigwait takes a blocked, pending signal */
    {
        sigset_t ss;
        sigemptyset(&ss);
        sigaddset(&ss, SIGUSR1);
        sigprocmask(SIG_BLOCK, &ss, NULL);
        kill(getpid(), SIGUSR1);
        int got = 0;
        CHECK(sigwait(&ss, &got) == 0 && got == SIGUSR1, "sigwait returns a blocked pending signal");
        sigprocmask(SIG_UNBLOCK, &ss, NULL);
    }
    /* error() */
    unsigned before = error_message_count;
    error(0, ENOENT, "cannot open %s", "file");
    error_at_line(0, 0, "f.c", 7, "bad %d", 3);
    CHECK(error_message_count == before + 2, "error counts its messages (the text is on standard error)");
    /* exec with a list of arguments, in a vfork child */
    pid_t pid = vfork();
    if (pid == 0) {
        execlp("echo", "echo", "from execlp", (char *)0);
        _exit(127);
    }
    int status = 0;
    CHECK(pid > 0 && waitpid(pid, &status, 0) == pid && WIFEXITED(status) && WEXITSTATUS(status) == 0, "execlp runs a program found by name");
    /* a script runs through its `#!` line, and /bin/sh is the compat shell */
    {
        FILE *f = fopen("/tmp/script.sh", "w");
        if (f) { fputs("#!/bin/sh\necho from-script $1\n", f); fclose(f); }
        chmod("/tmp/script.sh", 0755);
        fflush(stdout);
        int st = system("/tmp/script.sh arg");
        CHECK(st == 0, "a script with a #! line runs");
        pid_t sp;
        char *sh_argv[] = {"sh", "-c", "echo spawned-sh; exit 3", NULL};
        fflush(stdout);
        int rc = posix_spawn(&sp, "/bin/sh", NULL, NULL, sh_argv, environ);
        int wst = 0;
        if (rc == 0) waitpid(sp, &wst, 0);
        CHECK(rc == 0 && WIFEXITED(wst) && WEXITSTATUS(wst) == 3, "posix_spawn of /bin/sh runs the compat shell");
        char *bad_argv[] = {"nothere", NULL};
        CHECK(posix_spawn(&sp, "/tmp/nothere.sh", NULL, NULL, bad_argv, environ) == ENOENT, "a missing script is ENOENT");
        FILE *g = fopen("/tmp/plain.txt", "w");
        if (g) { fputs("not a script\n", g); fclose(g); }
        chmod("/tmp/plain.txt", 0755);
        CHECK(posix_spawn(&sp, "/tmp/plain.txt", NULL, NULL, bad_argv, environ) == ENOEXEC, "a file with no #! line is ENOEXEC");
    }
    /* the rest of POSIX's error list, in Linux numbers, each with its own message (the library publishes Linux's numbering) */
    {
        struct { const char *name; int v, want; } e[] = {
            {"EBADMSG", EBADMSG, 74}, {"ECANCELED", ECANCELED, 125}, {"ECONNABORTED", ECONNABORTED, 103}, {"EDQUOT", EDQUOT, 122},
            {"EFBIG", EFBIG, 27}, {"EIDRM", EIDRM, 43}, {"EMLINK", EMLINK, 31}, {"EMULTIHOP", EMULTIHOP, 72}, {"ENETRESET", ENETRESET, 102},
            {"ENODATA", ENODATA, 61}, {"ENOLINK", ENOLINK, 67}, {"ENOMSG", ENOMSG, 42}, {"ENOSR", ENOSR, 63}, {"ENOSTR", ENOSTR, 60},
            {"ENOTRECOVERABLE", ENOTRECOVERABLE, 131}, {"EOWNERDEAD", EOWNERDEAD, 130}, {"EPROTO", EPROTO, 71}, {"EPROTOTYPE", EPROTOTYPE, 91},
            {"EROFS", EROFS, 30}, {"ESTALE", ESTALE, 116}, {"ETIME", ETIME, 62}, {"ETXTBSY", ETXTBSY, 26}, {"ENOTBLK", ENOTBLK, 15},
        };
        int bad = 0;
        for (unsigned i = 0; i < sizeof e / sizeof e[0]; i++) {
            if (e[i].v != e[i].want) { printf("FAIL: %s is %d, not %d\n", e[i].name, e[i].v, e[i].want); bad++; }
            if (strcmp(strerror(e[i].want), "Unknown error") == 0) { printf("FAIL: %s has no message\n", e[i].name); bad++; }
        }
        CHECK(bad == 0, "the rest of POSIX's errno names have Linux's numbers and messages");
        CHECK(strcmp(strerror(EROFS), "Read-only file system") == 0 && strcmp(strerror(EDQUOT), "Disk quota exceeded") == 0, "strerror texts");
    }
    /* constants gnulib and busybox ask for */
    CHECK(MB_CUR_MAX == 4 && LC_MESSAGES == 5 && AT_EACCESS == 0x200 && FNM_FILE_NAME == FNM_PATHNAME && FNM_LEADING_DIR == 8, "MB_CUR_MAX, LC_MESSAGES, AT_EACCESS, FNM_FILE_NAME and FNM_LEADING_DIR");
    CHECK(VEOL == 11 && VSTART == 8 && VSTOP == 9 && VSUSP == 10 && CS5 == 0 && CS6 == 0020 && CS7 == 0040 && FLUSHO == 0010000, "the remaining termios names");
    /* C11 threads and POSIX semaphores, over the pthread layer */
    {
        mtx_init(&t_mtx, mtx_plain);
        cnd_init(&t_cnd);
        sem_init(&t_sem, 0, 0);
        tss_create(&t_key, NULL);
        thrd_t a, b;
        CHECK(thrd_create(&a, t_worker, (void *)1) == thrd_success && thrd_create(&b, t_worker, (void *)2) == thrd_success, "thrd_create");
        mtx_lock(&t_mtx);
        while (t_ready < 2) cnd_wait(&t_cnd, &t_mtx);
        mtx_unlock(&t_mtx);
        int ra = 0, rb = 0;
        CHECK(thrd_join(a, &ra) == thrd_success && thrd_join(b, &rb) == thrd_success && ra == 101 && rb == 102, "thrd_join returns the result");
        CHECK(t_sum == 3 && t_once_count == 1, "a mutex, a condition variable, thread-specific data and call_once");
        int v = -1;
        sem_getvalue(&t_sem, &v);
        CHECK(v == 2 && sem_trywait(&t_sem) == 0 && sem_wait(&t_sem) == 0 && sem_trywait(&t_sem) == -1 && errno == EAGAIN, "semaphore counts");
        struct timespec soon;
        clock_gettime(CLOCK_REALTIME, &soon);
        soon.tv_nsec += 20 * 1000 * 1000;
        if (soon.tv_nsec >= 1000000000L) { soon.tv_sec++; soon.tv_nsec -= 1000000000L; }
        CHECK(sem_timedwait(&t_sem, &soon) == -1 && errno == ETIMEDOUT, "sem_timedwait times out");
        CHECK(sem_post(&t_sem) == 0 && sem_timedwait(&t_sem, &soon) == 0, "and succeeds after a post");
        /* (OF5: a named semaphore is a page of a file under /tmp, mapped shared; `pshared.c` shares one with a child) */
        sem_unlink("/posix2_named");
        sem_t *ns = sem_open("/posix2_named", O_CREAT | O_EXCL, 0600, 1);
        int nv = -1;
        CHECK(ns != SEM_FAILED && sem_wait(ns) == 0 && sem_getvalue(ns, &nv) == 0 && nv == 0 && sem_close(ns) == 0 && sem_unlink("/posix2_named") == 0, "a named semaphore is made, waited, closed and removed");
        CHECK(mtx_trylock(&t_mtx) == thrd_success && mtx_trylock(&t_mtx) == thrd_busy && mtx_unlock(&t_mtx) == thrd_success, "mtx_trylock");
    }
    {
        /* mmap, munmap and mprotect over the kernel's mappings (MM7) */
        size_t len = 8 * 4096;
        unsigned char *m = mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        CHECK(m != MAP_FAILED && ((unsigned long)m % 4096) == 0, "mmap anywhere gives page-aligned memory");
        int zero = 1;
        for (size_t i = 0; i < len; i += 512) if (m[i]) zero = 0;
        CHECK(zero, "and it is zeroed");
        for (size_t i = 0; i < len; i += 4096) m[i] = (unsigned char)(i / 4096 + 1);
        CHECK(mprotect(m, len, PROT_READ) == 0 && m[4096] == 2, "mprotect to read-only keeps the contents");
        CHECK(mprotect(m, len, PROT_READ | PROT_WRITE | PROT_EXEC) == -1 && errno == ENOTSUP, "writable with executable is ENOTSUP");
        CHECK(mprotect(m, len, PROT_READ | PROT_WRITE) == 0, "and back to read-write");
        CHECK(munmap(m + 2 * 4096, 2 * 4096) == 0, "munmap of the middle pages");
        CHECK(m[0] == 1 && m[4096] == 2 && m[4 * 4096] == 5 && m[7 * 4096] == 8, "leaves the rest as it was");
        CHECK(munmap(m + 2 * 4096, 2 * 4096) == 0, "unmapping a hole is not an error");
        CHECK(mprotect(m, len, PROT_READ) == -1 && errno == ENOMEM, "a protect over the hole is ENOMEM");
        CHECK(munmap(m, 2 * 4096) == 0 && munmap(m + 4 * 4096, 4 * 4096) == 0, "the rest goes");
        unsigned char *f = mmap((void *)0x3800000000UL, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
        CHECK(f == (unsigned char *)0x3800000000UL, "MAP_FIXED maps where it is told");
        f[0] = 7;
        unsigned char *g = mmap(f, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
        CHECK(g == f && g[0] == 0, "and replaces what was there");
        f[0] = 9;
        CHECK(mmap(f, 4096, PROT_WRITE | PROT_EXEC, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0) == MAP_FAILED && errno == ENOTSUP && f[0] == 9, "a refused MAP_FIXED leaves the old mapping alone");
        munmap(f, 4096);
        CHECK(mmap(NULL, 4096, PROT_READ, MAP_PRIVATE, 3, 0) == MAP_FAILED && errno == EBADF, "a mapping of a descriptor that is not open is EBADF");
        /* T306: PROT_NONE is a guard range (NT's PAGE_NOACCESS): a touch faults, which ends the program with SIGSEGV (`ctest guard`, a
           child: the fault would end this one), and mprotect gives it access, zeroed, and takes it away again without losing the contents */
        unsigned char *gp = mmap(NULL, 2 * 4096, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        CHECK(gp != MAP_FAILED, "PROT_NONE maps a guard range");
        int up = gp != MAP_FAILED && mprotect(gp + 4096, 4096, PROT_READ | PROT_WRITE) == 0 && gp[4096] == 0;
        if (up) gp[4096] = 5;
        CHECK(up && gp[4096] == 5, "mprotect gives part of it access: zeroed and writable");
        CHECK(up && mprotect(gp + 4096, 4096, PROT_NONE) == 0 && mprotect(gp, 2 * 4096, PROT_READ) == 0 && gp[4096] == 5 && gp[0] == 0,
              "taking access away and giving it back keeps the contents");
        CHECK(gp != MAP_FAILED && munmap(gp, 2 * 4096) == 0, "the guard range goes");
        fflush(stdout);
        pid_t gpid = vfork();
        if (gpid == 0) {
            execlp("ctest", "ctest", "guard", (char *)0);
            _exit(127);
        }
        int gst = 0;
        CHECK(gpid > 0 && waitpid(gpid, &gst, 0) == gpid && WIFSIGNALED(gst) && WTERMSIG(gst) == SIGSEGV, "a touch of a guard page is SIGSEGV");
        fflush(stdout);
        gpid = vfork();
        if (gpid == 0) {
            execlp("ctest", "ctest", "guard2", (char *)0);
            _exit(127);
        }
        gst = 0;
        CHECK(gpid > 0 && waitpid(gpid, &gst, 0) == gpid && WIFSIGNALED(gst) && WTERMSIG(gst) == SIGSEGV,
              "a touch of a written page protected to none is SIGSEGV");
        /* T306: a MAP_FIXED over more mappings than the kernel replaces at once (64) is made in parts (the kernel's TOO_BIG) */
        unsigned char *many = mmap(NULL, 130 * 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        int parts = many != MAP_FAILED;
        for (int i = 1; parts && i < 130; i += 2) parts = munmap(many + i * 4096, 4096) == 0;
        for (int i = 0; parts && i < 130; i += 2) many[i * 4096] = 1;
        parts = parts && mmap(many, 130 * 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0) == many;
        for (int i = 0; parts && i < 130; i++) parts = many[i * 4096] == 0;
        if (parts) many[129 * 4096] = 3;
        CHECK(parts && many[129 * 4096] == 3 && munmap(many, 130 * 4096) == 0, "a MAP_FIXED over 65 mappings is made in parts, all of it new");
        CHECK(mmap(NULL, 0, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0) == MAP_FAILED && errno == EINVAL, "a zero length is EINVAL");
    }
    printf("posix2: %d failures\n", failures);
    return failures;
}

/* T306: `ctest guard` touches a PROT_NONE page, which must end it with SIGSEGV (posix2 checks the status); returning is a failure.
 * `ctest guard2` (`mapped`) first maps the page read-write and writes it, so that it has a translation, then protects it to none: the
 * protect must take the translation away (a read through it would succeed). */
int guard_test(int mapped) {
    volatile unsigned char *g = mmap(NULL, 4096, mapped ? PROT_READ | PROT_WRITE : PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (g == MAP_FAILED) return 1;
    if (mapped) {
        g[0] = 7;
        if (g[0] != 7 || mprotect((void *)g, 4096, PROT_NONE) != 0) return 3;
    }
    (void)g[0];
    return 2;
}

/* T306 (OD211, NT's MEM_DECOMMIT): a partial munmap gives the pages it took back to the job, not only the last munmap of a mapping. Run by
 * the suite in a job of 2048 pages beyond the program's own (`ctest trim`): 1200 pages are mapped, and 1200 more do not fit; a MAP_FIXED over
 * part of the first that the job cannot pay for is refused and leaves its pages as they were; 1000 pages are trimmed from it, and then 1200
 * fit. The return value says which check failed (0: none). */
int trim_test(void) {
    enum { PAGES = 1200, CUT = 1000 };
    const size_t big = (size_t)PAGES * 4096;
    unsigned char *a = mmap(NULL, big, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (a == MAP_FAILED) return 1;
    for (size_t p = 0; p < PAGES; p++) a[p * 4096] = (unsigned char)(p % 200 + 1);
    errno = 0;
    if (mmap(NULL, big, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0) != MAP_FAILED || errno != ENOMEM) return 2;
    errno = 0;
    if (mmap(a + 100 * 4096, (size_t)CUT * 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0) != MAP_FAILED ||
        errno != ENOMEM)
        return 3;
    for (size_t p = 0; p < PAGES; p++)
        if (a[p * 4096] != (unsigned char)(p % 200 + 1)) return 4;
    if (munmap(a + (size_t)(PAGES - CUT) * 4096, (size_t)CUT * 4096) != 0) return 5;
    for (size_t p = 0; p < PAGES - CUT; p++)
        if (a[p * 4096] != (unsigned char)(p % 200 + 1)) return 6;
    unsigned char *b = mmap(NULL, big, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (b == MAP_FAILED) return 7; /* the trimmed pages were not given back */
    b[big - 1] = 1;
    /* a MAP_FIXED that fits replaces part of it, and the rest is as it was */
    unsigned char *c = mmap(b + 4096, 4096, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
    if (c != b + 4096 || c[0] != 0 || b[big - 1] != 1) return 8;
    if (munmap(b, big) != 0 || munmap(a, (size_t)(PAGES - CUT) * 4096) != 0) return 9;
    return 0;
}

/* OF6 (INVARIANTS NM1): `pthread_setname_np` and `pthread_getname_np`. A name is a label for a dump or a debugger, at most 32 bytes: the calling thread names itself
 * (handle 0), another joinable thread is named through its handle, the main thread has no handle for another thread to use (ESRCH), a name that is too long is ERANGE,
 * a buffer that is too small is ERANGE, an unsafe character is EINVAL, and the empty name is valid. The return value says which check failed (0: none). */
static volatile int names_go;
static volatile int names_child_result;
static pthread_t names_main;

static void *names_thread(void *arg) {
    (void)arg;
    char buf[40];
    while (!names_go) sched_yield();
    if (pthread_getname_np(pthread_self(), buf, sizeof buf) != 0 || strcmp(buf, "child") != 0) names_child_result = 10;
    else if (pthread_setname_np(names_main, "nope") != ESRCH) names_child_result = 11;
    else if (pthread_setname_np(pthread_self(), "self-named") != 0) names_child_result = 12;
    else names_child_result = 0;
    return NULL;
}

int names_test(void) {
    char buf[40];
    char big[40];
    names_main = pthread_self();
    if (pthread_setname_np(pthread_self(), "worker-main") != 0) return 1;
    if (pthread_getname_np(pthread_self(), buf, sizeof buf) != 0 || strcmp(buf, "worker-main") != 0) return 2;
    if (pthread_getname_np(pthread_self(), buf, 3) != ERANGE) return 3;
    memset(big, 'x', 33);
    big[33] = 0;
    if (pthread_setname_np(pthread_self(), big) != ERANGE) return 4;
    big[32] = 0;
    if (pthread_setname_np(pthread_self(), big) != 0) return 5;
    if (pthread_getname_np(pthread_self(), buf, sizeof buf) != 0 || strcmp(buf, big) != 0) return 6;
    if (pthread_setname_np(pthread_self(), "a\nb") != EINVAL) return 7;
    if (pthread_getname_np(pthread_self(), buf, sizeof buf) != 0 || strcmp(buf, big) != 0) return 8; /* a refused name leaves the old one */
    if (pthread_setname_np(pthread_self(), "") != 0 || pthread_getname_np(pthread_self(), buf, sizeof buf) != 0 || buf[0] != 0) return 9;
    pthread_t t;
    if (pthread_create(&t, NULL, names_thread, NULL) != 0) return 13;
    if (pthread_setname_np(t, "child") != 0) return 14;
    names_go = 1;
    pthread_join(t, NULL);
    return names_child_result;
}

/* OD188, QDEF1: a program's job at its page limit (or the kernel bytes derived from it, OD213 (8)) is QUOTA to the kernel and ENOMEM to C, the same errno as a machine with no memory to give; the program
 * is refused, not ended, and has the room back when it gives the mappings up. A program has no limit of its own, so this runs where a job has one: the suite
 * starts `ctest mapfull` in a job of its footprint and 2 MiB (`a_c_programs_mmap_is_enomem_at_its_jobs_limit`). The return value says which check failed
 * (0: none). */
int mapfull_test(void) {
    enum { MANY = 4000 };
    static void *maps[MANY];
    int made = 0;
    errno = 0;
    for (; made < MANY; made++) {
        void *p = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (p == MAP_FAILED) break;
        maps[made] = p;
    }
    if (made == 0) return 1;
    if (made == MANY) return 2; /* never refused: the job's limit did not apply */
    if (errno != ENOMEM) return 3;
    for (int i = 0; i < made; i++)
        if (munmap(maps[i], 4096) != 0) return 5;
    /* the room is all back: the same mappings again, at the same addresses. (Not "as many again at addresses of the kernel's choosing": the kernel places a mapping at
     * random, and what a mapping costs in kernel bytes depends on where it falls (a mapping in a 2 MiB span that has a page table costs a region's record, one in a new
     * span costs a table frame as well), so the count of single pages that fit under the limit differs from one round to the next by a table or two: measured at four
     * harts, 28 and then 27, with no drain pending (`DRAINS_QUEUED` equal to `DRAINS_DONE`) at every refusal.) The same addresses cost the same. */
    for (int i = 0; i < made; i++) {
        void *p = mmap(maps[i], 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
        if (p == MAP_FAILED || p != maps[i]) return 6;
    }
    for (int i = 0; i < made; i++) munmap(maps[i], 4096);
    /* and a mapping still works where there was room (the first round's refused address, anywhere: nothing is left half done) */
    void *last = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (last == MAP_FAILED) return 4;
    munmap(last, 4096);
    return 0;
}

/* T297 (OD192, OD188): a program whose job has no pages left is told so by `malloc`, which returns NULL with ENOMEM, and is never ended by a
 * fault on a page that the job could not pay for: the heap's memory is charged when it is made (an arena is a VMO, charged whole), so a block
 * that `malloc` returned is there, end to end. Run by the suite in a job of a few megabytes (`ctest memlimit`); the return value says which
 * check failed (0: none), and a fault would end the program with the kernel's fault code instead. */
int memlimit_test(void) {
    enum { MAX = 8192, BLOCK = 64 * 1024 };
    static void *blocks[MAX];
    int n = 0;
    errno = 0;
    for (; n < MAX; n++) {
        void *p = malloc(BLOCK);
        if (!p) break;
        blocks[n] = p;
    }
    if (n == 0) return 1;     /* not even one block */
    if (n == MAX) return 2;   /* never refused: the job's limit did not apply */
    if (errno != ENOMEM) return 3;
    /* every page of every block is there to be written (an uncharged page would be a fault here) */
    for (int i = 0; i < n; i++)
        for (long off = 0; off < BLOCK; off += 4096) ((volatile unsigned char *)blocks[i])[off] = (unsigned char)i;
    for (int i = 0; i < n; i++)
        if (((volatile unsigned char *)blocks[i])[0] != (unsigned char)i) return 4;
    errno = 0;
    if (calloc(1, BLOCK) != NULL || errno != ENOMEM) return 5;
    errno = 0;
    if (realloc(blocks[0], 4 * 1024 * 1024) != NULL || errno != ENOMEM) return 6;
    for (int i = 0; i < n; i++) free(blocks[i]);
    void *again = malloc(BLOCK);
    if (!again) return 7;     /* the memory is the heap's again */
    free(again);
    return 0;
}

/* STR26 (OD451, item 6): a `write` larger than one grant is written whole. A file server grants a file's growth in steps, and the kernel ends a write short where leave is given in part, so the C library goes on after a short count until all is
   written or a call moves nothing: a program that does not look at the count (nearly all of them) would lose the rest. `ctest bigwrite` writes 1.25 MiB at an offset (`pwrite`) and as an append (`O_APPEND`, between two small appends that
   are whole beside it), and reads every byte back. */
static unsigned char big_at(long i) { return (unsigned char)(i * 7 + i / 4096 + 1); }

/* (the buffers are the heap's, not the program's: a static one of 1.25 MiB is in every fork of every other `ctest` run, `a_fork_bomb_stops_at_the_allowance`) */
static int big_reads_back(int fd, long from, long n, long head) {
    enum { PIECE = 64 * 1024 };
    unsigned char *in = malloc(PIECE);
    if (!in) return 0;
    int ok = 1;
    for (long at = 0; at < n && ok; at += PIECE) {
        long k = n - at < PIECE ? n - at : PIECE;
        if (pread(fd, in, (size_t)k, from + at) != k) ok = 0;
        for (long i = 0; ok && i < k; i++)
            if (in[i] != big_at(at + i + head)) ok = 0;
    }
    free(in);
    return ok;
}

int bigwrite_test(void) {
    enum { N = 1280 * 1024 };
    unsigned char *out = malloc(N);
    if (!out) return 1;
    for (long i = 0; i < N; i++) out[i] = big_at(i);
    int fd = open("/tmp/big-pwrite", O_RDWR | O_CREAT | O_TRUNC, 0644);
    struct stat st;
    CHECK(fd >= 0, "a file is made");
    ssize_t n = pwrite(fd, out, N, 100000);
    CHECK(n == N, "a pwrite larger than one grant is written whole");
    CHECK(fstat(fd, &st) == 0 && st.st_size == 100000 + N, "and the file ends where it should");
    CHECK(big_reads_back(fd, 100000, N, 0), "and its bytes are all there");
    close(fd);
    unlink("/tmp/big-pwrite");
    fd = open("/tmp/big-append", O_RDWR | O_CREAT | O_TRUNC | O_APPEND, 0644);
    CHECK(fd >= 0 && write(fd, "head", 4) == 4, "an append file is made");
    n = write(fd, out, N);
    CHECK(n == N, "an append larger than one grant is written whole");
    CHECK(write(fd, "tail", 4) == 4, "and an append after it");
    CHECK(fstat(fd, &st) == 0 && st.st_size == N + 8, "the file is as long as the three appends");
    CHECK(big_reads_back(fd, 4, N, 0), "the large append is one piece, after the first and before the last");
    char tail[4];
    CHECK(pread(fd, tail, 4, N + 4) == 4 && memcmp(tail, "tail", 4) == 0, "the last one is at the end");
    close(fd);
    unlink("/tmp/big-append");
    free(out);
    printf("bigwrite: %d failures\n", failures);
    return failures;
}

/* STR26 (item 6): `ctest bigwrite2` writes 1.25 MiB to its standard error, which the suite made a File over a stream of a file the suite serves itself: it gives the leave in part (128 KiB), refuses the rest of the
   first request, and gives all of it to the next. The kernel ends the first call short, with the part; the C library goes on, so `write` returns the whole. With the library's continuation removed the
   count is 128 KiB. */
int bigwrite2_test(void);

/* T52: `ctest stdiojump` leaves a stream call by `siglongjmp` while it waits for the server's pager, after the kernel has moved part of it: nothing is
   written twice, and nothing read is lost. The suite serves the file: descriptor 2 to write, 3 to read, and hears on 1 that the jump was made. */
static sigjmp_buf jump_out;
static pthread_t jump_of;

static void jump_handler(int sig) {
    (void)sig;
    siglongjmp(jump_out, 1);
}

static void *jumper(void *arg) {
    (void)arg;
    struct timespec t = {0, 500000000};
    nanosleep(&t, 0);
    pthread_kill(jump_of, SIGUSR1);
    return 0;
}

static unsigned char jump_at(long i) { return (unsigned char)(i * 7 + i / 251); }

int stdiojump_test(int reading) {
    struct sigaction a;
    memset(&a, 0, sizeof a);
    a.sa_handler = jump_handler;
    sigaction(SIGUSR1, &a, 0);
    pthread_t t;
    jump_of = pthread_self();
    if (!reading) {
        /* 4000 bytes at the file's start, then 1000 in the stream's buffer for offset 8000, across two pages the server has not given */
        static unsigned char head_out[4000], out[1000];
        for (long i = 0; i < 4000; i++) head_out[i] = jump_at(i);
        for (long i = 0; i < 1000; i++) out[i] = jump_at(8000 + i);
        if (write(2, head_out, sizeof head_out) != (ssize_t)sizeof head_out) return 2;
        if (lseek(2, 8000, SEEK_SET) != 8000) return 15;
        FILE *f = fdopen(2, "w");
        if (!f) return 3;
        if (fwrite(out, 1, sizeof out, f) != sizeof out) return 4;
        if (pthread_create(&t, 0, jumper, 0)) return 5;
        if (!sigsetjmp(jump_out, 1)) {
            fflush(f);
            return 6;
        }
        pthread_join(t, 0);
        if (write(1, "j", 1) != 1) return 7;
        return fflush(f) == 0 ? 0 : 8;
    }
    unsigned char head[100];
    if (read(3, head, sizeof head) != (ssize_t)sizeof head) return 9;
    FILE *r = fdopen(3, "r");
    if (!r) return 10;
    volatile long i = sizeof head;
    volatile int jumped = 0;
    if (pthread_create(&t, 0, jumper, 0)) return 11;
    if (sigsetjmp(jump_out, 1)) {
        jumped = 1;
        pthread_join(t, 0);
        if (write(1, "j", 1) != 1) return 12;
    }
    while (i < 8192) {
        if (getc(r) != jump_at(i)) return 13;
        i++;
    }
    return jumped ? 0 : 14;
}

int bigwrite2_test(void) {
    enum { N = 1280 * 1024 };
    unsigned char *out = malloc(N);
    if (!out) return 1;
    for (long i = 0; i < N; i++) out[i] = big_at(i);
    ssize_t n = write(2, out, N);
    CHECK(n == N, "a write the server gives its leave for in part is written whole");
    free(out);
    printf("bigwrite2: %d failures\n", failures);
    return failures;
}

/* QDEF2 (OD409): a program's account has no file-bytes limit of its own; a session's quota gives one. `ctest edquot` writes past the limit of
   the account it was started in (the suite gives it 4 MiB: `a_tmp_file_stops_at_its_accounts_bytes`), which is a test of the file
   server's accounting and not of the shell's table of programs (the table is gone). The lines are the ones the `posix2` step used to print. */
int edquot_test(void) {
    /* T294 (OD192, OD188): the file server holds each program's account to a quota of file bytes (the `c` the shell gives the program: 4 MiB for ctest, OD197); a write past it is QUOTA to the server's client and EDQUOT to C, not ENOMEM (the machine
       has memory) and not ENOSPC (a volume has no room). */
    static char chunk[64 * 1024];
    memset(chunk, 'q', sizeof chunk);
    /* Four files of 1.5 MiB (24 writes each: under the 4 MiB a file may hold) so the quota is reached in the middle of the third, not at the
       end of a file: what stops the writer is the account's 4 MiB, and nothing about a file's own maximum. */
    int fd[4];
    char name[4][16];
    long total = 0;
    int err = 0, opened = 0;
    for (int f = 0; f < 4; f++) {
        snprintf(name[f], sizeof name[f], "/tmp/quota-%d", f);
        fd[f] = open(name[f], O_WRONLY | O_CREAT | O_TRUNC, 0644);
        if (fd[f] >= 0) opened++;
    }
    for (int f = 0; f < 4 && !err; f++) {
        for (int i = 0; i < 24 && !err; i++) {
            ssize_t n = write(fd[f], chunk, sizeof chunk);
            if (n < 0) err = errno;
            else total += n;
        }
    }
    CHECK(opened == 4 && err == EDQUOT && total >= 4L * 1024 * 1024 - 32 * 1024 && total <= 4L * 1024 * 1024, "a write past the account's file-bytes quota (4 MiB for ctest) is EDQUOT");
    int gone = 1;
    for (int f = 0; f < 4; f++) {
        close(fd[f]);
        if (unlink(name[f]) != 0) gone = 0;
    }
    CHECK(gone, "the files go");
    int fc = open("/tmp/quota-c", O_WRONLY | O_CREAT | O_TRUNC, 0644);
    CHECK(fc >= 0 && write(fc, chunk, sizeof chunk) == (ssize_t)sizeof chunk, "and the bytes are the account's again");
    close(fc);
    unlink("/tmp/quota-c");
    printf("edquot: %d failures\n", failures);
    return failures;
}

/* DL4 (OD517): only this library refuses to run a file without an execute bit, with EACCES as Linux does (the programs of `/bin` are all marked, and
   `/bin` is read-only, so only a file named by a path can be without one). `ctest execx`, whose script runs `ctest execx-child`, which ends with 7. */
int execx_test(void) {
    failures = 0;
    FILE *f = fopen("/tmp/noexec.sh", "w");
    if (f) { fputs("#!/bin/ctest execx-child\n", f); fclose(f); }
    char *av[] = {"noexec.sh", NULL};
    pid_t p;
    CHECK(posix_spawn(&p, "/tmp/noexec.sh", NULL, NULL, av, environ) == EACCES, "posix_spawn of a script without x is EACCES");
    errno = 0;
    CHECK(execve("/tmp/noexec.sh", av, environ) == -1 && errno == EACCES, "execve of a script without x is EACCES");
    chmod("/tmp/noexec.sh", 0755);
    int rc = posix_spawn(&p, "/tmp/noexec.sh", NULL, NULL, av, environ);
    int st = 0;
    if (rc == 0) waitpid(p, &st, 0);
    CHECK(rc == 0 && WIFEXITED(st) && WEXITSTATUS(st) == 7, "and with x it runs");
    return failures;
}
