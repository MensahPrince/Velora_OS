// tcptest: the third networking round (tcp.md). TCP sockets on the
// loopback, against Linux: binding and listening, connecting (blocking
// and not), accepting, sending and receiving, bulk data both ways,
// shutdown and close and resets, errors, options, poll and epoll; and,
// only when named, an HTTP request over the wire. Prints one line per
// check and "tcptest: OK" if every one passed; `tcptest NAME` runs one
// part: listen, connect, data, bulk, close, options, poll, route or wire.
// `tcptest serve PORT` and `tcptest fetch IP PORT BYTES` are the two ends
// of a transfer with another machine.
//
// On Linux it wants the addresses Velora has, in a network namespace of
// its own, as nettest does:
//   unshare -rn sh -c 'ip link set lo up; ip link add eth0 type dummy;
//     ip addr add 10.0.2.15/24 dev eth0; ip link set eth0 up;
//     ip route add default via 10.0.2.2; ./tcptest'
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <netdb.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/ioctl.h>
#include <sys/sendfile.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define SA(a) ((struct sockaddr *)&(a))
#ifndef SIOCOUTQ
#define SIOCOUTQ TIOCOUTQ
#endif

static int failures;

static void check(int ok, const char *what) {
    printf("tcptest: %-62s %s\n", what, ok ? "ok" : "FAILED");
    fflush(stdout);
    if (!ok) failures++;
}

