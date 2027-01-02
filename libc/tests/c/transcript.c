/* The libc transcript (S7c-2): one C program, built twice - with the host's compiler and libc, and
 * with our headers and library on the OS - whose output must be identical. Everything printed is
 * defined by the C standard (no pointers, no rand() values, no strerror text, no last-digit libm). */
#include <assert.h>
#include <ctype.h>
#include <errno.h>
#include <math.h>
#include <pthread.h>
#include <setjmp.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <locale.h>
#include <signal.h>
#include <time.h>
#include <search.h>
#if defined(__linux__) || defined(__riscv)
#include <sys/prctl.h>
#endif
#include <sys/uio.h>
#include <unistd.h>

static void section(const char *name) { printf("== %s\n", name); }

static void formats(void) {
    section("printf");
    printf("%d %i %u %x %X %o %c %s %%\n", -42, 42, 4000000000u, 255, 255, 8, 'z', "text");
    printf("[%5d][%-5d][%05d][%+d][% d][%.3d][%5.3d]\n", 42, 42, 42, 42, 42, 7, 7);
    printf("[%#x][%#o][%#X][%x]\n", 255, 8, 255, 0);
    printf("[%10s][%-10s][%.3s][%10.3s]\n", "abcdef", "abcdef", "abcdef", "abcdef");
    printf("%ld %lld %hd %hhd %zu %jd %td\n", -1234567890123L, -1234567890123456789LL, (short)-5, (signed char)-5, (size_t)99, (long)7, (long)8);
    printf("%lu %llu %lx\n", 18446744073709551615UL, 18446744073709551615ULL, 0xdeadbeefUL);
    printf("%*d|%-*d|%.*f\n", 6, 42, 6, 42, 2, 3.14159);
    printf("%f %e %g %E %G\n", 3.14159, 31415.9, 0.0001234, 1e-10, 123456789.0);
    printf("%.0f %.1f %.10f %8.3f|%-8.2f|%+.2f\n", 2.5, 0.05, 1.0 / 3, 3.14159, 2.71828, 1.0);
    printf("%g %g %g %g %g\n", 100000.0, 1000000.0, 1e-5, 0.5, 123456.789);
    printf("%.3g %.10g %#g %g\n", 1234.5678, 1234.5678, 1.5, 0.0);
    printf("%a %a %a %A\n", 1.0, 0.5, 255.5, 3.0);
    printf("%f %f %e\n", 1e15, 123456789012345678.0, 0.0);
    printf("%d%%|%c%c|\n", 50, 'o', 'k');
    char buf[64];
    int n = snprintf(buf, sizeof buf, "%s-%d", "ab", 12);
    printf("snprintf: %d [%s]\n", n, buf);
    n = snprintf(buf, 5, "%s", "truncated");
    printf("snprintf trunc: %d [%s]\n", n, buf);
    n = snprintf(NULL, 0, "%05.1f", 3.14159);
    printf("snprintf size: %d\n", n);
    n = sprintf(buf, "%x", 48879);
    printf("sprintf: %d [%s]\n", n, buf);
}

static void strings(void) {
    section("string");
    char a[32], b[32];
    strcpy(a, "hello");
    strcat(a, ", world");
    printf("%s %zu\n", a, strlen(a));
    strncpy(b, "abc", 8);
    printf("%zu %d %d\n", strlen(b), b[3], b[7]);
    printf("%d %d %d\n", strcmp("a", "b") < 0, strcmp("b", "a") > 0, strcmp("same", "same"));
    printf("%d %d\n", strncmp("abcd", "abcz", 3), strncmp("abcd", "abcz", 4) < 0);
    const char *s = "the quick brown fox";
    printf("%d %d %d\n", (int)(strchr(s, 'q') - s), (int)(strrchr(s, 'o') - s), strchr(s, '!') == NULL);
    /* the terminating NUL is part of the string for strchr/strrchr */
    printf("%d %d\n", (int)(strchr(s, 0) - s) == (int)strlen(s), (int)(strrchr(s, 0) - s) == (int)strlen(s));
    printf("%d %d\n", (int)(strstr(s, "brown") - s), strstr(s, "slow") == NULL);
    printf("%zu %zu %d\n", strspn("aabbcc", "ab"), strcspn("hello world", " "), (int)(strpbrk("find the x", "xyz") - "find the x"));
    char *d = strdup("duplicate");
    printf("%s %zu\n", d, strlen(d));
    free(d);
    strcpy(a, "abc");
    strncat(a, "defgh", 2);
    printf("%s\n", a);
    char m[10];
    memset(m, 'x', 9);
    m[9] = 0;
    memcpy(m + 2, "AB", 2);
    memmove(m + 1, m, 4);
    printf("%s %d\n", m, memcmp("abc", "abd", 3) < 0);
    printf("%d\n", (int)((char *)memchr("hello", 'l', 5) - "hello"));
}

static void ctype_table(void) {
    section("ctype");
    for (int c = 0; c < 128; c += 1) {
        int bits = (isalpha(c) != 0) | (isdigit(c) != 0) << 1 | (isspace(c) != 0) << 2 | (isupper(c) != 0) << 3 |
                   (islower(c) != 0) << 4 | (isprint(c) != 0) << 5 | (ispunct(c) != 0) << 6 | (iscntrl(c) != 0) << 7 |
                   (isxdigit(c) != 0) << 8 | (isalnum(c) != 0) << 9 | (isgraph(c) != 0) << 10;
        printf("%x ", bits);
        if (c % 16 == 15) printf("\n");
    }
    printf("%c%c %c%c\n", toupper('a'), toupper('Z'), tolower('A'), tolower('z'));
}

static int cmp_int(const void *a, const void *b) {
    int x = *(const int *)a, y = *(const int *)b;
    return (x > y) - (x < y);
}
static int cmp_str(const void *a, const void *b) { return strcmp(*(const char *const *)a, *(const char *const *)b); }

static void stdlib_things(void) {
    section("stdlib");
    char *end;
    printf("%ld %ld %ld %ld\n", strtol("  123abc", &end, 10), strtol("-0x1f", NULL, 0), strtol("0777", NULL, 0), strtol("zz", NULL, 36));
    strtol("123abc", &end, 10);
    printf("%d\n", (int)(end - "123abc"));
    printf("%lu %llu\n", strtoul("4294967295", NULL, 10), strtoull("18446744073709551615", NULL, 10));
    errno = 0;
    long big = strtol("99999999999999999999", NULL, 10);
    printf("%ld %d\n", big, errno == ERANGE);
    errno = 0;
    strtol("12", NULL, 10);
    printf("%d\n", errno);
    printf("%g %g %g %g\n", strtod("3.5e2xyz", &end), strtod("0x1.8p1", NULL), strtod("-inf", NULL), strtod(".5", NULL));
    printf("%d %d %g\n", atoi("  -77x"), (int)atol("12345"), atof("2.25"));
    printf("%d %ld %lld\n", abs(-7), labs(-8L), llabs(-9LL));
    int v[] = {5, 3, 9, 1, 7, 2, 8, 6, 4, 0};
    qsort(v, 10, sizeof v[0], cmp_int);
    for (int i = 0; i < 10; i++) printf("%d ", v[i]);
    int key = 7;
    int *hit = bsearch(&key, v, 10, sizeof v[0], cmp_int);
    key = 11;
    printf("| %d %d\n", (int)(hit - v), bsearch(&key, v, 10, sizeof v[0], cmp_int) == NULL);
    const char *names[] = {"pear", "apple", "fig", "banana", "cherry"};
    qsort(names, 5, sizeof names[0], cmp_str);
    for (int i = 0; i < 5; i++) printf("%s ", names[i]);
    printf("\n");
    int r = rand();
    srand(7);
    printf("%d\n", r >= 0 && rand() >= 0);
    printf("%d\n", getenv("NO_SUCH_VARIABLE_HERE") == NULL);
}

