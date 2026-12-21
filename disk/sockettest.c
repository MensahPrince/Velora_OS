// sockettest: Unix-domain sockets (AF_UNIX), checked against what Linux
// does: making sockets and their options, connected pairs, binding to
// paths and abstract names, listen/connect/accept, datagrams and
// seqpacket, passing descriptors (SCM_RIGHTS) and credentials, poll and
// epoll, and calls that wait. Prints one line per check and
// "sockettest: OK" if every one passed; `sockettest NAME` runs one part
// (create, pair, stream, dgram, seqpacket, rights, block). It binds
// sockets to paths in the current directory.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/uio.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#ifndef POLLRDHUP
#define POLLRDHUP 0x2000
#endif

static int failures;

static void check(int ok, const char *what) {
    printf("sockettest: %-60s %s\n", what, ok ? "ok" : "FAILED");
    fflush(stdout);
    if (!ok) failures++;
}

// The result of a call that should fail: -errno, or what it returned.
static long err(long result) { return result < 0 ? -errno : result; }

static long now_ms(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec * 1000 + t.tv_nsec / 1000000;
}

static void sleep_ms(long ms) {
    struct timespec t = {ms / 1000, (ms % 1000) * 1000000};
    nanosleep(&t, NULL);
}

// An address for `name`: abstract if it starts with '@', else a path.
static socklen_t address(struct sockaddr_un *addr, const char *name) {
    memset(addr, 0, sizeof *addr);
    addr->sun_family = AF_UNIX;
    size_t len = strlen(name);
    memcpy(addr->sun_path, name, len);
    if (name[0] == '@') addr->sun_path[0] = 0;
    return offsetof(struct sockaddr_un, sun_path) + len + (name[0] == '@' ? 0 : 1);
}

static int bind_to(int fd, const char *name) {
    struct sockaddr_un addr;
    socklen_t len = address(&addr, name);
    return bind(fd, (struct sockaddr *)&addr, len) < 0 ? -errno : 0;
}

static int connect_to(int fd, const char *name) {
    struct sockaddr_un addr;
    socklen_t len = address(&addr, name);
    return connect(fd, (struct sockaddr *)&addr, len) < 0 ? -errno : 0;
}

static int option(int fd, int name) {
    int value = -1;
    socklen_t len = sizeof value;
    return getsockopt(fd, SOL_SOCKET, name, &value, &len) < 0 ? -errno : value;
}

// A listening stream socket bound to `name`.
static int listener(const char *name, int backlog) {
    int fd = socket(AF_UNIX, SOCK_STREAM, 0);
    if (name[0] != '@') unlink(name);
    bind_to(fd, name);
    listen(fd, backlog);
    return fd;
}

// ---- create ----

