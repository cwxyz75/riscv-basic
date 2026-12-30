/* LSC5: a process with many children. 200 `posix_spawn` children (this program again), of which 50 end one at a time in a known
 * order with 1000 blocking pipe reads in between, each waited for in turn; `WNOHANG`; `SIGCHLD` caught and ignored; waiting
 * threads beside reading ones; a child with children; stop and continue. The same program is built and run on the host, whose
 * transcript (`children.expected`) is what the OS must print. (`posix_spawn` and not `fork` for the 200: every `fork` whose child
 * still runs adds a link to the parent's copy-on-write chain, which the kernel holds to 64, INVARIANTS COW3.)
 *
 * On the OS it also counts the system calls of one blocking pipe read (the C library's own counter): the same number with 200
 * live children as with none, 7 (measured). (The read blocks for certain: nothing is ever written to its pipe, and `alarm` ends
 * it, so the count holds the whole path: the read, the signal check before it, the bind, the sleep, the look after it and the
 * unbind, and the alarm's handler's end.) */
#include <poll.h>
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <spawn.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>

#define CHILDREN 200
#define EXITERS 50
#define READS_PER_EXIT 20
/* a blocked read of a pipe: the try, the signals, the binding, the wait, the unbinding, the signals, and (DSC3) one `object_signals` of the description's event for its
 * flags, since the fork made the pipe's description shared: a read that finds bytes still makes one call */
#define BLOCKED_READ_CALLS 8

extern char **environ;

#ifdef STANDALONE
#define HEARD_TRIES 100000
#define VFORK fork /* (a real `vfork` child may only `exec`: the host's answers are a `fork` child's) */
static unsigned long __os_syscall_count(void) { return 0; }
#else
#define VFORK vfork
#define HEARD_TRIES 0x7fffffff
unsigned long __os_syscall_count(void);
#endif

static volatile sig_atomic_t alarms, chlds;
static void on_alarm(int s) { (void)s; alarms++; }
static void on_chld(int s) { (void)s; chlds++; }

static int catch(int sig, void (*f)(int)) {
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = f;
    sigemptyset(&sa.sa_mask);
    return sigaction(sig, &sa, NULL);
}

/* one read that blocks until SIGALRM's handler ends it: the system calls it made */
static unsigned long one_blocked_read(int fd);

/* The comparisons of counts allow two calls: a signal check looks at the process's port only once a wait has made one (before the read and
 * after it), and a read that sleeps on its pipe alone makes none. A cost per child would be hundreds.
 *
 * The least of three: a signal that reaches a thread after the call it was for has seen it wakes the next sleep once more, which adds calls
 * and says nothing of the number of children. */
static unsigned long blocked_read(int fd) {
    unsigned long least = one_blocked_read(fd);
    for (int i = 0; i < 2; i++) {
        unsigned long n = one_blocked_read(fd);
        if (n < least) least = n;
    }
    return least;
}

static unsigned long one_blocked_read(int fd) {
    char c;
    alarm(1);
    unsigned long before = __os_syscall_count();
    ssize_t r = read(fd, &c, 1);
    unsigned long n = __os_syscall_count() - before;
    if (!(r == -1 && errno == EINTR)) printf("DEBUG the read was not interrupted: %d %d\n", (int)r, errno);
    return n;
}

static int req[2], rep[2], stay[2];

/* a blocking pipe read: the reply of the child that echoes */
static int echo(char c) {
    char got = 0;
    return write(req[1], &c, 1) == 1 && read(rep[0], &got, 1) == 1 && got == c;
}

/* a pipe whose ends a program started does not keep (but for those it is given as its standard streams) */
static int mkpipe(int p[2]) {
    if (pipe(p)) return -1;
    fcntl(p[0], F_SETFD, FD_CLOEXEC);
    fcntl(p[1], F_SETFD, FD_CLOEXEC);
    return 0;
}

/* this program again as `children <mode> <code>`, its standard input `in` and, when not negative, its output `out` (put in
 * place of ours around the start: the library's file actions only move the standard streams) */