static void memory(void) {
    section("malloc");
    unsigned char *p[64];
    for (int i = 0; i < 64; i++) {
        p[i] = malloc((size_t)(i * 37 % 500 + 1));
        assert(p[i] != NULL);
        memset(p[i], i, (size_t)(i * 37 % 500 + 1));
    }
    int ok = 1;
    for (int i = 0; i < 64; i++)
        for (int j = 0; j < i * 37 % 500 + 1; j++)
            if (p[i][j] != i) ok = 0;
    printf("filled %d\n", ok);
    for (int i = 0; i < 64; i += 2) free(p[i]);
    unsigned char *q = calloc(100, 3);
    int zero = 1;
    for (int j = 0; j < 300; j++) if (q[j]) zero = 0;
    printf("calloc zero %d\n", zero);
    unsigned char *g = malloc(10);
    memcpy(g, "0123456789", 10);
    g = realloc(g, 5000);
    printf("grown %d %d\n", memcmp(g, "0123456789", 10), (int)(((unsigned long)g) % 16));
    g = realloc(g, 4);
    printf("shrunk %d\n", memcmp(g, "0123", 4));
    free(g);
    free(q);
    /* size classes: blocks are reused, a grown or shrunk block keeps its contents across every class
     * boundary (16-byte classes up to 512, then the heap), and nothing overlaps */
    {
        unsigned char *live[40];
        int sizes[40], intact = 1, aligned = 1;
        for (int round = 0; round < 6; round++) {
            for (int i = 0; i < 40; i++) {
                if (round == 0) live[i] = NULL, sizes[i] = 0;
                int want = (i * 53 + round * 211) % 900 + 1;
                live[i] = realloc(live[i], (size_t)want);
                assert(live[i] != NULL);
                if ((unsigned long)live[i] % 16) aligned = 0;
                int keep = sizes[i] < want ? sizes[i] : want;
                for (int j = 0; j < keep; j++) if (live[i][j] != (unsigned char)(i + j)) intact = 0;
                for (int j = 0; j < want; j++) live[i][j] = (unsigned char)(i + j);
                sizes[i] = want;
            }
            for (int i = 0; i < 40; i += 3) { free(live[i]); live[i] = NULL; sizes[i] = 0; }
            for (int i = 0; i < 40; i++)
                for (int j = 0; j < sizes[i]; j++) if (live[i][j] != (unsigned char)(i + j)) intact = 0;
        }
        for (int i = 0; i < 40; i++) free(live[i]);
        /* malloc(0) blocks sit next to small blocks; freeing and reusing them must not touch a
         * neighbour (a free list link written past a zero-size block would) */
        unsigned char *nb[16];
        for (int i = 0; i < 16; i++) { nb[i] = malloc(16); memset(nb[i], 0x5a + i, 16); }
        for (int round = 0; round < 4; round++) {
            void *z[16];
            for (int i = 0; i < 16; i++) z[i] = malloc(0);
            for (int i = 0; i < 16; i++) free(z[i]);
        }
        for (int i = 0; i < 16; i++) {
            for (int j = 0; j < 16; j++) if (nb[i][j] != (unsigned char)(0x5a + i)) intact = 0;
            free(nb[i]);
        }
        printf("classes %d %d\n", intact, aligned);
    }
    for (int i = 1; i < 64; i += 2) free(p[i]);
    void *fresh = realloc(NULL, 8); /* realloc(NULL, n) is malloc(n) */
    printf("%d\n", fresh != NULL);
    free(fresh);
}

static void math_things(void) {
    section("math");
    printf("%g %g %g %g\n", sqrt(2.0), floor(-2.5), ceil(-2.5), fabs(-3.25));
    printf("%g %g %g %g\n", fmod(10.5, 3), ldexp(1.5, 4), trunc(-2.7), round(2.5));
    int e;
    double m = frexp(48.0, &e);
    double ip;
    double fp = modf(-3.75, &ip);
    printf("%g %d %g %g\n", m, e, fp, ip);
    printf("%.6g %.6g %.6g %.6g\n", sin(1.0), cos(1.0), tan(0.5), atan2(1.0, 2.0));
    printf("%.6g %.6g %.6g %.6g\n", exp(1.0), log(10.0), pow(2.0, 0.5), log10(1000.0));
    printf("%.6g %.6g %.6g\n", sinh(1.0), cosh(1.0), tanh(0.5));
    printf("%d %d\n", isnan(NAN) != 0, isinf(-INFINITY) != 0); /* C says "nonzero": glibc gives -1 */
    printf("%g %g\n", pow(2, 10), hypot(3, 4));
}

static jmp_buf env;
static int depth_reached;
static void deep(int n) {
    depth_reached = n;
    if (n == 0) longjmp(env, 42);
    deep(n - 1);
}

static void jumps(void) {
    section("setjmp");
    volatile int counter = 0;
    int r = setjmp(env);
    printf("setjmp returned %d, counter %d\n", r, counter);
    if (r == 0) {
        counter = 1;
        deep(50);
    }
    printf("deep reached %d\n", depth_reached);
    r = setjmp(env);
    if (r == 0) longjmp(env, 0); /* a zero value becomes 1 */
    printf("longjmp(0) gave %d\n", r);
    volatile int loops = 0;
    for (int i = 0; i < 3; i++) {
        if (setjmp(env) == 0) {
            loops++;
            longjmp(env, 7);
        }
    }
    printf("loops %d\n", loops);
    /* the callee-saved floating-point registers survive a longjmp (lp64d): set fs0, jump, clobber, jump */
    {
        int same = 1;
#if defined(__riscv) && defined(__riscv_flen)
        unsigned long before = 0x4008000000000000UL, after = 0; /* 3.0 */
        __asm__ volatile("fmv.d.x fs0, %0" ::"r"(before) : "fs0");
        if (setjmp(env) == 0) {
            __asm__ volatile("fmv.d.x fs0, zero" ::: "fs0");
            longjmp(env, 1);
        }
        __asm__ volatile("fmv.x.d %0, fs0" : "=r"(after));
        same = after == before;
#endif
        printf("fp registers survive longjmp %d\n", same);
    }
}


static void files(void) {
    section("files");
    const char *path = "s7c-transcript.txt"; /* relative: the working directory is the scratch place */
    FILE *f = fopen(path, "w");
    assert(f != NULL);
    fprintf(f, "line one\nline %d\n", 2);
    fputs("third line\n", f);
    fwrite("binary\0data", 1, 11, f);
    fputc('!', f);
    printf("close %d\n", fclose(f));
    f = fopen(path, "r");
    assert(f != NULL);
    char line[40];
    while (fgets(line, sizeof line, f)) {
        size_t n = strlen(line);
        printf("got [%.*s] %zu\n", (int)(n > 0 && line[n - 1] == '\n' ? n - 1 : n), line, n);
    }
    printf("eof %d err %d tell %ld\n", feof(f) != 0, ferror(f) != 0, ftell(f));
    rewind(f);
    printf("after rewind: tell %ld eof %d\n", ftell(f), feof(f) != 0);
    char buf[16];
    fseek(f, 5, SEEK_SET);
    size_t got = fread(buf, 1, 6, f);
    printf("fread %zu [%.6s] tell %ld\n", got, buf, ftell(f));
    fseek(f, -4, SEEK_END);
    got = fread(buf, 1, 16, f);
    printf("tail %zu [%.3s] eof %d\n", got, buf, feof(f) != 0);
    fseek(f, 0, SEEK_SET);
    int c = getc(f);
    ungetc('X', f); /* only one push-back is guaranteed */
    int a = getc(f), b = getc(f), d = getc(f);
    printf("unget %c %c %c %c\n", c, a, b, d);
    fseek(f, 2, SEEK_CUR);
    c = getc(f);
    long where = ftell(f);
    printf("seek cur %d tell %ld\n", c, where);
    fseek(f, 0, SEEK_END);
    printf("size %ld\n", ftell(f));
    fclose(f);
    f = fopen(path, "a");
    fputs("appended\n", f);
    fclose(f);
    f = fopen(path, "r+");
    fputc('L', f);
    fseek(f, 0, SEEK_SET);
    fgets(line, sizeof line, f);
    printf("r+ [%s]", line);
    fseek(f, 0, SEEK_END);
    printf("size %ld\n", ftell(f));
    fclose(f);
    errno = 0;
    f = fopen("s7c-no-such-file", "r");
    printf("missing %d %d\n", f == NULL, errno == ENOENT);
    FILE *t = tmpfile();
    assert(t != NULL);
    fprintf(t, "scratch %d", 99);
    rewind(t);
    char sb[32] = {0};
    fread(sb, 1, 31, t);
    printf("tmpfile [%s]\n", sb);
    fclose(t);
    f = fopen(path, "w");
    setvbuf(f, NULL, _IONBF, 0);
    fputs("unbuffered", f);
    fclose(f);
    f = fopen(path, "r");
    char ub[16] = {0};
    fread(ub, 1, 15, f);
    fclose(f);
    printf("unbuf [%s]\n", ub);
    /* a failed seek changes nothing; freopen reuses the stream; paths with ./ and empty paths */
    f = fopen("./s7c-transcript.txt", "w");
    fputs("abcdefghij", f);
    fclose(f);
    f = fopen(path, "r");
    char three[4] = {0};
    fread(three, 1, 3, f);
    int rc = fseek(f, -1000, SEEK_CUR);
    long at = ftell(f); /* (the arguments of one call are evaluated in no particular order) */
    int next = getc(f);
    printf("bad seek %d tell %ld next %c\n", rc, at, next);
    FILE *same = freopen("s7c-second.txt", "w", f);
    printf("freopen same stream %d\n", same == f);
    fputs("second file", f);
    fclose(f);
    f = fopen("s7c-second.txt", "r");
    char two[16] = {0};
    fread(two, 1, 15, f);
    fclose(f);
    printf("second [%s]\n", two);
    printf("empty path %d\n", fopen("", "r") == NULL);
    /* rename: the data moves with the name, an existing file is replaced, a missing source is ENOENT */
    printf("rename %d\n", rename("s7c-second.txt", "s7c-moved.txt"));
    printf("old name gone %d\n", fopen("s7c-second.txt", "r") == NULL);
    f = fopen("s7c-moved.txt", "r");
    char moved[16] = {0};
    fread(moved, 1, 15, f);
    fclose(f);
    printf("moved [%s]\n", moved);
    f = fopen("s7c-victim.txt", "w");
    fputs("victim", f);
    fclose(f);
    printf("replace %d\n", rename("s7c-moved.txt", "s7c-victim.txt"));
    f = fopen("s7c-victim.txt", "r");
    char repl[16] = {0};
    fread(repl, 1, 15, f);
    fclose(f);
    printf("replaced [%s]\n", repl);
    errno = 0;
    int miss = rename("s7c-nothing.txt", "s7c-x.txt"); /* (separate statements: argument order is unspecified) */
    printf("missing %d %d\n", miss, errno == ENOENT);
    remove("s7c-victim.txt");
    printf("remove %d\n", remove(path));
    printf("gone %d\n", fopen(path, "r") == NULL);
}

