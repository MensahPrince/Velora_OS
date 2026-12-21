// nltest: the fifth networking round (netlink.md). NETLINK_ROUTE sockets,
// what `ip`, getifaddrs() and if_nameindex() use, against Linux: the
// sockets themselves, links, addresses, routes, neighbours, notices of
// changes, and the /proc/net files netstat reads. Prints one line per
// check and "nltest: OK" if every one passed; `nltest NAME` runs one part:
// socket, link, addr, route, neigh, notify, libc or proc. It changes
// eth0's settings, and puts back the address, mask and gateway it found.
//
// On Linux it runs in the same kind of namespace as iftest, with IPv6 off.
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <ifaddrs.h>
#include <linux/fib_rules.h>
#include <linux/if_addr.h>
#include <linux/if_link.h>
#include <linux/neighbour.h>
#include <linux/netlink.h>
#include <linux/rtnetlink.h>
#include <net/if.h>
#include <net/if_arp.h>
#include <netinet/in.h>
#include <netpacket/packet.h>
#include <poll.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

#define SA(a) ((struct sockaddr *)&(a))
#ifndef SOL_NETLINK
#define SOL_NETLINK 270
#endif
static int failures, eth;

static void check(int ok, const char *what) {
    printf("nltest: %-62s %s\n", what, ok ? "ok" : "FAILED");
    fflush(stdout);
    if (!ok) failures++;
}
static void fails(long ret, int err, const char *what) {
    int got = errno;
    char line[160];
    snprintf(line, sizeof line, "%s: %s", what, strerror(err));
    check(ret == -1 && got == err, line);
    if (!(ret == -1 && got == err)) printf("nltest:   (returned %ld, errno %d)\n", ret, ret == -1 ? got : 0);
}
static uint32_t ip(const char *text) {
    uint32_t a = 0;
    inet_pton(AF_INET, text, &a);
    return a;
}
static int nl(int groups) {
    int s = socket(AF_NETLINK, SOCK_RAW | SOCK_CLOEXEC, NETLINK_ROUTE);
    struct sockaddr_nl a = {.nl_family = AF_NETLINK, .nl_groups = groups};
    if (bind(s, SA(a), sizeof a) != 0) perror("bind");
    return s;
}

// ---- building requests, reading answers ----

static struct { struct nlmsghdr h; char body[1000]; } q;
static char in[65536];
static int in_len;
static uint32_t seq = 100;

static void start(int type, int flags, const void *head, int len) {
    memset(&q, 0, sizeof q);
    q.h.nlmsg_type = type;
    q.h.nlmsg_flags = NLM_F_REQUEST | flags;
    q.h.nlmsg_seq = ++seq;
    q.h.nlmsg_len = NLMSG_LENGTH(len);
    memcpy(NLMSG_DATA(&q.h), head, len);
}
static void put(int type, const void *data, int len) {
    struct rtattr *a = (struct rtattr *)((char *)&q + NLMSG_ALIGN(q.h.nlmsg_len));
    a->rta_type = type;
    a->rta_len = RTA_LENGTH(len);
    memcpy(RTA_DATA(a), data, len);
    q.h.nlmsg_len = NLMSG_ALIGN(q.h.nlmsg_len) + RTA_ALIGN(a->rta_len);
}
static void put32(int type, uint32_t v) { put(type, &v, 4); }
static int waiting(int s, int ms) {
    struct pollfd p = {s, POLLIN, 0};
    return poll(&p, 1, ms) == 1 && (p.revents & POLLIN);
}
// Send q; gather the whole answer in `in`: up to an error, DONE, or (one
// not asked for as a dump) one message. Its errno, or 0.
static int ask(int s) {
    in_len = 0;
    if (send(s, &q, q.h.nlmsg_len, 0) != (int)q.h.nlmsg_len) return errno ? errno : -1;
    int dump = (q.h.nlmsg_flags & NLM_F_DUMP) == NLM_F_DUMP && (q.h.nlmsg_type & 3) == 2;
    for (;;) {
        if (!waiting(s, 2000)) return -1;
        int n = recv(s, in + in_len, sizeof in - in_len, 0);
        if (n < 0) return errno;
        struct nlmsghdr *h = (void *)(in + in_len);
        int left = n;
        in_len += NLMSG_ALIGN(n);
        for (; NLMSG_OK(h, left); h = NLMSG_NEXT(h, left)) {
            if (h->nlmsg_seq != q.h.nlmsg_seq) return -2;
            if (h->nlmsg_type == NLMSG_ERROR) return -((struct nlmsgerr *)NLMSG_DATA(h))->error;
            if (h->nlmsg_type == NLMSG_DONE) return 0;
            if (dump && !(h->nlmsg_flags & NLM_F_MULTI)) return -3;
        }
        if (!dump) return 0;
    }
}
static struct nlmsghdr *next(struct nlmsghdr *h) {
    char *p = h ? (char *)h + NLMSG_ALIGN(h->nlmsg_len) : in;
    return p + 16 <= in + in_len ? (void *)p : NULL;
}
static struct rtattr *attr_at(struct nlmsghdr *h, int head, int type) {
    struct rtattr *a = (void *)((char *)NLMSG_DATA(h) + NLMSG_ALIGN(head));
    int left = h->nlmsg_len - NLMSG_LENGTH(NLMSG_ALIGN(head));
    for (; RTA_OK(a, left); a = RTA_NEXT(a, left)) if ((a->rta_type & 0x3fff) == type) return a;
    return NULL;
}
static uint32_t u32_at(struct nlmsghdr *h, int head, int type) {
    struct rtattr *a = attr_at(h, head, type);
    uint32_t v = 0;
    if (a && RTA_PAYLOAD(a) >= 4) memcpy(&v, RTA_DATA(a), 4);
    return v;
}
static int text_is(struct nlmsghdr *h, int head, int type, const char *want) {
    struct rtattr *a = attr_at(h, head, type);
    return a && RTA_PAYLOAD(a) == strlen(want) + 1 && strcmp(RTA_DATA(a), want) == 0;
}

// ---- requests used all over ----

