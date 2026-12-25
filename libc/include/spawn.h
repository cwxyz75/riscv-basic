#ifndef _OS_SPAWN_H
#define _OS_SPAWN_H
#include <sys/types.h>
/* posix_spawn (UV8, OD118): the program starts through the shell that started this one (a spawn grant). It is given every descriptor that is open and
   not close-on-exec (DSC2), of every kind but the network sockets (SKT3), and the working directory. File actions work on any descriptor number, in the order
   they were added, on a copy of the table: an action that fails (EBADF, ENOENT, ...) fails the call with that errno and nothing is started.
   A descriptor or the working directory that cannot be given (no room for its handle, a dead file server) refuses the start with ENOMEM or EIO: it is not
   silently left out.
   Not supported: POSIX_SPAWN_CLOEXEC_DEFAULT (a glibc 2.34 extension: there is no such flag, and the attribute is not looked at); a descriptor
   is passed unless it is close-on-exec, as at an exec. */
typedef struct { void *__actions; } posix_spawn_file_actions_t;
typedef struct { int __unused; } posix_spawnattr_t;
int posix_spawn_file_actions_init(posix_spawn_file_actions_t *fa);
int posix_spawn_file_actions_destroy(posix_spawn_file_actions_t *fa);
int posix_spawn_file_actions_adddup2(posix_spawn_file_actions_t *fa, int fd, int newfd);
int posix_spawn_file_actions_addclose(posix_spawn_file_actions_t *fa, int fd);
int posix_spawn_file_actions_addopen(posix_spawn_file_actions_t *fa, int fd, const char *path, int oflag, mode_t mode);
int posix_spawn_file_actions_addchdir_np(posix_spawn_file_actions_t *fa, const char *path);
int posix_spawn(pid_t *pid, const char *path, const posix_spawn_file_actions_t *fa, const posix_spawnattr_t *attr,
                char *const argv[], char *const envp[]);
int posix_spawnp(pid_t *pid, const char *file, const posix_spawn_file_actions_t *fa, const posix_spawnattr_t *attr,
                 char *const argv[], char *const envp[]);
#endif