static void times(void) {
    section("time");
    time_t t = 1700000000;
    struct tm *g = gmtime(&t);
    printf("%d-%02d-%02d %02d:%02d:%02d wday %d yday %d\n", g->tm_year + 1900, g->tm_mon + 1, g->tm_mday, g->tm_hour, g->tm_min, g->tm_sec, g->tm_wday, g->tm_yday);
    char b[128];
    size_t n = strftime(b, sizeof b, "%Y-%m-%d %H:%M:%S|%a %A|%b %B|%j|%U %W|%p %I|%y %C|%e|%D|%F|%T|%R", g);
    printf("%zu [%s]\n", n, b);
    n = strftime(b, 8, "%Y-%m-%d", g);
    printf("too small: %zu\n", n);
    struct tm m;
    memset(&m, 0, sizeof m);
    m.tm_year = 100;
    m.tm_mday = 1;
    m.tm_hour = 12;
    time_t u = timegm(&m);
    printf("timegm %lld wday %d\n", (long long)u, m.tm_wday);
    m.tm_mday = 32;
    m.tm_mon = 12;
    u = timegm(&m);
    printf("normalised %lld %d-%02d-%02d\n", (long long)u, m.tm_year + 1900, m.tm_mon + 1, m.tm_mday);
    printf("difftime %g\n", difftime(t, t - 86400));
    printf("%d %d\n", time(NULL) >= 0, clock() >= 0);
}

static volatile int got_signal;
static void on_signal(int sig) { got_signal = sig; }

static void misc(void) {
    section("signal and locale");
    printf("%s [%s]\n", setlocale(LC_ALL, "C"), localeconv()->decimal_point);
    signal(SIGINT, on_signal);
    raise(SIGINT);
    printf("handler saw %d\n", got_signal);
    signal(SIGTERM, SIG_IGN);
    printf("ignored raise %d\n", raise(SIGTERM));
}

/* T363, VID6: a thread's timer slack through `prctl`, the same lines on a Linux host (the oracle): no maximum (2 s is more than the 1 ms the OS capped it at, and
 * under the 2^31 ns an `int` return keeps), and 0 sets back the slack the thread was made with. An option that is not known is EINVAL. */
static void timer_slack(void) {
    section("timer slack");
#if !(defined(__linux__) || defined(__riscv))
    /* A host that is not Linux has no prctl (the oracle is a Linux host's: CI): the lines it prints */
    printf("set 1 s: 0\nget: 1000000000\nset 2 s: 0\nget: 2000000000\nset 0: 0\nback to what it was made with: 1\nunknown option: -1 errno 22\n");
    return;
#else
    long made_with = (long)prctl(PR_GET_TIMERSLACK);
    printf("set 1 s: %d\n", (int)prctl(PR_SET_TIMERSLACK, 1000000000UL));
    printf("get: %ld\n", (long)prctl(PR_GET_TIMERSLACK));
    printf("set 2 s: %d\n", (int)prctl(PR_SET_TIMERSLACK, 2000000000UL));
    printf("get: %ld\n", (long)prctl(PR_GET_TIMERSLACK));
    printf("set 0: %d\n", (int)prctl(PR_SET_TIMERSLACK, 0UL));
    printf("back to what it was made with: %d\n", (long)prctl(PR_GET_TIMERSLACK) == made_with);
    /* (the call and the read of errno are separate statements: the order a call's arguments are evaluated in is the compiler's, and gcc on the host read errno first) */
    errno = 0;
    int unknown = (int)prctl(0x7ffe);
    int unknown_errno = errno;
    printf("unknown option: %d errno %d\n", unknown, unknown_errno);
#endif
}

static pthread_mutex_t counter_lock = PTHREAD_MUTEX_INITIALIZER;
static long counter;
static pthread_cond_t not_empty = PTHREAD_COND_INITIALIZER;
static int queue[64], q_head, q_tail, q_closed;
static long consumed_sum;
static int consumed_count;
static pthread_once_t once = PTHREAD_ONCE_INIT;
static int once_runs;
static pthread_key_t key;
static volatile int detached_ran;

static void *count_up(void *arg) {
    for (int i = 0; i < 1000; i++) {
        pthread_mutex_lock(&counter_lock);
        counter++;
        pthread_mutex_unlock(&counter_lock);
    }
    return (void *)((long)arg * (long)arg);
}

static void *errno_thread(void *arg) {
    long id = (long)arg;
    errno = 100 + (int)id;
    for (int i = 0; i < 50; i++) sched_yield();
    return (void *)(long)(errno == 100 + (int)id);
}

static void *consumer(void *arg) {
    (void)arg;
    for (;;) {
        pthread_mutex_lock(&counter_lock);
        while (q_head == q_tail && !q_closed) pthread_cond_wait(&not_empty, &counter_lock);
        if (q_head == q_tail) {
            pthread_mutex_unlock(&counter_lock);
            return NULL;
        }
        consumed_sum += queue[q_head++ % 64];
        consumed_count++;
        pthread_mutex_unlock(&counter_lock);
    }
}

static void init_once(void) { once_runs++; }

static void *once_and_key(void *arg) {
    pthread_once(&once, init_once);
    pthread_setspecific(key, arg);
    for (int i = 0; i < 20; i++) sched_yield();
    return (void *)(long)(pthread_getspecific(key) == arg);
}

static void *set_flag(void *arg) {
    (void)arg;
    detached_ran = 1;
    return NULL;
}

static void *try_lock_thread(void *arg) {
    return (void *)(long)pthread_mutex_trylock((pthread_mutex_t *)arg);
}

/* T83 (7): a thread's handle is in its TCB before it runs. Each of these detaches itself at once (it holds its own pthread_t before its creator
   has returned from pthread_create), or joins the sibling created just before it, which may not have been joined by anyone yet */
static int self_detached;
static void *detach_self(void *arg) {
    (void)arg;
    int r = pthread_detach(pthread_self());
    pthread_mutex_lock(&counter_lock);
    self_detached += r == 0;
    pthread_mutex_unlock(&counter_lock);
    return NULL;
}