static int link_change(int s, int flags, int change, int mtu) {
    struct ifinfomsg m = {.ifi_index = eth, .ifi_flags = flags, .ifi_change = change};
    start(RTM_NEWLINK, NLM_F_ACK, &m, sizeof m);
    if (mtu) put32(IFLA_MTU, mtu);
    return ask(s);
}
static int addr(int s, int type, int flags, const char *local, int prefix, const char *brd) {
    struct ifaddrmsg m = {.ifa_family = AF_INET, .ifa_prefixlen = prefix, .ifa_index = eth};
    start(type, NLM_F_ACK | flags, &m, sizeof m);
    if (local) { put32(IFA_LOCAL, ip(local)); put32(IFA_ADDRESS, ip(local)); }
    if (brd) put32(IFA_BROADCAST, ip(brd));
    return ask(s);
}
#define ADD (NLM_F_CREATE | NLM_F_EXCL)
struct way { const char *dst; int len; const char *gw; int metric, oif, kind, scope, table; const char *src; };
static int route(int s, int type, int flags, struct way w) {
    struct rtmsg m = {.rtm_family = AF_INET, .rtm_dst_len = w.len, .rtm_table = w.table ? w.table : RT_TABLE_MAIN, .rtm_protocol = RTPROT_BOOT,
                      .rtm_scope = w.scope ? w.scope : w.gw || (w.kind && w.kind != RTN_UNICAST) ? RT_SCOPE_UNIVERSE : RT_SCOPE_LINK,
                      .rtm_type = w.kind ? w.kind : RTN_UNICAST};
    if (type == RTM_DELROUTE) { m.rtm_protocol = 0; m.rtm_scope = RT_SCOPE_NOWHERE; m.rtm_type = w.kind; }
    start(type, NLM_F_ACK | flags, &m, sizeof m);
    if (w.dst) put32(RTA_DST, ip(w.dst));
    if (w.gw) put32(RTA_GATEWAY, ip(w.gw));
    if (w.metric) put32(RTA_PRIORITY, w.metric);
    if (w.oif) put32(RTA_OIF, w.oif);
    if (w.src) put32(RTA_PREFSRC, ip(w.src));
    return ask(s);
}
static int dump(int s, int type, int family) {
    struct rtgenmsg m = {.rtgen_family = family};
    start(type, NLM_F_DUMP, &m, sizeof m);
    return ask(s);
}
// The address messages for eth0, one line each: "local/len brd scope flags label".
static char lines[8000];
static int addrs(int s) {
    int n = 0;
    lines[0] = 0;
    if (dump(s, RTM_GETADDR, AF_INET) != 0) return -1;
    for (struct nlmsghdr *h = NULL; (h = next(h)) && h->nlmsg_type == RTM_NEWADDR;) {
        struct ifaddrmsg *m = NLMSG_DATA(h);
        if ((int)m->ifa_index != eth) continue;
        char a[20], b[20];
        uint32_t l = u32_at(h, sizeof *m, IFA_LOCAL), br = u32_at(h, sizeof *m, IFA_BROADCAST);
        inet_ntop(AF_INET, &l, a, 20);
        inet_ntop(AF_INET, &br, b, 20);
        sprintf(lines + strlen(lines), "%s/%d brd %s scope %d flags %x;", a, m->ifa_prefixlen, b, m->ifa_scope, u32_at(h, sizeof *m, IFA_FLAGS));
        n++;
    }
    return n;
}
// The routes in a table: "dst/len via dev? metric proto scope src;".
static int routes(int s, int table) {
    int n = 0;
    lines[0] = 0;
    if (dump(s, RTM_GETROUTE, AF_INET) != 0) return -1;
    for (struct nlmsghdr *h = NULL; (h = next(h)) && h->nlmsg_type == RTM_NEWROUTE;) {
        struct rtmsg *m = NLMSG_DATA(h);
        if ((int)u32_at(h, sizeof *m, RTA_TABLE) != table || m->rtm_table != table) continue;
        char d[20], g[20], p[20];
        uint32_t v = u32_at(h, sizeof *m, RTA_DST), w = u32_at(h, sizeof *m, RTA_GATEWAY), x = u32_at(h, sizeof *m, RTA_PREFSRC);
        inet_ntop(AF_INET, &v, d, 20);
        inet_ntop(AF_INET, &w, g, 20);
        inet_ntop(AF_INET, &x, p, 20);
        int o = u32_at(h, sizeof *m, RTA_OIF);
        sprintf(lines + strlen(lines), "%s/%d via %s %s metric %u proto %d scope %d type %d src %s;", d, m->rtm_dst_len, g, o == eth ? "eth0" : o == 1 ? "lo" : "-",
                u32_at(h, sizeof *m, RTA_PRIORITY), m->rtm_protocol, m->rtm_scope, m->rtm_type, p);
        n++;
    }
    return n;
}
static int has(const char *what) { return strstr(lines, what) != NULL; }
static int get(int s, const char *dst, int oif) {
    struct rtmsg m = {.rtm_family = AF_INET, .rtm_dst_len = 32};
    start(RTM_GETROUTE, 0, &m, sizeof m);
    put32(RTA_DST, ip(dst));
    if (oif) put32(RTA_OIF, oif);
    return ask(s);
}
static void clean(int s) {
    addr(s, RTM_DELADDR, 0, NULL, 0, NULL);
    for (int i = 0; i < 20 && addrs(s) > 0; i++) addr(s, RTM_DELADDR, 0, NULL, 0, NULL);
}
static void fresh(int s) {
    clean(s);
    addr(s, RTM_NEWADDR, ADD, "10.9.0.1", 24, "10.9.0.255");
}

// ---- socket ----

