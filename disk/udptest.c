// udptest: the second networking round (udp.md). UDP sockets: ports and
// bind's conflicts, sending and receiving, connected sockets, ICMP errors
// as ECONNREFUSED, options and timeouts, MSG_MORE and UDP_CORK,
// broadcasts through the network card's 10.0.2.15/24, poll and epoll;
// and, only when named, names looked up over the wire (QEMU's resolver,
// 10.0.2.3). Prints one line per check and "udptest: OK" if every one
// passed; `udptest NAME` runs one part: ports, data, connect, errors,
// options, cork, route, hosts or wire.
//
// On Linux it wants the addresses Velora has, in a network namespace of
// its own, as nettest does:
//   unshare -rn sh -c 'ip link set lo up; ip link add eth0 type dummy;
//     ip addr add 10.0.2.15/24 dev eth0; ip link set eth0 up;
//     ip route add default via 10.0.2.2; ./udptest'
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <netdb.h>
#include <netinet/in.h>
#include <netinet/udp.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define SA(a) ((struct sockaddr *)&(a))

static int failures;

static void check(int ok, const char *what) {
    printf("udptest: %-62s %s\n", what, ok ? "ok" : "FAILED");
    fflush(stdout);
    if (!ok) failures++;
}

static void fails(long ret, int err, const char *what) {
    int got = errno;
    char line[160];
    snprintf(line, sizeof line, "%s: %s", what, strerror(err));
    check(ret == -1 && got == err, line);
    if (!(ret == -1 && got == err)) printf("udptest:   (returned %ld, errno %d)\n", ret, ret == -1 ? got : 0);
}

static long long now_ms(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec * 1000LL + t.tv_nsec / 1000000;
}

static void sleep_ms(long ms) {
    struct timespec t = {ms / 1000, (ms % 1000) * 1000000L};
    while (nanosleep(&t, &t) == -1 && errno == EINTR) {}
}

static struct sockaddr_in at(const char *ip, uint16_t port) {
    struct sockaddr_in a = {0};
    a.sin_family = AF_INET;
    a.sin_port = htons(port);
    inet_pton(AF_INET, ip, &a.sin_addr);
    return a;
}

static int is(struct sockaddr_in a, const char *ip, int port) {
    struct sockaddr_in want = at(ip, port);
    return a.sin_family == AF_INET && a.sin_addr.s_addr == want.sin_addr.s_addr && a.sin_port == want.sin_port;
}

static int udp(void) { return socket(AF_INET, SOCK_DGRAM, 0); }

static int bound(const char *ip, uint16_t port) {
    int s = udp();
    struct sockaddr_in a = at(ip, port);
    if (bind(s, SA(a), sizeof a) != 0) { close(s); return -1; }
    return s;
}

static struct sockaddr_in name_of(int s) {
    struct sockaddr_in a = {0};
    socklen_t len = sizeof a;
    getsockname(s, SA(a), &len);
    return a;
}
static int port_of(int s) { return ntohs(name_of(s).sin_port); }

static int conn(int s, const char *ip, uint16_t port) {
    struct sockaddr_in a = at(ip, port);
    return connect(s, SA(a), sizeof a);
}
static ssize_t to(int s, const void *data, size_t n, const char *ip, uint16_t port) {
    struct sockaddr_in a = at(ip, port);
    return sendto(s, data, n, 0, SA(a), sizeof a);
}
static int disconnect(int s) {
    struct sockaddr a = {.sa_family = AF_UNSPEC};
    return connect(s, &a, sizeof a);
}
static int ready(int fd, int ms) {
    struct pollfd p = {fd, POLLIN, 0};
    return poll(&p, 1, ms) == 1 ? p.revents : 0;
}
// The next datagram within 2 s, or -1.
static ssize_t get(int s, void *buf, size_t n, struct sockaddr_in *from) {
    socklen_t len = sizeof *from;
    if (!ready(s, 2000)) return -1;
    return recvfrom(s, buf, n, MSG_DONTWAIT, (struct sockaddr *)from, from ? &len : NULL);
}
static int gets_text(int s, const char *text) {
    char buf[64];
    ssize_t n = get(s, buf, sizeof buf, NULL);
    return n == (ssize_t)strlen(text) && memcmp(buf, text, n) == 0;
}
static int quiet(int s) { return !ready(s, 100); }

static int opt(int s, int level, int name) {
    int v = -12345;
    socklen_t len = sizeof v;
    if (getsockopt(s, level, name, &v, &len) != 0) return -errno;
    return v;
}
static int set(int s, int level, int name, int v) { return setsockopt(s, level, name, &v, sizeof v); }

// ---- ports: making sockets, bind, who may share a port ----