static void test_create(void) {
    // An address with a name, on what isn't a socket: this once
    // panicked Velora (udp.md).
    struct sockaddr_un nowhere = {.sun_family = AF_UNIX, .sun_path = "/tmp/a-name-long-enough-to-matter"};
    int not_socket = open("/", O_RDONLY);
    for (int i = 0; i < 20; i++) {
        bind(-1, (struct sockaddr *)&nowhere, sizeof nowhere);
        connect(-1, (struct sockaddr *)&nowhere, sizeof nowhere);
    }
    check(err(bind(-1, (struct sockaddr *)&nowhere, sizeof nowhere)) == -EBADF, "bind on no descriptor: EBADF");
    check(err(connect(-1, (struct sockaddr *)&nowhere, sizeof nowhere)) == -EBADF, "connect on no descriptor: EBADF");
    check(err(bind(not_socket, (struct sockaddr *)&nowhere, sizeof nowhere)) == -ENOTSOCK, "bind on a directory: ENOTSOCK");
    check(err(connect(not_socket, (struct sockaddr *)&nowhere, sizeof nowhere)) == -ENOTSOCK, "connect on a directory: ENOTSOCK");
    check(err(sendto(not_socket, "x", 1, 0, (struct sockaddr *)&nowhere, sizeof nowhere)) == -ENOTSOCK, "sendto on a directory: ENOTSOCK");
    close(not_socket);
    int s = socket(AF_UNIX, SOCK_STREAM, 0);
    check(s >= 0, "a stream socket");
    check(option(s, SO_TYPE) == SOCK_STREAM, "SO_TYPE: SOCK_STREAM");
    check(option(s, SO_DOMAIN) == AF_UNIX, "SO_DOMAIN: AF_UNIX");
    check(option(s, SO_PROTOCOL) == 0, "SO_PROTOCOL: 0");
    check(option(s, SO_ACCEPTCONN) == 0, "SO_ACCEPTCONN: 0");
    check(option(s, SO_ERROR) == 0, "SO_ERROR: 0");
    check(option(s, SO_SNDBUF) > 0 && option(s, SO_RCVBUF) > 0, "SO_SNDBUF and SO_RCVBUF");
    int size = 50000;
    setsockopt(s, SOL_SOCKET, SO_SNDBUF, &size, sizeof size);
    check(option(s, SO_SNDBUF) == 100000, "setting SO_SNDBUF to 50000: doubled");
    check(option(s, 9999) == -ENOPROTOOPT, "an unknown option: ENOPROTOOPT");
    int value;
    socklen_t len = sizeof value;
    check(err(getsockopt(s, 0, SO_TYPE, &value, &len)) == -EOPNOTSUPP, "a level other than SOL_SOCKET: EOPNOTSUPP");
    struct stat st;
    check(fstat(s, &st) == 0 && S_ISSOCK(st.st_mode), "fstat: a socket");
    check(err(lseek(s, 0, SEEK_SET)) == -ESPIPE, "lseek: ESPIPE");
    char c;
    check(err(read(s, &c, 1)) == -EINVAL, "read before connecting: EINVAL");
    check(err(write(s, "x", 1)) == -ENOTCONN, "write before connecting: ENOTCONN");
    struct pollfd pfd = {.fd = s, .events = POLLIN | POLLOUT};
    check(poll(&pfd, 1, 0) == 1 && pfd.revents == (POLLOUT | POLLHUP), "poll before connecting: POLLOUT and POLLHUP");
    close(s);

    int d = socket(AF_UNIX, SOCK_DGRAM, 0);
    check(d >= 0 && option(d, SO_TYPE) == SOCK_DGRAM, "a datagram socket");
    close(d);
    int q = socket(AF_UNIX, SOCK_SEQPACKET, 0);
    check(q >= 0 && option(q, SO_TYPE) == SOCK_SEQPACKET, "a seqpacket socket");
    close(q);
    int r = socket(AF_UNIX, SOCK_RAW, 0);
    check(r >= 0 && option(r, SO_TYPE) == SOCK_DGRAM, "SOCK_RAW: a datagram socket");
    close(r);
    int p = socket(AF_UNIX, SOCK_STREAM, PF_UNIX);
    check(p >= 0, "protocol PF_UNIX");
    close(p);
    check(err(socket(AF_UNIX, SOCK_STREAM, 2)) == -EPROTONOSUPPORT, "another protocol: EPROTONOSUPPORT");
    check(err(socket(AF_UNIX, SOCK_RDM, 0)) == -ESOCKTNOSUPPORT, "SOCK_RDM: ESOCKTNOSUPPORT");
    check(err(socket(AF_UNIX, 11, 0)) == -EINVAL, "type 11: EINVAL");
    check(err(socket(AF_UNIX, SOCK_STREAM | 0x10, 0)) == -EINVAL, "an unknown type flag: EINVAL");
    check(err(socket(9999, SOCK_STREAM, 0)) == -EAFNOSUPPORT, "an unknown family: EAFNOSUPPORT");
    s = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC | SOCK_NONBLOCK, 0);
    check(fcntl(s, F_GETFD) == FD_CLOEXEC && (fcntl(s, F_GETFL) & O_NONBLOCK), "SOCK_CLOEXEC and SOCK_NONBLOCK");
    check((fcntl(s, F_GETFL) & O_ACCMODE) == O_RDWR, "open for reading and writing");
    close(s);

    int fd = open("/", O_RDONLY);
    check(err(getsockopt(fd, SOL_SOCKET, SO_TYPE, &value, &len)) == -ENOTSOCK, "getsockopt on a directory: ENOTSOCK");
    check(err(listen(fd, 1)) == -ENOTSOCK, "listen on a directory: ENOTSOCK");
    close(fd);
    check(err(listen(99, 1)) == -EBADF, "listen on a closed fd: EBADF");
}

// ---- connected pairs ----