static pid_t spawn_child(const char *self, const char *mode, int code, int in, int out) {
    char num[16];
    snprintf(num, sizeof num, "%d", code);
    char *av[] = {(char *)self, "children", (char *)mode, num, NULL};
    fflush(stdout);
    int was_in = dup(0), was_out = dup(1); /* (we may have no standard input at all) */
    if (dup2(in, 0) != 0 || (out >= 0 && dup2(out, 1) != 1)) return -1;
    /* (a pipe's end that landed on 0 or 1 -- a program with no standard input has them -- is close-on-exec, and `dup2` onto the same number leaves the bit
     * as it was, as Linux does: the child is given the stream only with the bit clear) */
    fcntl(0, F_SETFD, 0);
    if (out >= 0) fcntl(1, F_SETFD, 0);
    pid_t p = -1;
    int r = posix_spawn(&p, self, NULL, NULL, av, environ);
    if (was_in >= 0) {
        dup2(was_in, 0);
        close(was_in);
    } else {
        close(0);
    }
    dup2(was_out, 1);
    close(was_out);
    errno = r;
    return r ? -1 : p;
}

/* what the program does as one of the 200: `echo` sends back what it reads until the end; `exit` ends with `code` once it has read
 * a byte; `stay` ends with `code` at the end of its input */
static int child_main(const char *mode, int code) {
    char c;
    if (strcmp(mode, "echo") == 0) {
        while (read(0, &c, 1) == 1) {
            if (write(1, &c, 1) != 1) return 125;
        }
        return 0;
    }
    int r = (int)read(0, &c, 1);
    return r == (strcmp(mode, "exit") == 0 ? 1 : 0) ? code : 124;
}

/* a `fork` child that ends with `code` once a byte is written to `go` */
static pid_t waiting_child(int go[2], int code) {
    if (mkpipe(go) != 0) return -1;
    pid_t p = fork();
    if (p == 0) {
        close(req[1]);
        close(stay[1]);
        char c;
        _exit(read(go[0], &c, 1) == 1 ? code : 126);
    }
    return p;
}

static int exited_with(int st, int code) { return WIFEXITED(st) && WEXITSTATUS(st) == code; }

/* (on the OS only, run by the suite) two children with one pid, which the suite's server gives to every `exitsame` child */
static int same_pid(const char *self) {
    int go1[2], go2[2], st = 0;
    sigset_t block, pend;
    sigemptyset(&block);
    sigaddset(&block, SIGCHLD);
    sigprocmask(SIG_BLOCK, &block, NULL);
    if (mkpipe(go1) || mkpipe(go2)) return 1;
    pid_t a = spawn_child(self, "exitsame", 5, go1[0], -1), b = spawn_child(self, "exitsame", 6, go2[0], -1);
    printf("two children with one pid: %d\n", a > 0 && a == b);
    if (write(go1[1], "g", 1) != 1) return 1;
    do {
        sched_yield();
        sigpending(&pend);
    } while (!sigismember(&pend, SIGCHLD)); /* (the first one's end is recorded) */
    printf("kill goes to the one still running: %d\n", kill(a, SIGKILL) == 0);
    close(go2[1]); /* (had the kill missed it, it now ends by itself) */
    int exited = 0, killed = 0;
    for (int i = 0; i < 2; i++) {
        if (waitpid(a, &st, 0) != a) break;
        exited += WIFEXITED(st) && WEXITSTATUS(st) == 5;
        killed += WIFSIGNALED(st) && WTERMSIG(st) == SIGKILL;
    }
    printf("both are waited for: exited %d, killed %d\n", exited, killed);
    printf("then ECHILD: %d\n", waitpid(a, &st, 0) == -1 && errno == ECHILD);
    return 0;
}

/* what a blocked read costs a `fork` child that has had a child of its own and has none now (100 and above: it could not be told) */
static int fork_child_calls(int fd) {
    int st = 0;
    pid_t q = fork();
    if (q == 0) _exit(0);
    if (q < 0 || waitpid(q, &st, 0) != q) return 100;
    blocked_read(fd); /* (the first one makes what a process makes once, such as the signal thread its `alarm` starts) */
    unsigned long n = blocked_read(fd);
    return n < 100 ? (int)n : 100;
}

/* (on the OS only) a process with a signal channel, as a shell's programs have, whose job has no object left for a signal port:
 * a wait that must hear signals beside its objects is refused, a read of one object needs none for its signals (the handler's thread
 * hears them), one for signals alone sleeps on the channel, and a child that cannot be watched is not started */