static void *join_sibling(void *arg) {
    pthread_t *prev = arg;
    void *ret = NULL;
    long got = 1;
    if (prev) got = pthread_join(*prev, &ret) == 0 ? (long)ret : 0;
    return (void *)got;
}

static long ms_between(const struct timespec *a, const struct timespec *b) {
    return (b->tv_sec - a->tv_sec) * 1000 + (b->tv_nsec - a->tv_nsec) / 1000000;
}

static void handoffs(void) {
    section("pthread hand-off");
    struct timespec t0, t1;
    clock_gettime(CLOCK_MONOTONIC, &t0);
    pthread_t d;
    int made = 0;
    for (int i = 0; i < 100; i++) made += pthread_create(&d, NULL, detach_self, NULL) == 0;
    for (int i = 0; i < 2000; i++) {
        pthread_mutex_lock(&counter_lock);
        int n = self_detached;
        pthread_mutex_unlock(&counter_lock);
        if (n == 100) break;
        struct timespec ts = {0, 5000000};
        nanosleep(&ts, NULL);
    }
    clock_gettime(CLOCK_MONOTONIC, &t1);
    printf("created %d, detached themselves %d, within 10 s %d\n", made, self_detached, ms_between(&t0, &t1) < 10000);
    /* a chain: each thread joins the one made before it; the last is joined here, and every link carried a 1 */
    static pthread_t chain[100];
    int ok = 1;
    clock_gettime(CLOCK_MONOTONIC, &t0);
    for (int i = 0; i < 100; i++) ok &= pthread_create(&chain[i], NULL, join_sibling, i ? &chain[i - 1] : NULL) == 0;
    void *ret = NULL;
    ok &= pthread_join(chain[99], &ret) == 0;
    clock_gettime(CLOCK_MONOTONIC, &t1);
    printf("a chain of 100 joins %d, the last carried %ld, within 10 s %d\n", ok, (long)ret, ms_between(&t0, &t1) < 10000);
}

/* T168 (5): CLOCK_MONOTONIC never steps back over 1000 reads, has a finer grain than a millisecond, and brackets a 5 ms sleep */
static void monotonic_clock(void) {
    section("clock_gettime");
    struct timespec prev, now;
    clock_gettime(CLOCK_MONOTONIC, &prev);
    int monotonic = 1, sub_ms = 0;
    for (int i = 0; i < 1000; i++) {
        clock_gettime(CLOCK_MONOTONIC, &now);
        if (now.tv_sec < prev.tv_sec || (now.tv_sec == prev.tv_sec && now.tv_nsec < prev.tv_nsec)) monotonic = 0;
        if (now.tv_nsec < 0 || now.tv_nsec >= 1000000000) monotonic = 0;
        if (now.tv_nsec % 1000000 != 0) sub_ms = 1;
        prev = now;
    }
    struct timespec before, after, five = {0, 5000000};
    clock_gettime(CLOCK_MONOTONIC, &before);
    nanosleep(&five, NULL);
    clock_gettime(CLOCK_MONOTONIC, &after);
    long long ns = (long long)(after.tv_sec - before.tv_sec) * 1000000000LL + (after.tv_nsec - before.tv_nsec);
    printf("monotonic %d, finer than a millisecond %d, a 5 ms sleep took at least 5 ms %d\n", monotonic, sub_ms, ns >= 5000000);
}

static int (*volatile deep_fn)(int);
static int deep_sum(int n) {
    char pad[1024];
    memset(pad, n & 0x7f, sizeof pad);
    __asm__ volatile("" : : "r"(pad) : "memory"); /* the buffer really lives on the stack */
    if (n == 0) return pad[5];
    return deep_fn(n - 1) + pad[n % 1024] % 3; /* not a tail call: the stack really grows */
}

static void threads(void) {
    section("pthreads");
    pthread_t t[4];
    void *ret;
    for (long i = 0; i < 4; i++) assert(pthread_create(&t[i], NULL, count_up, (void *)(i + 1)) == 0);
    long sum = 0;
    for (int i = 0; i < 4; i++) {
        pthread_join(t[i], &ret);
        sum += (long)ret;
    }
    printf("counter %ld returns %ld\n", counter, sum);

    errno = 7;
    for (long i = 0; i < 3; i++) assert(pthread_create(&t[i], NULL, errno_thread, (void *)i) == 0);
    long ok = 0;
    for (int i = 0; i < 3; i++) {
        pthread_join(t[i], &ret);
        ok += (long)ret;
    }
    printf("errno per thread %ld, main's errno %d\n", ok, errno);

    pthread_t c1, c2;
    pthread_create(&c1, NULL, consumer, NULL);
    pthread_create(&c2, NULL, consumer, NULL);
    for (int i = 1; i <= 300; i++) {
        pthread_mutex_lock(&counter_lock);
        while (q_tail - q_head >= 64) {
            pthread_mutex_unlock(&counter_lock);
            sched_yield();
            pthread_mutex_lock(&counter_lock);
        }
        queue[q_tail++ % 64] = i;
        pthread_cond_signal(&not_empty);
        pthread_mutex_unlock(&counter_lock);
    }
    pthread_mutex_lock(&counter_lock);
    q_closed = 1;
    pthread_cond_broadcast(&not_empty);
    pthread_mutex_unlock(&counter_lock);
    pthread_join(c1, NULL);
    pthread_join(c2, NULL);
    printf("consumed %d items, sum %ld\n", consumed_count, consumed_sum);

    pthread_key_create(&key, NULL);
    pthread_setspecific(key, (void *)99);
    long agree = 0;
    for (long i = 0; i < 4; i++) assert(pthread_create(&t[i], NULL, once_and_key, (void *)(i + 1)) == 0);
    for (int i = 0; i < 4; i++) {
        pthread_join(t[i], &ret);
        agree += (long)ret;
    }
    printf("once ran %d, keys agree %ld, main's key %ld\n", once_runs, agree, (long)pthread_getspecific(key));

    pthread_mutexattr_t attr;
    pthread_mutexattr_init(&attr);
    pthread_mutexattr_settype(&attr, PTHREAD_MUTEX_RECURSIVE);
    pthread_mutex_t rec;
    pthread_mutex_init(&rec, &attr);
    int a = pthread_mutex_lock(&rec), b = pthread_mutex_lock(&rec);
    pthread_t tt;
    pthread_create(&tt, NULL, try_lock_thread, &rec);
    pthread_join(tt, &ret);
    printf("recursive %d %d, other thread's trylock was EBUSY %d\n", a, b, (long)ret == EBUSY);
    pthread_mutex_unlock(&rec);
    pthread_mutex_unlock(&rec);
    pthread_create(&tt, NULL, try_lock_thread, &rec);
    pthread_join(tt, &ret);
    printf("after unlock: trylock %ld\n", (long)ret);
    pthread_mutex_unlock(&rec);

    pthread_attr_t da;
    pthread_attr_init(&da);
    pthread_attr_setdetachstate(&da, PTHREAD_CREATE_DETACHED);
    pthread_create(&tt, &da, set_flag, NULL);
    for (int i = 0; i < 200 && !detached_ran; i++) {
        struct timespec ts = {0, 5000000};
        nanosleep(&ts, NULL);
    }
    /* a timed wait that nobody signals ends with ETIMEDOUT, after the deadline */
    pthread_mutex_t tm = PTHREAD_MUTEX_INITIALIZER;
    pthread_cond_t tc = PTHREAD_COND_INITIALIZER;
    struct timespec before, deadline, after;
    clock_gettime(CLOCK_REALTIME, &before);
    deadline = before;
    deadline.tv_nsec += 30 * 1000000;
    if (deadline.tv_nsec >= 1000000000) {
        deadline.tv_sec++;
        deadline.tv_nsec -= 1000000000;
    }
    pthread_mutex_lock(&tm);
    int trc = pthread_cond_timedwait(&tc, &tm, &deadline);
    pthread_mutex_unlock(&tm);
    clock_gettime(CLOCK_REALTIME, &after);
    long waited_ms = (after.tv_sec - before.tv_sec) * 1000 + (after.tv_nsec - before.tv_nsec) / 1000000;
    printf("timedwait timed out %d, waited at least 30ms: %d\n", trc == ETIMEDOUT, waited_ms >= 29);
    printf("detached ran %d, self equal %d\n", detached_ran, pthread_equal(pthread_self(), pthread_self()));

    /* a recursion that needs more than the loader's 256 KiB stack */
    deep_fn = deep_sum;
    printf("deep %d\n", deep_sum(700)); /* about 700 KiB of stack */
}

