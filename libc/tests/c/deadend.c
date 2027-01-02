/* OT1 (S4-SPEC, the amendment of 2026-12-30 (eighth)): a program never starts with descriptor 0, 1 or 2 empty; what its starter did not give it is a dead end, which behaves
 * as `/dev/null` does. The suite starts each mode and reads the exit status (no mode needs a standard stream to report through: that is what is under test).
 *
 *   deadend given    the bundle named descriptor 1 alone: 0 and 2 are dead ends, and the first `open` is 3
 *   deadend none     no bundle: 0, 1 and 2 are dead ends, and the first `open` is 3
 *   deadend run      a running program that closes one has the number free; a program it starts (`posix_spawn` with `addclose(1)`, a dead end `dup`ed to 5, and at the end an
 *                    `exec` with 1 closed) gets dead ends at 0, 1 and 2 and nothing else
 *   deadend child    (what `run` starts)
 *
 * The exit status is `10 * (descriptor + 1) + check` for a dead end that is not one, else the step that failed (100 and up). */
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <spawn.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

extern char **environ;

/* 0: `fd` is a dead end; else the check that says it is not */
static int dead(int fd) {
    struct stat st;
    char b[4];
    if (fcntl(fd, F_GETFD) != 0) return 1; /* open, and not close-on-exec */
    if (fstat(fd, &st) != 0 || !S_ISCHR(st.st_mode)) return 2;
    errno = 0;
    if (isatty(fd) != 0 || errno != ENOTTY) return 3;
    struct pollfd p = {fd, POLLIN | POLLOUT, 0};
    if (poll(&p, 1, 0) != 1 || p.revents != (POLLIN | POLLOUT)) return 4;
    if (read(fd, b, sizeof b) != 0) return 5;
    if (write(fd, "xy", 2) != 2) return 6;
    if (lseek(fd, 7, SEEK_SET) != 0) return 7;
    if ((fcntl(fd, F_GETFL) & O_ACCMODE) != O_RDWR) return 8;
    return 0;
}

#define DEAD(fd)                                                                                                      \
    do {                                                                                                              \
        int why = dead(fd);                                                                                           \
        if (why) return 10 * ((fd) + 1) + why;                                                                        \
    } while (0)

static int first_open(void) {
    int f = open("/tmp/deadend", O_CREAT | O_RDWR | O_TRUNC, 0600);
    unlink("/tmp/deadend");
    return f;
}

static int child_of(const char *self, const posix_spawn_file_actions_t *fa) {
    char *av[] = {(char *)self, "deadend", "child", NULL};
    pid_t p = -1;
    int st = 0;
    if (posix_spawn(&p, self, fa, NULL, av, environ) != 0) return 200;
    if (waitpid(p, &st, 0) != p || !WIFEXITED(st)) return 201;
    return WEXITSTATUS(st);
}

static int run(const char *self) {
    /* a running program is not touched: what it closes is free */
    if (close(0) != 0) return 101;
    if (first_open() != 0) return 102;
    if (close(1) != 0) return 103;
    if (dup(0) != 1) return 104;
    /* (a dead end is a description like another: `dup2` and `close`) */
    if (dup2(2, 9) != 9) return 105;
    DEAD(9);
    if (close(9) != 0) return 106;
    /* it has no record, so it does not go over a socket either (`SCM_RIGHTS`) */
    int sv[2];
    if (socketpair(AF_UNIX, SOCK_STREAM, 0, sv) != 0) return 111;
    union {
        struct cmsghdr h;
        char b[CMSG_SPACE(sizeof(int))];
    } control;
    char byte = 'r';
    struct iovec iov = {&byte, 1};
    struct msghdr m;
    memset(&m, 0, sizeof m);
    m.msg_iov = &iov;
    m.msg_iovlen = 1;
    m.msg_control = control.b;
    m.msg_controllen = sizeof control.b;
    struct cmsghdr *c = CMSG_FIRSTHDR(&m);
    c->cmsg_level = SOL_SOCKET;
    c->cmsg_type = SCM_RIGHTS;
    c->cmsg_len = CMSG_LEN(sizeof(int));
    int two = 2;
    memcpy(CMSG_DATA(c), &two, sizeof two);
    if (sendmsg(sv[0], &m, 0) != -1 || errno != EINVAL) return 112;
    if (close(sv[0]) != 0 || close(sv[1]) != 0) return 113;
    /* `posix_spawn` with descriptor 1 closed by a file action */
    posix_spawn_file_actions_t fa;
    if (posix_spawn_file_actions_init(&fa) != 0 || posix_spawn_file_actions_addclose(&fa, 0) != 0 || posix_spawn_file_actions_addclose(&fa, 1) != 0) return 107;
    int r = child_of(self, &fa);
    posix_spawn_file_actions_destroy(&fa);
    if (r) return r;
    /* a dead end `dup`ed to 5 is not handed on: nothing at 5 in the program started */
    /* (1 was the file of the `dup` above: a dead end again, which the program started is to have of its own) */
    if (dup2(2, 0) != 0 || dup2(2, 1) != 1 || dup2(2, 5) != 5) return 108;
    r = child_of(self, NULL);
    if (r) return r;
    /* `exec` with 1 closed */
    if (close(1) != 0) return 109;
    char *av[] = {(char *)self, "deadend", "child", NULL};
    execv(self, av);
    return 110;
}

int deadend_test(int argc, char **argv) {
    const char *mode = argc > 2 ? argv[2] : "";
    if (mode[0] == 'g') {
        DEAD(0);
        DEAD(2);
        struct stat st;
        if (fstat(1, &st) != 0 || S_ISCHR(st.st_mode)) return 120; /* what was given is what was given */
        return first_open() == 3 ? 0 : 121;
    }
    if (mode[0] == 'n') {
        DEAD(0);
        DEAD(1);
        DEAD(2);
        return first_open() == 3 ? 0 : 121;
    }
    if (mode[0] == 'c') {
        DEAD(0);
        DEAD(1);
        DEAD(2);
        for (int fd = 3; fd < 12; fd++)
            if (fcntl(fd, F_GETFD) != -1 || errno != EBADF) return 130 + fd;
        return 0;
    }
    return run(argv[0]);
}