static void socket_part(void) {
    fails(socket(AF_NETLINK, SOCK_STREAM, 0), ESOCKTNOSUPPORT, "SOCK_STREAM");
    fails(socket(AF_NETLINK, SOCK_RAW, 77), EPROTONOSUPPORT, "protocol 77");
    int s = socket(AF_NETLINK, SOCK_DGRAM, NETLINK_ROUTE), t = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE);
    check(s >= 0 && t >= 0, "socket(AF_NETLINK, SOCK_DGRAM and SOCK_RAW)");
    int v = 0;
    socklen_t len = sizeof v;
    check(getsockopt(s, SOL_SOCKET, SO_DOMAIN, &v, &len) == 0 && v == AF_NETLINK && getsockopt(s, SOL_SOCKET, SO_TYPE, &v, &len) == 0 && v == SOCK_DGRAM,
          "SO_DOMAIN, SO_TYPE");
    struct sockaddr_nl a = {.nl_family = AF_NETLINK}, me;
    len = sizeof me;
    check(getsockname(s, SA(me), &len) == 0 && len == 12 && me.nl_family == AF_NETLINK && me.nl_pid == 0, "getsockname, unbound: 0");
    fails(bind(s, SA(a), 8), EINVAL, "bind with a short address");
    a.nl_family = AF_INET;
    fails(bind(s, SA(a), sizeof a), EINVAL, "bind with another family");
    a.nl_family = AF_NETLINK;
    check(bind(s, SA(a), sizeof a) == 0 && getsockname(s, SA(me), &len) == 0 && me.nl_pid == (unsigned)getpid(), "bind to 0: the pid");
    a.nl_pid = 4242;
    fails(bind(s, SA(a), sizeof a), EINVAL, "bind to another once bound");
    a.nl_pid = getpid();
    fails(bind(t, SA(a), sizeof a), EADDRINUSE, "a second socket can't have it");
    a.nl_pid = 0;
    check(bind(t, SA(a), sizeof a) == 0 && getsockname(t, SA(me), &len) == 0 && me.nl_pid != 0 && me.nl_pid != (unsigned)getpid(), "...it gets another");
    fails(recv(s, in, 10, MSG_DONTWAIT), EAGAIN, "recv, nothing there");
    fails(listen(s, 1), EOPNOTSUPP, "listen");
    fails(shutdown(s, SHUT_WR), EOPNOTSUPP, "shutdown");
    len = sizeof me;
    check(getpeername(s, SA(me), &len) == 0 && me.nl_pid == 0, "getpeername: 0, the kernel");
    // The protocol itself.
    struct ifinfomsg m = {0};
    start(RTM_GETLINK, 0, &m, sizeof m);
    check(send(s, &q, q.h.nlmsg_len, 0) == (int)q.h.nlmsg_len, "send a request");
    len = sizeof me;
    int n = recvfrom(s, in, sizeof in, 0, SA(me), &len);
    struct nlmsghdr *h = (void *)in;
    struct nlmsgerr *e = NLMSG_DATA(h);
    check(n > 0 && len == 12 && me.nl_pid == 0 && h->nlmsg_type == NLMSG_ERROR && h->nlmsg_seq == q.h.nlmsg_seq && h->nlmsg_pid == (unsigned)getpid(),
          "...the answer is from the kernel, with its number and our pid");
    check(e->error == -EINVAL && e->msg.nlmsg_type == RTM_GETLINK && e->msg.nlmsg_len == q.h.nlmsg_len && n == (int)(NLMSG_LENGTH(4) + q.h.nlmsg_len),
          "...an error, with the request in it");
    start(NLMSG_NOOP, NLM_F_ACK, &m, sizeof m);
    check(ask(s) == 0 && h->nlmsg_type == NLMSG_ERROR && h->nlmsg_len == 36 && (h->nlmsg_flags & NLM_F_CAPPED), "an acknowledgement: error 0, header only");
    start(RTM_GETLINK, NLM_F_ACK, &m, sizeof m);
    q.h.nlmsg_flags &= ~NLM_F_REQUEST;
    check(ask(s) == 0 && h->nlmsg_type == NLMSG_ERROR, "not marked as a request: only acknowledged");
    start(1000, 0, &m, sizeof m);
    check(ask(s) == EOPNOTSUPP, "a type there isn't: EOPNOTSUPP");
    q.h.nlmsg_len = 9;
    send(s, &q, 40, 0);
    check(!waiting(s, 60), "a length that's too small: no answer");
    // Two in one.
    struct ifinfomsg l = {.ifi_index = 1};
    start(RTM_GETLINK, 0, &l, sizeof l);
    char two[200];
    memcpy(two, &q, 32);
    memcpy(two + 32, &q, 32);
    ((struct nlmsghdr *)(two + 32))->nlmsg_seq = 7;
    send(s, two, 64, 0);
    n = recv(s, in, sizeof in, 0);
    int first = h->nlmsg_type == RTM_NEWLINK && h->nlmsg_seq == q.h.nlmsg_seq;
    n = recv(s, in, sizeof in, 0);
    check(first && h->nlmsg_type == RTM_NEWLINK && h->nlmsg_seq == 7, "two requests at once: two answers");
    send(s, &q, q.h.nlmsg_len, 0);
    n = recv(s, in, 20, MSG_PEEK | MSG_TRUNC);
    check(n > 100 && recv(s, in, 20, 0) == 20, "MSG_PEEK | MSG_TRUNC says how long it is");
    fails(recv(s, in, 10, MSG_DONTWAIT), EAGAIN, "...the rest is lost");
    // One to another.
    len = sizeof me;
    getsockname(t, SA(me), &len);
    check(sendto(s, "hello", 5, 0, SA(me), sizeof me) == 5 && recvfrom(t, in, 100, 0, SA(a), &len) == 5 && memcmp(in, "hello", 5) == 0 && a.nl_pid == (unsigned)getpid(),
          "from one socket to another");
    me.nl_pid = 987654;
    fails(sendto(s, "hello", 5, 0, SA(me), sizeof me), ECONNREFUSED, "...to nobody");
    int one = 1;
    check(setsockopt(s, SOL_NETLINK, NETLINK_CAP_ACK, &one, sizeof one) == 0, "NETLINK_CAP_ACK");
    start(RTM_GETLINK, 0, &m, sizeof m);
    check(ask(s) == EINVAL && h->nlmsg_len == 36, "...errors have only the request's header");
    fails(setsockopt(s, SOL_NETLINK, 99, &one, sizeof one), ENOPROTOOPT, "an option there isn't");
    close(s);
    close(t);
}

// ---- link ----