static void fails(long ret, int err, const char *what) {
    int got = errno;
    char line[160];
    snprintf(line, sizeof line, "%s: %s", what, strerror(err));
    check(ret == -1 && got == err, line);
    if (!(ret == -1 && got == err)) printf("tcptest:   (returned %ld, errno %d)\n", ret, ret == -1 ? got : 0);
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
static int tcp(void) { return socket(AF_INET, SOCK_STREAM, 0); }
static struct sockaddr_in name_of(int s) {
    struct sockaddr_in a = {0};
    socklen_t len = sizeof a;
    getsockname(s, SA(a), &len);
    return a;
}
static int port_of(int s) { return ntohs(name_of(s).sin_port); }
static int bind_to(int s, const char *ip, uint16_t port) {
    struct sockaddr_in a = at(ip, port);
    return bind(s, SA(a), sizeof a);
}
static int conn(int s, const char *ip, uint16_t port) {
    struct sockaddr_in a = at(ip, port);
    return connect(s, SA(a), sizeof a);
}
static int listener(const char *ip, uint16_t port, int backlog) {
    int s = tcp(), on = 1;
    setsockopt(s, SOL_SOCKET, SO_REUSEADDR, &on, sizeof on);
    if (bind_to(s, ip, port) != 0 || listen(s, backlog) != 0) { close(s); return -1; }
    return s;
}
static void nonblock(int s, int on) { ioctl(s, FIONBIO, &on); }
static int revents(int fd, int events, int ms) {
    struct pollfd p = {fd, events, 0};
    return poll(&p, 1, ms) == 1 ? p.revents : 0;
}
static int opt(int s, int level, int name) {
    int v = -12345;
    socklen_t len = sizeof v;
    if (getsockopt(s, level, name, &v, &len) != 0) return -errno;
    return v;
}
static int set(int s, int level, int name, int v) { return setsockopt(s, level, name, &v, sizeof v); }
static int state_of(int s) {
    struct tcp_info info = {0};
    socklen_t len = sizeof info;
    return getsockopt(s, IPPROTO_TCP, TCP_INFO, &info, &len) == 0 ? info.tcpi_state : -1;
}
// A connected pair over the loopback: *a connected, *b accepted.
static void pair(int *a, int *b) {
    int l = listener("127.0.0.1", 0, 5);
    *a = tcp();
    conn(*a, "127.0.0.1", port_of(l));
    *b = accept(l, NULL, NULL);
    close(l);
}
static int gets_text(int s, const char *text) {
    char buf[256];
    size_t want = strlen(text);
    return (revents(s, POLLIN, 2000) & POLLIN) && recv(s, buf, want, MSG_WAITALL) == (ssize_t)want && memcmp(buf, text, want) == 0;
}
static int closed_port(void) {
    int s = tcp();
    bind_to(s, "127.0.0.1", 0);
    int p = port_of(s);
    close(s);
    return p;
}
static volatile sig_atomic_t signals;
static void on_signal(int sig) { (void)sig; signals++; }
static void catch(int sig, int flags) {
    struct sigaction act = {.sa_handler = on_signal, .sa_flags = flags};
    sigaction(sig, &act, NULL);
    signals = 0;
}

// ---- listen: making, binding, listening, accepting ----

static void listen_part(void) {
    int s = tcp();
    check(s >= 0 && opt(s, SOL_SOCKET, SO_TYPE) == SOCK_STREAM && opt(s, SOL_SOCKET, SO_PROTOCOL) == IPPROTO_TCP, "socket(AF_INET, SOCK_STREAM, 0)");
    int f = socket(AF_INET, SOCK_STREAM | SOCK_CLOEXEC | SOCK_NONBLOCK, IPPROTO_TCP);
    check(f >= 0 && (fcntl(f, F_GETFL) & O_NONBLOCK) && (fcntl(f, F_GETFD) & FD_CLOEXEC), "IPPROTO_TCP, with both flags");
    close(f);
    fails(accept(s, NULL, NULL), EINVAL, "accept, not listening");
    struct sockaddr_in a = at("127.0.0.1", 0);
    socklen_t len = sizeof a;
    fails(getpeername(s, SA(a), &len), ENOTCONN, "getpeername, not connected");
    fails(bind_to(s, "8.8.8.8", 0), EADDRNOTAVAIL, "bind to an address that isn't ours");
    check(bind_to(s, "127.0.0.1", 6000) == 0 && is(name_of(s), "127.0.0.1", 6000), "bind to 127.0.0.1:6000");
    fails(bind_to(s, "127.0.0.1", 6001), EINVAL, "bind twice");
    int s2 = tcp();
    fails(bind_to(s2, "127.0.0.1", 6000), EADDRINUSE, "another can't");
    fails(bind_to(s2, "0.0.0.0", 6000), EADDRINUSE, "...nor 0.0.0.0:6000");
    set(s2, SOL_SOCKET, SO_REUSEADDR, 1);
    set(s, SOL_SOCKET, SO_REUSEADDR, 1);
    check(bind_to(s2, "127.0.0.1", 6000) == 0, "SO_REUSEADDR on both: bound");
    check(opt(s, SOL_SOCKET, SO_ACCEPTCONN) == 0 && listen(s, 5) == 0 && opt(s, SOL_SOCKET, SO_ACCEPTCONN) == 1, "listen");
    fails(listen(s2, 5), EADDRINUSE, "...only one can listen");
    int s3 = tcp();
    set(s3, SOL_SOCKET, SO_REUSEADDR, 1);
    fails(bind_to(s3, "127.0.0.1", 6000), EADDRINUSE, "...and no one binds beside a listener");
    close(s3);
    close(s2);
    check(listen(s, 10) == 0, "listen again changes the backlog");
    check(state_of(s) == TCP_LISTEN, "TCP_INFO: listening");
    fails(conn(s, "127.0.0.1", 6000), EISCONN, "connect a listening socket");
    char c;
    fails(recv(s, &c, 1, 0), ENOTCONN, "recv on a listening socket");
    catch(SIGPIPE, 0);
    fails(send(s, "x", 1, 0), EPIPE, "send on a listening socket");
    check(signals == 1, "...with SIGPIPE");
    nonblock(s, 1);
    fails(accept(s, NULL, NULL), EAGAIN, "accept, nobody there");
    check(revents(s, POLLIN | POLLOUT, 0) == 0, "...poll says nothing");
    int cl = tcp();
    check(conn(cl, "127.0.0.1", 6000) == 0, "connect");
    check(revents(s, POLLIN | POLLOUT, 2000) == POLLIN, "...poll: the listener has POLLIN");
    len = sizeof a;
    int sv = accept4(s, SA(a), &len, SOCK_CLOEXEC);
    check(sv >= 0 && len == 16 && is(a, "127.0.0.1", port_of(cl)), "accept4 gives the client's address");
    check((fcntl(sv, F_GETFD) & FD_CLOEXEC) && !(fcntl(sv, F_GETFL) & O_NONBLOCK), "...its flags, and not the listener's O_NONBLOCK");
    check(is(name_of(sv), "127.0.0.1", 6000), "...bound to the listener's address");
    len = sizeof a;
    check(getpeername(cl, SA(a), &len) == 0 && is(a, "127.0.0.1", 6000), "getpeername on the client");
    check(state_of(cl) == TCP_ESTABLISHED && state_of(sv) == TCP_ESTABLISHED, "both are established");
    fails(accept4(s, NULL, NULL, 0x10), EINVAL, "accept4 with an unknown flag");
    close(cl);
    close(sv);
    // Shutting a listener stops it.
    nonblock(s, 0);
    pid_t pid = fork();
    if (pid == 0) { sleep_ms(100); shutdown(s, SHUT_RD); _exit(0); }
    fails(accept(s, NULL, NULL), EINVAL, "shutdown(SHUT_RD) ends a waiting accept");
    waitpid(pid, NULL, 0);
    cl = tcp();
    fails(conn(cl, "127.0.0.1", 6000), ECONNREFUSED, "...and it no longer listens");
    close(cl);
    check(listen(s, 5) == 0, "...until listen again");
    close(s);

    s = tcp();
    check(listen(s, 5) == 0 && port_of(s) >= 32768 && name_of(s).sin_addr.s_addr == 0, "listen unbound: 0.0.0.0 and an ephemeral port");
    cl = tcp();
    check(conn(cl, "127.0.0.5", port_of(s)) == 0, "...reached at 127.0.0.5");
    sv = accept(s, NULL, NULL);
    check(is(name_of(sv), "127.0.0.5", port_of(s)), "...the accepted socket is at 127.0.0.5");
    close(sv);
    close(cl);
    // The backlog: two waiting with a backlog of 1, and no more.
    listen(s, 1);
    int q[4], done = 0;
    for (int i = 0; i < 4; i++) { q[i] = tcp(); nonblock(q[i], 1); conn(q[i], "127.0.0.1", port_of(s)); }
    sleep_ms(100);
    for (int i = 0; i < 4; i++) done += (revents(q[i], POLLOUT, 0) & POLLOUT) != 0;
    check(done == 2, "a backlog of 1 lets 2 connect");
    // Data sent before accept waits; closing the listener resets.
    send(q[0], "early", 5, 0);
    sv = accept(s, NULL, NULL);
    check(gets_text(sv, "early"), "what was sent before accept arrives");
    close(sv);
    close(s);
    char b[8];
    nonblock(q[1], 0);
    fails(recv(q[1], b, sizeof b, 0), ECONNRESET, "closing the listener resets who waited");
    for (int i = 0; i < 4; i++) close(q[i]);
    // The most specific listener.
    s = listener("0.0.0.0", 6010, 5);
    s2 = tcp();
    set(s2, SOL_SOCKET, SO_REUSEPORT, 1);
    fails(bind_to(s2, "127.0.0.1", 6010), EADDRINUSE, "a second listener on part of 0.0.0.0's port");
    close(s2);
    close(s);
    int r[2];
    for (int i = 0; i < 2; i++) {
        r[i] = tcp();
        set(r[i], SOL_SOCKET, SO_REUSEPORT, 1);
        bind_to(r[i], "127.0.0.1", 6011);
        listen(r[i], 64);
    }
    int cs[32];
    for (int i = 0; i < 32; i++) { cs[i] = tcp(); conn(cs[i], "127.0.0.1", 6011); }
    int got[2] = {0, 0};
    for (int i = 0; i < 2; i++) { nonblock(r[i], 1); while ((sv = accept(r[i], NULL, NULL)) >= 0) { got[i]++; close(sv); } close(r[i]); }
    check(got[0] + got[1] == 32 && got[0] && got[1], "SO_REUSEPORT: two listeners share 32 clients");
    for (int i = 0; i < 32; i++) close(cs[i]);
    // SO_RCVTIMEO applies to accept.
    s = listener("127.0.0.1", 0, 5);
    struct timeval tv = {0, 100000};
    setsockopt(s, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
    long long start = now_ms();
    fails(accept(s, NULL, NULL), EAGAIN, "accept gives up after SO_RCVTIMEO");
    check(now_ms() - start >= 95, "...of 100 ms");
    close(s);
}

// ---- connect ----

static void connect_part(void) {
    struct sockaddr_in a;
    int l = listener("127.0.0.1", 0, 50), lp = port_of(l), gone = closed_port();
    int s = tcp();
    a = at("127.0.0.1", lp);
    fails(connect(s, SA(a), 15), EINVAL, "connect with a short address");
    a.sin_family = AF_UNIX;
    fails(connect(s, SA(a), sizeof a), EAFNOSUPPORT, "connect with another family");
    fails(conn(s, "255.255.255.255", 1), ENETUNREACH, "connect to a broadcast address");
    fails(conn(s, "127.0.0.1", gone), ECONNREFUSED, "connect to a closed port");
    check(opt(s, SOL_SOCKET, SO_ERROR) == 0, "...told once");
    check(conn(s, "127.0.0.1", lp) == 0, "...the same socket can connect elsewhere");
    fails(conn(s, "127.0.0.1", lp), EISCONN, "connect twice");
    int p = port_of(s);
    check(p >= 32768 && p <= 60999 && is(name_of(s), "127.0.0.1", p), "it has an address and an ephemeral port");
    fails(bind_to(s, "127.0.0.1", 0), EINVAL, "bind once connected");
    int v = accept(l, NULL, NULL);
    struct sockaddr un = {.sa_family = AF_UNSPEC};
    check(connect(s, &un, sizeof un) == 0, "connect to AF_UNSPEC");
    char b[8];
    fails(recv(v, b, sizeof b, 0), ECONNRESET, "...resets the connection");
    check(state_of(s) == TCP_CLOSE, "...and closes it");
    opt(s, SOL_SOCKET, SO_ERROR);
    check(conn(s, "127.0.0.1", lp) == 0, "...and it can connect again");
    close(v);
    close(accept(l, NULL, NULL));
    close(s);

    s = tcp();
    nonblock(s, 1);
    int e = conn(s, "127.0.0.1", lp);
    check(e == 0 || errno == EINPROGRESS, "a non-blocking connect: EINPROGRESS");
    check(revents(s, POLLOUT, 2000) == POLLOUT && opt(s, SOL_SOCKET, SO_ERROR) == 0, "...POLLOUT when it's done, SO_ERROR 0");
    check(conn(s, "127.0.0.1", lp) == 0, "...connect then says 0");
    fails(conn(s, "127.0.0.1", lp), EISCONN, "...once");
    close(accept(l, NULL, NULL));
    close(s);
    s = tcp();
    nonblock(s, 1);
    conn(s, "127.0.0.1", gone);
    check(revents(s, POLLOUT | POLLIN, 2000) == (POLLIN | POLLOUT | POLLERR | POLLHUP), "a refused one: IN, OUT, ERR, HUP");
    check(opt(s, SOL_SOCKET, SO_ERROR) == ECONNREFUSED && opt(s, SOL_SOCKET, SO_ERROR) == 0, "...SO_ERROR: ECONNREFUSED, once");
    fails(conn(s, "127.0.0.1", gone), ECONNABORTED, "...connect with the error gone");
    close(s);
    s = tcp();
    nonblock(s, 1);
    // Nobody answers for 10.0.2.99: ARP fails, in a while.
    fails(conn(s, "10.0.2.99", 80), EINPROGRESS, "connect to a silent address");
    fails(conn(s, "10.0.2.99", 80), EALREADY, "...again");
    check(revents(s, POLLIN | POLLOUT, 0) == 0 && state_of(s) == TCP_SYN_SENT, "...nothing yet: SYN_SENT");
    fails(send(s, "x", 1, 0), EAGAIN, "...send");
    fails(recv(s, b, 1, 0), EAGAIN, "...recv");
    a = at("0.0.0.0", 0);
    socklen_t len = sizeof a;
    fails(getpeername(s, SA(a), &len), ENOTCONN, "...getpeername");
    close(s);
    s = tcp();
    struct timeval tv = {0, 100000};
    setsockopt(s, SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof tv);
    fails(conn(s, "10.0.2.99", 80), EINPROGRESS, "a blocking one gives up after SO_SNDTIMEO");
    close(s);
    s = tcp();
    catch(SIGALRM, 0);
    struct itimerval it = {{0, 0}, {0, 50000}};
    setitimer(ITIMER_REAL, &it, NULL);
    fails(conn(s, "10.0.2.99", 80), EINTR, "...or on a signal");
    close(s);

    // Bound first, to an address and port.
    s = tcp();
    set(s, SOL_SOCKET, SO_REUSEADDR, 1);
    bind_to(s, "127.0.0.7", 6020);
    check(conn(s, "127.0.0.1", lp) == 0, "connect from 127.0.0.7:6020");
    len = sizeof a;
    v = accept(l, SA(a), &len);
    check(is(a, "127.0.0.7", 6020), "...is where it comes from");
    int s2 = tcp();
    set(s2, SOL_SOCKET, SO_REUSEADDR, 1);
    check(bind_to(s2, "127.0.0.7", 6020) == 0, "SO_REUSEADDR: another bound there");
    fails(conn(s2, "127.0.0.1", lp), EADDRNOTAVAIL, "...can't connect to the same place");
    close(s2);
    close(v);
    close(s);
    // To itself: both ends send a SYN at once.
    s = tcp();
    bind_to(s, "127.0.0.1", 6021);
    check(conn(s, "127.0.0.1", 6021) == 0, "a socket connected to itself");
    check(send(s, "echo", 4, 0) == 4 && gets_text(s, "echo"), "...reads what it writes");
    close(s);
    // Many, one after another and all at once.
    int fine = 1;
    for (int i = 0; i < 200 && fine; i++) {
        s = tcp();
        fine = conn(s, "127.0.0.1", lp) == 0 && (v = accept(l, NULL, NULL)) >= 0 && send(v, "k", 1, 0) == 1 && recv(s, b, 1, 0) == 1;
        close(s);
        close(v);
    }
    check(fine, "200 connections one after another");
    int cs[50], vs[50];
    for (int i = 0; i < 50; i++) { cs[i] = tcp(); if (conn(cs[i], "127.0.0.1", lp) != 0) fine = 0; }
    for (int i = 0; i < 50; i++) { vs[i] = accept(l, NULL, NULL); if (write(vs[i], &i, sizeof i) != sizeof i) fine = 0; }
    for (int i = 0; i < 50; i++) { int k; if (read(cs[i], &k, sizeof k) != sizeof k || k != i) fine = 0; close(cs[i]); close(vs[i]); }
    check(fine, "50 at once, accepted in order");
    close(l);
}

// ---- data ----

static void data_part(void) {
    char b[256];
    int a, v;
    int s = tcp();
    fails(recv(s, b, 1, 0), ENOTCONN, "recv, not connected");
    catch(SIGPIPE, 0);
    fails(send(s, "x", 1, MSG_NOSIGNAL), EPIPE, "send, not connected");
    check(signals == 0, "...MSG_NOSIGNAL: no SIGPIPE");
    close(s);
    pair(&a, &v);
    fails(recv(v, b, 1, MSG_DONTWAIT), EAGAIN, "recv with nothing there");
    check(send(a, "hello ", 6, 0) == 6 && write(a, "world", 5) == 5 && gets_text(v, "hello world"), "two sends are one stream");
    check(send(v, "back", 4, 0) == 4 && gets_text(a, "back"), "and the other way");
    send(a, "abcdef", 6, 0);
    int n = 0;
    check(revents(v, POLLIN, 2000) == POLLIN && ioctl(v, FIONREAD, &n) == 0 && n == 6, "FIONREAD");
    check(recv(v, b, 4, MSG_PEEK) == 4 && memcmp(b, "abcd", 4) == 0 && recv(v, b, 2, 0) == 2 && memcmp(b, "ab", 2) == 0, "MSG_PEEK leaves it");
    check(recv(v, NULL, 2, MSG_TRUNC) == 2 && recv(v, b, sizeof b, 0) == 2 && memcmp(b, "ef", 2) == 0, "MSG_TRUNC throws it away");
    fails(recv(v, b, 1, MSG_OOB), EINVAL, "MSG_OOB with none");
    check(send(a, "", 0, 0) == 0 && revents(v, POLLIN, 50) == 0, "sending nothing sends nothing");
    struct iovec out[3] = {{"on", 2}, {"", 0}, {"etwo", 4}}, in[2] = {{b, 3}, {b + 10, 100}};
    check(writev(a, out, 3) == 6 && revents(v, POLLIN, 2000) && readv(v, in, 2) == 6 && memcmp(b, "one", 3) == 0 && memcmp(b + 10, "two", 3) == 0,
          "writev and readv");
    struct sockaddr_in from;
    memset(&from, 0x55, sizeof from);
    struct msghdr m = {.msg_name = &from, .msg_namelen = sizeof from, .msg_iov = in, .msg_iovlen = 1};
    struct sockaddr_in to = at("10.9.9.9", 9);
    check(sendto(a, "xyz", 3, 0, SA(to), sizeof to) == 3, "sendto ignores the address");
    revents(v, POLLIN, 2000);
    check(recvmsg(v, &m, 0) == 3 && m.msg_namelen == 0 && m.msg_flags == 0, "recvmsg gives none");
    fails(send(a, (void *)8, 4, 0), EFAULT, "send from a bad pointer");
    send(a, "keep", 4, 0);
    revents(v, POLLIN, 2000);
    fails(recv(v, (void *)8, 4, 0), EFAULT, "recv to a bad pointer");
    check(gets_text(v, "keep"), "...loses nothing");
    // MSG_WAITALL, SO_RCVLOWAT.
    pid_t pid = fork();
    if (pid == 0) { send(a, "12", 2, 0); sleep_ms(100); send(a, "34", 2, 0); _exit(0); }
    check(recv(v, b, 4, MSG_WAITALL) == 4 && memcmp(b, "1234", 4) == 0, "MSG_WAITALL waits for it all");
    waitpid(pid, NULL, 0);
    set(v, SOL_SOCKET, SO_RCVLOWAT, 3);
    send(a, "ab", 2, 0);
    check(revents(v, POLLIN, 100) == 0, "SO_RCVLOWAT of 3: 2 bytes aren't enough for poll");
    send(a, "c", 1, 0);
    check(revents(v, POLLIN, 2000) == POLLIN && recv(v, b, sizeof b, 0) == 3, "...3 are");
    set(v, SOL_SOCKET, SO_RCVLOWAT, 1);
    // Timeouts and signals.
    struct timeval tv = {0, 100000};
    setsockopt(v, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
    long long start = now_ms();
    fails(recv(v, b, 1, 0), EAGAIN, "SO_RCVTIMEO");
    check(now_ms() - start >= 95, "...of 100 ms");
    tv.tv_usec = 0;
    setsockopt(v, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
    catch(SIGALRM, 0);
    struct itimerval it = {{0, 0}, {0, 50000}};
    setitimer(ITIMER_REAL, &it, NULL);
    fails(recv(v, b, 1, 0), EINTR, "a signal ends recv");
    catch(SIGALRM, SA_RESTART);
    setitimer(ITIMER_REAL, &it, NULL);
    pid = fork();
    if (pid == 0) { sleep_ms(150); send(a, "r", 1, 0); _exit(0); }
    check(recv(v, b, 1, 0) == 1 && signals == 1, "...SA_RESTART goes on");
    waitpid(pid, NULL, 0);
    // Corked, and Nagle.
    set(a, IPPROTO_TCP, TCP_CORK, 1);
    send(a, "cork", 4, 0);
    check(revents(v, POLLIN, 60) == 0, "TCP_CORK holds a small segment");
    set(a, IPPROTO_TCP, TCP_CORK, 0);
    check(revents(v, POLLIN, 60) == POLLIN && gets_text(v, "cork"), "...until it's off");
    send(a, "mo", 2, MSG_MORE);
    check(revents(v, POLLIN, 60) == 0 && send(a, "re", 2, 0) == 2 && gets_text(v, "more"), "MSG_MORE holds until the next send");
    send(a, "late", 4, MSG_MORE);
    check(revents(v, POLLIN, 1000) == POLLIN && gets_text(v, "late"), "...but not for ever");
    // sendfile.
    int f = open("tcptest.tmp", O_RDWR | O_CREAT | O_TRUNC, 0644);
    static char page[20000], back[20000];
    for (size_t i = 0; i < sizeof page; i++) page[i] = (char)(i * 13 + i / 256);
    if (write(f, page, sizeof page) != sizeof page) check(0, "write the file");
    off_t off = 0;
    ssize_t sent = sendfile(a, f, &off, sizeof page);
    check(sent > 0 && recv(v, back, sent, MSG_WAITALL) == sent && memcmp(page, back, sent) == 0, "sendfile to a socket");
    close(f);
    unlink("tcptest.tmp");
    close(a);
    close(v);
}

// ---- bulk ----

static unsigned pattern(unsigned long i) { return (unsigned char)(i * 31 + (i >> 8) * 7 + (i >> 16)); }
struct flow { int fd; unsigned long bytes; int ok; size_t chunk; };
static void *pump(void *arg) {
    struct flow *f = arg;
    unsigned char *b = malloc(f->chunk);
    f->ok = 1;
    for (unsigned long at = 0; at < f->bytes;) {
        size_t n = f->chunk < f->bytes - at ? f->chunk : f->bytes - at;
        for (size_t i = 0; i < n; i++) b[i] = pattern(at + i);
        ssize_t r = send(f->fd, b, n, MSG_NOSIGNAL);
        if (r <= 0) { f->ok = 0; break; }
        at += r;
    }
    shutdown(f->fd, SHUT_WR);
    free(b);
    return NULL;
}
static void *drain(void *arg) {
    struct flow *f = arg;
    unsigned char *b = malloc(f->chunk);
    unsigned long at = 0;
    ssize_t r;
    f->ok = 1;
    while ((r = recv(f->fd, b, f->chunk, 0)) > 0) {
        for (ssize_t i = 0; i < r; i++) if (b[i] != pattern(at + i)) f->ok = 0;
        at += r;
    }
    if (r < 0 || at != f->bytes) f->ok = 0;
    free(b);
    return NULL;
}
static void bulk_part(void) {
    int a, v;
    static const struct { size_t out, in; const char *what; } sizes[] = {
        {65536, 65536, "2 MB each way at once"}, {1000, 70000, "...sent in 1000s"}, {100000, 777, "...read in 777s"},
    };
    for (int i = 0; i < 3; i++) {
        pair(&a, &v);
        unsigned long bytes = i == 0 ? 2000000 : 500000;
        struct flow f[4] = {{a, bytes, 0, sizes[i].out}, {v, bytes, 0, sizes[i].out}, {a, bytes, 0, sizes[i].in}, {v, bytes, 0, sizes[i].in}};
        pthread_t t[4];
        for (int k = 0; k < 4; k++) pthread_create(&t[k], NULL, k < 2 ? pump : drain, &f[k]);
        for (int k = 0; k < 4; k++) pthread_join(t[k], NULL);
        check(f[0].ok && f[1].ok && f[2].ok && f[3].ok, sizes[i].what);
        close(a);
        close(v);
    }
    // A full pipe: the writer stops, and goes on when it's read.
    pair(&a, &v);
    nonblock(a, 1);
    static char junk[65536];
    unsigned long put = 0;
    ssize_t r = 0;
    long long start = now_ms();
    while (now_ms() - start < 5000) {
        r = send(a, junk, sizeof junk, 0);
        if (r > 0) put += r;
        else if (!(revents(a, POLLOUT, 200) & POLLOUT)) break;
    }
    check(r == -1 && errno == EAGAIN && put > 65536, "a reader who doesn't read stops the writer");
    int q = 0;
    check(ioctl(a, SIOCOUTQ, &q) == 0 && q > 0, "SIOCOUTQ: some isn't acknowledged");
    struct timeval tv = {0, 100000};
    nonblock(a, 0);
    setsockopt(a, SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof tv);
    // (What fits in the last segment still goes.)
    while ((r = send(a, junk, sizeof junk, 0)) > 0) put += r;
    fails(r, EAGAIN, "SO_SNDTIMEO: a blocking send gives up");
    unsigned long took = 0;
    while (took < put && (r = recv(v, junk, sizeof junk, 0)) > 0) took += r;
    check(took == put, "...it's all there, and");
    check((revents(a, POLLOUT, 2000) & POLLOUT) && send(a, "on", 2, 0) == 2 && gets_text(v, "on"), "...the writer goes on");
    sleep_ms(100);
    check(ioctl(a, SIOCOUTQ, &q) == 0 && q == 0, "SIOCOUTQ: 0 once acknowledged");
    close(a);
    close(v);
    // Many full at once: the kernel has only so much memory for them.
    enum { MANY = 150 };
    static int c[MANY], s[MANY];
    static unsigned long held[MANY];
    int l = listener("127.0.0.1", 0, 5), whole = 1;
    for (int i = 0; i < MANY; i++) {
        c[i] = tcp();
        if (conn(c[i], "127.0.0.1", port_of(l)) != 0) whole = 0;
        s[i] = accept(l, NULL, NULL);
        nonblock(c[i], 1);
        for (int idle = 0; idle < 3;) {
            if (held[i] < 200000 && (r = send(c[i], junk, sizeof junk, 0)) > 0) { held[i] += r; idle = 0; }
            else { idle++; sleep_ms(2); }
        }
    }
    for (int i = 0; i < MANY; i++) {
        shutdown(c[i], SHUT_WR);
        for (took = 0; (r = recv(s[i], junk, sizeof junk, 0)) > 0;) took += r;
        if (r != 0 || took != held[i] || took == 0) whole = 0;
        close(c[i]);
        close(s[i]);
    }
    close(l);
    check(whole, "150 connections full at once: nothing lost");
}

// ---- close: shutdown, close, resets ----

static void close_part(void) {
    char b[64];
    int a, v;
    pair(&a, &v);
    send(a, "bye", 3, 0);
    check(shutdown(a, SHUT_WR) == 0, "shutdown(SHUT_WR)");
    check(gets_text(v, "bye") && recv(v, b, 1, 0) == 0 && recv(v, b, 1, 0) == 0, "the other end reads the rest, then 0");
    check(revents(v, POLLIN | POLLOUT | POLLRDHUP, 0) == (POLLIN | POLLOUT | POLLRDHUP), "...poll: IN, OUT, RDHUP");
    sleep_ms(60);
    check(state_of(a) == TCP_FIN_WAIT2 && state_of(v) == TCP_CLOSE_WAIT, "FIN_WAIT2 and CLOSE_WAIT");
    catch(SIGPIPE, 0);
    fails(send(a, "x", 1, 0), EPIPE, "sending after it");
    check(signals == 1, "...with SIGPIPE");
    check(send(v, "still", 5, 0) == 5 && gets_text(a, "still"), "the other way still works");
    close(v);
    check(recv(a, b, 1, 0) == 0, "both closed");
    check(revents(a, POLLIN | POLLOUT, 0) == (POLLIN | POLLOUT | POLLHUP), "...poll: IN, OUT, HUP");
    fails(shutdown(a, SHUT_WR), ENOTCONN, "...shutdown");
    close(a);

    pair(&a, &v);
    shutdown(v, SHUT_RD);
    check(recv(v, b, 1, 0) == 0, "shutdown(SHUT_RD): recv is 0");
    send(a, "anyway", 6, 0);
    check(revents(v, POLLIN, 1000) && (sleep_ms(50), recv(v, b, sizeof b, 0) == 6), "...what comes is still read");
    fails(shutdown(v, 5), EINVAL, "shutdown(5)");
    close(a);
    close(v);
    int s = tcp();
    fails(shutdown(s, SHUT_RDWR), ENOTCONN, "shutdown, not connected");
    close(s);

    // Closing with data unread resets.
    pair(&a, &v);
    send(a, "unread", 6, 0);
    revents(v, POLLIN, 2000);
    close(v);
    check((revents(a, POLLIN, 2000) & (POLLERR | POLLHUP)) == (POLLERR | POLLHUP), "closed with data unread: ERR and HUP");
    fails(recv(a, b, 1, 0), ECONNRESET, "...recv");
    check(recv(a, b, 1, 0) == 0, "...then 0");
    signals = 0;
    fails(send(a, "x", 1, 0), EPIPE, "...send");
    check(signals == 1, "...with SIGPIPE");
    close(a);
    // Closed cleanly, then written to: the first write goes, and comes back a reset.
    pair(&a, &v);
    close(v);
    check(recv(a, b, 1, 0) == 0 && send(a, "x", 1, 0) == 1, "writing to a closed end: the first goes");
    sleep_ms(60);
    signals = 0;
    fails(send(a, "y", 1, 0), EPIPE, "...the next doesn't");
    check(signals == 1 && opt(a, SOL_SOCKET, SO_ERROR) == 0, "...SIGPIPE");
    close(a);
    // What had arrived is read before the reset's error.
    pair(&a, &v);
    send(a, "unread", 6, 0);
    send(v, "last words", 10, 0);
    sleep_ms(60);
    close(v);
    sleep_ms(60);
    check(recv(a, b, sizeof b, 0) == 10, "what came before a reset is read");
    fails(recv(a, b, sizeof b, 0), ECONNRESET, "...then the error");
    close(a);
    // SO_LINGER of 0.
    pair(&a, &v);
    struct linger l = {1, 0}, l2 = {0, 0};
    socklen_t len = sizeof l2;
    check(setsockopt(v, SOL_SOCKET, SO_LINGER, &l, sizeof l) == 0 && getsockopt(v, SOL_SOCKET, SO_LINGER, &l2, &len) == 0 && l2.l_onoff == 1 && len == 8, "SO_LINGER");
    close(v);
    fails(recv(a, b, 1, 0), ECONNRESET, "...of 0: close resets");
    close(a);
    // Data still going when it's closed arrives whole.
    pair(&a, &v);
    static char big[200000];
    memset(big, 'z', sizeof big);
    pid_t pid = fork();
    if (pid == 0) {
        close(v);
        for (size_t at = 0; at < sizeof big;) { ssize_t r = send(a, big + at, sizeof big - at, 0); if (r <= 0) _exit(1); at += r; }
        _exit(0);
    }
    close(a);
    sleep_ms(100);
    size_t total = 0;
    ssize_t r;
    while ((r = recv(v, big, sizeof big, 0)) > 0) total += r;
    int status;
    waitpid(pid, &status, 0);
    check(total == sizeof big && r == 0 && status == 0, "a process that sends and exits: it all arrives");
    close(v);
    // A copy keeps it open.
    pair(&a, &v);
    int d = dup(a);
    close(a);
    check(revents(v, POLLIN, 60) == 0 && send(d, "dup", 3, 0) == 3 && gets_text(v, "dup"), "closing one of two descriptors closes nothing");
    close(d);
    check(recv(v, b, 1, 0) == 0, "...the last one does");
    close(v);
    // TIME_WAIT holds the port of whoever closed first.
    int ls = tcp();
    bind_to(ls, "127.0.0.1", 6030);
    listen(ls, 5);
    a = tcp();
    conn(a, "127.0.0.1", 6030);
    v = accept(ls, NULL, NULL);
    close(v);
    recv(a, b, 1, 0);
    close(a);
    close(ls);
    sleep_ms(60);
    s = tcp();
    fails(bind_to(s, "127.0.0.1", 6030), EADDRINUSE, "a port in TIME_WAIT is taken");
    set(s, SOL_SOCKET, SO_REUSEADDR, 1);
    int before = bind_to(s, "127.0.0.1", 6030);
    close(s);
    // (The old socket had no SO_REUSEADDR, so it says no still.)
    check(before == -1 && errno == EADDRINUSE, "...SO_REUSEADDR has to be on both");
    ls = listener("127.0.0.1", 6031, 5);
    a = tcp();
    conn(a, "127.0.0.1", 6031);
    v = accept(ls, NULL, NULL);
    close(v);
    recv(a, b, 1, 0);
    close(a);
    close(ls);
    ls = listener("127.0.0.1", 6031, 5);
    check(ls >= 0, "...as servers have it: they can start again");
    close(ls);
}

// ---- options ----

static void options_part(void) {
    int s = tcp();
    check(opt(s, SOL_SOCKET, SO_SNDBUF) == 16384 && opt(s, SOL_SOCKET, SO_RCVBUF) == 131072, "buffers start at 16384 and 131072");
    check(set(s, SOL_SOCKET, SO_SNDBUF, 30000) == 0 && opt(s, SOL_SOCKET, SO_SNDBUF) == 60000, "SO_SNDBUF is doubled");
    check(opt(s, SOL_SOCKET, SO_REUSEADDR) == 0 && opt(s, SOL_SOCKET, SO_KEEPALIVE) == 0, "SO_REUSEADDR and SO_KEEPALIVE start off");
    check(opt(s, IPPROTO_TCP, TCP_NODELAY) == 0 && set(s, IPPROTO_TCP, TCP_NODELAY, 7) == 0 && opt(s, IPPROTO_TCP, TCP_NODELAY) == 1, "TCP_NODELAY");
    check(opt(s, IPPROTO_TCP, TCP_KEEPIDLE) == 7200 && opt(s, IPPROTO_TCP, TCP_KEEPINTVL) == 75 && opt(s, IPPROTO_TCP, TCP_KEEPCNT) == 9, "keepalive's defaults: 7200, 75, 9");
    check(set(s, IPPROTO_TCP, TCP_KEEPIDLE, 60) == 0 && opt(s, IPPROTO_TCP, TCP_KEEPIDLE) == 60, "TCP_KEEPIDLE");
    fails(set(s, IPPROTO_TCP, TCP_KEEPIDLE, 0), EINVAL, "...of 0");
    fails(set(s, IPPROTO_TCP, TCP_KEEPIDLE, 32768), EINVAL, "...of 32768");
    fails(set(s, IPPROTO_TCP, TCP_KEEPCNT, 128), EINVAL, "TCP_KEEPCNT of 128");
    fails(set(s, IPPROTO_TCP, TCP_MAXSEG, 10), EINVAL, "TCP_MAXSEG of 10");
    check(opt(s, IPPROTO_TCP, TCP_MAXSEG) == 536 && set(s, IPPROTO_TCP, TCP_MAXSEG, 1000) == 0 && opt(s, IPPROTO_TCP, TCP_MAXSEG) == 1000, "TCP_MAXSEG");
    check(set(s, IPPROTO_TCP, TCP_USER_TIMEOUT, 5000) == 0 && opt(s, IPPROTO_TCP, TCP_USER_TIMEOUT) == 5000, "TCP_USER_TIMEOUT");
    check(opt(s, IPPROTO_TCP, TCP_SYNCNT) == 6, "TCP_SYNCNT");
    fails(set(s, IPPROTO_TCP, 200, 1), ENOPROTOOPT, "an unknown TCP option");
    fails(setsockopt(s, IPPROTO_TCP, TCP_NODELAY, "", 1), EINVAL, "TCP_NODELAY, too short");
    fails(set(s, IPPROTO_UDP, 1, 1), ENOPROTOOPT, "a UDP option");
    int l = listener("127.0.0.1", 0, 5);
    set(l, IPPROTO_TCP, TCP_NODELAY, 1);
    set(l, SOL_SOCKET, SO_KEEPALIVE, 1);
    set(l, IPPROTO_IP, IP_TTL, 33);
    check(conn(s, "127.0.0.1", port_of(l)) == 0, "connect with TCP_MAXSEG 1000");
    int v = accept(l, NULL, NULL), m = opt(v, IPPROTO_TCP, TCP_MAXSEG);
    check(m > 900 && m <= 1000, "...the other end sends no more than that");
    check(opt(v, IPPROTO_TCP, TCP_NODELAY) == 1 && opt(v, SOL_SOCKET, SO_KEEPALIVE) == 1 && opt(v, IPPROTO_IP, IP_TTL) == 33, "accepted sockets have the listener's options");
    // Keepalive over a live connection does no harm.
    set(v, IPPROTO_TCP, TCP_KEEPIDLE, 1);
    set(v, IPPROTO_TCP, TCP_KEEPINTVL, 1);
    set(v, IPPROTO_TCP, TCP_KEEPCNT, 1);
    sleep_ms(3300);
    check(state_of(v) == TCP_ESTABLISHED && send(s, "alive", 5, 0) == 5 && gets_text(v, "alive"), "keepalive: 3 s of probes, still up");
    close(s);
    close(v);
    close(l);
}

// ---- poll and epoll ----

static void poll_part(void) {
    char b[64];
    int s = tcp(), a, v;
    check(revents(s, POLLIN | POLLOUT, 0) == (POLLOUT | POLLHUP), "a new socket: OUT, HUP");
    close(s);
    pair(&a, &v);
    check(revents(a, POLLIN | POLLOUT, 0) == POLLOUT, "connected: OUT");
    int e = epoll_create1(0);
    struct epoll_event ev = {.events = EPOLLIN | EPOLLOUT | EPOLLRDHUP | EPOLLET, .data.fd = v}, got[4];
    epoll_ctl(e, EPOLL_CTL_ADD, v, &ev);
    check(epoll_wait(e, got, 4, 1000) == 1 && got[0].events == EPOLLOUT, "epoll, edge-triggered: OUT");
    check(epoll_wait(e, got, 4, 50) == 0, "...once");
    send(a, "x", 1, 0);
    check(epoll_wait(e, got, 4, 1000) == 1 && (got[0].events & EPOLLIN), "...data: IN");
    check(epoll_wait(e, got, 4, 50) == 0, "...once");
    send(a, "y", 1, 0);
    check(epoll_wait(e, got, 4, 1000) == 1 && (got[0].events & EPOLLIN), "...more data: IN");
    recv(v, b, sizeof b, 0);
    shutdown(a, SHUT_WR);
    check(epoll_wait(e, got, 4, 1000) == 1 && (got[0].events & (EPOLLIN | EPOLLRDHUP)) == (EPOLLIN | EPOLLRDHUP), "...the end: IN, RDHUP");
    // Full, then emptied: OUT again.
    nonblock(v, 1);
    static char junk[65536];
    long long start = now_ms();
    while (now_ms() - start < 5000) if (send(v, junk, sizeof junk, 0) < 0 && !(revents(v, POLLOUT, 200) & POLLOUT)) break;
    while (epoll_wait(e, got, 4, 50) > 0) {}
    check(revents(v, POLLOUT, 0) == 0, "full: no OUT");
    nonblock(a, 1);
    for (int i = 0; i < 100 && !(revents(v, POLLOUT, 5) & POLLOUT); i++) while (recv(a, junk, sizeof junk, 0) > 0) {}
    check(epoll_wait(e, got, 4, 1000) == 1 && (got[0].events & EPOLLOUT), "...read: OUT");
    close(a);
    close(v);
    int l = listener("127.0.0.1", 0, 5);
    ev.events = EPOLLIN | EPOLLET;
    epoll_ctl(e, EPOLL_CTL_ADD, l, &ev);
    s = tcp();
    conn(s, "127.0.0.1", port_of(l));
    check(epoll_wait(e, got, 4, 1000) == 1 && got[0].events == EPOLLIN, "a listener with someone waiting: IN");
    close(s);
    close(l);
    close(e);
}

// ---- route: through the card's address ----

static void route_part(void) {
    int l = listener("0.0.0.0", 0, 5), s = tcp();
    check(conn(s, "10.0.2.15", port_of(l)) == 0, "connect to our own 10.0.2.15");
    int v = accept(l, NULL, NULL);
    check(name_of(s).sin_addr.s_addr == at("10.0.2.15", 0).sin_addr.s_addr, "...from it");
    check(send(s, "own", 3, 0) == 3 && gets_text(v, "own"), "...and talk");
    close(s);
    close(v);
    s = tcp();
    check(conn(s, "0.0.0.0", port_of(l)) == 0 && is(name_of(s), "127.0.0.1", port_of(s)), "connect to 0.0.0.0 is to 127.0.0.1");
    close(s);
    s = tcp();
    fails(conn(s, "10.0.2.15", closed_port()), ECONNREFUSED, "a closed port at 10.0.2.15");
    close(s);
    close(l);
}

// ---- wire (named only): HTTP from example.com ----

static void wire_part(void) {
    struct addrinfo hints = {.ai_family = AF_INET, .ai_socktype = SOCK_STREAM}, *res;
    if (getaddrinfo("example.com", "80", &hints, &res) != 0) { check(0, "example.com has an address"); return; }
    int s = tcp();
    check(connect(s, res->ai_addr, res->ai_addrlen) == 0, "connect to example.com:80");
    const char *q = "GET / HTTP/1.1\r\nHost: example.com\r\nConnection: close\r\n\r\n";
    check(send(s, q, strlen(q), 0) == (ssize_t)strlen(q), "send a request");
    static char page[100000];
    size_t n = 0;
    ssize_t r;
    while (n < sizeof page - 1 && (r = recv(s, page + n, sizeof page - 1 - n, 0)) > 0) n += r;
    check(r == 0 && strncmp(page, "HTTP/1.1 200", 12) == 0 && strstr(page, "Example Domain"), "the page comes, then the end");
    close(s);
}

// ---- the two ends of a transfer ----

// One client after another: a line with a number, answered by that many
// bytes of the pattern; or "sink", answered by how many bytes matched.
static int serve(int port) {
    int l = listener("0.0.0.0", port, 16);
    if (l < 0) { perror("tcptest: serve"); return 1; }
    printf("tcptest: serving\n");
    fflush(stdout);
    for (;;) {
        int v = accept(l, NULL, NULL);
        if (v < 0) continue;
        char line[32] = {0};
        for (int i = 0; i < 31 && recv(v, line + i, 1, 0) == 1 && line[i] != '\n'; i++) {}
        if (strncmp(line, "quit", 4) == 0) { close(v); return 0; }
        if (strncmp(line, "sink", 4) == 0) {
            static unsigned char b[65536];
            unsigned long at = 0, good = 0;
            ssize_t r;
            while ((r = recv(v, b, sizeof b, 0)) > 0) { for (ssize_t i = 0; i < r; i++) good += b[i] == pattern(at + i); at += r; }
            int n = snprintf((char *)b, 64, "%lu of %lu\n", good, at);
            send(v, b, n, 0);
        } else {
            struct flow f = {v, strtoul(line, NULL, 10), 0, 30000};
            pump(&f);
        }
        close(v);
    }
}
static int fetch(const char *ip, int port, const char *bytes) {
    int s = tcp();
    if (conn(s, ip, port) != 0) { perror("tcptest: connect"); return 1; }
    dprintf(s, "%s\n", bytes);
    struct flow f = {s, strtoul(bytes, NULL, 10), 0, 65536};
    long long start = now_ms();
    drain(&f);
    long long ms = now_ms() - start;
    printf("tcptest: fetched %s bytes in %lld ms: %s\n", bytes, ms, f.ok ? "OK" : "FAILED");
    close(s);
    s = tcp();
    if (conn(s, ip, port) != 0) { perror("tcptest: connect"); return 1; }
    dprintf(s, "sink\n");
    struct flow g = {s, strtoul(bytes, NULL, 10), 0, 30000};
    start = now_ms();
    pump(&g);
    char answer[64] = {0}, want[64];
    recv(s, answer, 63, MSG_WAITALL);
    snprintf(want, sizeof want, "%s of %s\n", bytes, bytes);
    int ok = strcmp(answer, want) == 0;
    printf("tcptest: sent %s bytes in %lld ms: %s\n", bytes, now_ms() - start, ok ? "OK" : "FAILED");
    close(s);
    return !(f.ok && ok);
}

int main(int argc, char **argv) {
    if (argc == 3 && strcmp(argv[1], "serve") == 0) return serve(atoi(argv[2]));
    if (argc == 5 && strcmp(argv[1], "fetch") == 0) return fetch(argv[2], atoi(argv[3]), argv[4]);
    static const struct { const char *name; void (*run)(void); int named_only; } parts[] = {
        {"listen", listen_part, 0}, {"connect", connect_part, 0}, {"data", data_part, 0}, {"bulk", bulk_part, 0}, {"close", close_part, 0},
        {"options", options_part, 0}, {"poll", poll_part, 0}, {"route", route_part, 0}, {"wire", wire_part, 1},
    };
    for (unsigned i = 0; i < sizeof parts / sizeof parts[0]; i++) {
        int chosen = 0;
        for (int a = 1; a < argc; a++) chosen |= strcmp(argv[a], parts[i].name) == 0;
        if ((argc < 2 && !parts[i].named_only) || chosen) parts[i].run();
    }
    puts(failures ? "tcptest: FAILED" : "tcptest: OK");
    return failures != 0;
}