static void test_pair(void) {
    int sv[2];
    check(socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0, "socketpair");
    check(write(sv[0], "hello", 5) == 5, "write one end");
    char buf[64] = {0};
    check(read(sv[1], buf, sizeof buf) == 5 && memcmp(buf, "hello", 5) == 0, "read it at the other");
    check(write(sv[1], "back", 4) == 4 && read(sv[0], buf, sizeof buf) == 4, "and back");
    struct ucred cred;
    socklen_t len = sizeof cred;
    check(getsockopt(sv[0], SOL_SOCKET, SO_PEERCRED, &cred, &len) == 0 && cred.pid == getpid() && len == sizeof cred,
          "SO_PEERCRED: this process");
    struct sockaddr_un addr;
    len = sizeof addr;
    check(getpeername(sv[0], (struct sockaddr *)&addr, &len) == 0 && len == sizeof(sa_family_t) && addr.sun_family == AF_UNIX,
          "getpeername of a pair: no name");
    send(sv[0], "abc", 3, 0);
    int ready = 0;
    ioctl(sv[1], FIONREAD, &ready);
    check(ready == 3, "FIONREAD: 3");
    check(recv(sv[1], buf, 2, MSG_PEEK) == 2 && recv(sv[1], buf, sizeof buf, 0) == 3, "MSG_PEEK leaves the bytes");
    check(err(recv(sv[1], buf, sizeof buf, MSG_DONTWAIT)) == -EAGAIN, "MSG_DONTWAIT with nothing: EAGAIN");

    struct iovec out[2] = {{"ab", 2}, {"cde", 3}};
    struct msghdr msg = {.msg_iov = out, .msg_iovlen = 2};
    check(sendmsg(sv[0], &msg, 0) == 5, "sendmsg from two buffers");
    char one[2], two[8] = {0};
    struct iovec in[2] = {{one, 2}, {two, 8}};
    struct msghdr got = {.msg_iov = in, .msg_iovlen = 2};
    check(recvmsg(sv[1], &got, 0) == 5 && memcmp(one, "ab", 2) == 0 && memcmp(two, "cde", 3) == 0,
          "recvmsg into two buffers");

    struct pollfd pfd = {.fd = sv[1], .events = POLLIN | POLLOUT | POLLRDHUP};
    check(poll(&pfd, 1, 0) == 1 && pfd.revents == POLLOUT, "poll, nothing to read: POLLOUT");
    check(shutdown(sv[0], SHUT_WR) == 0, "shutdown SHUT_WR");
    check(read(sv[1], buf, sizeof buf) == 0, "the other end reads end of file");
    check(poll(&pfd, 1, 0) == 1 && pfd.revents == (POLLIN | POLLOUT | POLLRDHUP), "and polls POLLIN, POLLOUT, POLLRDHUP");
    check(write(sv[1], "still", 5) == 5 && read(sv[0], buf, sizeof buf) == 5, "but can still write back");
    signal(SIGPIPE, SIG_IGN);
    check(err(write(sv[0], "x", 1)) == -EPIPE, "writing after SHUT_WR: EPIPE");
    check(shutdown(sv[0], SHUT_RD) == 0 && read(sv[0], buf, sizeof buf) == 0, "SHUT_RD: reads end of file");
    check(err(shutdown(sv[0], 3)) == -EINVAL, "shutdown 3: EINVAL");
    close(sv[0]);
    close(sv[1]);

    socketpair(AF_UNIX, SOCK_STREAM, 0, sv);
    close(sv[1]);
    check(err(write(sv[0], "x", 1)) == -EPIPE, "the other end closed: EPIPE");
    signal(SIGPIPE, SIG_DFL);
    check(err(send(sv[0], "x", 1, MSG_NOSIGNAL)) == -EPIPE, "MSG_NOSIGNAL: EPIPE without SIGPIPE");
    pfd.fd = sv[0];
    check(poll(&pfd, 1, 0) == 1 && pfd.revents == (POLLIN | POLLOUT | POLLHUP | POLLRDHUP), "and polls POLLIN, POLLOUT, POLLHUP, POLLRDHUP");
    check(read(sv[0], buf, sizeof buf) == 0, "reads end of file");
    close(sv[0]);

    // Closing with data unread resets the other end.
    socketpair(AF_UNIX, SOCK_STREAM, 0, sv);
    write(sv[0], "x", 1);
    close(sv[1]);
    socketpair(AF_UNIX, SOCK_STREAM, 0, sv);
    write(sv[1], "unread", 6);
    close(sv[1]);
    check(read(sv[0], buf, sizeof buf) == 6, "the other end closed: what it sent can still be read");
    close(sv[0]);
    socketpair(AF_UNIX, SOCK_STREAM, 0, sv);
    write(sv[0], "unread", 6);
    close(sv[1]);
    check(err(read(sv[0], buf, sizeof buf)) == -ECONNRESET, "closed with data unread: ECONNRESET");
    check(read(sv[0], buf, sizeof buf) == 0, "then end of file");
    close(sv[0]);

    check(err(socketpair(AF_UNIX, SOCK_STREAM, 0, NULL)) == -EFAULT, "socketpair into NULL: EFAULT");
    int s = socket(AF_UNIX, SOCK_STREAM, 0);
    check(shutdown(s, SHUT_RDWR) == 0, "shutdown before connecting: allowed");
    pfd.fd = s;
    check(poll(&pfd, 1, 0) == 1 && pfd.revents == (POLLIN | POLLOUT | POLLHUP | POLLRDHUP), "and polls POLLIN, POLLOUT, POLLHUP, POLLRDHUP");
    check(err(getpeername(s, (struct sockaddr *)&addr, &len)) == -ENOTCONN, "getpeername before connecting: ENOTCONN");
    close(s);

    int ep = epoll_create1(0);
    socketpair(AF_UNIX, SOCK_STREAM, 0, sv);
    struct epoll_event event = {.events = EPOLLIN, .data.u64 = 1};
    epoll_ctl(ep, EPOLL_CTL_ADD, sv[1], &event);
    check(epoll_wait(ep, &event, 1, 0) == 0, "epoll, nothing sent: nothing");
    write(sv[0], "x", 1);
    check(epoll_wait(ep, &event, 1, 0) == 1 && event.events == EPOLLIN, "epoll, a byte sent: EPOLLIN");
    close(ep);
    close(sv[0]);
    close(sv[1]);
}

// ---- stream: bind, listen, connect, accept ----