static int no_room(const char *self) {
    int quiet[2], st = 0, n = 0;
    static int made[400][2];
    char c;
    catch(SIGALRM, on_alarm);
    if (mkpipe(quiet)) return 1;
    while (n < 400 && mkpipe(made[n]) == 0) n++;
    printf("out of objects: %d\n", n < 400);
    struct pollfd two[2] = {{quiet[0], POLLIN, 0}, {made[0][0], POLLIN, 0}};
    int r = poll(two, 2, -1);
    printf("a wait on two that must hear signals too is refused: %d\n", r == -1 && errno == ENOMEM);
    alarm(1);
    r = (int)read(quiet[0], &c, 1);
    printf("a read of one needs no object for its signals, and the alarm ends it: %d\n", r == -1 && errno == EINTR && alarms == 1);
    alarm(1);
    r = pause();
    printf("a wait for a signal alone sleeps until the alarm: %d\n", r == -1 && errno == EINTR && alarms == 2);
    /* (a start needs objects for the descriptors it passes before it needs one for the child's watch: with none left it is refused there, ENOMEM, and the child is
     * not started either. Pipe ends are given back one at a time until the descriptors fit and the watch does not. The pipes are close-on-exec, so a start
     * passes none of them: what it needs does not change with what is given back, and no step is larger than the watch's need, so none passes over that point,
     * wherever what else the process holds (SGN3's signal thread) puts it) */
    pid_t k = -1;
    int seen = 0, given = 0;
    for (; given < 2 * n && !seen; given++) {
        k = spawn_child(self, "stay", 0, quiet[0], -1);
        if (k != -1 || errno == EAGAIN) seen = 1;
        else {
            close(made[given / 2][given % 2]);
        }
    }
    int refused = k == -1 && errno == EAGAIN;
    if (!refused) printf("DEBUG after %d pipe ends given back: pid %d, errno %d\n", given, (int)k, errno);
    printf("a child that cannot be watched is not started: %d\n", refused);
    printf("and is no child: %d\n", waitpid(-1, &st, WNOHANG) == -1 && errno == ECHILD);
    return 0;
}

static void *wait_thread(void *arg) {
    int st = 0;
    pid_t p = (pid_t)(long)arg;
    return (void *)(long)(waitpid(p, &st, 0) == p && exited_with(st, 7));
}

static void *read_thread(void *arg) {
    char c = 0;
    return (void *)(long)(read(*(int *)arg, &c, 1) == 1 && c == 'z');
}