static void tail(void) { printf("atexit handler\n"); }

static int sum(int count, ...) {
    va_list ap;
    va_start(ap, count);
    int s = 0;
    for (int i = 0; i < count; i++) s += va_arg(ap, int);
    va_end(ap);
    return s;
}

static void streams(void) {
    section("stdio");
    puts("puts line");
    putchar('c');
    putchar('\n');
    fputs("fputs text\n", stdout);
    fputc('f', stdout);
    fputc('\n', stdout);
    fwrite("fwrite\n", 1, 7, stdout);
    fprintf(stdout, "fprintf %d\n", 5);
    fflush(stdout);
    printf("va_arg %d\n", sum(4, 10, 20, 30, 40));
}

static int walked[16], nwalked;
static void visit(const void *node, VISIT v, int depth) {
    (void)depth;
    /* in-order on any binary search tree: the key at the middle visit of an inner node, and at a leaf */
    if (v == postorder || v == leaf) walked[nwalked++] = **(int *const *)node;
}

static void searching(void) {
    section("search.h and sys/uio.h");
    /* insque and remque */
    struct qe { struct qe *next, *prev; int v; } a = {0, 0, 1}, b = {0, 0, 2}, c = {0, 0, 3};
    insque(&a, NULL);
    insque(&b, &a);
    insque(&c, &b);
    for (struct qe *p = &a; p; p = p->next) printf("q%d ", p->v);
    remque(&b);
    for (struct qe *p = &a; p; p = p->next) printf("q%d ", p->v);
    printf("\n");
    /* lfind and lsearch */
    int arr[8] = {5, 3, 9};
    size_t n = 3;
    int key = 9;
    printf("lfind %d, ", lfind(&key, arr, &n, sizeof(int), cmp_int) == &arr[2]);
    key = 4;
    printf("lfind absent %d, ", lfind(&key, arr, &n, sizeof(int), cmp_int) == NULL);
    int *added = lsearch(&key, arr, &n, sizeof(int), cmp_int); /* (statements, not arguments: the order they are evaluated in is unspecified) */
    printf("lsearch adds %d (n=%zu), ", *added, n);
    int *again = lsearch(&key, arr, &n, sizeof(int), cmp_int);
    printf("again %d (n=%zu)\n", again == &arr[3], n);
    /* the hash table */
    printf("hcreate %d, ", hcreate(10) != 0);
    ENTRY e1 = {"alpha", (void *)1}, e2 = {"beta", (void *)2};
    int in1 = hsearch(e1, ENTER) != NULL;
    int in2 = hsearch(e2, ENTER) != NULL;
    printf("enter %d %d, ", in1, in2);
    ENTRY look = {"beta", NULL};
    ENTRY *f = hsearch(look, FIND);
    printf("find beta -> %ld, ", f ? (long)f->data : -1L);
    look.key = "gamma";
    printf("find gamma %d, ", hsearch(look, FIND) == NULL);
    ENTRY dup = {"alpha", (void *)9};
    f = hsearch(dup, ENTER);
    printf("enter an existing key keeps %ld\n", f ? (long)f->data : -1L);
    /* (no hdestroy: the BSD one frees the keys, glibc's does not, so the oracle cannot call it) */
    /* the tree, walked in order, and deletion */
    int keys[7] = {40, 20, 60, 10, 30, 50, 70};
    void *root = NULL;
    for (int i = 0; i < 7; i++) tsearch(&keys[i], &root, cmp_int);
    printf("tsearch of a present key does not add: %d, ", **(int **)tsearch(&keys[2], &root, cmp_int) == 60);
    nwalked = 0;
    twalk(root, visit);
    for (int i = 0; i < nwalked; i++) printf("%d ", walked[i]);
    int gone = 20;
    int deleted = tdelete(&gone, &root, cmp_int) != NULL;
    int deleted_again = tdelete(&gone, &root, cmp_int) == NULL;
    printf("| delete 20 %d, again %d, ", deleted, deleted_again);
    printf("find 20 %d, find 30 %d | ", tfind(&gone, &root, cmp_int) == NULL, tfind(&keys[4], &root, cmp_int) != NULL);
    nwalked = 0;
    twalk(root, visit);
    for (int i = 0; i < nwalked; i++) printf("%d ", walked[i]);
    printf("\n");
    /* readv and writev through a pipe */
    int p[2];
    if (pipe(p) == 0) {
        char x[] = "hello ", y[] = "scatter";
        struct iovec out[2] = {{x, 6}, {y, 7}};
        printf("writev %zd, ", writev(p[1], out, 2));
        char r1[4] = {0}, r2[16] = {0};
        struct iovec in[2] = {{r1, 3}, {r2, 15}};
        close(p[1]);
        printf("readv %zd: [%s][%s]\n", readv(p[0], in, 2), r1, r2);
        close(p[0]);
    }
}

/* the socket test exists only in the OS build (a strong reference pulls its object out of the archive); the host oracle
 * has no such function and never takes this branch */