static void test_stream(void) {
    int a = socket(AF_UNIX, SOCK_STREAM, 0), b = socket(AF_UNIX, SOCK_STREAM, 0);
    check(bind_to(a, "@sockettest-a") == 0, "bind to an abstract name");
    check(bind_to(b, "@sockettest-a") == -EADDRINUSE, "the same name again: EADDRINUSE");
    check(bind_to(a, "@sockettest-other") == -EINVAL, "binding a bound socket: EINVAL");
    struct sockaddr_un addr;
    socklen_t len = sizeof addr;
    getsockname(a, (struct sockaddr *)&addr, &len);
    check(len == offsetof(struct sockaddr_un, sun_path) + 13 && addr.sun_path[0] == 0 &&
              memcmp(addr.sun_path + 1, "sockettest-a", 12) == 0,
          "getsockname: the name");
    addr.sun_family = AF_UNIX;
    check(err(bind(b, (struct sockaddr *)&addr, 1)) == -EINVAL, "an address of 1 byte: EINVAL");
    check(err(bind(b, (struct sockaddr *)&addr, sizeof addr + 1)) == -EINVAL, "an address too long: EINVAL");
    addr.sun_family = AF_INET;
    check(err(bind(b, (struct sockaddr *)&addr, sizeof addr)) == -EINVAL, "the wrong family: EINVAL");
    addr.sun_family = AF_UNIX;
    check(bind(b, (struct sockaddr *)&addr, sizeof(sa_family_t)) == 0, "bind with no name: one is made up");
    len = sizeof addr;
    getsockname(b, (struct sockaddr *)&addr, &len);
    check(len == sizeof(sa_family_t) + 6 && addr.sun_path[0] == 0, "an abstract name of 5 characters");
    close(a);
    close(b);
    a = socket(AF_UNIX, SOCK_STREAM, 0);
    check(bind_to(a, "@sockettest-a") == 0, "closed: the name is free again");
    close(a);

    unlink("sockettest.sock");
    a = socket(AF_UNIX, SOCK_STREAM, 0);
    check(bind_to(a, "sockettest.sock") == 0, "bind to a path");
    struct stat st;
    check(stat("sockettest.sock", &st) == 0 && S_ISSOCK(st.st_mode), "stat: a socket file");
    b = socket(AF_UNIX, SOCK_STREAM, 0);
    check(bind_to(b, "sockettest.sock") == -EADDRINUSE, "the same path again: EADDRINUSE");
    check(bind_to(b, "no-such-dir/x.sock") == -ENOENT, "a path in a missing directory: ENOENT");
    close(b);

    int c = socket(AF_UNIX, SOCK_STREAM, 0);
    check(connect_to(c, "sockettest.sock") == -ECONNREFUSED, "connect to one not listening: ECONNREFUSED");
    check(err(listen(c, 1)) == -EINVAL, "listen unbound: EINVAL");
    int d = socket(AF_UNIX, SOCK_DGRAM, 0);
    check(err(listen(d, 1)) == -EOPNOTSUPP, "listen on a datagram socket: EOPNOTSUPP");
    close(d);
    check(listen(a, 5) == 0 && option(a, SO_ACCEPTCONN) == 1, "listen: SO_ACCEPTCONN 1");
    check(listen(a, 10) == 0, "listen again");
    check(connect_to(c, "no-such.sock") == -ENOENT, "connect to a missing path: ENOENT");
    check(connect_to(c, "@sockettest-none") == -ECONNREFUSED, "connect to an unknown abstract name: ECONNREFUSED");
    int file = open("sockettest.txt", O_WRONLY | O_CREAT | O_TRUNC, 0644);
    close(file);
    check(connect_to(c, "sockettest.txt") == -ECONNREFUSED, "connect to a regular file: ECONNREFUSED");
    unlink("sockettest.txt");
    d = socket(AF_UNIX, SOCK_DGRAM, 0);
    unlink("sockettest.dgram");
    bind_to(d, "sockettest.dgram");
    check(connect_to(c, "sockettest.dgram") == -EPROTOTYPE, "connect to a datagram socket: EPROTOTYPE");
    close(d);
    unlink("sockettest.dgram");

    check(connect_to(c, "sockettest.sock") == 0, "connect");
    check(connect_to(c, "sockettest.sock") == -EISCONN, "connect again: EISCONN");
    check(write(c, "early", 5) == 5, "write before it's accepted");
    struct pollfd pfd = {.fd = a, .events = POLLIN};
    check(poll(&pfd, 1, 0) == 1 && pfd.revents == POLLIN, "the listener polls POLLIN");
    len = sizeof addr;
    int s = accept(a, (struct sockaddr *)&addr, &len);
    check(s >= 0 && len == sizeof(sa_family_t), "accept: the client has no name");
    char buf[64];
    check(read(s, buf, sizeof buf) == 5 && memcmp(buf, "early", 5) == 0, "what was written before is there");
    len = sizeof addr;
    getsockname(s, (struct sockaddr *)&addr, &len);
    check(strcmp(addr.sun_path, "sockettest.sock") == 0, "the accepted one's name: the listener's");
    len = sizeof addr;
    getpeername(c, (struct sockaddr *)&addr, &len);
    check(strcmp(addr.sun_path, "sockettest.sock") == 0, "the client's peer: the listener's name");
    struct ucred cred;
    len = sizeof cred;
    check(getsockopt(s, SOL_SOCKET, SO_PEERCRED, &cred, &len) == 0 && cred.pid == getpid(), "SO_PEERCRED: the client");
    check(connect_to(a, "sockettest.sock") == -EINVAL, "connect a listening socket: EINVAL");
    close(s);
    close(c);

    fcntl(a, F_SETFL, O_NONBLOCK);
    check(err(accept(a, NULL, NULL)) == -EAGAIN, "accept with nothing, non-blocking: EAGAIN");
    fcntl(a, F_SETFL, 0);
    check(err(accept4(a, NULL, NULL, 0x40)) == -EINVAL, "accept4 with an unknown flag: EINVAL");
    c = socket(AF_UNIX, SOCK_STREAM, 0);
    connect_to(c, "sockettest.sock");
    s = accept4(a, NULL, NULL, SOCK_CLOEXEC | SOCK_NONBLOCK);
    check(s >= 0 && fcntl(s, F_GETFD) == FD_CLOEXEC && (fcntl(s, F_GETFL) & O_NONBLOCK), "accept4 with SOCK_CLOEXEC and SOCK_NONBLOCK");
    close(s);
    close(c);
    int x = socket(AF_UNIX, SOCK_STREAM, 0);
    check(err(accept(x, NULL, NULL)) == -EINVAL, "accept on one not listening: EINVAL");
    close(x);

    // The backlog: listen(n) takes n + 1 waiting connections.
    close(a);
    unlink("sockettest.sock");
    a = listener("sockettest.sock", 1);
    int waiting[3], made = 0;
    for (int i = 0; i < 3; i++) {
        waiting[i] = socket(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK, 0);
        if (connect_to(waiting[i], "sockettest.sock") == 0) made++;
    }
    check(made == 2, "listen(1): two wait, a third is refused");
    check(connect_to(waiting[2], "sockettest.sock") == -EAGAIN, "refused with EAGAIN, non-blocking");
    close(a); // with two not accepted
    check(err(read(waiting[0], buf, sizeof buf)) == -ECONNRESET, "the listener closed: ECONNRESET");
    for (int i = 0; i < 3; i++) close(waiting[i]);

    check(unlink("sockettest.sock") == 0, "the socket file can be removed");
    a = listener("sockettest.sock", 5);
    check(a >= 0 && option(a, SO_ACCEPTCONN) == 1, "and the path bound again");
    c = socket(AF_UNIX, SOCK_STREAM, 0);
    unlink("sockettest.sock");
    check(connect_to(c, "sockettest.sock") == -ENOENT, "file removed: connect is ENOENT, though still listening");
    close(c);
    close(a);
}

