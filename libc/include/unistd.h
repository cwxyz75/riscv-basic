#ifndef _OS_UNISTD_H
#define _OS_UNISTD_H
#include <stddef.h>
#include <sys/types.h>
ssize_t read(int fd, void *buf, size_t n);
ssize_t write(int fd, const void *buf, size_t n);
ssize_t pread(int fd, void *buf, size_t n, off_t offset);
ssize_t pwrite(int fd, const void *buf, size_t n, off_t offset);
int close(int fd);
off_t lseek(int fd, off_t off, int whence);
int isatty(int fd);
unsigned alarm(unsigned seconds);
unsigned sleep(unsigned seconds);
int usleep(unsigned usec);
int unlink(const char *path);
char *getcwd(char *buf, size_t size);
int chdir(const char *path);
int access(const char *path, int mode);
/* (mprotect is here: POSIX programs ask before they use it) */
#define _POSIX_MEMORY_PROTECTION 200809L
#define _POSIX_TIMERS 200809L
#define _POSIX_REALTIME_SIGNALS 200809L
#define _POSIX_MONOTONIC_CLOCK 200809L
#define _POSIX_MAPPED_FILES 200809L
#define _POSIX_THREAD_PROCESS_SHARED 200809L
#define _POSIX_CLOCK_SELECTION 200809L
#define _POSIX_CPUTIME 200809L
#define _POSIX_THREAD_CPUTIME 200809L
#define _POSIX_PRIORITY_SCHEDULING 200809L
#define _POSIX_THREAD_PRIORITY_SCHEDULING 200809L

#define F_OK 0
#define X_OK 1
#define W_OK 2
#define R_OK 4
long readlink(const char *path, char *buf, size_t size);
int symlink(const char *target, const char *linkpath);
int link(const char *oldpath, const char *newpath);
int chown(const char *path, int uid, int gid);
int fchown(int fd, int uid, int gid);
int rmdir(const char *path);
#define STDIN_FILENO 0
#define STDOUT_FILENO 1
#define STDERR_FILENO 2
extern char **environ;
extern char *optarg;
extern int optind, opterr, optopt;
int getopt(int argc, char *const argv[], const char *optstring);
void _exit(int code) __attribute__((noreturn));
pid_t getpid(void);
/* syscall (DSC5): the four calls of <sys/syscall.h> (pidfd_open, pidfd_send_signal, memfd_create, waitid); any other number is ENOSYS. */
long syscall(long number, ...);
int pause(void);
pid_t getppid(void);
pid_t gettid(void);
uid_t getuid(void);
uid_t geteuid(void);
gid_t getgid(void);
gid_t getegid(void);
int setuid(uid_t uid);
int setgid(gid_t gid);
int seteuid(uid_t uid);
int setegid(gid_t gid);
int getgroups(int size, gid_t list[]);
pid_t setsid(void);
pid_t getsid(pid_t pid);
int dup(int fd);
int dup2(int from, int to);
int dup3(int from, int to, int flags);
int pipe(int fds[2]);
int pipe2(int fds[2], int flags);
int fsync(int fd);
int fdatasync(int fd);
int ftruncate(int fd, off_t len);
int fchdir(int fd);
int chroot(const char *path);
int lchown(const char *path, uid_t uid, gid_t gid);
pid_t fork(void) __attribute__((returns_twice));
pid_t vfork(void) __attribute__((returns_twice));
int execv(const char *path, char *const argv[]);
int execve(const char *path, char *const argv[], char *const envp[]);
int execvp(const char *file, char *const argv[]);
int execvpe(const char *file, char *const argv[], char *const envp[]);
int execl(const char *path, const char *arg, ...);
int execlp(const char *file, const char *arg, ...);
int execle(const char *path, const char *arg, ...);
/* the `*at` family: `dirfd` is a directory descriptor or AT_FDCWD (fcntl.h); `linkat` is refused (EPERM), `mkfifoat` and `mknodat` are ENOSYS */
int unlinkat(int dirfd, const char *path, int flags);
int faccessat(int dirfd, const char *path, int mode, int flags);
int fchownat(int dirfd, const char *path, int uid, int gid, int flags);
long readlinkat(int dirfd, const char *path, char *buf, size_t size);
int symlinkat(const char *target, int dirfd, const char *linkpath);
int linkat(int olddirfd, const char *old, int newdirfd, const char *new_, int flags);
int creat(const char *path, unsigned mode);
void tzset(void);
int getlogin_r(char *buf, size_t n);
int ttyname_r(int fd, char *buf, size_t n);
int getpagesize(void);
long gethostid(void);
long sysconf(int name);
long pathconf(const char *path, int name);
long fpathconf(int fd, int name);
#define _PC_LINK_MAX 0
#define _PC_MAX_CANON 1
#define _PC_MAX_INPUT 2
#define _PC_NAME_MAX 3
#define _PC_PATH_MAX 4
#define _PC_PIPE_BUF 5
#define _PC_SYMLINK_MAX 19
#define _SC_ARG_MAX 0
#define _SC_CLK_TCK 2
#define _SC_NGROUPS_MAX 3
#define _SC_OPEN_MAX 4
#define _SC_PAGESIZE 30
#define _SC_PAGE_SIZE _SC_PAGESIZE
#define _SC_STREAM_MAX 5
#define _SC_MAPPED_FILES 16
#define _SC_THREAD_STACK_MIN 75
#define _SC_THREAD_PROCESS_SHARED 82
#define _SC_CLOCK_SELECTION 137
#define _SC_THREAD_KEYS_MAX 74
#define _SC_NPROCESSORS_CONF 83
#define _SC_NPROCESSORS_ONLN 84
#define _SC_ATEXIT_MAX 87
#define _SC_SEM_NSEMS_MAX 32 /* -1: no limit */
#define _SC_REALTIME_SIGNALS 9
#define _SC_RTSIG_MAX 31
#define _SC_SIGQUEUE_MAX 34 /* -1: no limit but the sender's memory */
#define _SC_SEM_VALUE_MAX 33
#define _SC_TIMERS 11
#define _SC_DELAYTIMER_MAX 26
#define _SC_MONOTONIC_CLOCK 149
#define _SC_CPUTIME 138
#define _SC_THREAD_CPUTIME 139
#define _SC_PRIORITY_SCHEDULING 10
#define _SC_THREAD_PRIORITY_SCHEDULING 79
int tcsetpgrp(int fd, pid_t pgrp);
pid_t tcgetpgrp(int fd);
int setpgid(pid_t pid, pid_t pgid);
pid_t getpgrp(void);
/* (XSI, obsolescent: the Open POSIX cases use it) */
static inline int setpgrp(void) { return setpgid(0, 0); }
pid_t getpgid(pid_t pid);
#endif