#ifdef __riscv
int sockets_test(void);
#define RUN_SOCKETS(argc, argv) ((argc) > 1 && strcmp((argv)[1], "sockets") == 0)
int sockets_eintr_test(void);
#define RUN_SOCKETS_EINTR(argc, argv) ((argc) > 1 && strcmp((argv)[1], "sockets-eintr") == 0)
int mount_test(const char *mnt);
#define RUN_MOUNT(argc, argv) ((argc) > 2 && strcmp((argv)[1], "mount") == 0)
int signals_test(int argc, char **argv);
#define RUN_SIGNALS(argc, argv) ((argc) > 1 && strcmp((argv)[1], "signals") == 0)
int mmap_test(int argc, char **argv);
#define RUN_MMAP(argc, argv) ((argc) > 1 && strcmp((argv)[1], "mmap") == 0)
int pts_test(int argc, char **argv);
#define RUN_PTS(argc, argv) ((argc) > 1 && (strcmp((argv)[1], "pts") == 0 || (strcmp((argv)[1], "verify") == 0 && getenv("PTS_CASE"))))
int posix2_test(void);
#define RUN_POSIX2(argc, argv) ((argc) > 1 && strcmp((argv)[1], "posix2") == 0)
int execx_test(void);
#define RUN_EXECX(argc, argv) ((argc) > 1 && strcmp((argv)[1], "execx") == 0)
#define RUN_EXECX_CHILD(argc, argv) ((argc) > 1 && strcmp((argv)[1], "execx-child") == 0)
int edquot_test(void);
#define RUN_EDQUOT(argc, argv) ((argc) > 1 && strcmp((argv)[1], "edquot") == 0)
int bigwrite_test(void);
int bigwrite2_test(void);
int stdiojump_test(int reading);
#define RUN_STDIOJUMP(argc, argv) ((argc) > 2 && strcmp((argv)[1], "stdiojump") == 0)
#define RUN_BIGWRITE2(argc, argv) ((argc) > 1 && strcmp((argv)[1], "bigwrite2") == 0)
#define RUN_BIGWRITE(argc, argv) ((argc) > 1 && strcmp((argv)[1], "bigwrite") == 0)
int memlimit_test(void);
int mapfull_test(void);
#define RUN_MEMLIMIT(argc, argv) ((argc) > 1 && strcmp((argv)[1], "memlimit") == 0)
#define RUN_MAPFULL(argc, argv) ((argc) > 1 && strcmp((argv)[1], "mapfull") == 0)
int names_test(void);
#define RUN_NAMES(argc, argv) ((argc) > 1 && strcmp((argv)[1], "names") == 0)
int guard_test(int mapped);
#define RUN_GUARD(argc, argv) ((argc) > 1 && (strcmp((argv)[1], "guard") == 0 || strcmp((argv)[1], "guard2") == 0))
int trim_test(void);
#define RUN_TRIM(argc, argv) ((argc) > 1 && strcmp((argv)[1], "trim") == 0)
int fork_test(const char *which, const char *dir);
#define RUN_FORK(argc, argv) ((argc) > 2 && strcmp((argv)[1], "fork") == 0)
int spawnmany_test(int argc, char **argv);
#define RUN_SPAWNMANY(argc, argv) ((argc) > 1 && strcmp((argv)[1], "spawnmany") == 0)
int chaintmp_test(int argc, char **argv);
#define RUN_CHAINTMP(argc, argv) ((argc) > 1 && strcmp((argv)[1], "chaintmp") == 0)
int pshared_test(void);
#define RUN_PSHARED(argc, argv) ((argc) > 1 && strcmp((argv)[1], "pshared") == 0)
int malloc_test(void);
#define RUN_MALLOC(argc, argv) ((argc) > 1 && strcmp((argv)[1], "malloc") == 0)
int fdthreads_test(int argc, char **argv);
#define RUN_FDTHREADS(argc, argv) ((argc) > 1 && strcmp((argv)[1], "fdthreads") == 0)
int limits_test(int argc, char **argv);
#define RUN_LIMITS(argc, argv) ((argc) > 1 && strcmp((argv)[1], "limits") == 0)
int tls_test(int argc, char **argv);
#define RUN_TLS(argc, argv) ((argc) > 1 && strcmp((argv)[1], "tls") == 0)
int stdiolock_run(void);
#define RUN_STDIOLOCK(argc, argv) ((argc) > 1 && strcmp((argv)[1], "stdiolock") == 0)
int stdiocost_test(const char *what);
#define RUN_STDIOCOST(argc, argv) ((argc) > 2 && strcmp((argv)[1], "stdiocost") == 0)
int eintr_test(int argc, char **argv);
int sigrt_test(const char *what, const char *path);
#define RUN_SIGRT(argc, argv) ((argc) > 2 && strcmp((argv)[1], "sigrt") == 0)
int sigctx_test(const char *what);
#define RUN_SIGCTX(argc, argv) ((argc) > 2 && strcmp((argv)[1], "sigctx") == 0)
int sigasync_test(const char *what);
#define RUN_SIGASYNC(argc, argv) ((argc) > 2 && strcmp((argv)[1], "sigasync") == 0)
int timers_test(int argc, char **argv);
#define RUN_TIMERS(argc, argv) ((argc) > 2 && strcmp((argv)[1], "timers") == 0)
int cancel_test(void);
#define RUN_CANCEL(argc, argv) ((argc) > 1 && strcmp((argv)[1], "cancel") == 0)
int faults_test(const char *which, const char *arg);
#define RUN_FAULTS(argc, argv) ((argc) > 2 && strcmp((argv)[1], "faults") == 0)
int sigrestart_test(const char *which, const char *dir);
#define RUN_SIGRESTART(argc, argv) ((argc) > 2 && strcmp((argv)[1], "sigrestart") == 0)
#define RUN_EINTR(argc, argv) ((argc) > 1 && strcmp((argv)[1], "eintr") == 0)
int rwlock_test(void);
#define RUN_RWLOCK(argc, argv) ((argc) > 1 && strcmp((argv)[1], "rwlock") == 0)
int trace_test(void);
#define RUN_TRACE(argc, argv) ((argc) > 1 && strcmp((argv)[1], "trace") == 0)
int sched_test(int argc, char **argv);
#define RUN_SCHED(argc, argv) ((argc) > 2 && strcmp((argv)[1], "sched") == 0)
int files_test(const char *dir);
#define RUN_FILES(argc, argv) ((argc) > 1 && strcmp((argv)[1], "files") == 0)
int locks_test(const char *which, const char *dir);
#define RUN_LOCKS(argc, argv) ((argc) > 2 && strcmp((argv)[1], "locks") == 0)
int ttyeof_test(const char *which);
#define RUN_TTYEOF(argc, argv) ((argc) > 2 && strcmp((argv)[1], "ttyeof") == 0)
int stdstreams_test(void);
#define RUN_STDSTREAMS(argc, argv) ((argc) > 1 && strcmp((argv)[1], "stdstreams") == 0)
int onecall_test(const char *dir);
#define RUN_ONECALL(argc, argv) ((argc) > 2 && strcmp((argv)[1], "onecall") == 0)
int args_test(int argc, char **argv);
#define RUN_ARGS(argc, argv) ((argc) > 1 && strcmp((argv)[1], "args") == 0)
int children_test(int argc, char **argv);
#define RUN_CHILDREN(argc, argv) ((argc) > 1 && strcmp((argv)[1], "children") == 0)
int udp_test(int argc, char **argv);
#define RUN_UDP(argc, argv) ((argc) > 1 && strcmp((argv)[1], "udp") == 0)
int epoll_test(int argc, char **argv);
#define RUN_EPOLL(argc, argv) ((argc) > 1 && strcmp((argv)[1], "epoll") == 0)
int pollmany_test(int argc, char **argv);
#define RUN_POLLMANY(argc, argv) ((argc) > 1 && strcmp((argv)[1], "pollmany") == 0)
int fdkinds_test(int argc, char **argv);
#define RUN_FDKINDS(argc, argv) ((argc) > 1 && strcmp((argv)[1], "fdkinds") == 0)
int paths_test(int argc, char **argv);
#define RUN_PATHS(argc, argv) ((argc) > 1 && strcmp((argv)[1], "paths") == 0)
int cloexec_test(int argc, char **argv);
#define RUN_CLOEXEC(argc, argv) ((argc) > 1 && strcmp((argv)[1], "cloexec") == 0)
int inherit_test(int argc, char **argv);
#define RUN_INHERIT(argc, argv) ((argc) > 1 && strcmp((argv)[1], "inherit") == 0)
int shareflags_test(int argc, char **argv);
#define RUN_SHAREFLAGS(argc, argv) ((argc) > 1 && strcmp((argv)[1], "shareflags") == 0)
int prefork_test(int argc, char **argv);
#define RUN_PREFORK(argc, argv) ((argc) > 1 && strcmp((argv)[1], "prefork") == 0)
int pidfd_test(int argc, char **argv);
int groups_test(int argc, char **argv);
#define RUN_GROUPS(argc, argv) ((argc) > 1 && strcmp((argv)[1], "groups") == 0)
int exec_test(int argc, char **argv);
#define RUN_EXEC(argc, argv) ((argc) > 1 && strcmp((argv)[1], "exec") == 0)
#define RUN_PIDFD(argc, argv) ((argc) > 1 && strcmp((argv)[1], "pidfd") == 0)
int deadend_test(int argc, char **argv);
#define RUN_DEADEND(argc, argv) ((argc) > 1 && strcmp((argv)[1], "deadend") == 0)
int onetable_test(int argc, char **argv);
#define RUN_ONETABLE(argc, argv) ((argc) > 1 && strcmp((argv)[1], "onetable") == 0)
int redir_test(int argc, char **argv);
#define RUN_REDIR(argc, argv) ((argc) > 1 && strcmp((argv)[1], "redir") == 0)
int pids_test(int argc, char **argv);
#define RUN_PIDS(argc, argv) ((argc) > 1 && strcmp((argv)[1], "pids") == 0)
int memfd_test(int argc, char **argv);
#define RUN_MEMFD(argc, argv) ((argc) > 1 && strcmp((argv)[1], "memfd") == 0)
int msgs_test(int argc, char **argv);
#define RUN_MSGS(argc, argv) ((argc) > 1 && strcmp((argv)[1], "msgs") == 0)
int pipes_test(int argc, char **argv);
#define RUN_PIPES(argc, argv) ((argc) > 1 && strcmp((argv)[1], "pipes") == 0)
int unix_test(int argc, char **argv);
#define RUN_UNIX(argc, argv) ((argc) > 1 && strcmp((argv)[1], "unix") == 0)
int scm_test(int argc, char **argv);
#define RUN_SCM(argc, argv) ((argc) > 1 && strcmp((argv)[1], "scm") == 0)
int iobench_test(int argc, char **argv);
#define RUN_IOBENCH(argc, argv) ((argc) > 1 && strcmp((argv)[1], "iobench") == 0)
#else
static int sockets_test(void) { return 0; }
#define RUN_SOCKETS(argc, argv) 0
static int sockets_eintr_test(void) { return 0; }
#define RUN_SOCKETS_EINTR(argc, argv) 0
static int mount_test(const char *mnt) { (void)mnt; return 0; }
#define RUN_MOUNT(argc, argv) 0
static int signals_test(int argc, char **argv) { (void)argc; (void)argv; return 0; }
#define RUN_SIGNALS(argc, argv) 0
static int mmap_test(int argc, char **argv) { (void)argc; (void)argv; return 0; }
#define RUN_MMAP(argc, argv) 0
static int pts_test(int argc, char **argv) { (void)argc; (void)argv; return 0; }
#define RUN_PTS(argc, argv) 0
static int posix2_test(void) { return 0; }
#define RUN_POSIX2(argc, argv) 0
static int edquot_test(void) { return 0; }
#define RUN_EDQUOT(argc, argv) 0
static int bigwrite_test(void) { return 0; }
static int bigwrite2_test(void) { return 0; }
static int stdiojump_test(int reading) { (void)reading; return 99; }
#define RUN_STDIOJUMP(argc, argv) 0
#define RUN_BIGWRITE2(argc, argv) 0
#define RUN_BIGWRITE(argc, argv) 0
static int memlimit_test(void) { return 0; }
static int mapfull_test(void) { return 0; }
static int execx_test(void) { return 0; }
#define RUN_EXECX(argc, argv) 0
#define RUN_EXECX_CHILD(argc, argv) 0
#define RUN_MAPFULL(argc, argv) 0
#define RUN_MEMLIMIT(argc, argv) 0
static int names_test(void) { return 0; }
#define RUN_NAMES(argc, argv) 0
static int guard_test(int mapped) { (void)mapped; return 0; }
#define RUN_GUARD(argc, argv) 0
static int trim_test(void) { return 0; }
#define RUN_TRIM(argc, argv) 0
static int fork_test(const char *which, const char *dir) { (void)which; (void)dir; return 0; }
#define RUN_FORK(argc, argv) 0
static int spawnmany_test(int argc, char **argv) { (void)argc; (void)argv; return 0; }
#define RUN_SPAWNMANY(argc, argv) 0
static int chaintmp_test(int argc, char **argv) { (void)argc; (void)argv; return 0; }
#define RUN_CHAINTMP(argc, argv) 0
static int pshared_test(void) { return 0; }
#define RUN_PSHARED(argc, argv) 0
static int malloc_test(void) { return 0; }
static int fdthreads_test(int argc, char **argv) { (void)argc; (void)argv; return 0; }
#define RUN_FDTHREADS(argc, argv) 0
#define RUN_MALLOC(argc, argv) 0
static int limits_test(int argc, char **argv) { (void)argc; (void)argv; return 0; }
#define RUN_LIMITS(argc, argv) 0
static int sigrestart_test(const char *which, const char *dir) { (void)which; (void)dir; return 0; }
#define RUN_SIGRESTART(argc, argv) 0
static int eintr_test(int argc, char **argv) { (void)argc; (void)argv; return 0; }
static int faults_test(const char *which, const char *arg) { (void)which; (void)arg; return 0; }
#define RUN_FAULTS(argc, argv) 0
static int sigctx_test(const char *what) { (void)what; return 0; }
#define RUN_SIGCTX(argc, argv) 0
static int sigasync_test(const char *what) { (void)what; return 0; }
static int stdiolock_run(void) { return 0; }
#define RUN_STDIOLOCK(argc, argv) 0
static int sigrt_test(const char *what, const char *path) { (void)what; (void)path; return 0; }
#define RUN_SIGRT(argc, argv) 0
#define RUN_SIGASYNC(argc, argv) 0
static int timers_test(int argc, char **argv) { (void)argc; (void)argv; return 0; }
#define RUN_TIMERS(argc, argv) 0
static int cancel_test(void) { return 0; }
#define RUN_CANCEL(argc, argv) 0
#define RUN_EINTR(argc, argv) 0
static int rwlock_test(void) { return 0; }
#define RUN_RWLOCK(argc, argv) 0
static int sched_test(int argc, char **argv) { (void)argc; (void)argv; return 0; }
#define RUN_SCHED(argc, argv) 0
static int trace_test(void) { return 0; }
#define RUN_TRACE(argc, argv) 0
static int tls_test(int argc, char **argv) { (void)argc; (void)argv; return 0; }
#define RUN_TLS(argc, argv) 0
static int stdiocost_test(const char *what) { (void)what; return 0; }
#define RUN_STDIOCOST(argc, argv) 0
static int files_test(const char *dir) { (void)dir; return 0; }
#define RUN_FILES(argc, argv) 0
static int locks_test(const char *which, const char *dir) { (void)which; (void)dir; return 0; }
#define RUN_LOCKS(argc, argv) 0
static int ttyeof_test(const char *which) { (void)which; return 0; }
#define RUN_TTYEOF(argc, argv) 0
static int stdstreams_test(void) { return 0; }
#define RUN_STDSTREAMS(argc, argv) 0
static int onecall_test(const char *dir) { (void)dir; return 0; }
#define RUN_ONECALL(argc, argv) 0
static int args_test(int argc, char **argv) { (void)argc; (void)argv; return 0; }
#define RUN_ARGS(argc, argv) 0
static int children_test(int argc, char **argv) { (void)argc; (void)argv; return 0; }
#define RUN_CHILDREN(argc, argv) 0
static int udp_test(int argc, char **argv) { (void)argc; (void)argv; return 0; }
#define RUN_UDP(argc, argv) 0
static int epoll_test(int argc, char **argv) { (void)argc; (void)argv; return 0; }
#define RUN_EPOLL(argc, argv) 0
static int pollmany_test(int argc, char **argv) { (void)argc; (void)argv; return 0; }
#define RUN_POLLMANY(argc, argv) 0
static int fdkinds_test(int argc, char **argv) { (void)argc; (void)argv; return 0; }
#define RUN_FDKINDS(argc, argv) 0
static int paths_test(int argc, char **argv) { (void)argc; (void)argv; return 0; }
static int cloexec_test(int argc, char **argv) { (void)argc; (void)argv; return 0; }
#define RUN_CLOEXEC(argc, argv) 0
static int inherit_test(int argc, char **argv) { (void)argc; (void)argv; return 0; }
#define RUN_INHERIT(argc, argv) 0
static int shareflags_test(int argc, char **argv) { (void)argc; (void)argv; return 0; }
#define RUN_SHAREFLAGS(argc, argv) 0
static int prefork_test(int argc, char **argv) { (void)argc; (void)argv; return 0; }
#define RUN_PREFORK(argc, argv) 0
static int pidfd_test(int argc, char **argv) { (void)argc; (void)argv; return 0; }
#define RUN_PIDFD(argc, argv) 0
static int groups_test(int argc, char **argv) { (void)argc; (void)argv; return 0; }
#define RUN_GROUPS(argc, argv) 0
static int exec_test(int argc, char **argv) { (void)argc; (void)argv; return 0; }
#define RUN_EXEC(argc, argv) 0
static int pids_test(int argc, char **argv) { (void)argc; (void)argv; return 0; }
#define RUN_PIDS(argc, argv) 0
static int memfd_test(int argc, char **argv) { (void)argc; (void)argv; return 0; }
#define RUN_MEMFD(argc, argv) 0
static int msgs_test(int argc, char **argv) { (void)argc; (void)argv; return 0; }
#define RUN_MSGS(argc, argv) 0
static int pipes_test(int argc, char **argv) { (void)argc; (void)argv; return 0; }
#define RUN_PIPES(argc, argv) 0
static int unix_test(int argc, char **argv) { (void)argc; (void)argv; return 0; }
#define RUN_UNIX(argc, argv) 0
static int scm_test(int argc, char **argv) { (void)argc; (void)argv; return 0; }
#define RUN_SCM(argc, argv) 0
static int iobench_test(int argc, char **argv) { (void)argc; (void)argv; return 0; }
#define RUN_IOBENCH(argc, argv) 0
#define RUN_PATHS(argc, argv) 0
static int deadend_test(int argc, char **argv) { (void)argc; (void)argv; return 0; }
#define RUN_DEADEND(argc, argv) 0
static int redir_test(int argc, char **argv) { (void)argc; (void)argv; return 0; }
#define RUN_REDIR(argc, argv) 0
static int onetable_test(int argc, char **argv) { (void)argc; (void)argv; return 0; }
#define RUN_ONETABLE(argc, argv) 0
#endif