// ---- datagrams ----

static void test_dgram(void) {
    int sv[2];
    socketpair(AF_UNIX, SOCK_DGRAM, 0, sv);
    send(sv[0], "ab", 2, 0);
    send(sv[0], "cde", 3, 0);
    char buf[64];
    check(recv(sv[1], buf, sizeof buf, 0) == 2 && recv(sv[1], buf, sizeof buf, 0) == 3, "messages keep their boundaries");
    send(sv[0], "hello", 5, 0);
    int ready = 0;
    send(sv[0], "x", 1, 0);
    ioctl(sv[1], FIONREAD, &ready);
    check(ready == 5, "FIONREAD: the first message's size");
    check(recv(sv[1], buf, 2, 0) == 2, "a short read takes part");
    check(recv(sv[1], buf, sizeof buf, 0) == 1, "and loses the rest");
    send(sv[0], "hello", 5, 0);
    check(recv(sv[1], buf, 2, MSG_TRUNC) == 5, "MSG_TRUNC: the real size");
    send(sv[0], "hello", 5, 0);
    struct iovec iov = {buf, 2};
    struct msghdr msg = {.msg_iov = &iov, .msg_iovlen = 1};
    check(recvmsg(sv[1], &msg, 0) == 2 && (msg.msg_flags & MSG_TRUNC), "recvmsg flags it MSG_TRUNC");
    check(send(sv[0], "", 0, 0) == 0 && recv(sv[1], buf, sizeof buf, 0) == 0, "an empty message");
    check(err(recv(sv[1], buf, sizeof buf, MSG_DONTWAIT)) == -EAGAIN, "nothing: EAGAIN");
    close(sv[0]);
    close(sv[1]);

    int r = socket(AF_UNIX, SOCK_DGRAM, 0), s = socket(AF_UNIX, SOCK_DGRAM, 0);
    bind_to(r, "@sockettest-r");
    struct sockaddr_un to, from;
    socklen_t to_len = address(&to, "@sockettest-r"), from_len = sizeof from;
    check(sendto(s, "hi", 2, 0, (struct sockaddr *)&to, to_len) == 2, "sendto a name");
    check(recvfrom(r, buf, sizeof buf, 0, (struct sockaddr *)&from, &from_len) == 2, "recvfrom");
    check(from_len == 0, "from one with no name: no address");
    bind_to(s, "@sockettest-s");
    from_len = sizeof from;
    sendto(s, "hi", 2, 0, (struct sockaddr *)&to, to_len);
    recvfrom(r, buf, sizeof buf, 0, (struct sockaddr *)&from, &from_len);
    check(from_len == offsetof(struct sockaddr_un, sun_path) + 13 && memcmp(from.sun_path + 1, "sockettest-s", 12) == 0,
          "from a named one: its name");
    check(err(send(s, "x", 1, 0)) == -ENOTCONN, "send, not connected: ENOTCONN");
    struct sockaddr_un none;
    socklen_t none_len = address(&none, "@sockettest-none");
    check(err(sendto(s, "x", 1, 0, (struct sockaddr *)&none, none_len)) == -ECONNREFUSED, "sendto an unknown name: ECONNREFUSED");
    none_len = address(&none, "no-such.sock");
    check(err(sendto(s, "x", 1, 0, (struct sockaddr *)&none, none_len)) == -ENOENT, "sendto a missing path: ENOENT");
    check(connect_to(s, "@sockettest-r") == 0 && send(s, "y", 1, 0) == 1, "connect, then send");
    check(recv(r, buf, sizeof buf, 0) == 1 && buf[0] == 'y', "received");
    static char big[300000];
    check(err(send(s, big, sizeof big, 0)) == -EMSGSIZE, "a message bigger than the buffer: EMSGSIZE");

    // A receiver that doesn't read fills up.
    fcntl(s, F_SETFL, O_NONBLOCK);
    int sent = 0;
    while (send(s, "z", 1, 0) == 1 && sent < 10000) sent++;
    check(sent > 0 && sent < 10000 && errno == EAGAIN, "a full receiver: EAGAIN");
    close(r);
    check(err(send(s, "z", 1, 0)) == -ECONNREFUSED, "the receiver closed: ECONNREFUSED");
    close(s);
}

