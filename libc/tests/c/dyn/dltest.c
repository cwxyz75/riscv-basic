/* `dltest` (DL7): what the suite's `dlopen` tests need, one mode a test (`argv[1]`). A dynamic program with no library of its own beside `libos.so`:
 * everything else it loads through its loader service. `__os_test_*` are test hooks of `libos.so`. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

int __os_test_dl_modules(void);

typedef int (*fn0)(void);
typedef int (*fn1)(int);

/* the failure that `dlerror` keeps, which is then gone */
static void said(const char *what) {
    const char *e = dlerror();
    printf("%s: %s\n", what, e ? e : "(no error)");
    if (dlerror()) printf("%s: kept\n", what);
}

#define NEED(x)                                     \
    do {                                            \
        if (!(x)) {                                 \
            printf("line %d: %s\n", __LINE__, dlerror()); \
            return 1;                               \
        }                                           \
    } while (0)

int shown = 9; /* (`dlsym` of the program's own) */

static int basic(void) {
    void *h = dlopen("libplug.so", RTLD_NOW);
    NEED(h);
    fn1 add = (fn1)dlsym(h, "plug_add");
    int *value = dlsym(h, "plug_value");
    NEED(add && value);
    printf("add: %d, value: %d\n", add(1), *value);
    *value = 7;
    printf("add after a write: %d\n", add(1));
    fn0 dep = (fn0)dlsym(h, "dep_only");
    fn0 who = (fn0)dlsym(h, "who");
    NEED(dep && who);
    printf("of what it needs: %d, who: %d\n", dep(), who());
    printf("local: %d\n", dlsym(RTLD_DEFAULT, "plug_add") == NULL);
    said("local");
    printf("missing: %d\n", dlsym(h, "plug_nothing") == NULL);
    said("missing");
    printf("version: %d\n", dlvsym(h, "plug_add", "NONE_1") == NULL);
    said("version");
    printf("library's: %d %d\n", dlsym(h, "printf") == (void *)printf, dlvsym(RTLD_DEFAULT, "printf", "LIBOS_1") == (void *)printf);
    printf("again: %d\n", dlopen("libplug.so", RTLD_LAZY) == h);

    void *self = dlopen(NULL, RTLD_NOW);
    NEED(self);
    int *mine = dlsym(self, "shown");
    printf("self: %d\n", mine == &shown);

    Dl_info info;
    NEED(dladdr((char *)add + 2, &info));
    printf("dladdr: %s %s %d\n", info.dli_fname, info.dli_sname, info.dli_saddr == (void *)add);
    NEED(dladdr(value, &info));
    printf("dladdr: %s %s\n", info.dli_fname, info.dli_sname);
    NEED(dladdr((void *)basic, &info));
    printf("dladdr: %s\n", info.dli_fname);
    printf("dladdr of no module: %d\n", dladdr(&info, &info));

    /* the RELRO of a module loaded late cannot be written */
    int **word = dlsym(h, "plug_ro");
    NEED(word && *word == value);
    fflush(stdout);
    pid_t child = fork();
    if (child == 0) {
        *(int *volatile *)word = 0;
        _exit(0);
    }
    int status = 0;
    NEED(child > 0 && waitpid(child, &status, 0) == child);
    printf("relro: %s\n", WIFSIGNALED(status) && WTERMSIG(status) == SIGSEGV ? "SIGSEGV" : "written");

    /* its thread-local, by the module's own code and by `dlsym` */
    fn0 bump = (fn0)dlsym(h, "plug_bump");
    NEED(bump);
    int first = bump();
    int *tls = dlsym(h, "plug_tls");
    NEED(tls);
    printf("tls: %d %d\n", first, *tls);
    return 0;
}

static int closes(void) {
    void *h = dlopen("libplug.so", RTLD_NOW);
    NEED(h && dlopen("libplug.so", RTLD_NOW) == h);
    fn1 add = (fn1)dlsym(h, "plug_add");
    NEED(add);
    int modules = __os_test_dl_modules();
    printf("close: %d %d\n", dlclose(h), dlclose(h));
    printf("close once more: %d\n", dlclose(h) != 0);
    said("close once more");
    printf("still: %d, modules: %d\n", add(1), __os_test_dl_modules() - modules);
    printf("noload: %d\n", dlopen("libplug.so", RTLD_NOW | RTLD_NOLOAD) == h);
    printf("no handle: %d\n", dlclose((void *)1000) != 0);
    said("no handle");
    printf("done\n");
    return 0;
}

static pthread_barrier_t before_load, after_load;
static fn0 bump_of;

static void *early(void *arg) {
    (void)arg;
    pthread_barrier_wait(&before_load);
    pthread_barrier_wait(&after_load);
    int first = bump_of();
    return (void *)(long)(first * 1000 + bump_of());
}

static void *late(void *arg) {
    (void)arg;
    int first = bump_of();
    return (void *)(long)(first * 1000 + bump_of());
}