/* PL3: the user build is RVA23U64, so a vector loop and `cbo.zero` run here when the compiler was told so (`__riscv_vector`,
 * `__riscv_zicboz`); the host build does the same work in plain C and prints the same lines. */
static void rva23(void) {
    static unsigned a[100], b[100], c[100];
    for (unsigned i = 0; i < 100; i++) { a[i] = i; b[i] = 3 * i; c[i] = 0; }
#ifdef __riscv_vector
    {
        unsigned *pa = a, *pb = b, *pc = c;
        long n = 100, vl, t;
        __asm__ volatile(
            "1: vsetvli %[vl], %[n], e32, m1, ta, ma\n"
            "vle32.v v0, (%[a])\n"
            "vle32.v v1, (%[b])\n"
            "vadd.vv v2, v0, v1\n"
            "vse32.v v2, (%[c])\n"
            "slli %[t], %[vl], 2\n"
            "add %[a], %[a], %[t]\n"
            "add %[b], %[b], %[t]\n"
            "add %[c], %[c], %[t]\n"
            "sub %[n], %[n], %[vl]\n"
            "bnez %[n], 1b\n"
            : [a] "+r"(pa), [b] "+r"(pb), [c] "+r"(pc), [n] "+r"(n), [vl] "=&r"(vl), [t] "=&r"(t)
            :
            : "v0", "v1", "v2", "memory");
    }
#else
    for (unsigned i = 0; i < 100; i++) c[i] = a[i] + b[i];
#endif
    unsigned sum = 0;
    for (unsigned i = 0; i < 100; i++) sum += c[i];
    printf("vector loop: sum %u\n", sum);
    static unsigned char page[4096] __attribute__((aligned(4096)));
    memset(page, 0xff, sizeof page);
#ifdef __riscv
    /* `cbo.zero 0(rs1)` as its raw encoding (MISC-MEM, funct3 2, imm 4), whatever the compiler was told: no compiler macro decides whether it runs,
     * and `scripts/check_vector_codegen.py` requires it in the archive (T188 item 4). */
    __asm__ volatile(".insn i 0x0f, 2, x0, %0, 4" : : "r"(page) : "memory");
#else
    memset(page, 0, 64);
#endif
    int zeros = 0, ones = 0;
    for (int i = 0; i < 64; i++) zeros += page[i] == 0;
    for (int i = 256; i < 4096; i++) ones += page[i] == 0xff;
    printf("cbo.zero: block zeroed %d, rest kept %d\n", zeros == 64, ones == 4096 - 256);
}