// ---- seqpacket ----

static void test_seqpacket(void) {
    int sv[2];
    check(socketpair(AF_UNIX, SOCK_SEQPACKET, 0, sv) == 0, "a seqpacket pair");
    send(sv[0], "ab", 2, 0);
    send(sv[0], "cde", 3, 0);
    char buf[64];
    check(recv(sv[1], buf, sizeof buf, 0) == 2 && recv(sv[1], buf, sizeof buf, 0) == 3, "messages keep their boundaries");
    send(sv[0], "hello", 5, 0);
    send(sv[0], "x", 1, 0);
    struct iovec iov = {buf, 2};
    struct msghdr msg = {.msg_iov = &iov, .msg_iovlen = 1};
    check(recvmsg(sv[1], &msg, 0) == 2 && (msg.msg_flags & MSG_TRUNC), "a short read: MSG_TRUNC");
    check(recv(sv[1], buf, sizeof buf, 0) == 1, "and the rest is lost");
    close(sv[0]);
    check(recv(sv[1], buf, sizeof buf, 0) == 0, "the other end closed: end of file");
    close(sv[1]);

    int a = socket(AF_UNIX, SOCK_SEQPACKET, 0);
    bind_to(a, "@sockettest-seq");
    check(listen(a, 1) == 0, "listen");
    int c = socket(AF_UNIX, SOCK_SEQPACKET, 0);
    check(connect_to(c, "@sockettest-seq") == 0, "connect");
    int s = accept(a, NULL, NULL);
    check(s >= 0 && send(c, "msg", 3, 0) == 3 && recv(s, buf, sizeof buf, 0) == 3, "accept, send, receive");
    int t = socket(AF_UNIX, SOCK_SEQPACKET, 0);
    check(err(send(t, "x", 1, 0)) == -ENOTCONN, "send, not connected: ENOTCONN");
    close(t);
    close(s);
    close(c);
    close(a);
}

// ---- passing descriptors and credentials ----

// Send `data` with `count` copies of `fd` attached.
static long send_fds(int sock, const char *data, int fd, int count) {
    char control[CMSG_SPACE(sizeof(int) * 300)];
    memset(control, 0, sizeof control);
    struct iovec iov = {(void *)data, strlen(data)};
    struct msghdr msg = {.msg_iov = &iov, .msg_iovlen = 1, .msg_control = control, .msg_controllen = CMSG_SPACE(sizeof(int) * count)};
    struct cmsghdr *c = CMSG_FIRSTHDR(&msg);
    c->cmsg_level = SOL_SOCKET;
    c->cmsg_type = SCM_RIGHTS;
    c->cmsg_len = CMSG_LEN(sizeof(int) * count);
    for (int i = 0; i < count; i++) memcpy(CMSG_DATA(c) + i * sizeof(int), &fd, sizeof(int));
    return err(sendmsg(sock, &msg, 0));
}