static void ports_part(void) {
    int s = udp();
    check(s >= 0, "socket(AF_INET, SOCK_DGRAM, 0)");
    check(opt(s, SOL_SOCKET, SO_PROTOCOL) == IPPROTO_UDP && opt(s, SOL_SOCKET, SO_TYPE) == SOCK_DGRAM &&
              opt(s, SOL_SOCKET, SO_DOMAIN) == AF_INET, "...is IPPROTO_UDP, SOCK_DGRAM, AF_INET");
    int s2 = socket(AF_INET, SOCK_DGRAM | SOCK_CLOEXEC | SOCK_NONBLOCK, IPPROTO_UDP);
    check(s2 >= 0 && (fcntl(s2, F_GETFL) & O_NONBLOCK) && (fcntl(s2, F_GETFD) & FD_CLOEXEC), "IPPROTO_UDP, with both flags");
    close(s2);
    int sv[2];
    fails(socketpair(AF_INET, SOCK_DGRAM, 0, sv), EOPNOTSUPP, "socketpair");
    check(is(name_of(s), "0.0.0.0", 0), "unbound, its name is 0.0.0.0:0");
    fails(listen(s, 1), EOPNOTSUPP, "listen");
    fails(accept(s, NULL, NULL), EOPNOTSUPP, "accept");
    struct sockaddr_in a = at("0.0.0.0", 0);
    fails(bind(s, SA(a), 15), EINVAL, "bind with a short address");
    a.sin_family = AF_UNIX;
    fails(bind(s, SA(a), sizeof a), EAFNOSUPPORT, "bind with another family");
    a = at("127.0.0.1", 0);
    a.sin_family = AF_UNSPEC;
    fails(bind(s, SA(a), sizeof a), EAFNOSUPPORT, "bind AF_UNSPEC to an address");
    a = at("8.8.8.8", 0);
    fails(bind(s, SA(a), sizeof a), EADDRNOTAVAIL, "bind to an address that isn't ours");
    a = at("0.0.0.0", 0);
    a.sin_family = AF_UNSPEC;
    check(bind(s, SA(a), sizeof a) == 0, "bind AF_UNSPEC to 0.0.0.0");
    int p = port_of(s);
    check(p >= 32768 && p <= 60999, "port 0 picks an ephemeral port (32768-60999)");
    fails(bind(s, SA(a), sizeof a), EINVAL, "bind twice");
    int many[200], distinct = 1;
    for (int i = 0; i < 200; i++) many[i] = bound("127.0.0.1", 0);
    for (int i = 0; i < 200; i++) {
        if (many[i] < 0 || port_of(many[i]) == p) distinct = 0;
        for (int j = 0; j < i; j++) if (port_of(many[i]) == port_of(many[j])) distinct = 0;
    }
    check(distinct, "200 more get ports of their own");
    for (int i = 0; i < 200; i++) close(many[i]);
    close(s);

    s = bound("127.0.0.1", 5000);
    check(s >= 0 && is(name_of(s), "127.0.0.1", 5000), "bind to 127.0.0.1:5000");
    s2 = udp();
    a = at("127.0.0.1", 5000);
    fails(bind(s2, SA(a), sizeof a), EADDRINUSE, "another can't");
    a = at("0.0.0.0", 5000);
    fails(bind(s2, SA(a), sizeof a), EADDRINUSE, "...nor 0.0.0.0:5000");
    check(is(name_of(s2), "0.0.0.0", 0), "...and is left unbound");
    a = at("127.0.0.2", 5000);
    check(bind(s2, SA(a), sizeof a) == 0, "...but 127.0.0.2:5000 is free");
    close(s2);
    close(s);
    s = bound("127.0.0.1", 5000);
    check(s >= 0, "a closed socket's port is free again");
    s2 = udp();
    set(s2, SOL_SOCKET, SO_REUSEADDR, 1);
    a = at("127.0.0.1", 5000);
    fails(bind(s2, SA(a), sizeof a), EADDRINUSE, "SO_REUSEADDR on only one");
    set(s, SOL_SOCKET, SO_REUSEADDR, 1);
    check(bind(s2, SA(a), sizeof a) == 0, "SO_REUSEADDR on both: shared");
    int c = udp();
    to(c, "last", 4, "127.0.0.1", 5000);
    check(gets_text(s2, "last") && quiet(s), "...the last bound gets a datagram, the first doesn't");
    close(s);
    close(s2);

    int g[4], got = 0, all = 1;
    for (int i = 0; i < 4; i++) {
        g[i] = udp();
        set(g[i], SOL_SOCKET, SO_REUSEPORT, 1);
        a = at("127.0.0.1", 5001);
        if (bind(g[i], SA(a), sizeof a) != 0) all = 0;
    }
    check(all && opt(g[0], SOL_SOCKET, SO_REUSEPORT) == 1, "SO_REUSEPORT: four sockets on one port");
    s = udp();
    fails(bind(s, SA(a), sizeof a), EADDRINUSE, "...not one without it");
    close(s);
    for (int i = 0; i < 64; i++) {
        s = udp();
        to(s, "x", 1, "127.0.0.1", 5001);
        close(s);
    }
    sleep_ms(50);
    int used = 0;
    for (int i = 0; i < 4; i++) {
        char b[4];
        int mine = 0;
        while (recv(g[i], b, sizeof b, MSG_DONTWAIT) == 1) mine++;
        got += mine;
        used += mine > 0;
        close(g[i]);
    }
    check(got == 64 && used == 4, "...which share 64 senders' datagrams");

    s = bound("0.0.0.0", 5002);
    s2 = udp();
    set(s2, SOL_SOCKET, SO_REUSEADDR, 1);
    set(s, SOL_SOCKET, SO_REUSEADDR, 1);
    a = at("127.0.0.1", 5002);
    check(bind(s2, SA(a), sizeof a) == 0, "0.0.0.0:5002 and 127.0.0.1:5002");
    int s3 = bound("0.0.0.0", 0);
    to(c, "exact", 5, "127.0.0.1", 5002);
    check(gets_text(s2, "exact") && quiet(s), "...the exact address wins");
    to(c, "any", 3, "127.0.0.9", 5002);
    check(gets_text(s, "any") && quiet(s2), "...and 0.0.0.0 gets the rest");
    close(s3);
    close(s2);
    close(s);
    close(c);
}

// ---- data: sending and receiving ----

static void *send_later(void *arg) {
    sleep_ms(100);
    int s = udp();
    to(s, "late", 4, "127.0.0.1", *(int *)arg);
    close(s);
    return NULL;
}
static volatile sig_atomic_t signals;
static void on_signal(int sig) { (void)sig; signals++; }

