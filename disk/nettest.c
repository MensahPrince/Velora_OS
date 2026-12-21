// nettest: the first networking round (networking.md). Interval timers
// (setitimer, getitimer, alarm and SIGALRM), making IPv4 sockets, ping
// sockets (SOCK_DGRAM, IPPROTO_ICMP) and raw sockets on the loopback,
// routing through the network card's 10.0.2.15/24 (broadcasts, source
// addresses), and, only when named, a ping over the wire to QEMU's
// gateway. Prints one line per check and "nettest: OK" if every one
// passed; `nettest NAME` runs one part: timers, create, ping, raw, route
// or wire.
//
// On Linux it needs root for raw sockets and the addresses Velora has, in
// a network namespace of its own (see networking.md):
//   unshare -rn sh -c 'ip link set lo up; ip link add eth0 type dummy;
//     ip addr add 10.0.2.15/24 dev eth0; ip link set eth0 up;
//     ip route add default via 10.0.2.2;
//     echo "0 0" > /proc/sys/net/ipv4/ping_group_range; ./nettest'
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <poll.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/time.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#ifndef ICMP_FILTER
#define ICMP_FILTER 1
#endif
#ifndef SOL_RAW
#define SOL_RAW 255
#endif

static int failures;
static const char *self_path;

static void check(int ok, const char *what) {
    printf("nettest: %-60s %s\n", what, ok ? "ok" : "FAILED");
    fflush(stdout);
    if (!ok) failures++;
}

