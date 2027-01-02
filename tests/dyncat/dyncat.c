// `dyncat` (DL9 9A): opens the file named by its argument, reads it to the end and writes it to standard output. The stored binary beside this file
// was built from it once (`PROVENANCE.txt`) and is not rebuilt; the static negative control is built from it every time, linked into `probe` with
// `-Dmain=dyncat_main` (`init/build.rs`).
#include <fcntl.h>
#include <string.h>
#include <unistd.h>

static int fail(const char *what) {
    write(2, what, strlen(what));
    return 1;
}

int main(int argc, char **argv) {
    char buf[256];
    if (argc != 2)
        return fail("dyncat: one argument\n");
    int fd = open(argv[1], O_RDONLY);
    if (fd < 0)
        return fail("dyncat: cannot open\n");
    for (;;) {
        ssize_t n = read(fd, buf, sizeof buf);
        if (n < 0)
            return fail("dyncat: cannot read\n");
        if (n == 0)
            return 0;
        if (write(1, buf, (size_t)n) != n)
            return fail("dyncat: cannot write\n");
    }
}