static void data_part(void) {
    char buf[256];
    struct sockaddr_in from;
    int r = bound("127.0.0.1", 0), s = udp();
    int rp = port_of(r);
    fails(recv(r, buf, sizeof buf, MSG_DONTWAIT), EAGAIN, "recv with nothing there, MSG_DONTWAIT");
    check(to(s, "hello", 5, "127.0.0.1", rp) == 5, "sendto from an unbound socket");
    int sp = port_of(s);
    check(sp >= 32768 && name_of(s).sin_addr.s_addr == 0, "...which gets a port, and stays at 0.0.0.0");
    check(get(r, buf, sizeof buf, &from) == 5 && memcmp(buf, "hello", 5) == 0, "recvfrom");
    check(is(from, "127.0.0.1", sp), "...from 127.0.0.1 and that port");
    check(sendto(r, "back", 4, 0, SA(from), sizeof from) == 4 && get(s, buf, sizeof buf, &from) == 4 && is(from, "127.0.0.1", rp),
          "an answer to it");
    check(to(s, "", 0, "127.0.0.1", rp) == 0 && ready(r, 2000) == POLLIN, "an empty datagram is a datagram");
    int n = -1;
    check(ioctl(r, FIONREAD, &n) == 0 && n == 0, "...FIONREAD says 0");
    check(recv(r, buf, sizeof buf, MSG_DONTWAIT) == 0, "...recv says 0");
    fails(recv(r, buf, sizeof buf, MSG_DONTWAIT), EAGAIN, "...once");
    to(s, "one", 3, "127.0.0.1", rp);
    to(s, "three", 5, "127.0.0.1", rp);
    check(ready(r, 2000) && ioctl(r, FIONREAD, &n) == 0 && n == 3, "FIONREAD: the first one's length");
    check(recv(r, buf, sizeof buf, MSG_PEEK) == 3 && recv(r, buf, sizeof buf, 0) == 3, "MSG_PEEK leaves it");
    check(recv(r, buf, sizeof buf, 0) == 5, "boundaries are kept");
    to(s, "truncated", 9, "127.0.0.1", rp);
    check(ready(r, 2000) && recv(r, buf, 4, MSG_PEEK | MSG_TRUNC) == 9, "MSG_TRUNC: the real length");
    struct iovec iov[2] = {{buf, 2}, {buf + 10, 2}};
    struct msghdr m = {.msg_name = &from, .msg_namelen = sizeof from, .msg_iov = iov, .msg_iovlen = 2};
    check(recvmsg(r, &m, 0) == 4 && memcmp(buf, "tr", 2) == 0 && memcmp(buf + 10, "un", 2) == 0, "recvmsg into two pieces");
    check((m.msg_flags & MSG_TRUNC) && m.msg_namelen == sizeof from && is(from, "127.0.0.1", sp) && m.msg_controllen == 0,
          "...MSG_TRUNC in the flags, and the sender");
    fails(recv(r, buf, sizeof buf, MSG_DONTWAIT), EAGAIN, "...the rest is gone");
    struct sockaddr_in a = at("127.0.0.1", rp);
    struct iovec out[2] = {{"ab", 2}, {"cde", 3}};
    struct msghdr mo = {.msg_name = &a, .msg_namelen = sizeof a, .msg_iov = out, .msg_iovlen = 2};
    check(sendmsg(s, &mo, 0) == 5 && gets_text(r, "abcde"), "sendmsg from two pieces");

    fails(send(s, "x", 1, 0), EDESTADDRREQ, "send, not connected");
    fails(write(s, "x", 1), EDESTADDRREQ, "write, not connected");
    fails(to(s, "x", 1, "127.0.0.1", 0), EINVAL, "sendto port 0");
    fails(sendto(s, "x", 1, 0, SA(a), 15), EINVAL, "sendto a short address");
    fails(sendto(s, "x", 1, 0, SA(a), 0), EINVAL, "sendto an address of no length");
    fails(sendto(s, "x", 1, MSG_OOB, SA(a), sizeof a), EOPNOTSUPP, "sendto MSG_OOB");
    a.sin_family = AF_UNIX;
    fails(sendto(s, "x", 1, 0, SA(a), sizeof a), EAFNOSUPPORT, "sendto another family");
    a.sin_family = AF_UNSPEC;
    check(sendto(s, "u", 1, 0, SA(a), sizeof a) == 1 && gets_text(r, "u"), "sendto AF_UNSPEC is AF_INET");
    fails(to(s, NULL, 5, "127.0.0.1", rp), EFAULT, "sendto from a bad pointer");

    static char big[70000], in[70000];
    for (size_t i = 0; i < sizeof big; i++) big[i] = (char)(i * 7 + i / 256);
    check(to(s, big, 65507, "127.0.0.1", rp) == 65507 && get(r, in, sizeof in, NULL) == 65507 && memcmp(big, in, 65507) == 0,
          "65507 bytes, the most there is");
    fails(to(s, big, 65508, "127.0.0.1", rp), EMSGSIZE, "65508");
    fails(to(s, big, 65536, "127.0.0.1", rp), EMSGSIZE, "65536");
    int odd = 1;
    for (int len = 1; len < 40; len++)
        if (to(s, big + len, len, "127.0.0.1", rp) != len || get(r, in, sizeof in, NULL) != len || memcmp(big + len, in, len)) odd = 0;
    check(odd, "every length from 1 to 39");

    pthread_t t;
    long long start = now_ms();
    pthread_create(&t, NULL, send_later, &rp);
    check(recv(r, buf, sizeof buf, 0) == 4 && now_ms() - start >= 80, "a blocking recv waits for one");
    pthread_join(t, NULL);
    check(read(r, buf, 0) == 0, "read of 0 bytes doesn't wait");

    // A full receive buffer drops what's too much, and says nothing.
    set(r, SOL_SOCKET, SO_RCVBUF, 4096);
    int fine = 1, count = 0;
    for (int i = 0; i < 100; i++) if (to(s, big, 1000, "127.0.0.1", rp) != 1000) fine = 0;
    sleep_ms(50);
    while (recv(r, in, sizeof in, MSG_DONTWAIT) == 1000) count++;
    check(fine && count > 0 && count < 20, "a full receive buffer drops datagrams quietly");
    check(to(s, big, 30000, "127.0.0.1", rp) == 30000 && get(r, in, sizeof in, NULL) == 30000, "...but an empty one takes any one datagram");

    // SO_RCVTIMEO, and signals.
    struct timeval tv = {0, 150000}, tv2 = {9, 9};
    socklen_t len = sizeof tv2;
    check(setsockopt(r, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv) == 0 && getsockopt(r, SOL_SOCKET, SO_RCVTIMEO, &tv2, &len) == 0 &&
              len == sizeof tv2 && tv2.tv_sec == 0 && tv2.tv_usec == 150000, "SO_RCVTIMEO of 150 ms, read back");
    start = now_ms();
    fails(recv(r, buf, sizeof buf, 0), EAGAIN, "recv then gives up");
    long long took = now_ms() - start;
    check(took >= 145 && took < 600, "...after 150 ms");
    struct sigaction act = {.sa_handler = on_signal, .sa_flags = SA_RESTART};
    sigaction(SIGALRM, &act, NULL);
    struct itimerval it = {{0, 0}, {0, 50000}};
    tv.tv_sec = 1;
    setsockopt(r, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
    setitimer(ITIMER_REAL, &it, NULL);
    fails(recv(r, buf, sizeof buf, 0), EINTR, "with a timeout, a signal is EINTR even with SA_RESTART");
    tv.tv_sec = 0;
    tv.tv_usec = 1000000;
    fails(setsockopt(r, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv), EDOM, "a timeout of 1000000 us");
    fails(setsockopt(r, SOL_SOCKET, SO_RCVTIMEO, &tv, 8), EINVAL, "a short timeval");
    tv.tv_sec = -1;
    tv.tv_usec = 0;
    check(setsockopt(r, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv) == 0, "a negative timeout");
    fails(recv(r, buf, sizeof buf, 0), EAGAIN, "...doesn't wait at all");
    tv.tv_sec = 0;
    setsockopt(r, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
    setitimer(ITIMER_REAL, &it, NULL);
    pthread_create(&t, NULL, send_later, &rp);
    signals = 0;
    check(recv(r, buf, sizeof buf, 0) == 4 && signals <= 1, "timeout 0 waits, and SA_RESTART goes on waiting");
    pthread_join(t, NULL);

    // epoll, edge-triggered.
    int e = epoll_create1(0);
    struct epoll_event ev = {.events = EPOLLIN | EPOLLET, .data.fd = r}, evs[4];
    epoll_ctl(e, EPOLL_CTL_ADD, r, &ev);
    check(epoll_wait(e, evs, 4, 50) == 0, "epoll: nothing yet");
    to(s, "a", 1, "127.0.0.1", rp);
    check(epoll_wait(e, evs, 4, 2000) == 1 && evs[0].events == EPOLLIN, "...a datagram is EPOLLIN");
    check(epoll_wait(e, evs, 4, 50) == 0, "...once, with EPOLLET");
    to(s, "b", 1, "127.0.0.1", rp);
    check(epoll_wait(e, evs, 4, 2000) == 1, "...again for the next");
    close(e);
    close(r);
    close(s);
}

// ---- connect ----

static void connect_part(void) {
    char buf[64];
    struct sockaddr_in a, from;
    socklen_t len = sizeof a;
    int r = bound("127.0.0.1", 0), s = udp(), other = bound("127.0.0.1", 0);
    int rp = port_of(r);
    fails(getpeername(s, SA(a), &len), ENOTCONN, "getpeername, not connected");
    a = at("127.0.0.1", rp);
    fails(connect(s, SA(a), 15), EINVAL, "connect with a short address");
    fails(connect(s, SA(a), 1), EINVAL, "...or no family");
    a.sin_family = AF_UNIX;
    fails(connect(s, SA(a), sizeof a), EAFNOSUPPORT, "connect with another family");
    check(conn(s, "127.0.0.1", rp) == 0, "connect");
    len = sizeof a;
    check(getpeername(s, SA(a), &len) == 0 && is(a, "127.0.0.1", rp) && len == 16, "getpeername");
    int sp = port_of(s);
    check(sp >= 32768 && is(name_of(s), "127.0.0.1", sp), "...and it's bound, to 127.0.0.1 and a port");
    a = at("127.0.0.1", 0);
    fails(bind(s, SA(a), sizeof a), EINVAL, "bind once connected");
    check(send(s, "s", 1, 0) == 1 && gets_text(r, "s"), "send");
    check(write(s, "write", 5) == 5 && gets_text(r, "write"), "write");
    struct iovec iov[2] = {{"wr", 2}, {"itev", 4}};
    check(writev(s, iov, 2) == 6 && gets_text(r, "writev"), "writev");
    to(other, "stranger", 8, "127.0.0.1", sp);
    check(quiet(s), "a datagram from anyone else doesn't get in");
    to(r, "friend", 6, "127.0.0.1", sp);
    check(ready(s, 2000) && read(s, buf, sizeof buf) == 6, "one from the peer does");
    check(to(s, "aside", 5, "127.0.0.1", port_of(other)) == 5 && get(other, buf, sizeof buf, &from) == 5 && is(from, "127.0.0.1", sp),
          "sendto somewhere else still works");
    check(conn(s, "127.0.0.1", port_of(other)) == 0 && port_of(s) == sp && send(s, "2", 1, 0) == 1 && gets_text(other, "2"),
          "connect again, elsewhere, with the same port");
    check(disconnect(s) == 0, "connect to AF_UNSPEC");
    check(is(name_of(s), "0.0.0.0", 0), "...forgets the peer, the address and the port");
    fails(getpeername(s, SA(a), &len), ENOTCONN, "...getpeername");
    fails(send(s, "x", 1, 0), EDESTADDRREQ, "...send");
    check(port_of(s) >= 32768, "...(the send gave it a port again)");
    close(s);
    s = bound("127.0.0.1", 5010);
    check(conn(s, "127.0.0.1", rp) == 0 && disconnect(s) == 0 && is(name_of(s), "127.0.0.1", 5010), "a bound socket keeps its name");
    close(s);
    s = bound("0.0.0.0", 5011);
    conn(s, "127.0.0.1", rp);
    check(is(name_of(s), "127.0.0.1", 5011) && disconnect(s) == 0 && is(name_of(s), "0.0.0.0", 5011),
          "bound to 0.0.0.0:5011, it takes an address and gives it back");
    to(other, "open", 4, "127.0.0.3", 5011);
    check(gets_text(s, "open"), "...and hears everyone again");
    close(s);

    // A connected socket is chosen over one that isn't.
    s = bound("127.0.0.1", 5012);
    int s2 = udp();
    set(s, SOL_SOCKET, SO_REUSEADDR, 1);
    set(s2, SOL_SOCKET, SO_REUSEADDR, 1);
    a = at("127.0.0.1", 5012);
    bind(s2, SA(a), sizeof a);
    conn(s, "127.0.0.1", rp);
    to(r, "conn", 4, "127.0.0.1", 5012);
    to(other, "any", 3, "127.0.0.1", 5012);
    check(gets_text(s, "conn") && gets_text(s2, "any") && quiet(s) && quiet(s2), "the connected socket gets its peer's, another the rest");
    close(s);
    close(s2);

    s = udp();
    check(conn(s, "0.0.0.0", rp) == 0, "connect to 0.0.0.0");
    len = sizeof a;
    getpeername(s, SA(a), &len);
    check(is(a, "127.0.0.1", rp), "...is 127.0.0.1");
    close(s);
    s = udp();
    check(conn(s, "127.0.0.1", 0) == 0, "connect to port 0");
    fails(getpeername(s, SA(a), &len), ENOTCONN, "...getpeername");
    close(s);

    // To itself.
    s = bound("127.0.0.1", 0);
    conn(s, "127.0.0.1", port_of(s));
    check(send(s, "me", 2, 0) == 2 && gets_text(s, "me"), "a socket connected to itself");
    close(s);

    // shutdown.
    s = udp();
    fails(shutdown(s, SHUT_RDWR), ENOTCONN, "shutdown, not connected");
    close(s);
    s = udp();
    conn(s, "127.0.0.1", rp);
    fails(shutdown(s, 3), EINVAL, "shutdown(3)");
    check(shutdown(s, SHUT_WR) == 0, "shutdown(SHUT_WR)");
    signals = 0;
    signal(SIGPIPE, on_signal);
    fails(send(s, "x", 1, 0), EPIPE, "...send");
    check(signals == 0, "...without SIGPIPE");
    check(shutdown(s, SHUT_RD) == 0 && recv(s, buf, sizeof buf, 0) == 0, "shutdown(SHUT_RD): recv is 0");
    fails(recv(s, buf, sizeof buf, MSG_DONTWAIT), EAGAIN, "...but with MSG_DONTWAIT");
    len = sizeof a;
    memset(&a, 0x55, sizeof a);
    check(recvfrom(s, buf, sizeof buf, 0, SA(a), &len) == 0 && len == 0, "...recvfrom gives no address");
    struct pollfd p = {s, POLLIN | POLLOUT | POLLRDHUP, 0};
    check(poll(&p, 1, 0) == 1 && p.revents == (POLLIN | POLLOUT | POLLRDHUP | POLLHUP), "...poll: IN, OUT, RDHUP, HUP");
    close(s);

    // Shared across fork.
    s = udp();
    conn(s, "127.0.0.1", rp);
    pid_t pid = fork();
    if (pid == 0) {
        send(s, "child", 5, 0);
        _exit(0);
    }
    waitpid(pid, NULL, 0);
    check(gets_text(r, "child"), "a child sends on its parent's socket");
    close(s);
    close(other);
    close(r);
}

// ---- errors: ICMP port unreachable ----

static int closed_port(void) {
    int s = bound("127.0.0.1", 0), p = port_of(s);
    close(s);
    return p;
}

static void errors_part(void) {
    char buf[64];
    int gone = closed_port();
    int s = udp();
    conn(s, "127.0.0.1", gone);
    check(send(s, "x", 1, 0) == 1, "send to a closed port");
    struct pollfd p = {s, POLLIN, 0};
    check(poll(&p, 1, 2000) == 1 && (p.revents & POLLERR), "...poll: POLLERR");
    fails(recv(s, buf, sizeof buf, 0), ECONNREFUSED, "...recv");
    fails(recv(s, buf, sizeof buf, MSG_DONTWAIT), EAGAIN, "...once");
    send(s, "x", 1, 0);
    sleep_ms(50);
    fails(send(s, "y", 1, 0), ECONNREFUSED, "the next send tells too");
    sleep_ms(50);
    check(opt(s, SOL_SOCKET, SO_ERROR) == 0, "...and wasn't sent");
    check(send(s, "z", 1, 0) == 1, "...the one after is");
    sleep_ms(50);
    check(opt(s, SOL_SOCKET, SO_ERROR) == ECONNREFUSED && opt(s, SOL_SOCKET, SO_ERROR) == 0, "SO_ERROR gives it and clears it");
    struct timeval tv = {2, 0};
    setsockopt(s, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
    pid_t pid = fork();
    if (pid == 0) {
        sleep_ms(100);
        send(s, "w", 1, 0);
        _exit(0);
    }
    fails(recv(s, buf, sizeof buf, 0), ECONNREFUSED, "a recv already waiting");
    waitpid(pid, NULL, 0);
    close(s);
    s = udp();
    to(s, "x", 1, "127.0.0.1", gone);
    sleep_ms(50);
    check(opt(s, SOL_SOCKET, SO_ERROR) == 0 && to(s, "x", 1, "127.0.0.1", gone) == 1, "an unconnected socket isn't told");
    close(s);
    s = udp();
    conn(s, "10.0.2.15", gone);
    send(s, "x", 1, 0);
    check((ready(s, 2000) & POLLERR) && opt(s, SOL_SOCKET, SO_ERROR) == ECONNREFUSED, "the same through 10.0.2.15");
    close(s);

    // Hand-made ICMP: soft errors are ignored, hard ones aren't.
    int raw = socket(AF_INET, SOCK_RAW, IPPROTO_ICMP);
    if (raw < 0) { check(0, "a raw socket (run as root)"); return; }
    int peer = bound("127.0.0.1", 0);
    s = udp();
    conn(s, "127.0.0.1", port_of(peer));
    struct { uint8_t type, code; int err; const char *what; } cases[] = {
        {3, 0, 0, "ICMP net unreachable: soft"}, {3, 1, 0, "ICMP host unreachable: soft"},
        {3, 2, ENOPROTOOPT, "ICMP protocol unreachable: ENOPROTOOPT"}, {3, 3, ECONNREFUSED, "ICMP port unreachable: ECONNREFUSED"},
        {3, 7, EHOSTDOWN, "ICMP host unknown: EHOSTDOWN"}, {3, 13, EHOSTUNREACH, "ICMP filtered: EHOSTUNREACH"},
        {11, 0, 0, "ICMP time exceeded: soft"}, {12, 0, EPROTO, "ICMP parameter problem: EPROTO"},
    };
    for (unsigned i = 0; i < sizeof cases / sizeof cases[0]; i++) {
        uint8_t m[36] = {cases[i].type, cases[i].code};
        m[8] = 0x45; m[11] = 28; m[16] = 64; m[17] = IPPROTO_UDP;
        memcpy(m + 20, "\x7f\0\0\x01\x7f\0\0\x01", 8);
        uint16_t sp = htons(port_of(s)), dp = htons(port_of(peer));
        memcpy(m + 28, &sp, 2); memcpy(m + 30, &dp, 2); m[33] = 8;
        uint32_t sum = 0;
        for (int k = 0; k < 36; k += 2) sum += (m[k] << 8) | m[k + 1];
        while (sum >> 16) sum = (sum & 0xffff) + (sum >> 16);
        m[2] = (uint8_t)(~sum >> 8); m[3] = (uint8_t)~sum;
        to(raw, m, sizeof m, "127.0.0.1", 0);
        sleep_ms(30);
        check(opt(s, SOL_SOCKET, SO_ERROR) == cases[i].err, cases[i].what);
    }

    // Raw datagrams with wrong lengths or checksums don't arrive.
    int ru = socket(AF_INET, SOCK_RAW, IPPROTO_UDP);
    int pp = port_of(peer);
    uint8_t d[12] = {0x30, 0x39, pp >> 8, pp, 0, 12, 0, 0, 'r', 'a', 'w', '!'};
    to(ru, d, sizeof d, "127.0.0.1", 0);
    struct sockaddr_in from;
    check(get(peer, buf, sizeof buf, &from) == 4 && is(from, "127.0.0.1", 12345), "a raw datagram without a checksum arrives");
    d[5] = 10;
    to(ru, d, sizeof d, "127.0.0.1", 0);
    check(get(peer, buf, sizeof buf, NULL) == 2, "...a UDP length shorter than the packet cuts it");
    d[5] = 13;
    to(ru, d, sizeof d, "127.0.0.1", 0);
    check(quiet(peer), "...a longer one drops it");
    d[5] = 12; d[6] = 0x12; d[7] = 0x34;
    to(ru, d, sizeof d, "127.0.0.1", 0);
    check(quiet(peer), "...as does a wrong checksum");
    // What a UDP socket sends, seen whole.
    close(ru);
    ru = socket(AF_INET, SOCK_RAW, IPPROTO_UDP);
    send(s, "odd", 3, 0);
    uint8_t w[64];
    int ok = get(ru, w, sizeof w, NULL) == 31 && w[25] == 11 && (w[26] | w[27]) != 0 && w[6] == 0x40 && w[8] == 64;
    // (Not whether it's right: over the loopback Linux leaves the sum for
    // a card to finish.)
    check(ok, "on the wire: the length, a checksum, DF, TTL 64");
    close(ru);
    close(raw);
    close(peer);
    close(s);
}

// ---- options ----

static void options_part(void) {
    int s = udp();
    check(opt(s, SOL_SOCKET, SO_REUSEADDR) == 0 && opt(s, SOL_SOCKET, SO_REUSEPORT) == 0 && opt(s, SOL_SOCKET, SO_BROADCAST) == 0,
          "SO_REUSEADDR, SO_REUSEPORT and SO_BROADCAST start off");
    check(opt(s, SOL_SOCKET, SO_RCVBUF) == 212992 && opt(s, SOL_SOCKET, SO_SNDBUF) == 212992, "buffers of 212992");
    check(set(s, SOL_SOCKET, SO_RCVBUF, 10000) == 0 && opt(s, SOL_SOCKET, SO_RCVBUF) == 20000, "SO_RCVBUF is doubled");
    check(opt(s, IPPROTO_IP, IP_TTL) == 64 && set(s, IPPROTO_IP, IP_TTL, 5) == 0 && opt(s, IPPROTO_IP, IP_TTL) == 5, "IP_TTL");
    check(opt(s, IPPROTO_IP, IP_MTU_DISCOVER) == IP_PMTUDISC_WANT, "IP_MTU_DISCOVER starts as WANT");
    check(opt(s, IPPROTO_IP, IP_MULTICAST_TTL) == 1 && opt(s, IPPROTO_IP, IP_MULTICAST_LOOP) == 1, "IP_MULTICAST_TTL and LOOP start at 1");
    fails(set(s, IPPROTO_IP, IP_HDRINCL, 1), ENOPROTOOPT, "IP_HDRINCL");
    fails(set(s, IPPROTO_UDP, 99, 1), ENOPROTOOPT, "an unknown UDP option");
    fails(opt(s, IPPROTO_UDP, 99) < 0 ? (errno = ENOPROTOOPT, -1) : 0, ENOPROTOOPT, "...reading it");
    fails(setsockopt(s, IPPROTO_UDP, UDP_CORK, "", 1), EINVAL, "UDP_CORK, too short");
    fails(set(s, IPPROTO_TCP, 1, 1), ENOPROTOOPT, "a TCP option");
    check(opt(s, SOL_SOCKET, 11) == 0 && set(s, SOL_SOCKET, 11, 1) == 0 && opt(s, SOL_SOCKET, 11) == 1, "SO_NO_CHECK");
    int ru = socket(AF_INET, SOCK_RAW, IPPROTO_UDP), r = bound("127.0.0.1", 0);
    uint8_t w[64];
    if (ru >= 0) {
        to(s, "nock", 4, "127.0.0.1", port_of(r));
        check(get(ru, w, sizeof w, NULL) == 32 && (w[26] | w[27]) == 0 && w[8] == 5, "...sends no checksum (and TTL 5)");
        check(gets_text(r, "nock"), "...which arrives");
        set(s, IPPROTO_IP, IP_MTU_DISCOVER, IP_PMTUDISC_DONT);
        to(s, "nodf", 4, "127.0.0.1", port_of(r));
        check(get(ru, w, sizeof w, NULL) == 32 && w[6] == 0, "IP_PMTUDISC_DONT: no DF");
        close(ru);
    }
    close(r);
    close(s);
}

// ---- cork: one datagram from several sends ----

static void cork_part(void) {
    int r = bound("127.0.0.1", 0), other = bound("127.0.0.1", 0), s = udp();
    struct sockaddr_in a = at("127.0.0.1", port_of(r)), b = at("127.0.0.1", port_of(other));
    check(sendto(s, "ab", 2, MSG_MORE, SA(a), sizeof a) == 2 && quiet(r), "MSG_MORE holds what's sent");
    check(send(s, "cd", 2, MSG_MORE) == 2 && quiet(r), "...and more, with no address");
    check(sendto(s, "ef", 2, 0, SA(b), sizeof b) == 2 && gets_text(r, "abcdef") && quiet(other), "...until one without it, all to the first address");
    check(set(s, IPPROTO_UDP, UDP_CORK, 1) == 0 && opt(s, IPPROTO_UDP, UDP_CORK) == 1, "UDP_CORK");
    sendto(s, "x", 1, 0, SA(a), sizeof a);
    sendto(s, "yz", 2, 0, SA(a), sizeof a);
    check(quiet(r), "...holds too");
    check(set(s, IPPROTO_UDP, UDP_CORK, 0) == 0 && gets_text(r, "xyz") && quiet(r), "...until it's off");
    static char big[40000];
    check(sendto(s, big, 40000, MSG_MORE, SA(a), sizeof a) == 40000, "MSG_MORE with 40000 bytes");
    fails(sendto(s, big, 40000, 0, SA(a), sizeof a), EMSGSIZE, "...and 40000 more");
    check(quiet(r) && sendto(s, "new", 3, 0, SA(b), sizeof b) == 3 && gets_text(other, "new"), "...which drops it all");
    close(s);
    close(r);
    close(other);
}

// ---- route: through the card's 10.0.2.15/24 ----

static void route_part(void) {
    char buf[64];
    struct sockaddr_in from;
    int s = udp();
    check(conn(s, "10.0.2.2", 53) == 0 && name_of(s).sin_addr.s_addr == at("10.0.2.15", 0).sin_addr.s_addr, "connect to the gateway, from 10.0.2.15");
    close(s);
    s = udp();
    check(conn(s, "1.1.1.1", 53) == 0 && name_of(s).sin_addr.s_addr == at("10.0.2.15", 0).sin_addr.s_addr, "...and to the internet");
    close(s);
    int r = bound("0.0.0.0", 5020);
    s = udp();
    to(s, "own", 3, "10.0.2.15", 5020);
    check(get(r, buf, sizeof buf, &from) == 3 && from.sin_addr.s_addr == at("10.0.2.15", 0).sin_addr.s_addr, "to our own address, from it");
    close(s);
    s = bound("10.0.2.15", 0);
    to(s, "self", 4, "0.0.0.0", 5020);
    check(get(r, buf, sizeof buf, &from) == 4 && from.sin_addr.s_addr == at("10.0.2.15", 0).sin_addr.s_addr,
          "bound to 10.0.2.15, sending to 0.0.0.0 is to itself");
    close(s);
    s = udp();
    fails(to(s, "b", 1, "255.255.255.255", 5020), EACCES, "a broadcast without SO_BROADCAST");
    fails(conn(s, "10.0.2.255", 5020), EACCES, "...connect");
    set(s, SOL_SOCKET, SO_BROADCAST, 1);
    int r2 = udp(), lo = bound("127.0.0.1", 5021), me = bound("10.0.2.15", 5022);
    set(r, SOL_SOCKET, SO_REUSEADDR, 1);
    set(r2, SOL_SOCKET, SO_REUSEADDR, 1);
    struct sockaddr_in a = at("0.0.0.0", 5020);
    bind(r2, SA(a), sizeof a);
    check(to(s, "all", 3, "255.255.255.255", 5020) == 3, "a broadcast with it");
    check(gets_text(r, "all") && gets_text(r2, "all"), "...every socket on the port here hears it");
    check(to(s, "net", 3, "10.0.2.255", 5020) == 3 && gets_text(r, "net") && gets_text(r2, "net"), "...and one to 10.0.2.255");
    to(s, "all", 3, "255.255.255.255", 5021);
    to(s, "all", 3, "255.255.255.255", 5022);
    check(quiet(lo) && quiet(me), "...but not one bound to an address");
    int bc = bound("10.0.2.255", 5023);
    check(bc >= 0, "bind to the broadcast address");
    to(s, "net", 3, "10.0.2.255", 5023);
    check(gets_text(bc, "net"), "...gets broadcasts to it");
    to(s, "one", 3, "10.0.2.15", 5023);
    check(quiet(bc), "...and nothing else");
    sleep_ms(20);
    check(opt(s, SOL_SOCKET, SO_ERROR) == 0, "a broadcast to nobody is no error");
    close(bc);
    close(me);
    close(lo);
    close(r2);
    close(r);
    close(s);
}

// ---- hosts: /etc/hosts and numeric names (named only: needs the files) ----

static int resolves(const char *name, const char *want) {
    struct addrinfo hints = {.ai_family = AF_INET, .ai_socktype = SOCK_DGRAM}, *res;
    int e = getaddrinfo(name, "53", &hints, &res);
    if (e != 0) {
        printf("udptest:   (%s: %s)\n", name, gai_strerror(e));
        return 0;
    }
    struct sockaddr_in a = *(struct sockaddr_in *)res->ai_addr;
    char text[32];
    inet_ntop(AF_INET, &a.sin_addr, text, sizeof text);
    printf("udptest:   (%s is %s)\n", name, text);
    freeaddrinfo(res);
    return want == NULL || is(a, want, 53);
}

static void hosts_part(void) {
    check(resolves("10.1.2.3", "10.1.2.3"), "getaddrinfo of a number");
    check(resolves("localhost", "127.0.0.1"), "localhost, from /etc/hosts");
    check(resolves("velora", "10.0.2.15"), "velora, from /etc/hosts");
}

// ---- wire (named only): DNS through QEMU's resolver ----

static void wire_part(void) {
    uint8_t q[] = {0x12, 0x34, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 3, 'o', 'n', 'e', 3, 'o', 'n', 'e', 3, 'o', 'n', 'e', 3, 'o', 'n', 'e', 0, 0, 1, 0, 1};
    uint8_t in[600];
    struct sockaddr_in from;
    int s = udp();
    check(to(s, q, sizeof q, "10.0.2.3", 53) == sizeof q, "a DNS query to 10.0.2.3");
    socklen_t len = sizeof from;
    ssize_t n = ready(s, 5000) ? recvfrom(s, in, sizeof in, 0, SA(from), &len) : -1;
    check(n > (ssize_t)sizeof q && in[0] == 0x12 && in[1] == 0x34 && (in[2] & 0x80) && is(from, "10.0.2.3", 53), "...is answered");
    close(s);
    check(resolves("one.one.one.one", NULL), "getaddrinfo(one.one.one.one)");
    check(resolves("example.com", NULL), "getaddrinfo(example.com)");
    struct addrinfo *res;
    check(getaddrinfo("no-such-name.invalid", NULL, NULL, &res) == EAI_NONAME, "a name that doesn't exist: EAI_NONAME");
    struct addrinfo hints = {.ai_socktype = SOCK_STREAM};
    check(getaddrinfo("example.com", "80", &hints, &res) == 0 && res->ai_family == AF_INET, "asked for any family, IPv4 comes first");
}

int main(int argc, char **argv) {
    static const struct { const char *name; void (*run)(void); int named_only; } parts[] = {
        {"ports", ports_part, 0}, {"data", data_part, 0}, {"connect", connect_part, 0}, {"errors", errors_part, 0},
        {"options", options_part, 0}, {"cork", cork_part, 0}, {"route", route_part, 0}, {"hosts", hosts_part, 1}, {"wire", wire_part, 1},
    };
    for (unsigned i = 0; i < sizeof parts / sizeof parts[0]; i++) {
        int chosen = 0;
        for (int a = 1; a < argc; a++) chosen |= strcmp(argv[a], parts[i].name) == 0;
        if ((argc < 2 && !parts[i].named_only) || chosen) parts[i].run();
    }
    puts(failures ? "udptest: FAILED" : "udptest: OK");
    return failures != 0;
}