static void link_part(void) {
    int s = nl(0), n = 0, lo_ok = 0, eth_ok = 0, head = sizeof(struct ifinfomsg);
    check(dump(s, RTM_GETLINK, AF_UNSPEC) == 0, "RTM_GETLINK, all of them");
    for (struct nlmsghdr *h = NULL; (h = next(h)) && h->nlmsg_type == RTM_NEWLINK; n++) {
        struct ifinfomsg *m = NLMSG_DATA(h);
        struct rtattr *mac = attr_at(h, head, IFLA_ADDRESS), *brd = attr_at(h, head, IFLA_BROADCAST), *st = attr_at(h, head, IFLA_STATS64);
        if (m->ifi_index == 1)
            lo_ok = m->ifi_type == ARPHRD_LOOPBACK && text_is(h, head, IFLA_IFNAME, "lo") && u32_at(h, head, IFLA_MTU) == 65536 &&
                    (m->ifi_flags & (IFF_UP | IFF_LOOPBACK | 0x10000)) == (IFF_UP | IFF_LOOPBACK | 0x10000);
        if (m->ifi_index == eth)
            eth_ok = m->ifi_type == ARPHRD_ETHER && text_is(h, head, IFLA_IFNAME, "eth0") && u32_at(h, head, IFLA_MTU) == 1500 && mac && RTA_PAYLOAD(mac) == 6 &&
                     brd && memcmp(RTA_DATA(brd), "\xff\xff\xff\xff\xff\xff", 6) == 0 && st && RTA_PAYLOAD(st) >= 184 &&
                     (m->ifi_flags & (IFF_UP | IFF_BROADCAST | 0x10000)) == (IFF_UP | IFF_BROADCAST | 0x10000);
    }
    check(lo_ok, "...lo: index, type, name, MTU, UP and LOWER_UP");
    check(eth_ok, "...eth0: those, its address and its counters");
    struct ifinfomsg m = {0};
    start(RTM_GETLINK, 0, &m, sizeof m);
    put(IFLA_IFNAME, "eth0", 5);
    check(ask(s) == 0 && ((struct ifinfomsg *)NLMSG_DATA(next(NULL)))->ifi_index == eth && !(next(NULL)->nlmsg_flags & NLM_F_MULTI), "one, by name");
    struct rtattr *op = attr_at(next(NULL), head, IFLA_OPERSTATE);
    check(op && *(uint8_t *)RTA_DATA(op) == 6, "...IFLA_OPERSTATE: up");
    m.ifi_index = 777;
    start(RTM_GETLINK, 0, &m, sizeof m);
    check(ask(s) == ENODEV, "one that isn't there: ENODEV");
    check(link_change(s, 0, IFF_UP, 0) == 0, "RTM_NEWLINK: down");
    m.ifi_index = eth;
    start(RTM_GETLINK, 0, &m, sizeof m);
    ask(s);
    op = attr_at(next(NULL), head, IFLA_OPERSTATE);
    check(!(((struct ifinfomsg *)NLMSG_DATA(next(NULL)))->ifi_flags & (IFF_UP | IFF_RUNNING | 0x10000)) && op && *(uint8_t *)RTA_DATA(op) == 2, "...it is");
    check(link_change(s, IFF_UP, IFF_UP, 1400) == 0, "...up, with an MTU of 1400");
    start(RTM_GETLINK, 0, &m, sizeof m);
    ask(s);
    check((((struct ifinfomsg *)NLMSG_DATA(next(NULL)))->ifi_flags & (IFF_UP | IFF_MULTICAST)) == (IFF_UP | IFF_MULTICAST) &&
              u32_at(next(NULL), head, IFLA_MTU) == 1400, "...they are, and MULTICAST stayed");
    check(link_change(s, 0, 0, 10) == EINVAL, "an MTU of 10: EINVAL");
    link_change(s, 0, 0, 1500);
    m.ifi_index = 0;
    start(RTM_NEWLINK, NLM_F_ACK, &m, sizeof m);
    put(IFLA_IFNAME, "nosuch0", 8);
    check(ask(s) == ENODEV, "changing one that isn't there: ENODEV");
    start(RTM_NEWLINK, NLM_F_ACK | ADD, &m, sizeof m);
    put(IFLA_IFNAME, "eth0", 5);
    check(ask(s) == EEXIST, "making one that is: EEXIST");
    close(s);
}

// ---- addr ----

static void addr_part(void) {
    int s = nl(0);
    clean(s);
    check(addrs(s) == 0, "RTM_DELADDR: none left");
    check(addr(s, RTM_DELADDR, 0, "10.9.0.1", 24, NULL) == EADDRNOTAVAIL, "...one that isn't there: EADDRNOTAVAIL");
    check(addr(s, RTM_NEWADDR, ADD, "10.9.0.1", 24, "10.9.0.255") == 0 && addrs(s) == 1 && has("10.9.0.1/24 brd 10.9.0.255 scope 0 flags 80;"), "RTM_NEWADDR");
    struct nlmsghdr *h = next(NULL);
    while (h && ((struct ifaddrmsg *)NLMSG_DATA(h))->ifa_index != (unsigned)eth) h = next(h);
    struct rtattr *c = h ? attr_at(h, sizeof(struct ifaddrmsg), IFA_CACHEINFO) : NULL;
    check(h && text_is(h, sizeof(struct ifaddrmsg), IFA_LABEL, "eth0") && c && ((struct ifa_cacheinfo *)RTA_DATA(c))->ifa_valid == 0xffffffff,
          "...with a label, valid for ever");
    check(addr(s, RTM_NEWADDR, ADD, "10.9.0.1", 24, NULL) == EEXIST, "...again: EEXIST");
    check(addr(s, RTM_NEWADDR, NLM_F_CREATE | NLM_F_REPLACE, "10.9.0.1", 24, NULL) == 0 && addrs(s) == 1, "...unless replaced");
    check(addr(s, RTM_NEWADDR, ADD, "10.9.0.2", 24, NULL) == 0 && addrs(s) == 2 && has("10.9.0.2/24 brd 0.0.0.0 scope 0 flags 81;"), "a second in the network: secondary");
    check(addr(s, RTM_NEWADDR, ADD, "172.16.5.5", 16, NULL) == 0 && addrs(s) == 3 && has("172.16.5.5/16 brd 0.0.0.0 scope 0 flags 80;"), "a third in another");
    check(routes(s, RT_TABLE_MAIN) == 2 && has("10.9.0.0/24 via 0.0.0.0 eth0 metric 0 proto 2 scope 253 type 1 src 10.9.0.1;") &&
              has("172.16.0.0/16 via 0.0.0.0 eth0 metric 0 proto 2 scope 253 type 1 src 172.16.5.5;"),
          "...a route to each network");
    routes(s, RT_TABLE_LOCAL);
    check(has("local") == 0 && has("10.9.0.1/32 via 0.0.0.0 eth0 metric 0 proto 2 scope 254 type 2 src 10.9.0.1;") && has("10.9.0.2/32") && has("172.16.5.5/32") &&
              has("10.9.0.255/32 via 0.0.0.0 eth0 metric 0 proto 2 scope 253 type 3 src 10.9.0.1;") && has("172.16.255.255/32"),
          "...local and broadcast ones in the local table");
    check(has("127.0.0.0/8 via 0.0.0.0 lo metric 0 proto 2 scope 254 type 2 src 127.0.0.1;") && has("127.0.0.1/32") && has("127.255.255.255/32"), "...lo's too");
    // All three are really there.
    int u[3], ok = 1;
    const char *each[3] = {"10.9.0.1", "10.9.0.2", "172.16.5.5"};
    for (int i = 0; i < 3; i++) {
        struct sockaddr_in a = {.sin_family = AF_INET, .sin_port = htons(7100 + i)};
        a.sin_addr.s_addr = ip(each[i]);
        u[i] = socket(AF_INET, SOCK_DGRAM, 0);
        ok &= bind(u[i], SA(a), sizeof a) == 0 && sendto(u[i], "me", 2, 0, SA(a), sizeof a) == 2 && waiting(u[i], 1000) && recv(u[i], in, 10, 0) == 2;
        close(u[i]);
    }
    check(ok, "each can be bound and reached");
    struct ifreq r[8];
    struct ifconf cf = {.ifc_len = sizeof r, .ifc_req = r};
    int t = socket(AF_INET, SOCK_DGRAM, 0);
    check(ioctl(t, SIOCGIFCONF, &cf) == 0 && cf.ifc_len == 4 * sizeof r[0], "SIOCGIFCONF lists them all");
    close(t);
    check(addr(s, RTM_DELADDR, 0, "10.9.0.2", 24, NULL) == 0 && addrs(s) == 2, "the secondary deleted");
    addr(s, RTM_NEWADDR, ADD, "10.9.0.3", 24, NULL);
    check(addr(s, RTM_DELADDR, 0, "10.9.0.1", 24, NULL) == 0 && addrs(s) == 1 && has("172.16.5.5"), "deleting the first takes its secondaries along");
    check(routes(s, RT_TABLE_MAIN) == 1 && has("172.16.0.0/16"), "...and its route");
    check(addr(s, RTM_NEWADDR, ADD, "10.9.0.9", 33, NULL) == EINVAL, "a prefix of 33: EINVAL");
    check(addr(s, RTM_NEWADDR, ADD, NULL, 24, NULL) == EINVAL, "no address: EINVAL");
    struct ifaddrmsg m = {.ifa_family = AF_INET, .ifa_prefixlen = 24, .ifa_index = 777};
    start(RTM_NEWADDR, NLM_F_ACK | ADD, &m, sizeof m);
    put32(IFA_LOCAL, ip("10.9.0.1"));
    check(ask(s) == ENODEV, "an interface that isn't there: ENODEV");
    m.ifa_index = eth;
    start(RTM_NEWADDR, NLM_F_ACK | ADD, &m, sizeof m);
    put32(IFA_LOCAL, ip("10.9.0.1"));
    put32(IFA_ADDRESS, ip("10.9.0.1"));
    put32(IFA_FLAGS, IFA_F_NOPREFIXROUTE);
    check(ask(s) == 0 && routes(s, RT_TABLE_MAIN) == 1 && !has("10.9.0.0"), "IFA_F_NOPREFIXROUTE: no route comes with it");
    // Asked strictly, only one interface's.
    int one = 1;
    check(setsockopt(s, SOL_NETLINK, NETLINK_GET_STRICT_CHK, &one, sizeof one) == 0, "NETLINK_GET_STRICT_CHK");
    struct ifaddrmsg only = {.ifa_family = AF_INET, .ifa_index = 1};
    start(RTM_GETADDR, NLM_F_DUMP, &only, sizeof only);
    int e = ask(s), n = 0;
    for (h = NULL; (h = next(h)) && h->nlmsg_type == RTM_NEWADDR;) n++;
    check(e == 0 && n == 1, "...then lo's addresses are only lo's");
    close(s);
}