// A call expected to fail with `err`.
static void fails(long ret, int err, const char *what) {
    char line[128];
    snprintf(line, sizeof line, "%s: %s", what, strerror(err));
    check(ret == -1 && errno == err, line);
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

static uint16_t cksum(const void *data, size_t len) {
    const uint8_t *p = data;
    uint32_t sum = 0;
    for (size_t i = 0; i + 1 < len; i += 2) sum += (p[i] << 8) | p[i + 1];
    if (len & 1) sum += p[len - 1] << 8;
    while (sum >> 16) sum = (sum & 0xffff) + (sum >> 16);
    return (uint16_t)~sum;
}

static struct sockaddr_in addr_of(const char *ip, uint16_t port) {
    struct sockaddr_in a = {0};
    a.sin_family = AF_INET;
    a.sin_port = htons(port);
    inet_pton(AF_INET, ip, &a.sin_addr);
    return a;
}

static int same_ip(struct sockaddr_in *a, const char *ip) {
    struct in_addr want;
    inet_pton(AF_INET, ip, &want);
    return a->sin_addr.s_addr == want.s_addr;
}

// An echo request: type, code, id, seq, then `extra` bytes of pattern.
static size_t echo(uint8_t *buf, uint8_t type, uint8_t code, uint16_t id, uint16_t seq, size_t extra, int with_sum) {
    memset(buf, 0, 8);
    buf[0] = type;
    buf[1] = code;
    buf[4] = id >> 8; buf[5] = id;
    buf[6] = seq >> 8; buf[7] = seq;
    for (size_t i = 0; i < extra; i++) buf[8 + i] = (uint8_t)('a' + i % 26);
    if (with_sum) {
        uint16_t s = cksum(buf, 8 + extra);
        buf[2] = s >> 8; buf[3] = s;
    }
    return 8 + extra;
}

static int readable(int fd, int ms) {
    struct pollfd p = {fd, POLLIN, 0};
    return poll(&p, 1, ms) == 1 && (p.revents & POLLIN);
}

// ---- timers: setitimer/getitimer/alarm, as kernel/time/itimer.c ----

static volatile sig_atomic_t alarms, alarm_code;
static void on_alarm(int sig, siginfo_t *info, void *ctx) {
    (void)sig; (void)ctx;
    alarms++;
    alarm_code = info->si_code;
}

static long left_us(struct itimerval *v) { return v->it_value.tv_sec * 1000000L + v->it_value.tv_usec; }

static void timers_part(void) {
    struct itimerval v, old;
    struct sigaction sa = {0};
    sa.sa_sigaction = on_alarm;
    sa.sa_flags = SA_SIGINFO | SA_RESTART;
    sigaction(SIGALRM, &sa, NULL);

    check(getitimer(ITIMER_REAL, &v) == 0 && left_us(&v) == 0 && v.it_interval.tv_usec == 0, "getitimer: nothing set at first");
    fails(getitimer(3, &v), EINVAL, "getitimer(3)");
    fails(getitimer(-1, &v), EINVAL, "getitimer(-1)");
    struct itimerval bad = {{0, 0}, {1, 1000000}};
    fails(setitimer(ITIMER_REAL, &bad, NULL), EINVAL, "setitimer: 1000000 microseconds");
    bad = (struct itimerval){{0, 0}, {1, -1}};
    fails(setitimer(ITIMER_REAL, &bad, NULL), EINVAL, "setitimer: -1 microseconds");
    bad = (struct itimerval){{0, 0}, {-1, 0}};
    fails(setitimer(ITIMER_REAL, &bad, NULL), EINVAL, "setitimer: -1 seconds");
    bad = (struct itimerval){{0, 1000000}, {1, 0}};
    fails(setitimer(ITIMER_REAL, &bad, NULL), EINVAL, "setitimer: an interval of 1000000 microseconds");
    v = (struct itimerval){{0, 0}, {1, 0}};
    fails(setitimer(3, &v, NULL), EINVAL, "setitimer(3)");
    fails(syscall(38, ITIMER_REAL, (void *)8, NULL), EFAULT, "setitimer: new value unreadable");

    v = (struct itimerval){{0, 0}, {2, 0}};
    check(setitimer(ITIMER_REAL, &v, &old) == 0 && left_us(&old) == 0, "setitimer 2 s: the old value was 0");
    getitimer(ITIMER_REAL, &v);
    check(left_us(&v) > 1500000 && left_us(&v) <= 2000000 && v.it_interval.tv_sec == 0, "getitimer: under 2 s left");
    v = (struct itimerval){{0, 0}, {0, 0}};
    check(setitimer(ITIMER_REAL, &v, &old) == 0 && left_us(&old) > 1500000 && left_us(&old) <= 2000000, "setitimer 0: disarms, old value near 2 s");
    getitimer(ITIMER_REAL, &v);
    check(left_us(&v) == 0, "getitimer: disarmed");
    v = (struct itimerval){{0, 0}, {3, 0}};
    setitimer(ITIMER_REAL, &v, NULL);
    check(setitimer(ITIMER_REAL, NULL, &old) == 0 && left_us(&old) > 2500000, "setitimer with no new value disarms");
    getitimer(ITIMER_REAL, &v);
    check(left_us(&v) == 0, "...and it is disarmed");
    v = (struct itimerval){{0, 0}, {4, 0}};
    fails(syscall(38, ITIMER_REAL, &v, (void *)8), EFAULT, "setitimer: old value unwritable");
    getitimer(ITIMER_REAL, &v);
    check(left_us(&v) > 3500000, "...but the timer was set");
    v = (struct itimerval){{0, 0}, {0, 0}};
    setitimer(ITIMER_REAL, &v, NULL);

    check(alarm(5) == 0, "alarm(5) with none set: 0");
    check(alarm(3) == 5, "alarm(3): 5 left (rounded)");
    check(alarm(0) == 3, "alarm(0): 3 left");
    check(alarm(0) == 0, "alarm(0) again: 0");
    v = (struct itimerval){{0, 0}, {0, 300000}};
    setitimer(ITIMER_REAL, &v, NULL);
    check(alarm(0) == 1, "alarm(0) with 0.3 s left: 1, never 0");

    alarms = 0;
    v = (struct itimerval){{0, 0}, {0, 50000}};
    setitimer(ITIMER_REAL, &v, NULL);
    long long start = now_ms();
    while (!alarms && now_ms() - start < 2000) sleep_ms(5);
    check(alarms == 1 && now_ms() - start >= 40, "SIGALRM after 50 ms");
    check(alarm_code == SI_KERNEL, "SIGALRM's si_code is SI_KERNEL");
    sleep_ms(150);
    check(alarms == 1, "a one-shot timer fires once");
    getitimer(ITIMER_REAL, &v);
    check(left_us(&v) == 0, "...and is disarmed after");

    v = (struct itimerval){{0, 0}, {0, 50000}};
    setitimer(ITIMER_REAL, &v, NULL);
    struct timespec req = {1, 0}, rem = {-1, -1};
    int slept = nanosleep(&req, &rem);
    check(slept == -1 && errno == EINTR && rem.tv_sec == 0 && rem.tv_nsec > 800000000 && rem.tv_nsec < 1000000000,
          "nanosleep cut short by SIGALRM: EINTR, the time left in rem");

    alarms = 0;
    v = (struct itimerval){{0, 20000}, {0, 20000}};
    setitimer(ITIMER_REAL, &v, NULL);
    getitimer(ITIMER_REAL, &v);
    check(v.it_interval.tv_sec == 0 && v.it_interval.tv_usec == 20000, "getitimer: the interval");
    sleep_ms(300);
    v = (struct itimerval){{0, 0}, {0, 0}};
    setitimer(ITIMER_REAL, &v, NULL);
    int seen = alarms;
    check(seen >= 5 && seen <= 16, "a 20 ms interval timer fires over and over");
    sleep_ms(100);
    check(alarms == seen, "...and stops once disarmed");

    v = (struct itimerval){{0, 0}, {10, 0}};
    setitimer(ITIMER_REAL, &v, NULL);
    pid_t pid = fork();
    if (pid == 0) {
        struct itimerval c;
        getitimer(ITIMER_REAL, &c);
        _exit(left_us(&c) == 0 ? 0 : 1);
    }
    int status;
    waitpid(pid, &status, 0);
    check(WIFEXITED(status) && WEXITSTATUS(status) == 0, "fork: the child has no timer");
    getitimer(ITIMER_REAL, &v);
    check(left_us(&v) > 9000000, "fork: the parent's is still set");
    v = (struct itimerval){{0, 0}, {0, 0}};
    setitimer(ITIMER_REAL, &v, NULL);

    pid = fork();
    if (pid == 0) {
        struct itimerval c = {{0, 0}, {30, 0}};
        setitimer(ITIMER_REAL, &c, NULL);
        execl(self_path, self_path, "--timer-after-exec", (char *)NULL);
        _exit(2);
    }
    waitpid(pid, &status, 0);
    check(WIFEXITED(status) && WEXITSTATUS(status) == 0, "execve keeps the timer");

    v = (struct itimerval){{0, 0}, {10, 0}};
    check(setitimer(ITIMER_VIRTUAL, &v, &old) == 0 && left_us(&old) == 0, "ITIMER_VIRTUAL can be set");
    getitimer(ITIMER_VIRTUAL, &v);
    check(left_us(&v) > 0 && left_us(&v) <= 10100000, "ITIMER_VIRTUAL reads back");
    v = (struct itimerval){{0, 0}, {0, 0}};
    setitimer(ITIMER_VIRTUAL, &v, NULL);
    signal(SIGALRM, SIG_DFL);
}

// ---- create: socket(AF_INET, ...) and what a new socket says ----

static int opt(int fd, int level, int name) {
    int v = -12345;
    socklen_t len = sizeof v;
    if (getsockopt(fd, level, name, &v, &len) < 0) return -12345;
    return v;
}

static void create_part(void) {
    int raw = socket(AF_INET, SOCK_RAW, IPPROTO_ICMP);
    check(raw >= 0, "socket(AF_INET, SOCK_RAW, IPPROTO_ICMP)");
    int ping = socket(AF_INET, SOCK_DGRAM, IPPROTO_ICMP);
    check(ping >= 0, "socket(AF_INET, SOCK_DGRAM, IPPROTO_ICMP): a ping socket");
    fails(socket(AF_INET, SOCK_SEQPACKET, 0), ESOCKTNOSUPPORT, "SOCK_SEQPACKET");
    fails(socket(AF_INET, 4, 0), ESOCKTNOSUPPORT, "SOCK_RDM");
    fails(socket(AF_INET, 11, 0), EINVAL, "type 11 (past SOCK_MAX)");
    fails(socket(AF_INET, SOCK_RAW, -1), EINVAL, "protocol -1");
    fails(socket(AF_INET, SOCK_RAW, 263), EINVAL, "protocol 263 (IPPROTO_MAX)");
    int r262 = socket(AF_INET, SOCK_RAW, 262);
    check(r262 >= 0, "a raw socket for protocol 262");
    close(r262);
    fails(socket(AF_INET, SOCK_RAW, 0), EPROTONOSUPPORT, "a raw socket for protocol 0");
    fails(socket(AF_INET, SOCK_DGRAM, IPPROTO_TCP), EPROTONOSUPPORT, "SOCK_DGRAM with IPPROTO_TCP");
    fails(socket(AF_INET, SOCK_STREAM, IPPROTO_ICMP), EPROTONOSUPPORT, "SOCK_STREAM with IPPROTO_ICMP");
    fails(socket(AF_INET, SOCK_STREAM, IPPROTO_UDP), EPROTONOSUPPORT, "SOCK_STREAM with IPPROTO_UDP");
    fails(socket(AF_INET, SOCK_RAW | 0x1000, IPPROTO_ICMP), EINVAL, "an unknown flag");
    int nb = socket(AF_INET, SOCK_DGRAM | SOCK_NONBLOCK | SOCK_CLOEXEC, IPPROTO_ICMP);
    check(nb >= 0 && (fcntl(nb, F_GETFL) & O_NONBLOCK) && (fcntl(nb, F_GETFD) & FD_CLOEXEC), "SOCK_NONBLOCK and SOCK_CLOEXEC");
    close(nb);
    int sv[2];
    fails(socketpair(AF_INET, SOCK_DGRAM, IPPROTO_ICMP, sv), EOPNOTSUPP, "socketpair of ping sockets");
    fails(socketpair(AF_INET, SOCK_STREAM, 0, sv), EOPNOTSUPP, "socketpair(AF_INET, SOCK_STREAM)");
    fails(socketpair(AF_INET, SOCK_SEQPACKET, 0, sv), ESOCKTNOSUPPORT, "socketpair(AF_INET, SOCK_SEQPACKET)");
    check(opt(raw, SOL_SOCKET, SO_TYPE) == SOCK_RAW && opt(raw, SOL_SOCKET, SO_PROTOCOL) == IPPROTO_ICMP &&
              opt(raw, SOL_SOCKET, SO_DOMAIN) == AF_INET, "raw: SO_TYPE, SO_PROTOCOL, SO_DOMAIN");
    check(opt(ping, SOL_SOCKET, SO_TYPE) == SOCK_DGRAM && opt(ping, SOL_SOCKET, SO_PROTOCOL) == IPPROTO_ICMP,
          "ping: SO_TYPE, SO_PROTOCOL");
    struct stat st;
    check(fstat(raw, &st) == 0 && S_ISSOCK(st.st_mode) && fstat(ping, &st) == 0 && S_ISSOCK(st.st_mode), "fstat: sockets");
    struct sockaddr_in a;
    socklen_t len = sizeof a;
    fails(getpeername(raw, (struct sockaddr *)&a, &len), ENOTCONN, "getpeername, not connected");
    len = sizeof a;
    check(getsockname(raw, (struct sockaddr *)&a, &len) == 0 && len == 16 && ntohs(a.sin_port) == IPPROTO_ICMP &&
              a.sin_addr.s_addr == 0, "raw: getsockname gives the protocol as the port");
    len = sizeof a;
    check(getsockname(ping, (struct sockaddr *)&a, &len) == 0 && a.sin_port == 0 && a.sin_family == AF_INET,
          "ping: getsockname before bind: port 0");
    check(opt(raw, SOL_IP, IP_HDRINCL) == 0, "raw: IP_HDRINCL off");
    check(opt(raw, SOL_SOCKET, SO_REUSEADDR) == 1 && opt(ping, SOL_SOCKET, SO_REUSEADDR) == 1, "SO_REUSEADDR starts on");
    int rr = socket(AF_INET, SOCK_RAW, IPPROTO_RAW);
    check(rr >= 0 && opt(rr, SOL_IP, IP_HDRINCL) == 1, "IPPROTO_RAW: IP_HDRINCL on");
    close(rr);
    fails(listen(ping, 1), EOPNOTSUPP, "listen");
    fails(accept(ping, NULL, NULL), EOPNOTSUPP, "accept");
    close(raw);
    close(ping);
}

// ---- ping: ICMP echo over ping sockets, to the loopback ----

static void ping_part(void) {
    uint8_t buf[5000], in[5000];
    int s = socket(AF_INET, SOCK_DGRAM, IPPROTO_ICMP);
    struct sockaddr_in lo = addr_of("127.0.0.1", 4242);
    check(bind(s, (struct sockaddr *)&lo, sizeof lo) == 0, "bind to 127.0.0.1, identifier 4242");
    struct sockaddr_in a;
    socklen_t len = sizeof a;
    check(getsockname(s, (struct sockaddr *)&a, &len) == 0 && ntohs(a.sin_port) == 4242 && same_ip(&a, "127.0.0.1"),
          "getsockname: 127.0.0.1, port 4242");
    fails(bind(s, (struct sockaddr *)&lo, sizeof lo), EINVAL, "bind again");
    int t = socket(AF_INET, SOCK_DGRAM, IPPROTO_ICMP);
    check(bind(t, (struct sockaddr *)&lo, sizeof lo) == 0, "another socket, same identifier (both SO_REUSEADDR)");
    close(t);
    t = socket(AF_INET, SOCK_DGRAM, IPPROTO_ICMP);
    int off = 0;
    setsockopt(t, SOL_SOCKET, SO_REUSEADDR, &off, sizeof off);
    fails(bind(t, (struct sockaddr *)&lo, sizeof lo), EADDRINUSE, "...but not without SO_REUSEADDR");
    struct sockaddr_in any0 = addr_of("0.0.0.0", 0);
    check(bind(t, (struct sockaddr *)&any0, sizeof any0) == 0, "identifier 0: one is picked");
    len = sizeof a;
    getsockname(t, (struct sockaddr *)&a, &len);
    check(a.sin_port != 0 && ntohs(a.sin_port) != 4242, "...and it's free");
    close(t);
    t = socket(AF_INET, SOCK_DGRAM, IPPROTO_ICMP);
    fails(bind(t, (struct sockaddr *)&lo, 8), EINVAL, "bind with a short address");
    struct sockaddr_in un = lo;
    un.sin_family = AF_UNIX;
    fails(bind(t, (struct sockaddr *)&un, sizeof un), EAFNOSUPPORT, "bind AF_UNIX");
    struct sockaddr_in far = addr_of("8.8.8.8", 0);
    fails(bind(t, (struct sockaddr *)&far, sizeof far), EADDRNOTAVAIL, "bind to an address not Velora's");
    struct sockaddr_in unspec = addr_of("0.0.0.0", 0);
    unspec.sin_family = AF_UNSPEC;
    check(bind(t, (struct sockaddr *)&unspec, sizeof unspec) == 0, "bind AF_UNSPEC to 0.0.0.0");
    close(t);

    size_t n = echo(buf, 8, 0, 0x1234, 7, 40, 0);
    check(sendto(s, buf, n, 0, (struct sockaddr *)&lo, sizeof lo) == (ssize_t)n, "sendto an echo request");
    check(readable(s, 2000), "poll: the reply arrives");
    struct sockaddr_in from;
    socklen_t flen = sizeof from;
    memset(&from, 0xff, sizeof from);
    ssize_t got = recvfrom(s, in, sizeof in, 0, (struct sockaddr *)&from, &flen);
    check(got == (ssize_t)n, "recvfrom: the reply, without an IP header");
    check(in[0] == 0 && in[1] == 0, "...an echo reply");
    check(in[4] == (4242 >> 8) && in[5] == (4242 & 0xff), "...with the socket's identifier, not the one sent");
    check(in[6] == 0 && in[7] == 7 && memcmp(in + 8, buf + 8, 40) == 0, "...the sequence number and data sent");
    check(cksum(in, got) == 0, "...and a good checksum");
    check(flen == 16 && from.sin_family == AF_INET && from.sin_port == 0 && same_ip(&from, "127.0.0.1"),
          "...from 127.0.0.1, port 0");
    fails(recv(s, in, sizeof in, MSG_DONTWAIT), EAGAIN, "MSG_DONTWAIT with nothing there");

    n = echo(buf, 13, 0, 1, 1, 0, 0);
    fails(sendto(s, buf, n, 0, (struct sockaddr *)&lo, sizeof lo), EINVAL, "a timestamp request");
    n = echo(buf, 8, 1, 1, 1, 0, 0);
    fails(sendto(s, buf, n, 0, (struct sockaddr *)&lo, sizeof lo), EINVAL, "an echo request with code 1");
    fails(sendto(s, buf, 4, 0, (struct sockaddr *)&lo, sizeof lo), EINVAL, "4 bytes");
    n = echo(buf, 8, 0, 1, 1, 0, 0);
    fails(sendto(s, buf, n, MSG_OOB, (struct sockaddr *)&lo, sizeof lo), EOPNOTSUPP, "MSG_OOB");
    static uint8_t huge[70000];
    echo(huge, 8, 0, 1, 1, 0, 0);
    fails(sendto(s, huge, sizeof huge, 0, (struct sockaddr *)&lo, sizeof lo), EMSGSIZE, "70000 bytes");
    fails(send(s, buf, n, 0), EDESTADDRREQ, "send, not connected");
    fails(sendto(s, buf, n, 0, (struct sockaddr *)&lo, 8), EINVAL, "sendto a short address");
    fails(sendto(s, buf, n, 0, (struct sockaddr *)&un, sizeof un), EAFNOSUPPORT, "sendto AF_UNIX");
    fails(sendto(s, buf, n, 0, (struct sockaddr *)&unspec, sizeof unspec), EAFNOSUPPORT, "sendto AF_UNSPEC");

    n = echo(buf, 8, 0, 0, 21, 10, 0);
    sendto(s, buf, n, 0, (struct sockaddr *)&lo, sizeof lo);
    readable(s, 2000);
    check(recv(s, in, sizeof in, MSG_PEEK) == (ssize_t)n && in[7] == 21, "MSG_PEEK");
    check(recv(s, in, sizeof in, 0) == (ssize_t)n && in[7] == 21, "...then the same reply again");

    n = echo(buf, 8, 0, 0, 22, 30, 0);
    sendto(s, buf, n, 0, (struct sockaddr *)&lo, sizeof lo);
    readable(s, 2000);
    struct iovec iov = {in, 10};
    struct msghdr msg = {.msg_iov = &iov, .msg_iovlen = 1};
    check(recvmsg(s, &msg, 0) == 10 && (msg.msg_flags & MSG_TRUNC), "recvmsg into 10 bytes: 10, MSG_TRUNC");
    fails(recv(s, in, sizeof in, MSG_DONTWAIT), EAGAIN, "...and the rest is gone");
    sendto(s, buf, n, 0, (struct sockaddr *)&lo, sizeof lo);
    readable(s, 2000);
    check(recv(s, in, 10, MSG_TRUNC) == 10, "MSG_TRUNC on a ping socket still gives what was copied");

    for (int i = 1; i <= 3; i++) {
        n = echo(buf, 8, 0, 0, 100 + i, 8, 0);
        sendto(s, buf, n, 0, (struct sockaddr *)&lo, sizeof lo);
    }
    int order = 1;
    for (int i = 1; i <= 3; i++) {
        readable(s, 2000);
        order &= recv(s, in, sizeof in, 0) == (ssize_t)n && in[7] == 100 + i;
    }
    check(order, "three replies, in order");

    n = echo(buf, 8, 0, 0, 5, 4000, 0);
    sendto(s, buf, n, 0, (struct sockaddr *)&lo, sizeof lo);
    readable(s, 2000);
    check(recv(s, in, sizeof in, 0) == (ssize_t)n && memcmp(in + 8, buf + 8, 4000) == 0, "4000 bytes of data, whole");

    struct sockaddr_in lo5 = addr_of("127.0.0.5", 0);
    int u = socket(AF_INET, SOCK_DGRAM, IPPROTO_ICMP);
    n = echo(buf, 8, 0, 0, 1, 0, 0);
    sendto(u, buf, n, 0, (struct sockaddr *)&lo5, sizeof lo5);
    flen = sizeof from;
    check(readable(u, 2000) && recvfrom(u, in, sizeof in, 0, (struct sockaddr *)&from, &flen) == (ssize_t)n &&
              same_ip(&from, "127.0.0.5"), "an echo to 127.0.0.5 comes back from it");
    len = sizeof a;
    check(getsockname(u, (struct sockaddr *)&a, &len) == 0 && a.sin_port != 0, "sendto binds an unbound socket");
    struct sockaddr_in zero = addr_of("0.0.0.0", 0);
    sendto(u, buf, n, 0, (struct sockaddr *)&zero, sizeof zero);
    flen = sizeof from;
    check(readable(u, 2000) && recvfrom(u, in, sizeof in, 0, (struct sockaddr *)&from, &flen) == (ssize_t)n &&
              same_ip(&from, "127.0.0.1"), "an echo to 0.0.0.0 comes back from 127.0.0.1");
    close(u);

    u = socket(AF_INET, SOCK_DGRAM, IPPROTO_ICMP);
    check(connect(u, (struct sockaddr *)&lo, sizeof lo) == 0, "connect to 127.0.0.1");
    len = sizeof a;
    check(getpeername(u, (struct sockaddr *)&a, &len) == 0 && same_ip(&a, "127.0.0.1"), "getpeername");
    len = sizeof a;
    check(getsockname(u, (struct sockaddr *)&a, &len) == 0 && same_ip(&a, "127.0.0.1") && a.sin_port != 0,
          "getsockname: bound by connect, from 127.0.0.1");
    check(send(u, buf, n, 0) == (ssize_t)n && readable(u, 2000) && recv(u, in, sizeof in, 0) == (ssize_t)n, "send and recv, connected");
    check(write(u, buf, n) == (ssize_t)n && readable(u, 2000) && read(u, in, sizeof in) == (ssize_t)n, "write and read, connected");
    check(connect(u, (struct sockaddr *)&unspec, sizeof unspec) == 0, "connect AF_UNSPEC: disconnect");
    len = sizeof a;
    fails(getpeername(u, (struct sockaddr *)&a, &len), ENOTCONN, "getpeername after");
    fails(send(u, buf, n, 0), EDESTADDRREQ, "send after");
    close(u);

    u = socket(AF_INET, SOCK_DGRAM, IPPROTO_ICMP);
    fails(shutdown(u, SHUT_RD), ENOTCONN, "shutdown, not connected");
    check(recv(u, in, sizeof in, 0) == 0, "...but it took effect: recv gives 0");
    struct pollfd p = {u, POLLIN | POLLOUT | POLLRDHUP, 0};
    check(poll(&p, 1, 0) == 1 && (p.revents & POLLIN) && (p.revents & POLLRDHUP) && (p.revents & POLLOUT), "poll: POLLIN, POLLRDHUP, POLLOUT");
    fails(shutdown(u, 3), EINVAL, "shutdown(3)");
    close(u);

    check(opt(s, SOL_SOCKET, SO_ERROR) == 0, "SO_ERROR: 0");
    int v = 4096;
    setsockopt(s, SOL_SOCKET, SO_RCVBUF, &v, sizeof v);
    check(opt(s, SOL_SOCKET, SO_RCVBUF) == 8192, "SO_RCVBUF 4096 reads back 8192");
    check(opt(s, SOL_IP, IP_TTL) == 64, "IP_TTL: 64");
    v = 0;
    fails(setsockopt(s, SOL_IP, IP_TTL, &v, sizeof v), EINVAL, "IP_TTL 0");
    v = 256;
    fails(setsockopt(s, SOL_IP, IP_TTL, &v, sizeof v), EINVAL, "IP_TTL 256");
    v = 10;
    setsockopt(s, SOL_IP, IP_TTL, &v, sizeof v);
    check(opt(s, SOL_IP, IP_TTL) == 10, "IP_TTL 10");
    v = -1;
    check(setsockopt(s, SOL_IP, IP_TTL, &v, sizeof v) == 0 && opt(s, SOL_IP, IP_TTL) == 64, "IP_TTL -1: back to 64");
    v = 1;
    fails(setsockopt(s, SOL_IP, IP_HDRINCL, &v, sizeof v), ENOPROTOOPT, "IP_HDRINCL on a ping socket");
    fails(setsockopt(s, SOL_RAW, ICMP_FILTER, &v, sizeof v), ENOPROTOOPT, "ICMP_FILTER on a ping socket");
    fails(setsockopt(s, SOL_SOCKET, 9999, &v, sizeof v), ENOPROTOOPT, "an unknown socket option");
    fails(setsockopt(s, 999, 1, &v, sizeof v), ENOPROTOOPT, "an unknown level");
    close(s);
}

// ---- raw: raw sockets on the loopback ----

static void raw_part(void) {
    uint8_t buf[2000], in[2000];
    struct sockaddr_in lo = addr_of("127.0.0.1", 0);
    int r = socket(AF_INET, SOCK_RAW, IPPROTO_ICMP);
    size_t n = echo(buf, 8, 0, 0x4321, 9, 24, 1);
    check(sendto(r, buf, n, 0, (struct sockaddr *)&lo, sizeof lo) == (ssize_t)n, "sendto an echo request");
    check(readable(r, 2000), "poll: something arrives");
    struct sockaddr_in from;
    socklen_t flen = sizeof from;
    ssize_t got = recvfrom(r, in, sizeof in, 0, (struct sockaddr *)&from, &flen);
    check(got == (ssize_t)(20 + n) && in[0] == 0x45 && in[9] == IPPROTO_ICMP, "the request itself, with its IP header");
    check(in[6] == 0x40 && in[7] == 0, "...DF set");
    check(((in[2] << 8) | in[3]) == got && cksum(in, 20) == 0, "...its total length and header checksum");
    check(memcmp(in + 12, "\x7f\0\0\x01\x7f\0\0\x01", 8) == 0 && in[8] == 64, "...from and to 127.0.0.1, TTL 64");
    check(in[20] == 8 && in[24] == 0x43 && in[25] == 0x21, "...an echo request with the identifier sent");
    check(same_ip(&from, "127.0.0.1") && from.sin_port == 0 && flen == 16, "recvfrom: 127.0.0.1, port 0");
    check(readable(r, 2000), "then the reply");
    got = recv(r, in, sizeof in, 0);
    check(got == (ssize_t)(20 + n) && in[20] == 0 && in[24] == 0x43 && in[25] == 0x21 && in[27] == 9, "...an echo reply, same identifier and sequence");
    check(cksum(in + 20, n) == 0 && memcmp(in + 28, buf + 8, 24) == 0, "...a good checksum, the data sent");
    check(in[6] == 0 && in[7] == 0 && cksum(in, 20) == 0, "...without DF, a good header checksum");

    uint32_t filter = 1u << 8;
    check(setsockopt(r, SOL_RAW, ICMP_FILTER, &filter, sizeof filter) == 0, "ICMP_FILTER: no echo requests");
    uint32_t back = 0;
    socklen_t blen = sizeof back;
    check(getsockopt(r, SOL_RAW, ICMP_FILTER, &back, &blen) == 0 && back == filter && blen == 4, "ICMP_FILTER reads back");
    sendto(r, buf, n, 0, (struct sockaddr *)&lo, sizeof lo);
    readable(r, 2000);
    got = recv(r, in, sizeof in, 0);
    check(got > 20 && in[20] == 0, "only the reply arrives");
    sleep_ms(50);
    fails(recv(r, in, sizeof in, MSG_DONTWAIT), EAGAIN, "...and nothing else");
    sendto(r, buf, n, 0, (struct sockaddr *)&lo, sizeof lo);
    readable(r, 2000);
    check(recv(r, in, 10, MSG_TRUNC) == (ssize_t)(20 + n), "MSG_TRUNC on a raw socket gives the real length");

    struct sockaddr_in unspec = lo;
    unspec.sin_family = AF_UNSPEC;
    check(sendto(r, buf, n, 0, (struct sockaddr *)&unspec, sizeof unspec) == (ssize_t)n, "sendto AF_UNSPEC: taken as AF_INET");
    readable(r, 2000);
    recv(r, in, sizeof in, 0);
    struct sockaddr_in un = lo;
    un.sin_family = AF_UNIX;
    fails(sendto(r, buf, n, 0, (struct sockaddr *)&un, sizeof un), EAFNOSUPPORT, "sendto AF_UNIX");
    fails(sendto(r, buf, n, 0, (struct sockaddr *)&lo, 8), EINVAL, "sendto a short address");
    fails(send(r, buf, n, 0), EDESTADDRREQ, "send, not connected");

    int seer = socket(AF_INET, SOCK_RAW, IPPROTO_ICMP);
    int ttl = 5;
    int s5 = socket(AF_INET, SOCK_RAW, IPPROTO_ICMP);
    setsockopt(s5, SOL_IP, IP_TTL, &ttl, sizeof ttl);
    sendto(s5, buf, n, 0, (struct sockaddr *)&lo, sizeof lo);
    readable(seer, 2000);
    got = recv(seer, in, sizeof in, 0);
    check(got > 20 && in[20] == 8 && in[8] == 5, "IP_TTL 5: the request goes out with TTL 5");
    close(s5);
    close(seer);

    // UDP to a closed port: ICMP port unreachable.
    int ru = socket(AF_INET, SOCK_RAW, IPPROTO_UDP);
    uint8_t udp[12] = {0x30, 0x39, 0x00, 0x09, 0x00, 0x0c, 0x00, 0x00, 'p', 'i', 'n', 'g'};
    check(sendto(ru, udp, sizeof udp, 0, (struct sockaddr *)&lo, sizeof lo) == sizeof udp, "a raw UDP datagram to port 9");
    check(readable(ru, 2000) && recv(ru, in, sizeof in, 0) == 32 && in[9] == IPPROTO_UDP, "the raw UDP socket sees it");
    int found = 0;
    for (int i = 0; i < 4 && readable(r, 1000); i++) {
        got = recv(r, in, sizeof in, 0);
        if (got >= 20 + 8 + 20 + 8 && in[20] == 3 && in[21] == 3) {
            found = in[28 + 9] == IPPROTO_UDP && in[28 + 20 + 2] == 0 && in[28 + 20 + 3] == 9 &&
                    cksum(in + 20, got - 20) == 0 && (in[1] & 0xc0) == 0xc0;
            break;
        }
    }
    check(found, "ICMP port unreachable, quoting the datagram");
    close(ru);

    // IP_HDRINCL: a packet of protocol 253, header and all.
    int rr = socket(AF_INET, SOCK_RAW, IPPROTO_RAW);
    uint8_t pkt[28] = {0x45, 0, 0, 0, 0, 0, 0x40, 0, 33, 253, 0, 0, 0, 0, 0, 0, 127, 0, 0, 1, 'v', 'e', 'l', 'o', 'r', 'a', '!', '!'};
    check(sendto(rr, pkt, sizeof pkt, 0, (struct sockaddr *)&lo, sizeof lo) == sizeof pkt, "IPPROTO_RAW: send a whole packet of protocol 253");
    found = 0;
    for (int i = 0; i < 4 && readable(r, 1000); i++) {
        got = recv(r, in, sizeof in, 0);
        if (got >= 48 && in[20] == 3 && in[21] == 2 && in[28 + 9] == 253) {
            found = 1;
            break;
        }
    }
    check(found, "...nobody takes it: ICMP protocol unreachable");
    int r253 = socket(AF_INET, SOCK_RAW, 253);
    sendto(rr, pkt, sizeof pkt, 0, (struct sockaddr *)&lo, sizeof lo);
    check(readable(r253, 2000) && recv(r253, in, sizeof in, 0) == 28, "a raw socket for 253 gets it");
    check(((in[2] << 8) | in[3]) == 28 && cksum(in, 20) == 0 && memcmp(in + 12, "\x7f\0\0\x01", 4) == 0 &&
              in[8] == 33 && (in[4] | in[5]) == 0 && memcmp(in + 20, "velora!!", 8) == 0,
          "...with the length, checksum and source filled in, DF so no identification");
    pkt[6] = 0;
    sendto(rr, pkt, sizeof pkt, 0, (struct sockaddr *)&lo, sizeof lo);
    check(readable(r253, 2000) && recv(r253, in, sizeof in, 0) == 28 && (in[4] | in[5]) != 0 && cksum(in, 20) == 0,
          "without DF it gets an identification");
    sleep_ms(100);
    found = 0;
    while (recv(r, in, sizeof in, MSG_DONTWAIT) > 0) {
        if (in[20] == 3 && in[21] == 2) found = 1;
    }
    check(!found, "...and no protocol unreachable this time");
    uint8_t shortpkt[10] = {0x45};
    fails(sendto(rr, shortpkt, sizeof shortpkt, 0, (struct sockaddr *)&lo, sizeof lo), EINVAL, "IP_HDRINCL: less than a header");
    close(rr);
    close(r253);

    int b = socket(AF_INET, SOCK_RAW, IPPROTO_ICMP);
    check(bind(b, (struct sockaddr *)&lo, sizeof lo) == 0, "bind to 127.0.0.1");
    struct sockaddr_in far = addr_of("8.8.8.8", 0);
    int b2 = socket(AF_INET, SOCK_RAW, IPPROTO_ICMP);
    fails(bind(b2, (struct sockaddr *)&far, sizeof far), EADDRNOTAVAIL, "bind to an address not Velora's");
    check(connect(b2, (struct sockaddr *)&lo, sizeof lo) == 0, "connect to 127.0.0.1");
    fails(bind(b2, (struct sockaddr *)&lo, sizeof lo), EINVAL, "bind once connected");
    n = echo(buf, 8, 0, 0x777, 1, 0, 1);
    check(send(b2, buf, n, 0) == (ssize_t)n, "send, connected");
    check(readable(b2, 2000) && recv(b2, in, sizeof in, 0) == (ssize_t)(20 + n), "recv, connected");
    close(b);
    close(b2);
    close(r);
}

// ---- route: through the card's 10.0.2.15/24, gateway 10.0.2.2 ----

static void route_part(void) {
    uint8_t buf[64], in[256];
    struct sockaddr_in gw = addr_of("10.0.2.2", 0), bcast = addr_of("255.255.255.255", 0);
    struct sockaddr_in subnet_bcast = addr_of("10.0.2.255", 0), me = addr_of("10.0.2.15", 0);
    size_t n = echo(buf, 8, 0, 0, 1, 8, 0);
    int s = socket(AF_INET, SOCK_DGRAM, IPPROTO_ICMP);
    check(connect(s, (struct sockaddr *)&gw, sizeof gw) == 0, "connect to the gateway");
    struct sockaddr_in a;
    socklen_t len = sizeof a;
    check(getsockname(s, (struct sockaddr *)&a, &len) == 0 && same_ip(&a, "10.0.2.15"), "...from 10.0.2.15");
    close(s);
    s = socket(AF_INET, SOCK_DGRAM, IPPROTO_ICMP);
    check(sendto(s, buf, n, 0, (struct sockaddr *)&gw, sizeof gw) == (ssize_t)n, "sendto the gateway");
    fails(sendto(s, buf, n, 0, (struct sockaddr *)&bcast, sizeof bcast), EACCES, "sendto 255.255.255.255");
    fails(sendto(s, buf, n, 0, (struct sockaddr *)&subnet_bcast, sizeof subnet_bcast), EACCES, "sendto 10.0.2.255");
    int on = 1;
    setsockopt(s, SOL_SOCKET, SO_BROADCAST, &on, sizeof on);
    check(opt(s, SOL_SOCKET, SO_BROADCAST) == 1, "SO_BROADCAST");
    check(sendto(s, buf, n, 0, (struct sockaddr *)&bcast, sizeof bcast) == (ssize_t)n, "...then sendto 255.255.255.255");
    close(s);
    s = socket(AF_INET, SOCK_DGRAM, IPPROTO_ICMP);
    fails(connect(s, (struct sockaddr *)&bcast, sizeof bcast), EACCES, "connect to 255.255.255.255");
    close(s);
    s = socket(AF_INET, SOCK_DGRAM, IPPROTO_ICMP);
    check(bind(s, (struct sockaddr *)&me, sizeof me) == 0, "bind to 10.0.2.15");
    sendto(s, buf, n, 0, (struct sockaddr *)&me, sizeof me);
    struct sockaddr_in from;
    socklen_t flen = sizeof from;
    check(readable(s, 2000) && recvfrom(s, in, sizeof in, 0, (struct sockaddr *)&from, &flen) == (ssize_t)n &&
              same_ip(&from, "10.0.2.15"), "an echo to 10.0.2.15 comes back from it");
    close(s);
    s = socket(AF_INET, SOCK_DGRAM, IPPROTO_ICMP);
    struct sockaddr_in other = addr_of("10.0.2.99", 0);
    fails(bind(s, (struct sockaddr *)&other, sizeof other), EADDRNOTAVAIL, "bind to 10.0.2.99");
    close(s);
    int r = socket(AF_INET, SOCK_RAW, IPPROTO_ICMP);
    check(bind(r, (struct sockaddr *)&bcast, sizeof bcast) == 0, "a raw socket binds to 255.255.255.255");
    close(r);
}

// ---- wire (named only): a ping over the card, to QEMU's gateway ----

static void wire_part(void) {
    uint8_t buf[128], in[256];
    struct sockaddr_in gw = addr_of("10.0.2.2", 0);
    int s = socket(AF_INET, SOCK_DGRAM, IPPROTO_ICMP);
    size_t n = echo(buf, 8, 0, 0, 3, 56, 0);
    check(sendto(s, buf, n, 0, (struct sockaddr *)&gw, sizeof gw) == (ssize_t)n, "ping socket: sendto 10.0.2.2");
    struct sockaddr_in from;
    socklen_t flen = sizeof from;
    check(readable(s, 3000) && recvfrom(s, in, sizeof in, 0, (struct sockaddr *)&from, &flen) == (ssize_t)n &&
              in[0] == 0 && in[7] == 3 && same_ip(&from, "10.0.2.2"), "...the gateway answers");
    close(s);
    int r = socket(AF_INET, SOCK_RAW, IPPROTO_ICMP);
    n = echo(buf, 8, 0, 0xbeef, 4, 56, 1);
    check(sendto(r, buf, n, 0, (struct sockaddr *)&gw, sizeof gw) == (ssize_t)n, "raw socket: sendto 10.0.2.2");
    check(readable(r, 3000) && recv(r, in, sizeof in, 0) == (ssize_t)(20 + n) && in[20] == 0 && in[24] == 0xbe &&
              memcmp(in + 12, "\x0a\0\x02\x02", 4) == 0, "...the reply, from 10.0.2.2");
    close(r);
}

int main(int argc, char **argv) {
    self_path = argv[0];
    if (argc > 1 && strcmp(argv[1], "--timer-after-exec") == 0) {
        struct itimerval v;
        getitimer(ITIMER_REAL, &v);
        return left_us(&v) > 20000000 ? 0 : 1;
    }
    static const struct { const char *name; void (*run)(void); int named_only; } parts[] = {
        {"timers", timers_part, 0}, {"create", create_part, 0}, {"ping", ping_part, 0},
        {"raw", raw_part, 0}, {"route", route_part, 0}, {"wire", wire_part, 1},
    };
    for (unsigned i = 0; i < sizeof parts / sizeof parts[0]; i++) {
        int chosen = 0;
        for (int a = 1; a < argc; a++) chosen |= strcmp(argv[a], parts[i].name) == 0;
        if ((argc < 2 && !parts[i].named_only) || chosen) parts[i].run();
    }
    puts(failures ? "nettest: FAILED" : "nettest: OK");
    return failures != 0;
}