// Receive into `buf`, with room for `room` descriptors; the descriptors
// in fds, their count in *count; the message flags in *flags.
static long recv_fds(int sock, char *buf, size_t size, int room, int flags, int *fds, int *count, int *msg_flags) {
    char control[CMSG_SPACE(sizeof(int) * 8)];
    struct iovec iov = {buf, size};
    struct msghdr msg = {.msg_iov = &iov, .msg_iovlen = 1, .msg_control = control, .msg_controllen = room ? CMSG_SPACE(sizeof(int) * room) : 0};
    long n = recvmsg(sock, &msg, flags);
    *count = 0;
    if (n < 0) return -errno;
    for (struct cmsghdr *c = CMSG_FIRSTHDR(&msg); c; c = CMSG_NXTHDR(&msg, c)) {
        if (c->cmsg_level == SOL_SOCKET && c->cmsg_type == SCM_RIGHTS) {
            int k = (c->cmsg_len - CMSG_LEN(0)) / sizeof(int);
            memcpy(fds + *count, CMSG_DATA(c), k * sizeof(int));
            *count += k;
        }
    }
    *msg_flags = msg.msg_flags;
    return n;
}

static void test_rights(void) {
    int sv[2], p[2];
    socketpair(AF_UNIX, SOCK_STREAM, 0, sv);
    pipe(p);
    check(send_fds(sv[0], "fd", p[0], 1) == 2, "send a pipe's read end");
    char buf[64];
    int fds[16], count, flags;
    check(recv_fds(sv[1], buf, sizeof buf, 1, 0, fds, &count, &flags) == 2 && count == 1, "receive it");
    check(fds[0] != p[0] && fcntl(fds[0], F_GETFD) == 0, "as a new descriptor, not close-on-exec");
    write(p[1], "through", 7);
    check(read(fds[0], buf, sizeof buf) == 7 && memcmp(buf, "through", 7) == 0, "reading it reads the pipe");
    close(fds[0]);
    send_fds(sv[0], "fd", p[0], 1);
    recv_fds(sv[1], buf, sizeof buf, 1, MSG_CMSG_CLOEXEC, fds, &count, &flags);
    check(count == 1 && fcntl(fds[0], F_GETFD) == FD_CLOEXEC, "MSG_CMSG_CLOEXEC: close-on-exec");
    close(fds[0]);
    send_fds(sv[0], "fd", p[0], 3);
    check(recv_fds(sv[1], buf, sizeof buf, 1, 0, fds, &count, &flags) == 2 && count == 2 && (flags & MSG_CTRUNC),
          "a 24-byte control buffer: 2 of 3, MSG_CTRUNC");
    close(fds[0]);
    close(fds[1]);
    send_fds(sv[0], "fd", p[0], 1);
    check(recv_fds(sv[1], buf, sizeof buf, 0, 0, fds, &count, &flags) == 2 && count == 0 && (flags & MSG_CTRUNC),
          "no room: the data, MSG_CTRUNC");
    check(send_fds(sv[0], "fd", 99, 1) == -EBADF, "a closed fd: EBADF");
    check(send_fds(sv[0], "fd", p[0], 254) == -EINVAL, "254 of them: EINVAL");

    // Stream: descriptors come with the bytes they were sent with.
    send_fds(sv[0], "one", p[0], 1);
    send(sv[0], "two", 3, 0);
    long n = recv_fds(sv[1], buf, sizeof buf, 2, 0, fds, &count, &flags);
    check(n >= 3 && count == 1, "with the bytes they were sent with");
    close(fds[0]);
    if (n == 3) recv(sv[1], buf, sizeof buf, 0);

    // Credentials.
    int on = 1;
    setsockopt(sv[1], SOL_SOCKET, SO_PASSCRED, &on, sizeof on);
    send(sv[0], "c", 1, 0);
    char control[CMSG_SPACE(sizeof(struct ucred))];
    struct iovec iov = {buf, sizeof buf};
    struct msghdr msg = {.msg_iov = &iov, .msg_iovlen = 1, .msg_control = control, .msg_controllen = sizeof control};
    n = recvmsg(sv[1], &msg, 0);
    struct cmsghdr *c = CMSG_FIRSTHDR(&msg);
    struct ucred cred = {0};
    if (c && c->cmsg_type == SCM_CREDENTIALS) memcpy(&cred, CMSG_DATA(c), sizeof cred);
    check(n == 1 && c && c->cmsg_type == SCM_CREDENTIALS && cred.pid == getpid() && cred.uid == getuid(),
          "SO_PASSCRED: SCM_CREDENTIALS with the sender's pid");
    check(option(sv[1], SO_PASSCRED) == 1, "SO_PASSCRED reads back 1");

    // An unknown control message.
    char bad[CMSG_SPACE(4)] = {0};
    struct msghdr bmsg = {.msg_iov = &iov, .msg_iovlen = 1, .msg_control = bad, .msg_controllen = sizeof bad};
    struct cmsghdr *b = CMSG_FIRSTHDR(&bmsg);
    b->cmsg_level = SOL_SOCKET;
    b->cmsg_type = 99;
    b->cmsg_len = CMSG_LEN(4);
    iov.iov_len = 1;
    check(err(sendmsg(sv[0], &bmsg, 0)) == -EINVAL, "an unknown control message: EINVAL");
    close(sv[0]);
    close(sv[1]);

    // A datagram carrying a descriptor.
    socketpair(AF_UNIX, SOCK_DGRAM, 0, sv);
    send_fds(sv[0], "dg", p[1], 1);
    check(recv_fds(sv[1], buf, sizeof buf, 1, 0, fds, &count, &flags) == 2 && count == 1, "a datagram carries one too");
    write(fds[0], "w", 1);
    check(read(p[0], buf, 1) == 1 && buf[0] == 'w', "and it works");
    close(fds[0]);
    close(sv[0]);
    close(sv[1]);
    close(p[0]);
    close(p[1]);
}