// ---- route ----

static void route_part(void) {
    int s = nl(0), head = sizeof(struct rtmsg);
    fresh(s);
    check(get(s, "8.8.8.8", 0) == ENETUNREACH, "RTM_GETROUTE of 8.8.8.8, no gateway: ENETUNREACH");
    struct way d = {.gw = "10.9.0.2"};
    check(route(s, RTM_NEWROUTE, ADD, d) == 0 && routes(s, RT_TABLE_MAIN) == 2 && has("0.0.0.0/0 via 10.9.0.2 eth0 metric 0 proto 3 scope 0 type 1 src 0.0.0.0;"),
          "RTM_NEWROUTE: a default gateway");
    check(route(s, RTM_NEWROUTE, ADD, d) == EEXIST, "...again: EEXIST");
    check(get(s, "8.8.8.8", 0) == 0, "RTM_GETROUTE of 8.8.8.8");
    struct nlmsghdr *h = next(NULL);
    struct rtmsg *m = NLMSG_DATA(h);
    check(h->nlmsg_type == RTM_NEWROUTE && m->rtm_dst_len == 32 && m->rtm_type == RTN_UNICAST && (m->rtm_flags & RTM_F_CLONED) &&
              u32_at(h, head, RTA_DST) == ip("8.8.8.8") && u32_at(h, head, RTA_GATEWAY) == ip("10.9.0.2") && u32_at(h, head, RTA_PREFSRC) == ip("10.9.0.1") &&
              (int)u32_at(h, head, RTA_OIF) == eth,
          "...its gateway, interface and source");
    check(get(s, "10.9.0.1", 0) == 0 && ((struct rtmsg *)NLMSG_DATA(next(NULL)))->rtm_type == RTN_LOCAL && u32_at(next(NULL), head, RTA_OIF) == 1, "...of our own: local, by lo");
    check(get(s, "10.9.0.255", 0) == 0 && ((struct rtmsg *)NLMSG_DATA(next(NULL)))->rtm_type == RTN_BROADCAST, "...of the broadcast address");
    d.gw = "10.9.0.3";
    check(route(s, RTM_NEWROUTE, NLM_F_CREATE | NLM_F_REPLACE, d) == 0 && routes(s, RT_TABLE_MAIN) == 2 && has("via 10.9.0.3") && !has("via 10.9.0.2"), "replaced");
    d.metric = 50;
    check(route(s, RTM_NEWROUTE, 0, d) == ENOENT, "without NLM_F_CREATE: ENOENT");
    check(route(s, RTM_NEWROUTE, ADD, d) == 0 && routes(s, RT_TABLE_MAIN) == 3 && has("metric 50"), "one with a metric beside it");
    struct way n = {.dst = "10.7.0.0", .len = 16, .gw = "10.9.0.4"};
    check(route(s, RTM_NEWROUTE, ADD, n) == 0 && get(s, "10.7.1.1", 0) == 0 && u32_at(next(NULL), head, RTA_GATEWAY) == ip("10.9.0.4"), "a network's");
    n.gw = "10.9.0.5";
    check(route(s, RTM_NEWROUTE, NLM_F_CREATE | NLM_F_APPEND, n) == 0 && get(s, "10.7.1.1", 0) == 0 && u32_at(next(NULL), head, RTA_GATEWAY) == ip("10.9.0.4"),
          "...another appended: the first is used");
    check(route(s, RTM_DELROUTE, 0, (struct way){.dst = "10.7.0.0", .len = 16, .gw = "10.9.0.4"}) == 0 && get(s, "10.7.1.1", 0) == 0 &&
              u32_at(next(NULL), head, RTA_GATEWAY) == ip("10.9.0.5"),
          "...the first deleted: the other");
    check(route(s, RTM_DELROUTE, 0, (struct way){.dst = "10.7.0.0", .len = 16}) == 0 && route(s, RTM_DELROUTE, 0, (struct way){.dst = "10.7.0.0", .len = 16}) == ESRCH,
          "...deleted, then ESRCH");
    check(route(s, RTM_NEWROUTE, ADD, (struct way){.dst = "10.7.0.1", .len = 16, .gw = "10.9.0.4"}) == EINVAL, "a destination outside its prefix: EINVAL");
    check(route(s, RTM_NEWROUTE, ADD, (struct way){.dst = "10.7.0.0", .len = 16, .gw = "99.9.0.4"}) == ENETUNREACH, "a gateway that isn't on the wire: ENETUNREACH");
    check(route(s, RTM_NEWROUTE, ADD, (struct way){.dst = "10.7.0.0", .len = 16, .oif = 777}) == ENODEV, "an interface that isn't there: ENODEV");
    check(route(s, RTM_NEWROUTE, ADD, (struct way){.dst = "10.7.0.0", .len = 16, .oif = eth, .src = "9.9.9.9"}) == EINVAL, "a source that isn't ours: EINVAL");
    addr(s, RTM_NEWADDR, ADD, "10.9.0.11", 24, NULL);
    check(route(s, RTM_NEWROUTE, ADD, (struct way){.dst = "10.7.0.0", .len = 16, .oif = eth, .src = "10.9.0.11"}) == 0 && get(s, "10.7.1.1", 0) == 0 &&
              u32_at(next(NULL), head, RTA_PREFSRC) == ip("10.9.0.11"), "a source of its own");
    int u = socket(AF_INET, SOCK_DGRAM, 0);
    struct sockaddr_in a = {.sin_family = AF_INET, .sin_port = htons(9)}, me = {0};
    socklen_t len = sizeof me;
    a.sin_addr.s_addr = ip("10.7.1.1");
    check(connect(u, SA(a), sizeof a) == 0 && getsockname(u, SA(me), &len) == 0 && me.sin_addr.s_addr == ip("10.9.0.11"), "...is what connect uses");
    close(u);
    struct { int kind, err; const char *what; } no[] = {{RTN_UNREACHABLE, EHOSTUNREACH, "unreachable: EHOSTUNREACH"}, {RTN_PROHIBIT, EACCES, "prohibit: EACCES"},
                                                       {RTN_BLACKHOLE, EINVAL, "blackhole: EINVAL"}};
    for (int i = 0; i < 3; i++) {
        struct way w = {.dst = "55.0.0.0", .len = 8, .kind = no[i].kind};
        int made = route(s, RTM_NEWROUTE, ADD, w);
        u = socket(AF_INET, SOCK_DGRAM, 0);
        a.sin_addr.s_addr = ip("55.1.1.1");
        int c = connect(u, SA(a), sizeof a) == -1 ? errno : 0;
        close(u);
        routes(s, RT_TABLE_MAIN);
        check(made == 0 && c == no[i].err && has("55.0.0.0/8 via 0.0.0.0 -") && route(s, RTM_DELROUTE, 0, w) == 0, no[i].what);
    }
    check(addr(s, RTM_DELADDR, 0, "10.9.0.11", 24, NULL) == 0 && routes(s, RT_TABLE_MAIN) >= 1 && !has("10.7.0.0"), "its source address deleted: the route goes");
    link_change(s, 0, IFF_UP, 0);
    check(routes(s, RT_TABLE_MAIN) == 0, "the interface down: no routes");
    check(route(s, RTM_NEWROUTE, ADD, (struct way){.dst = "10.7.0.0", .len = 16, .oif = eth}) == ENETDOWN, "...nor can one be added: ENETDOWN");
    link_change(s, IFF_UP, IFF_UP, 0);
    check(routes(s, RT_TABLE_MAIN) == 1 && has("10.9.0.0/24"), "...up: its network's is back");
    // Many: more than one buffer's worth.
    int ok = 1;
    char t[20];
    for (int i = 0; i < 200; i++) {
        sprintf(t, "20.0.%d.0", i);
        ok &= route(s, RTM_NEWROUTE, ADD, (struct way){.dst = t, .len = 24, .gw = "10.9.0.2"}) == 0;
    }
    int many = 0;
    ok &= dump(s, RTM_GETROUTE, AF_INET) == 0;
    for (h = NULL; (h = next(h));) many += h->nlmsg_type == RTM_NEWROUTE && (u32_at(h, head, RTA_DST) & 0xffff) == 20;
    check(ok && many == 200, "200 routes, all listed");
    check(dump(s, RTM_GETRULE, AF_INET) == 0 && (h = next(NULL)) && h->nlmsg_type == RTM_NEWRULE && ((struct fib_rule_hdr *)NLMSG_DATA(h))->table == RT_TABLE_LOCAL &&
              (h = next(h)) && u32_at(h, sizeof(struct fib_rule_hdr), FRA_PRIORITY) == 32766 && u32_at(h, sizeof(struct fib_rule_hdr), FRA_TABLE) == RT_TABLE_MAIN,
          "RTM_GETRULE: local, main, default");
    close(s);
}