int main(int argc, char **argv) {
    if (RUN_SOCKETS(argc, argv)) return sockets_test();
    if (RUN_SOCKETS_EINTR(argc, argv)) return sockets_eintr_test();
    if (RUN_MOUNT(argc, argv)) return mount_test(argv[2]);
    if (RUN_SIGNALS(argc, argv)) return signals_test(argc, argv);
    if (RUN_MMAP(argc, argv)) return mmap_test(argc, argv);
    if (RUN_PTS(argc, argv)) return pts_test(argc, argv);
    if (RUN_POSIX2(argc, argv)) return posix2_test();
    if (RUN_EDQUOT(argc, argv)) return edquot_test();
    if (RUN_BIGWRITE(argc, argv)) return bigwrite_test();
    if (RUN_BIGWRITE2(argc, argv)) return bigwrite2_test();
    if (RUN_STDIOJUMP(argc, argv)) return stdiojump_test(!strcmp(argv[2], "read"));
    if (RUN_STDSTREAMS(argc, argv)) return stdstreams_test();
    if (RUN_TTYEOF(argc, argv)) return ttyeof_test(argv[2]);
    if (RUN_EXECX(argc, argv)) return execx_test();
    if (RUN_EXECX_CHILD(argc, argv)) return 7;
    if (RUN_MEMLIMIT(argc, argv)) return memlimit_test();
    if (RUN_MAPFULL(argc, argv)) return mapfull_test();
    if (RUN_NAMES(argc, argv)) return names_test();
    if (RUN_GUARD(argc, argv)) return guard_test(strcmp(argv[1], "guard2") == 0);
    if (RUN_TRIM(argc, argv)) return trim_test();
    if (RUN_DEADEND(argc, argv)) return deadend_test(argc, argv);
    if (RUN_REDIR(argc, argv)) return redir_test(argc, argv);
    if (RUN_ONETABLE(argc, argv)) return onetable_test(argc, argv);
    if (RUN_FORK(argc, argv)) return fork_test(argv[2], argc > 3 ? argv[3] : ".");
    if (RUN_SPAWNMANY(argc, argv)) return spawnmany_test(argc, argv);
    if (RUN_CHAINTMP(argc, argv)) return chaintmp_test(argc, argv);
    if (RUN_PSHARED(argc, argv)) return pshared_test();
    if (RUN_MALLOC(argc, argv)) return malloc_test();
    if (RUN_FDTHREADS(argc, argv)) return fdthreads_test(argc, argv);
    if (RUN_LIMITS(argc, argv)) return limits_test(argc, argv);
    if (RUN_TLS(argc, argv)) return tls_test(argc, argv);
    if (RUN_STDIOCOST(argc, argv)) return stdiocost_test(argv[2]);
    if (RUN_STDIOLOCK(argc, argv)) return stdiolock_run();
    if (RUN_FAULTS(argc, argv)) return faults_test(argv[2], argc > 3 ? argv[3] : "/tmp");
    if (RUN_SIGRESTART(argc, argv)) return sigrestart_test(argv[2], argc > 3 ? argv[3] : "/tmp");
    if (RUN_EINTR(argc, argv)) return eintr_test(argc, argv);
    if (RUN_SIGCTX(argc, argv)) return sigctx_test(argv[2]);
    if (RUN_SIGASYNC(argc, argv)) return sigasync_test(argv[2]);
    if (RUN_SIGRT(argc, argv)) return sigrt_test(argv[2], "/bin/ctest");
    if (RUN_CANCEL(argc, argv)) return cancel_test();
    if (RUN_TIMERS(argc, argv)) return timers_test(argc, argv);
    if (RUN_RWLOCK(argc, argv)) return rwlock_test();
    if (RUN_SCHED(argc, argv)) return sched_test(argc, argv);
    if (RUN_TRACE(argc, argv)) return trace_test();
    if (RUN_FILES(argc, argv)) return files_test(argc > 2 ? argv[2] : "/tmp");
    if (RUN_LOCKS(argc, argv)) return locks_test(argv[2], argc > 3 ? argv[3] : "/tmp");
    if (RUN_ONECALL(argc, argv)) return onecall_test(argv[2]);
    if (RUN_ARGS(argc, argv)) return args_test(argc, argv);
    if (RUN_CHILDREN(argc, argv)) return children_test(argc, argv);
    if (RUN_UDP(argc, argv)) return udp_test(argc, argv);
    if (RUN_EPOLL(argc, argv)) return epoll_test(argc, argv);
    if (RUN_POLLMANY(argc, argv)) return pollmany_test(argc, argv);
    if (RUN_FDKINDS(argc, argv)) return fdkinds_test(argc, argv);
    if (RUN_CLOEXEC(argc, argv)) return cloexec_test(argc, argv);
    if (RUN_INHERIT(argc, argv)) return inherit_test(argc, argv);
    if (RUN_SHAREFLAGS(argc, argv)) return shareflags_test(argc, argv);
    if (RUN_PREFORK(argc, argv)) return prefork_test(argc, argv);
    if (RUN_PIDFD(argc, argv)) return pidfd_test(argc, argv);
    if (RUN_GROUPS(argc, argv)) return groups_test(argc, argv);
    if (RUN_EXEC(argc, argv)) return exec_test(argc, argv);
    if (RUN_PIDS(argc, argv)) return pids_test(argc, argv);
    if (RUN_MEMFD(argc, argv)) return memfd_test(argc, argv);
    if (RUN_MSGS(argc, argv)) return msgs_test(argc, argv);
    if (RUN_PIPES(argc, argv)) return pipes_test(argc, argv);
    if (RUN_UNIX(argc, argv)) return unix_test(argc, argv);
    if (RUN_SCM(argc, argv)) return scm_test(argc, argv);
    if (RUN_IOBENCH(argc, argv)) return iobench_test(argc, argv);
    /* (the suite serves a program's start with this program again: `popen` and `system` start `busybox hush -c CMD`, which here is `true`) */
    if (argc > 0 && strcmp(argv[0], "busybox") == 0) return 0;
    if (RUN_PATHS(argc, argv)) return paths_test(argc, argv);
    atexit(tail);
    printf("argc %d\n", argc);
    formats();
    strings();
    ctype_table();
    stdlib_things();
    memory();
    math_things();
    jumps();
    streams();
    files();
    times();
    misc();
    timer_slack();
    rva23();
    searching();
    threads();
    handoffs();
    monotonic_clock();
    printf("done\n");
    return 0;
}