// ---- calls that wait ----

static volatile sig_atomic_t usr1;
static void on_usr1(int sig) {
    (void)sig;
    usr1 = 1;
}

static pid_t later(long ms, void (*then)(int), int arg) {
    pid_t child = fork();
    if (child == 0) {
        sleep_ms(ms);
        then(arg);
        _exit(0);
    }
    return child;
}

static void write_one(int fd) { write(fd, "x", 1); }
static void connect_one(int unused) {
    (void)unused;
    int c = socket(AF_UNIX, SOCK_STREAM, 0);
    connect_to(c, "@sockettest-block");
    write(c, "hi", 2);
    sleep_ms(200);
}
static void signal_parent(int unused) {
    (void)unused;
    kill(getppid(), SIGUSR1);
}
static void drain(int fd) {
    char buf[4096];
    fcntl(fd, F_SETFL, O_NONBLOCK);
    while (read(fd, buf, sizeof buf) > 0) {
    }
}
static void send_in_pieces(int fd) {
    write(fd, "ab", 2);
    sleep_ms(100);
    write(fd, "cd", 2);
}

static void test_block(void) {
    int sv[2];
    socketpair(AF_UNIX, SOCK_STREAM, 0, sv);
    char buf[64];
    long start = now_ms();
    pid_t child = later(100, write_one, sv[0]);
    long n = read(sv[1], buf, sizeof buf);
    long took = now_ms() - start;
    waitpid(child, NULL, 0);
    check(n == 1 && took >= 80, "read waits for a write");

    child = later(50, send_in_pieces, sv[0]);
    n = recv(sv[1], buf, 4, MSG_WAITALL);
    waitpid(child, NULL, 0);
    check(n == 4 && memcmp(buf, "abcd", 4) == 0, "MSG_WAITALL waits for all 4 bytes");

    int a = socket(AF_UNIX, SOCK_STREAM, 0);
    bind_to(a, "@sockettest-block");
    listen(a, 1);
    child = later(100, connect_one, 0);
    int s = accept(a, NULL, NULL);
    check(s >= 0 && read(s, buf, sizeof buf) == 2, "accept waits for a connection");
    waitpid(child, NULL, 0);
    close(s);
    close(a);

    // A full buffer: write waits until the other end reads.
    fcntl(sv[0], F_SETFL, O_NONBLOCK);
    static char chunk[4096];
    long filled = 0;
    while ((n = write(sv[0], chunk, sizeof chunk)) > 0) filled += n;
    check(filled > 0 && errno == EAGAIN, "a full buffer, non-blocking: EAGAIN");
    struct pollfd pfd = {.fd = sv[0], .events = POLLOUT};
    check(poll(&pfd, 1, 0) == 0, "and not POLLOUT");
    fcntl(sv[0], F_SETFL, 0);
    child = later(100, drain, sv[1]);
    start = now_ms();
    n = write(sv[0], chunk, sizeof chunk);
    took = now_ms() - start;
    waitpid(child, NULL, 0);
    check(n == sizeof chunk && took >= 80, "blocking: waits until the other end reads");
    drain(sv[1]);
    fcntl(sv[1], F_SETFL, 0);

    // Signals.
    struct sigaction sa = {0};
    sa.sa_handler = on_usr1;
    sigaction(SIGUSR1, &sa, NULL);
    usr1 = 0;
    child = later(100, signal_parent, 0);
    n = err(read(sv[1], buf, sizeof buf));
    waitpid(child, NULL, 0);
    check(n == -EINTR && usr1, "a signal: EINTR");
    sa.sa_flags = SA_RESTART;
    sigaction(SIGUSR1, &sa, NULL);
    usr1 = 0;
    child = later(100, signal_parent, 0);
    pid_t writer = later(300, write_one, sv[0]);
    n = read(sv[1], buf, sizeof buf);
    waitpid(child, NULL, 0);
    waitpid(writer, NULL, 0);
    check(n == 1 && usr1, "with SA_RESTART: read again, gets the byte");
    signal(SIGUSR1, SIG_DFL);
    close(sv[0]);
    close(sv[1]);
}

int main(int argc, char **argv) {
    struct {
        const char *name;
        void (*run)(void);
    } parts[] = {
        {"create", test_create}, {"pair", test_pair},     {"stream", test_stream}, {"dgram", test_dgram},
        {"seqpacket", test_seqpacket}, {"rights", test_rights}, {"block", test_block},
    };
    for (unsigned i = 0; i < sizeof parts / sizeof parts[0]; i++) {
        int chosen = argc < 2;
        for (int a = 1; a < argc; a++) chosen |= strcmp(argv[a], parts[i].name) == 0;
        if (chosen) parts[i].run();
    }
    if (failures) {
        printf("sockettest: %d FAILED\n", failures);
        return 1;
    }
    printf("sockettest: OK\n");
    return 0;
}