// ---- neigh ----

static int neigh(int s, int type, int flags, const char *who, int state, const char *mac) {
    struct ndmsg m = {.ndm_family = AF_INET, .ndm_ifindex = eth, .ndm_state = state};
    start(type, NLM_F_ACK | flags, &m, sizeof m);
    put32(NDA_DST, ip(who));
    if (mac) put(NDA_LLADDR, mac, 6);
    return ask(s);
}
static int known(int s, const char *who, int state) {
    if (dump(s, RTM_GETNEIGH, AF_INET) != 0) return 0;
    for (struct nlmsghdr *h = NULL; (h = next(h)) && h->nlmsg_type == RTM_NEWNEIGH;) {
        struct ndmsg *m = NLMSG_DATA(h);
        if (u32_at(h, sizeof *m, NDA_DST) == ip(who) && m->ndm_ifindex == eth && (m->ndm_state & state)) return 1;
    }
    return 0;
}
static void neigh_part(void) {
    int s = nl(0);
    fresh(s);
    check(neigh(s, RTM_NEWNEIGH, ADD, "10.9.0.77", NUD_PERMANENT, "\2\0\0\0\0\7") == 0 && known(s, "10.9.0.77", NUD_PERMANENT), "RTM_NEWNEIGH: a permanent neighbour");
    check(neigh(s, RTM_NEWNEIGH, ADD, "10.9.0.77", NUD_PERMANENT, "\2\0\0\0\0\7") == EEXIST, "...again: EEXIST");
    int p = socket(AF_PACKET, SOCK_RAW, htons(3)), u = socket(AF_INET, SOCK_DGRAM, 0);
    struct sockaddr_ll l = {.sll_family = AF_PACKET, .sll_protocol = htons(3), .sll_ifindex = eth};
    bind(p, SA(l), sizeof l);
    struct sockaddr_in a = {.sin_family = AF_INET, .sin_port = htons(9)};
    a.sin_addr.s_addr = ip("10.9.0.77");
    sendto(u, "x", 1, 0, SA(a), sizeof a);
    int seen = 0;
    while (!seen && waiting(p, 500)) seen = recv(p, in, 2000, 0) > 14 && memcmp(in, "\2\0\0\0\0\7", 6) == 0 && in[12] == 8 && in[13] == 0;
    check(seen, "...what's sent to it goes to its hardware address, unasked");
    FILE *f = fopen("/proc/net/arp", "r");
    char line[200];
    int in_file = 0;
    while (f && fgets(line, sizeof line, f)) in_file |= strstr(line, "10.9.0.77 ") && strstr(line, "02:00:00:00:00:07") && strstr(line, "0x6") && strstr(line, "eth0");
    if (f) fclose(f);
    check(in_file, "...and it's in /proc/net/arp");
    check(neigh(s, RTM_DELNEIGH, 0, "10.9.0.77", 0, NULL) == 0 && !known(s, "10.9.0.77", NUD_PERMANENT), "RTM_DELNEIGH");
    check(neigh(s, RTM_DELNEIGH, 0, "10.9.0.78", 0, NULL) == ENOENT, "...of nobody: ENOENT");
    a.sin_addr.s_addr = ip("10.9.0.99");
    sendto(u, "x", 1, 0, SA(a), sizeof a);
    check(known(s, "10.9.0.99", NUD_INCOMPLETE), "one that's being asked for: incomplete");
    close(p);
    close(u);
    close(s);
}