int children_test(int argc, char **argv) {
    if (argc > 3) return child_main(argv[2], atoi(argv[3]));
    const char *self = argv[0];
    if (argc == 3 && strcmp(argv[2], "samepid") == 0) return same_pid(self);
    if (argc == 3 && strcmp(argv[2], "nomem") == 0) return no_room(self);
    static pid_t kids[CHILDREN];
    static int go[CHILDREN][2];
    int quiet[2], st = 0;
    setvbuf(stdout, NULL, _IOLBF, 0);
    catch(SIGALRM, on_alarm);
    if (mkpipe(quiet) || mkpipe(req) || mkpipe(rep) || mkpipe(stay)) return 1;
    /* "none": a process that has had a child and has none now (one that never had a child waits on the pipe alone) */
    pid_t first = fork();
    if (first == 0) _exit(0);
    if (first < 0 || waitpid(first, &st, 0) != first) return 1;
    blocked_read(quiet[0]); /* (the first one makes what a process makes once) */
    unsigned long none = blocked_read(quiet[0]);

    /* child 0 echoes, the exiters are every third from 1, the rest end when `stay` is closed */
    for (int i = 0; i < CHILDREN; i++) {
        if (i == 0) {
            kids[i] = spawn_child(self, "echo", 0, req[0], rep[1]);
        } else if (i % 3 == 1 && i / 3 < EXITERS) {
            if (mkpipe(go[i])) return 1;
            kids[i] = spawn_child(self, "exit", i, go[i][0], -1);
        } else {
            kids[i] = spawn_child(self, "stay", i, stay[0], -1);
        }
        if (kids[i] < 0) {
            printf("spawn %d failed: %d\n", i, errno);
            return 1;
        }
    }
    printf("children started: %d\n", CHILDREN);
    printf("WNOHANG with all of them running: %d %d\n", (int)waitpid(-1, &st, WNOHANG), (int)waitpid(kids[4], &st, WNOHANG));

    unsigned long many = blocked_read(quiet[0]);
    printf("a blocked read makes the same system calls with %d children as with none: %d\n", CHILDREN, many <= none + 2);
    printf("and no more than it needs: %d\n", many <= BLOCKED_READ_CALLS);
    if (many > none + 2 || many > BLOCKED_READ_CALLS) printf("DEBUG calls: %lu with none, %lu with %d\n", none, many, CHILDREN);

    int reads = 0, waited = 0, gone = 0;
    for (int k = 0; k < EXITERS; k++) {
        int i = 1 + 3 * ((k * 17) % EXITERS); /* (the known order) */
        for (int j = 0; j < READS_PER_EXIT; j++) reads += echo((char)('a' + j));
        if (write(go[i][1], "g", 1) != 1) return 1;
        pid_t p = 0;
        if (k % 3 == 0) {
            p = waitpid(kids[i], &st, 0);
        } else if (k % 3 == 1) {
            p = waitpid(-1, &st, 0); /* (only this one has been told to end) */
        } else {
            while ((p = waitpid(kids[i], &st, WNOHANG)) == 0) sched_yield();
        }
        waited += p == kids[i] && exited_with(st, i);
        gone += waitpid(kids[i], &st, WNOHANG) == -1 && errno == ECHILD;
        close(go[i][0]);
        close(go[i][1]);
    }
    printf("pipe reads in between: %d\n", reads);
    printf("waited for in turn, each with its status: %d\n", waited);
    printf("and then no longer a child: %d\n", gone);
    printf("WNOHANG with the others running: %d\n", (int)waitpid(-1, &st, WNOHANG));

    /* SIGCHLD caught: a child's end ends a sigsuspend */
    sigset_t block, was, open;
    sigemptyset(&block);
    sigaddset(&block, SIGCHLD);
    sigprocmask(SIG_BLOCK, &block, &was);
    catch(SIGCHLD, on_chld);
    pid_t p = fork();
    if (p == 0) _exit(3);
    sigemptyset(&open);
    int r = sigsuspend(&open);
    printf("SIGCHLD ends a sigsuspend: %d, handler ran %d\n", r == -1 && errno == EINTR, (int)chlds);
    sigprocmask(SIG_SETMASK, &was, NULL);
    printf("and the child is waited for: %d\n", waitpid(p, &st, 0) == p && exited_with(st, 3));
    signal(SIGCHLD, SIG_DFL);

    /* SIGCHLD ignored: an ended child is not kept (in a process whose only child it is: POSIX lets waitpid wait for all) */
    p = fork();
    if (p == 0) {
        signal(SIGCHLD, SIG_IGN);
        pid_t q = fork();
        if (q == 0) _exit(0);
        _exit(q > 0 && waitpid(q, &st, 0) == -1 && errno == ECHILD ? 4 : 5);
    }
    printf("with SIGCHLD ignored waitpid says ECHILD: %d\n", waitpid(p, &st, 0) == p && exited_with(st, 4));

    /* a vfork child that ignores SIGCHLD on its way does not change what becomes of the parent's children meanwhile */
    int gv[2];
    sigprocmask(SIG_BLOCK, &block, &was);
    pid_t other = waiting_child(gv, 8);
    if (other < 0) return 1;
    pid_t v = VFORK();
    if (v == 0) {
        signal(SIGCHLD, SIG_IGN);
        sigset_t pend;
        if (write(gv[1], "g", 1) != 1) _exit(1);
        /* (until the other one's end is heard of here: certain on the OS; the host's `fork` child never hears of it) */
        for (int i = 0; i < HEARD_TRIES; i++) {
            sigpending(&pend);
            if (sigismember(&pend, SIGCHLD)) break;
            sched_yield();
        }
        _exit(0);
    }
    printf("a vfork child's SIG_IGN leaves the parent's: %d\n", waitpid(other, &st, 0) == other && exited_with(st, 8));
    printf("and the vfork child is waited for: %d\n", waitpid(v, &st, 0) == v && exited_with(st, 0));
    sigprocmask(SIG_SETMASK, &was, NULL);

    /* one thread waits for a child and one reads a pipe while this one reads another */
    int g[2], g2[2], tp[2];
    pid_t a = waiting_child(g, 7), b = waiting_child(g2, 9);
    if (a < 0 || b < 0 || mkpipe(tp)) return 1;
    pthread_t t1, t2;
    void *v1 = NULL, *v2 = NULL;
    pthread_create(&t1, NULL, wait_thread, (void *)(long)a);
    pthread_create(&t2, NULL, read_thread, &tp[0]);
    int meanwhile = 0;
    for (int j = 0; j < 50; j++) meanwhile += echo((char)('A' + j % 26));
    if (write(g[1], "g", 1) != 1) return 1;
    pthread_join(t1, &v1);
    for (int j = 0; j < 50; j++) meanwhile += echo((char)('A' + j % 26));
    if (write(g2[1], "g", 1) != 1) return 1;
    r = waitpid(b, &st, 0) == b && exited_with(st, 9);
    if (write(tp[1], "z", 1) != 1) return 1;
    pthread_join(t2, &v2);
    printf("threads: waitpid %d, read %d, reads beside them %d, this thread's waitpid %d\n", (int)(long)v1, (int)(long)v2, meanwhile, r);

    /* a child has children of its own */
    p = fork();
    if (p == 0) {
        int n = 0;
        for (int i = 0; i < 3; i++) {
            pid_t q = fork();
            if (q == 0) _exit(20 + i);
            if (q < 0) _exit(100);
        }
        for (int i = 0; i < 3; i++) n += waitpid(-1, &st, 0) > 0 && WIFEXITED(st) && WEXITSTATUS(st) >= 20;
        _exit(waitpid(-1, &st, 0) == -1 && errno == ECHILD ? n : 101);
    }
    printf("a child waits for its own children: %d\n", waitpid(p, &st, 0) == p && exited_with(st, 3));

    /* stop and continue */
    pid_t base = fork();
    if (base == 0) _exit(fork_child_calls(quiet[0]));
    if (base < 0 || waitpid(base, &st, 0) != base || !WIFEXITED(st) || WEXITSTATUS(st) >= 100) return 1;
    int before = WEXITSTATUS(st);
    int g3[2];
    p = waiting_child(g3, 0);
    if (p < 0) return 1;
    kill(p, SIGSTOP);
    r = waitpid(p, &st, WUNTRACED) == p;
    printf("stopped: %d\n", r && WIFSTOPPED(st) && WSTOPSIG(st) == SIGSTOP);
    /* continued and stopped again with nothing asked in between: the second stop is one more to report */
    kill(p, SIGCONT);
    kill(p, SIGSTOP);
    pid_t again = 0;
    for (int i = 0; i < 2000 && again == 0; i++) {
        again = waitpid(p, &st, WUNTRACED | WNOHANG);
        if (!again) usleep(1000);
    }
    printf("stopped again: %d\n", again == p && WIFSTOPPED(st) && WSTOPSIG(st) == SIGSTOP);
    printf("and reported once: %d\n", (int)waitpid(p, &st, WUNTRACED | WNOHANG));
    /* a `fork` child made now has no stopped child of its own: its signal checks cost what they did in one made before anything was stopped */
    pid_t f = fork();
    if (f == 0) {
        int n = fork_child_calls(quiet[0]);
        if (n > before) printf("DEBUG calls: %d in the fork child, %d before\n", n, before);
        fflush(stdout);
        _exit(n >= 0 && n <= before ? 0 : 2);
    }
    printf("a fork child does not carry the parent's stopped child: %d\n", waitpid(f, &st, 0) == f && exited_with(st, 0));
    kill(p, SIGCONT);
    r = waitpid(p, &st, WCONTINUED) == p;
    printf("continued: %d\n", r && WIFCONTINUED(st));
    kill(p, SIGKILL);
    r = waitpid(p, &st, 0) == p;
    printf("killed: %d\n", r && WIFSIGNALED(st) && WTERMSIG(st) == SIGKILL);

    /* the rest end; any of them is waited for until there is none */
    close(req[1]);
    close(stay[1]);
    int n = 0, sum = 0;
    while ((p = waitpid(-1, &st, 0)) > 0) {
        n++;
        sum += WIFEXITED(st) ? WEXITSTATUS(st) : 1000;
    }
    printf("the others: %d, codes %d, then ECHILD %d\n", n, sum, p == -1 && errno == ECHILD);
    printf("WNOHANG with no children: %d\n", waitpid(-1, &st, WNOHANG) == -1 && errno == ECHILD);
    return 0;
}

#ifdef STANDALONE
int main(int argc, char **argv) { return children_test(argc, argv); }
#endif
