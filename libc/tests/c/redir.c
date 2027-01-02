/* OT4 (S4-SPEC, the amendment of 2026-12-30 (seventh)): what a program under a shell redirection has is the open file itself. `ctest redir <fd>` says of descriptor
 * `<fd>` (0 or 1) whether it is a regular file and where its offset is, and for 0 also seeks in it. It reports on standard error. */
#include <stdio.h>
#include <stdlib.h>
#include <sys/stat.h>
#include <unistd.h>

int redir_test(int argc, char **argv) {
    struct stat st;
    int fd = argc > 2 ? atoi(argv[2]) : 1;
    if (fstat(fd, &st) != 0) {
        perror("fstat");
        return 1;
    }
    off_t at = lseek(fd, 0, SEEK_CUR);
    fprintf(stderr, "descriptor %d: regular %d, offset %ld\n", fd, S_ISREG(st.st_mode) != 0, (long)at);
    if (fd != 0) return 0;
    char b[32];
    if (lseek(fd, 4, SEEK_SET) != 4) {
        perror("lseek");
        return 1;
    }
    ssize_t n = read(fd, b, sizeof b - 1);
    if (n < 0) {
        perror("read");
        return 1;
    }
    b[n] = 0;
    fprintf(stderr, "sought to 4, read %s\n", b);
    return 0;
}