// ---- notify ----

static int told(int s, int type, int head, int attr, uint32_t value) {
    while (waiting(s, 300)) {
        in_len = recv(s, in, sizeof in, 0);
        for (struct nlmsghdr *h = NULL; (h = next(h));)
            if (h->nlmsg_type == type && (!attr || u32_at(h, head, attr) == value)) return 1;
    }
    return 0;
}
static void notify_part(void) {
    int c = nl(0);
    fresh(c);
    int s = nl(RTMGRP_LINK | RTMGRP_IPV4_IFADDR | RTMGRP_IPV4_ROUTE), links = nl(0), head = sizeof(struct ifaddrmsg);
    struct sockaddr_nl a;
    socklen_t len = sizeof a;
    check(getsockname(s, SA(a), &len) == 0 && a.nl_groups == (RTMGRP_LINK | RTMGRP_IPV4_IFADDR | RTMGRP_IPV4_ROUTE), "getsockname gives the groups");
    int g = RTNLGRP_LINK, one = 1;
    check(setsockopt(links, SOL_NETLINK, NETLINK_ADD_MEMBERSHIP, &g, sizeof g) == 0, "NETLINK_ADD_MEMBERSHIP");
    check(!waiting(s, 50), "nothing has happened yet");
    addr(c, RTM_NEWADDR, ADD, "172.20.0.1", 16, NULL);
    check(told(s, RTM_NEWADDR, head, IFA_LOCAL, ip("172.20.0.1")), "an address added: told");
    check(told(s, RTM_NEWROUTE, sizeof(struct rtmsg), RTA_DST, ip("172.20.0.0")), "...and of its route");
    addr(c, RTM_DELADDR, 0, "172.20.0.1", 16, NULL);
    check(told(s, RTM_DELADDR, head, IFA_LOCAL, ip("172.20.0.1")), "deleted: told");
    route(c, RTM_NEWROUTE, ADD, (struct way){.dst = "10.7.0.0", .len = 16, .gw = "10.9.0.4"});
    check(told(s, RTM_NEWROUTE, sizeof(struct rtmsg), RTA_DST, ip("10.7.0.0")), "a route added");
    route(c, RTM_DELROUTE, 0, (struct way){.dst = "10.7.0.0", .len = 16});
    check(told(s, RTM_DELROUTE, sizeof(struct rtmsg), RTA_DST, ip("10.7.0.0")), "...deleted");
    check(!waiting(links, 50), "the one that asked about links heard nothing");
    struct ifreq r = {.ifr_name = "eth0"};
    int t = socket(AF_INET, SOCK_DGRAM, 0);
    ioctl(t, SIOCGIFFLAGS, &r);
    r.ifr_flags &= ~IFF_UP;
    ioctl(t, SIOCSIFFLAGS, &r);
    check(told(links, RTM_NEWLINK, 0, 0, 0) && !(((struct ifinfomsg *)NLMSG_DATA(next(NULL)))->ifi_flags & IFF_UP), "an interface taken down by an ioctl: told");
    r.ifr_flags |= IFF_UP;
    ioctl(t, SIOCSIFFLAGS, &r);
    close(t);
    check(told(links, RTM_NEWLINK, 0, 0, 0), "...and up");
    check(setsockopt(links, SOL_NETLINK, NETLINK_DROP_MEMBERSHIP, &g, sizeof g) == 0, "NETLINK_DROP_MEMBERSHIP");
    while (waiting(links, 100)) if (recv(links, in, sizeof in, 0) < 0) break;
    link_change(c, 0, 0, 1400);
    check(!waiting(links, 60) && told(s, RTM_NEWLINK, sizeof(struct ifinfomsg), IFLA_MTU, 1400), "...then it's told nothing, the other is");
    link_change(c, 0, 0, 1500);
    // Nobody reading: told that some were lost.
    int small = 2000;
    setsockopt(s, SOL_SOCKET, SO_RCVBUF, &small, sizeof small);
    for (int i = 0; i < 60; i++) link_change(c, 0, 0, 1400 + i);
    int lost = 0;
    for (int i = 0; i < 100 && waiting(s, 50); i++) if (recv(s, in, sizeof in, 0) < 0 && errno == ENOBUFS) lost = 1;
    check(lost, "too many to keep: ENOBUFS");
    link_change(c, 0, 0, 1500);
    (void)one;
    close(s);
    close(links);
    close(c);
}

// ---- libc ----