static int tls(void) {
    pthread_t t[4];
    NEED(pthread_barrier_init(&before_load, NULL, 3) == 0 && pthread_barrier_init(&after_load, NULL, 3) == 0);
    for (int i = 0; i < 2; i++) NEED(pthread_create(&t[i], NULL, early, NULL) == 0);
    pthread_barrier_wait(&before_load);
    void *h = dlopen("libplug.so", RTLD_NOW);
    NEED(h);
    bump_of = (fn0)dlsym(h, "plug_bump");
    NEED(bump_of);
    printf("main: %d\n", bump_of());
    pthread_barrier_wait(&after_load);
    for (int i = 2; i < 4; i++) NEED(pthread_create(&t[i], NULL, late, NULL) == 0);
    for (int i = 0; i < 4; i++) {
        void *r;
        NEED(pthread_join(t[i], &r) == 0);
        printf("thread %s %d: %ld then %ld\n", i < 2 ? "before" : "after", i % 2, (long)r / 1000, (long)r % 1000);
    }
    printf("main: %d\n", bump_of());
    return 0;
}

static int missing(void) {
    int modules = __os_test_dl_modules();
    printf("missing dependency: %d\n", dlopen("libmiss.so", RTLD_NOW) == NULL);
    said("missing dependency");
    printf("missing: %d\n", dlopen("libnone.so", RTLD_NOW) == NULL);
    said("missing");
    printf("missing file: %d\n", dlopen("/no/such.so", RTLD_NOW) == NULL);
    dlerror();
    printf("noload: %d, modules: %d\n", dlopen("libmiss.so", RTLD_NOW | RTLD_NOLOAD) == NULL, __os_test_dl_modules() - modules);
    dlerror();
    NEED(dlopen("libplug.so", RTLD_NOW));
    printf("after: loaded\n");
    return 0;
}

static int nomem(void) {
    int modules = __os_test_dl_modules();
    void *h = dlopen("libbigtls.so", RTLD_NOW | RTLD_GLOBAL);
    printf("refused: %d\n", h == NULL);
    said("refused");
    printf("modules: %d, symbol: %d\n", __os_test_dl_modules() - modules, dlsym(RTLD_DEFAULT, "big_at") == NULL);
    dlerror();
    /* (the process goes on, and loads what it can pay for) */
    NEED(dlopen("libplug.so", RTLD_NOW));
    printf("after: loaded\n");
    return 0;
}

static int global(void) {
    void *plug = dlopen("libplug.so", RTLD_NOW);
    NEED(plug);
    printf("local: %d\n", dlsym(RTLD_DEFAULT, "who") == NULL);
    dlerror();
    void *glob = dlopen("libglob.so", RTLD_NOW | RTLD_GLOBAL);
    NEED(glob);
    fn0 next = (fn0)dlsym(glob, "next_who");
    fn0 who = (fn0)dlsym(RTLD_DEFAULT, "who");
    NEED(next && who);
    printf("default: %d, next: %d\n", who(), next());
    NEED(dlopen("libplug.so", RTLD_NOW | RTLD_NOLOAD | RTLD_GLOBAL) == plug);
    who = (fn0)dlsym(RTLD_DEFAULT, "who");
    printf("default: %d, next: %d\n", who(), next());
    printf("handle: %d\n", ((fn0)dlsym(plug, "who"))());
    return 0;
}

static volatile sig_atomic_t hits;
static void hit(int sig) {
    (void)sig;
    hits++;
}

static pthread_t loader_thread;
static int loaded_all; /* (atomic) */

static void *pester(void *arg) {
    (void)arg;
    while (!__atomic_load_n(&loaded_all, __ATOMIC_ACQUIRE)) {
        pthread_kill(loader_thread, SIGUSR1);
        usleep(50);
    }
    return NULL;
}

/* signals that keep arriving while the library's pages are waited for (the test serves them slowly) */
static int signalled(void) {
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = hit;
    sa.sa_flags = SA_RESTART;
    NEED(sigaction(SIGUSR1, &sa, NULL) == 0);
    loader_thread = pthread_self();
    pthread_t t;
    NEED(pthread_create(&t, NULL, pester, NULL) == 0);
    while (!hits) usleep(100);
    void *h = dlopen("libslow.so", RTLD_NOW);
    __atomic_store_n(&loaded_all, 1, __ATOMIC_RELEASE);
    NEED(pthread_join(t, NULL) == 0);
    NEED(h);
    printf("loaded under signals\n");
    return 0;
}

int main(int argc, char **argv) {
    const char *mode = argc > 1 ? argv[1] : "";
    if (strcmp(mode, "basic") == 0) return basic();
    if (strcmp(mode, "close") == 0) return closes();
    if (strcmp(mode, "tls") == 0) return tls();
    if (strcmp(mode, "missing") == 0) return missing();
    if (strcmp(mode, "nomem") == 0) return nomem();
    if (strcmp(mode, "global") == 0) return global();
    if (strcmp(mode, "signals") == 0) return signalled();
    return 2;
}
