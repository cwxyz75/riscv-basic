/* `forkbomb` (QDEF1): the fork bomb of the suite, a program of its own so that what a child costs the machine is the OS's and not the size of `ctest` (a child is a snapshot of
 * its parent: its cost follows the parent's writable footprint, and `ctest` holds every C test's data). It forks until it is refused (the children wait on a pipe), says how many
 * forks worked and why the next did not ("forks N errno E"), ends every child, and checks that a fork works again. It stops at the process limit of the job it runs in with
 * EAGAIN, or with ENOMEM if the machine's memory runs out first: the suite reads the line and wants EAGAIN. */
#include <errno.h>
#include <signal.h>
#include <stdio.h>
#include <sys/wait.h>
#include <unistd.h>

static int wait_code(pid_t p) {
    int st = 0;
    if (waitpid(p, &st, 0) != p) return -1;
    if (!WIFEXITED(st)) return -2;
    return WEXITSTATUS(st);
}

int main(void) {
    int fds[2];
    if (pipe(fds)) return 1;
    static pid_t kids[300];
    int n = 0, err = 0;
    for (; n < 300; n++) {
        errno = 0;
        pid_t p = fork();
        if (p == 0) {
            char c;
            read(fds[0], &c, 1);
            _exit(0);
        }
        if (p < 0) {
            err = errno;
            break;
        }
        kids[n] = p;
    }
    printf("forks %d errno %d\n", n, err);
    fflush(stdout);
    for (int i = 0; i < n; i++) kill(kids[i], SIGKILL);
    for (int i = 0; i < n; i++) {
        int st;
        if (waitpid(kids[i], &st, 0) != kids[i]) return 3;
    }
    if (err != EAGAIN && err != ENOMEM) return 2;
    /* with the children gone, a fork works again */
    pid_t p = fork();
    if (p == 0) _exit(0);
    if (p < 0 || wait_code(p) != 0) return 4;
    return 0;
}