static void libc_part(void) {
    int s = nl(0);
    fresh(s);
    addr(s, RTM_NEWADDR, ADD, "172.16.5.5", 16, "172.16.255.255");
    struct if_nameindex *list = if_nameindex();
    int lo = 0, e = 0;
    for (int i = 0; list && list[i].if_index; i++) {
        lo |= list[i].if_index == 1 && strcmp(list[i].if_name, "lo") == 0;
        e |= (int)list[i].if_index == eth && strcmp(list[i].if_name, "eth0") == 0;
    }
    check(lo && e, "if_nameindex: lo and eth0");
    struct ifaddrs *all = NULL;
    int link = 0, first = 0, second = 0, loop = 0;
    check(getifaddrs(&all) == 0, "getifaddrs");
    for (struct ifaddrs *a = all; a; a = a->ifa_next) {
        if (!a->ifa_addr) continue;
        if (a->ifa_addr->sa_family == AF_PACKET && strcmp(a->ifa_name, "eth0") == 0)
            link = ((struct sockaddr_ll *)a->ifa_addr)->sll_halen == 6 && a->ifa_data && (a->ifa_flags & IFF_UP);
        if (a->ifa_addr->sa_family != AF_INET) continue;
        uint32_t x = ((struct sockaddr_in *)a->ifa_addr)->sin_addr.s_addr, m = ((struct sockaddr_in *)a->ifa_netmask)->sin_addr.s_addr;
        loop |= strcmp(a->ifa_name, "lo") == 0 && x == ip("127.0.0.1") && m == ip("255.0.0.0");
        first |= strcmp(a->ifa_name, "eth0") == 0 && x == ip("10.9.0.1") && m == ip("255.255.255.0");
        second |= x == ip("172.16.5.5") && m == ip("255.255.0.0") && a->ifa_broadaddr && ((struct sockaddr_in *)a->ifa_broadaddr)->sin_addr.s_addr == ip("172.16.255.255");
    }
    check(link && loop, "...eth0's hardware address, and lo's 127.0.0.1/8");
    check(first && second, "...both of eth0's addresses, masks and broadcast");
    freeifaddrs(all);
    close(s);
}

// ---- proc ----

static int line_with(const char *file, const char *a, const char *b) {
    static char line[400];
    FILE *f = fopen(file, "r");
    int found = 0;
    while (f && fgets(line, sizeof line, f)) found |= strstr(line, a) && strstr(line, b);
    if (f) fclose(f);
    return found;
}
static void proc_part(void) {
    struct sockaddr_in a = {.sin_family = AF_INET, .sin_port = htons(0x1F90)};
    a.sin_addr.s_addr = ip("127.0.0.1");
    int l = socket(AF_INET, SOCK_STREAM, 0), c = socket(AF_INET, SOCK_STREAM, 0), one = 1;
    setsockopt(l, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one);
    bind(l, SA(a), sizeof a);
    listen(l, 5);
    check(line_with("/proc/net/tcp", "0100007F:1F90 00000000:0000 0A", ": "), "/proc/net/tcp: a listener");
    connect(c, SA(a), sizeof a);
    check(line_with("/proc/net/tcp", " 0100007F:1F90 01 ", ": "), "...a connection, from the client");
    // Velora's network thread may take a moment to hand it to the listener.
    waiting(l, 1000);
    check(line_with("/proc/net/tcp", " 0A 00000000:00000001 ", "0100007F:1F90"), "...one waiting for accept");
    int v = accept(l, NULL, NULL);
    send(c, "12345", 5, 0);
    waiting(v, 1000);
    check(line_with("/proc/net/tcp", ": 0100007F:1F90 0100007F:", " 01 00000000:00000005 "), "...5 bytes not read yet");
    int u = socket(AF_INET, SOCK_DGRAM, 0), r = socket(AF_INET, SOCK_RAW, 200), x = socket(AF_UNIX, SOCK_STREAM, 0);
    bind(u, SA(a), sizeof a);
    check(line_with("/proc/net/udp", ": 0100007F:1F90 00000000:0000 07 ", ""), "/proc/net/udp: a bound one");
    check(line_with("/proc/net/raw", ": 00000000:00C8 00000000:0000 07 ", ""), "/proc/net/raw");
    struct sockaddr_un n = {.sun_family = AF_UNIX, .sun_path = "\0nltest-name"};
    bind(x, SA(n), 2 + 12);
    listen(x, 1);
    check(line_with("/proc/net/unix", ": 00000002 00000000 00010000 0001 01 ", " @nltest-name"), "/proc/net/unix: a listener");
    close(l);
    close(c);
    close(v);
    close(u);
    close(r);
    close(x);
    check(!line_with("/proc/net/udp", ": 0100007F:1F90 ", ""), "closed: gone");
}

int main(int argc, char **argv) {
    static const struct { const char *name; void (*run)(void); } parts[] = {
        {"socket", socket_part}, {"link", link_part}, {"addr", addr_part}, {"route", route_part},
        {"neigh", neigh_part}, {"notify", notify_part}, {"libc", libc_part}, {"proc", proc_part},
    };
    int t = socket(AF_INET, SOCK_DGRAM, 0);
    struct ifreq r = {.ifr_name = "eth0"};
    eth = ioctl(t, SIOCGIFINDEX, &r) == 0 ? r.ifr_ifindex : -1;
    close(t);
    char old[20] = "", gw[20] = "";
    int len = 0, s = nl(0);
    // At boot the DHCP client may still be setting them: wait for that, up
    // to the gateway, which comes last.
    for (int i = 0; eth > 0 && i < 50 && !(routes(s, RT_TABLE_MAIN) > 0 && has("0.0.0.0/0 via ")); i++) usleep(100000);
    usleep(300000);
    if (addrs(s) > 0) sscanf(lines, "%19[0-9.]/%d", old, &len);
    routes(s, RT_TABLE_MAIN);
    char *via = strstr(lines, "0.0.0.0/0 via ");
    if (via) sscanf(via + 14, "%19s", gw);
    close(s);
    for (unsigned i = 0; i < sizeof parts / sizeof parts[0]; i++) {
        int chosen = argc < 2;
        for (int a = 1; a < argc; a++) chosen |= strcmp(argv[a], parts[i].name) == 0;
        if (chosen) parts[i].run();
    }
    s = nl(0);
    clean(s);
    if (old[0]) {
        char brd[20];
        uint32_t b = ip(old) | htonl(len < 32 ? 0xffffffffu >> len : 0);
        inet_ntop(AF_INET, &b, brd, 20);
        addr(s, RTM_NEWADDR, ADD, old, len, brd);
        if (gw[0]) route(s, RTM_NEWROUTE, ADD, (struct way){.gw = gw});
    }
    puts(failures ? "nltest: FAILED" : "nltest: OK");
    return failures != 0;
}
