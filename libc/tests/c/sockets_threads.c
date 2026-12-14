/* A socket used by several threads at once (LSC4), part of `ctest sockets`: one thread is blocked in `recv` on a TCP socket while another
 * `send`s on it and a third `poll`s it, and a `poll` of a listener another thread is blocked in `accept` on. The same program runs on the
 * host (`cc -DSTANDALONE`), and `sockets_threads.expected` is its transcript (`posix_tests.py --sockets-c`).
 *
 * That the other calls return while the first is blocked is shown by the peer's echo and by the blocked call not having returned, never by
 * time: the peer sends nothing until it has received what the second thread sent, so the `recv` cannot end before that. The short sleep before
 * the second thread starts only gives the first one time to be inside its call (a system that does not have the property is then certain to show
 * it); a correct one passes however the threads are scheduled. The receive timeouts only turn a hang into a failed check. */
#include <errno.h>
#include <poll.h>
#include <pthread.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <netinet/in.h>
#include <arpa/inet.h>

static int failures;

#define CHECK(cond, what) do { if (cond) printf("ok: %s\n", what); else { printf("FAIL: %s (errno %d)\n", what, errno); failures++; } fflush(stdout); } while (0)

#define PORT 7304

/* a thread about to block says so */
static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t cond = PTHREAD_COND_INITIALIZER;
static int about, returned;

static void announce(int *flag) {
    pthread_mutex_lock(&lock);
    *flag = 1;
    pthread_cond_broadcast(&cond);
    pthread_mutex_unlock(&lock);
}

static void await(int *flag) {
    pthread_mutex_lock(&lock);
    while (!*flag) pthread_cond_wait(&cond, &lock);
    pthread_mutex_unlock(&lock);
}

static int has_returned(void) {
    pthread_mutex_lock(&lock);
    int r = returned;
    pthread_mutex_unlock(&lock);
    return r;
}

struct call {
    int fd;
    long result;
    char buf[8];
    short revents;
};

static void *blocked_recv(void *arg) {
    struct call *c = arg;
    announce(&about);
    c->result = recv(c->fd, c->buf, 4, 0);
    announce(&returned);
    return NULL;
}

static void *blocked_accept(void *arg) {
    struct call *c = arg;
    announce(&about);
    c->result = accept(c->fd, NULL, NULL);
    announce(&returned);
    return NULL;
}

static void *sender(void *arg) {
    struct call *c = arg;
    c->result = send(c->fd, "ping", 4, 0);
    return NULL;
}

static void *poller(void *arg) {
    struct call *c = arg;
    struct pollfd p = {c->fd, POLLIN | POLLOUT, 0};
    c->result = poll(&p, 1, -1);
    c->revents = p.revents;
    return NULL;
}

static void deadline(int fd) {
    struct timeval tv = {10, 0};
    setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
}

int sockets_threads_test(void) {
    failures = 0;
    about = returned = 0;
    int one = 1;
    int l = socket(AF_INET, SOCK_STREAM, 0);
    setsockopt(l, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one);
    struct sockaddr_in a;
    memset(&a, 0, sizeof a);
    a.sin_family = AF_INET;
    a.sin_port = htons(PORT);
    inet_pton(AF_INET, "127.0.0.1", &a.sin_addr);
    CHECK(bind(l, (struct sockaddr *)&a, sizeof a) == 0 && listen(l, 4) == 0, "threads: a listener");
    int c = socket(AF_INET, SOCK_STREAM, 0);
    CHECK(connect(c, (struct sockaddr *)&a, sizeof a) == 0, "threads: connected");
    int s = accept(l, NULL, NULL);
    CHECK(s >= 0, "threads: accepted");
    deadline(c);
    deadline(s);
    deadline(l);

    struct call r = {c, -2, {0}, 0}, w = {c, -2, {0}, 0}, p = {c, -2, {0}, 0};
    pthread_t rt, wt, pt;
    pthread_create(&rt, NULL, blocked_recv, &r);
    await(&about);
    usleep(100000);
    pthread_create(&wt, NULL, sender, &w);
    pthread_create(&pt, NULL, poller, &p);
    pthread_join(wt, NULL);
    pthread_join(pt, NULL);
    CHECK(w.result == 4, "threads: send returned while another thread is in recv");
    CHECK(p.result == 1 && p.revents == POLLOUT, "threads: poll returned while another thread is in recv: writable, nothing to read");
    CHECK(!has_returned(), "threads: the recv is still waiting");
    char got[8] = {0};
    CHECK(recv(s, got, 4, 0) == 4 && memcmp(got, "ping", 4) == 0, "threads: the peer got what was sent past the blocked recv");
    send(s, "pong", 4, 0);
    pthread_join(rt, NULL);
    CHECK(r.result == 4 && memcmp(r.buf, "pong", 4) == 0, "threads: and the blocked recv got the peer's echo");

    about = returned = 0;
    struct call ac = {l, -2, {0}, 0};
    pthread_t at;
    pthread_create(&at, NULL, blocked_accept, &ac);
    await(&about);
    usleep(100000);
    struct pollfd lp = {l, POLLIN, 0};
    int n = poll(&lp, 1, 0);
    CHECK(n == 0 && !has_returned(), "threads: poll of a listener returned while another thread is in accept: nothing yet");
    int c2 = socket(AF_INET, SOCK_STREAM, 0);
    CHECK(connect(c2, (struct sockaddr *)&a, sizeof a) == 0, "threads: a second connection");
    pthread_join(at, NULL);
    CHECK(ac.result >= 0, "threads: and the blocked accept took it");

    close((int)ac.result);
    close(c2);
    close(s);
    close(c);
    close(l);
    printf("sockets threads: %d failures\n", failures);
    return failures;
}

#ifdef STANDALONE
int main(void) { return sockets_threads_test() != 0; }
#endif
