// iftest: the fourth networking round (dhcp.md). What `ifconfig`, `route`
// and `udhcpc` need, against Linux: the interface ioctls, the routing
// table, packet sockets and SO_BINDTODEVICE. Prints one line per check
// and "iftest: OK" if every one passed; `iftest NAME` runs one part:
// names, address, flags, routes, packet or device. It changes eth0's
// settings as it goes, and puts back the address, mask and gateway it
// found.
//
// On Linux it wants an eth0 in a network namespace of its own:
//   unshare -rn sh -c 'ip link set lo up; ip link add eth0 type veth peer
//     name far; ip link set far up; ip addr add 10.0.2.15/24 dev eth0;
//     ip link set eth0 up; ip route add default via 10.0.2.2; ./iftest'
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <net/ethernet.h>
#include <net/if.h>
#include <net/if_arp.h>
#include <net/route.h>
#include <netinet/in.h>
#include <netpacket/packet.h>
#include <poll.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <unistd.h>

#define SA(a) ((struct sockaddr *)&(a))
static int failures, ctl;

static void check(int ok, const char *what) {
    printf("iftest: %-62s %s\n", what, ok ? "ok" : "FAILED");
    fflush(stdout);
    if (!ok) failures++;
}
static void fails(long ret, int err, const char *what) {
    int got = errno;
    char line[160];
    snprintf(line, sizeof line, "%s: %s", what, strerror(err));
    check(ret == -1 && got == err, line);
    if (!(ret == -1 && got == err)) printf("iftest:   (returned %ld, errno %d)\n", ret, ret == -1 ? got : 0);
}
static struct sockaddr_in at(const char *ip, uint16_t port) {
    struct sockaddr_in a = {.sin_family = AF_INET, .sin_port = htons(port)};
    inet_pton(AF_INET, ip, &a.sin_addr);
    return a;
}
static struct ifreq req(const char *name) {
    struct ifreq r = {0};
    strncpy(r.ifr_name, name, IFNAMSIZ - 1);
    return r;
}
// Set an address (SIOCSIFADDR and its relatives); get one as text.
static int set(const char *name, unsigned long what, const char *ip) {
    struct ifreq r = req(name);
    struct sockaddr_in a = at(ip, 0);
    memcpy(&r.ifr_addr, &a, sizeof a);
    return ioctl(ctl, what, &r);
}
static const char *get(const char *name, unsigned long what) {
    static char text[4][20];
    static int turn;
    char *out = text[turn++ % 4];
    struct ifreq r = req(name);
    if (ioctl(ctl, what, &r) != 0) return errno == EADDRNOTAVAIL ? "none" : "error";
    if (r.ifr_addr.sa_family != AF_INET) return "family";
    return inet_ntop(AF_INET, &((struct sockaddr_in *)&r.ifr_addr)->sin_addr, out, 20);
}
static int same(const char *a, const char *b) { return strcmp(a, b) == 0; }
static int flags_of(const char *name) {
    struct ifreq r = req(name);
    return ioctl(ctl, SIOCGIFFLAGS, &r) == 0 ? (unsigned short)r.ifr_flags : -1;
}
static int set_flags(const char *name, int flags) {
    struct ifreq r = req(name);
    r.ifr_flags = flags;
    return ioctl(ctl, SIOCSIFFLAGS, &r);
}
static int index_of(const char *name) {
    struct ifreq r = req(name);
    return ioctl(ctl, SIOCGIFINDEX, &r) == 0 ? r.ifr_ifindex : -1;
}
// The routes in /proc/net/route, as "iface dest gateway flags metric mask" lines.
static char table[2048];
static int routes(void) {
    char line[256], name[20];
    unsigned dst, gw, flags, metric, mask;
    int n = 0;
    FILE *f = fopen("/proc/net/route", "r");
    table[0] = 0;
    if (!f || !fgets(line, sizeof line, f)) return -1;
    while (fgets(line, sizeof line, f)) {
        if (sscanf(line, "%19s %x %x %x %*d %*d %u %x", name, &dst, &gw, &flags, &metric, &mask) != 6) continue;
        if (!same(name, "eth0")) continue;
        char d[20], g[20], m[20];
        inet_ntop(AF_INET, &dst, d, 20);
        inet_ntop(AF_INET, &gw, g, 20);
        inet_ntop(AF_INET, &mask, m, 20);
        sprintf(table + strlen(table), "%s/%s via %s flags %x metric %u\n", d, m, g, flags, metric);
        n++;
    }
    fclose(f);
    return n;
}
static int has(const char *route) { routes(); return strstr(table, route) != NULL; }
static int change(unsigned long what, const char *dst, const char *mask, const char *gw, int flags, int metric, char *dev) {
    struct rtentry r = {0};
    struct sockaddr_in d = at(dst, 0), m = at(mask, 0), g = at(gw ? gw : "0.0.0.0", 0);
    memcpy(&r.rt_dst, &d, sizeof d);
    memcpy(&r.rt_genmask, &m, sizeof m);
    if (gw) memcpy(&r.rt_gateway, &g, sizeof g);
    r.rt_flags = RTF_UP | flags;
    r.rt_metric = metric;
    r.rt_dev = dev;
    return ioctl(ctl, what, &r);
}
// The address a datagram to `ip` would come from; or "" and errno.
static const char *source_to(const char *ip) {
    static char out[20];
    int s = socket(AF_INET, SOCK_DGRAM, 0), on = 1;
    struct sockaddr_in a = at(ip, 9), me = {0};
    socklen_t len = sizeof me;
    setsockopt(s, SOL_SOCKET, SO_BROADCAST, &on, sizeof on);
    out[0] = 0;
    if (connect(s, SA(a), sizeof a) == 0 && getsockname(s, SA(me), &len) == 0) inet_ntop(AF_INET, &me.sin_addr, out, 20);
    int e = errno;
    close(s);
    errno = e;
    return out;
}
static int unreachable(const char *ip) { return source_to(ip)[0] == 0 && errno == ENETUNREACH; }

// ---- names ----

static void names_part(void) {
    struct ifreq r = req("nosuch0");
    fails(ioctl(ctl, SIOCGIFINDEX, &r), ENODEV, "SIOCGIFINDEX of an interface that isn't there");
    fails(ioctl(ctl, SIOCGIFADDR, &r), ENODEV, "SIOCGIFADDR of it");
    fails(ioctl(ctl, SIOCGIFFLAGS, &r), ENODEV, "SIOCGIFFLAGS of it");
    int lo = index_of("lo"), eth = index_of("eth0");
    check(lo == 1 && eth > 1, "lo is 1, eth0 comes after");
    r = req("");
    r.ifr_ifindex = eth;
    check(ioctl(ctl, SIOCGIFNAME, &r) == 0 && same(r.ifr_name, "eth0"), "SIOCGIFNAME");
    r.ifr_ifindex = 12345;
    fails(ioctl(ctl, SIOCGIFNAME, &r), ENODEV, "...of no index");
    r = req("eth0");
    check(ioctl(ctl, SIOCGIFHWADDR, &r) == 0 && r.ifr_hwaddr.sa_family == ARPHRD_ETHER && memcmp(r.ifr_hwaddr.sa_data, "\0\0\0\0\0\0", 6) != 0,
          "SIOCGIFHWADDR: Ethernet, with an address");
    r = req("lo");
    check(ioctl(ctl, SIOCGIFHWADDR, &r) == 0 && r.ifr_hwaddr.sa_family == ARPHRD_LOOPBACK, "...lo's type is loopback");
    r = req("eth0");
    check(ioctl(ctl, SIOCGIFMTU, &r) == 0 && r.ifr_mtu == 1500, "SIOCGIFMTU: 1500");
    r = req("lo");
    check(ioctl(ctl, SIOCGIFMTU, &r) == 0 && r.ifr_mtu == 65536, "...lo's is 65536");
    r = req("eth0");
    check(ioctl(ctl, SIOCGIFMETRIC, &r) == 0 && r.ifr_metric == 0, "SIOCGIFMETRIC: 0");
    r = req("eth0");
    check(ioctl(ctl, SIOCGIFTXQLEN, &r) == 0 && r.ifr_qlen == 1000, "SIOCGIFTXQLEN: 1000");
    fails(ioctl(ctl, SIOCGIFADDR, (void *)8), EFAULT, "a bad pointer");
    fails(ioctl(ctl, 0x89EF, &r), ENOTTY, "a request there isn't");
    check(same(get("lo", SIOCGIFADDR), "127.0.0.1") && same(get("lo", SIOCGIFNETMASK), "255.0.0.0"), "lo is 127.0.0.1/8");
    check((flags_of("lo") & (IFF_UP | IFF_LOOPBACK | IFF_RUNNING | IFF_BROADCAST)) == (IFF_UP | IFF_LOOPBACK | IFF_RUNNING), "lo: UP LOOPBACK RUNNING");
    check(flags_of("eth0") == (IFF_UP | IFF_BROADCAST | IFF_RUNNING | IFF_MULTICAST), "eth0: UP BROADCAST RUNNING MULTICAST");
    struct ifreq list[8];
    struct ifconf c = {.ifc_len = 0, .ifc_req = NULL};
    check(ioctl(ctl, SIOCGIFCONF, &c) == 0 && c.ifc_len == 2 * sizeof(struct ifreq), "SIOCGIFCONF says how long it is");
    c.ifc_len = sizeof list;
    c.ifc_req = list;
    check(ioctl(ctl, SIOCGIFCONF, &c) == 0 && c.ifc_len == 2 * sizeof(struct ifreq) && same(list[0].ifr_name, "lo") && same(list[1].ifr_name, "eth0"),
          "...lo and eth0");
    c.ifc_len = sizeof(struct ifreq) + 5;
    check(ioctl(ctl, SIOCGIFCONF, &c) == 0 && c.ifc_len == sizeof(struct ifreq), "...as many as fit");
    FILE *f = fopen("/proc/net/dev", "r");
    char line[300];
    int found = 0, head = 0;
    while (f && fgets(line, sizeof line, f)) {
        unsigned long long n[16];
        char *colon = strchr(line, ':');
        if (!colon) { head++; continue; }
        if (sscanf(colon + 1, "%llu %llu %llu %llu %llu %llu %llu %llu %llu %llu %llu %llu %llu %llu %llu %llu", n, n + 1, n + 2, n + 3, n + 4, n + 5, n + 6,
                   n + 7, n + 8, n + 9, n + 10, n + 11, n + 12, n + 13, n + 14, n + 15) == 16)
            found += strstr(line, "lo:") || strstr(line, "eth0:");
    }
    if (f) fclose(f);
    check(found == 2 && head == 2, "/proc/net/dev has both");
    int u = socket(AF_UNIX, SOCK_STREAM, 0);
    r = req("eth0");
    check(ioctl(u, SIOCGIFINDEX, &r) == 0 && r.ifr_ifindex == eth, "SIOCGIFINDEX on a Unix socket");
    fails(ioctl(u, SIOCGIFADDR, &r), ENOTTY, "...but not SIOCGIFADDR");
    close(u);
    int p[2];
    if (pipe(p) == 0) fails(ioctl(p[0], SIOCGIFINDEX, &r), ENOTTY, "...and nothing on a pipe");
    close(p[0]);
    close(p[1]);
}

// ---- address ----

static void address_part(void) {
    check(set("eth0", SIOCSIFADDR, "0.0.0.0") == 0 && same(get("eth0", SIOCGIFADDR), "none"), "address 0.0.0.0: none at all");
    check(same(get("eth0", SIOCGIFNETMASK), "none"), "...no mask");
    check(routes() == 0, "...no routes");
    fails(set("eth0", SIOCSIFNETMASK, "255.255.0.0"), EADDRNOTAVAIL, "...a mask can't be set");
    check(unreachable("10.0.2.2") && unreachable("1.1.1.1"), "...nothing can be reached");
    int s = socket(AF_INET, SOCK_DGRAM, 0);
    struct sockaddr_in a = at("10.9.0.1", 0);
    fails(bind(s, SA(a), sizeof a), EADDRNOTAVAIL, "...bind to 10.9.0.1");
    struct ifconf c = {0};
    check(ioctl(ctl, SIOCGIFCONF, &c) == 0 && c.ifc_len == sizeof(struct ifreq), "...SIOCGIFCONF lists only lo");
    check(set("eth0", SIOCSIFADDR, "10.9.0.1") == 0 && same(get("eth0", SIOCGIFADDR), "10.9.0.1"), "address 10.9.0.1");
    check(same(get("eth0", SIOCGIFNETMASK), "255.0.0.0") && same(get("eth0", SIOCGIFBRDADDR), "10.255.255.255"), "...its class's mask, and broadcast");
    check(same(get("eth0", SIOCGIFDSTADDR), "10.9.0.1"), "SIOCGIFDSTADDR is the address");
    check(has("10.0.0.0/255.0.0.0 via 0.0.0.0 flags 1 metric 0") && routes() == 1, "...and a route to its network");
    check(bind(s, SA(a), sizeof a) == 0, "...bind to it");
    close(s);
    check(set("eth0", SIOCSIFNETMASK, "255.255.255.0") == 0 && same(get("eth0", SIOCGIFNETMASK), "255.255.255.0"), "mask 255.255.255.0");
    check(same(get("eth0", SIOCGIFBRDADDR), "10.9.0.255"), "...the broadcast address goes with it");
    check(has("10.9.0.0/255.255.255.0 via 0.0.0.0 flags 1") && routes() == 1, "...and the route");
    fails(set("eth0", SIOCSIFNETMASK, "255.0.255.0"), EINVAL, "a mask with a hole");
    check(same(source_to("10.9.0.7"), "10.9.0.1") && unreachable("10.9.1.7"), "its network is reached from it, others not");
    check(set("eth0", SIOCSIFBRDADDR, "10.9.0.200") == 0 && same(get("eth0", SIOCGIFBRDADDR), "10.9.0.200"), "a broadcast address of its own");
    check(set("eth0", SIOCSIFADDR, "192.168.7.7") == 0 && same(get("eth0", SIOCGIFNETMASK), "255.255.255.0"), "192.168.7.7: a class C mask");
    check(unreachable("10.9.0.7") && same(source_to("192.168.7.1"), "192.168.7.7"), "...the old network's gone");
    fails(set("eth0", SIOCSIFADDR, "224.1.1.1"), EINVAL, "address 224.1.1.1 (multicast)");
    struct ifreq r = req("eth0");
    r.ifr_addr.sa_family = AF_UNIX;
    fails(ioctl(ctl, SIOCSIFADDR, &r), EINVAL, "an address of another family");
}

// ---- flags, MTU ----

static void flags_part(void) {
    set("eth0", SIOCSIFADDR, "10.9.0.1");
    set("eth0", SIOCSIFNETMASK, "255.255.255.0");
    change(SIOCADDRT, "0.0.0.0", "0.0.0.0", "10.9.0.2", RTF_GATEWAY, 0, NULL);
    int f = flags_of("eth0");
    check(set_flags("eth0", f & ~IFF_UP) == 0 && !(flags_of("eth0") & (IFF_UP | IFF_RUNNING)), "down: neither UP nor RUNNING");
    check(routes() == 0 && unreachable("10.9.0.2"), "...no routes");
    check(same(get("eth0", SIOCGIFADDR), "10.9.0.1"), "...the address stays");
    fails(change(SIOCADDRT, "10.8.0.0", "255.255.0.0", NULL, 0, 0, "eth0"), ENETDOWN, "...a route can't be added");
    int up = set_flags("eth0", f) == 0;
    for (int i = 0; i < 40 && flags_of("eth0") != f; i++) usleep(50000); // the link takes a moment
    check(up && flags_of("eth0") == f, "up again");
    check(routes() == 1 && has("10.9.0.0/255.255.255.0"), "...its network's route is back, the gateway's isn't");
    struct ifreq r = req("eth0");
    r.ifr_mtu = 1400;
    check(ioctl(ctl, SIOCSIFMTU, &r) == 0 && ioctl(ctl, SIOCGIFMTU, &r) == 0 && r.ifr_mtu == 1400, "MTU 1400");
    int s = socket(AF_INET, SOCK_DGRAM, 0), two = 2;
    setsockopt(s, IPPROTO_IP, IP_MTU_DISCOVER, &two, sizeof two);
    static char big[1500];
    struct sockaddr_in a = at("10.9.0.7", 9);
    fails(sendto(s, big, 1373, 0, SA(a), sizeof a), EMSGSIZE, "...1373 bytes don't go");
    check(sendto(s, big, 1372, 0, SA(a), sizeof a) == 1372, "...1372 do");
    close(s);
    r.ifr_mtu = 20;
    fails(ioctl(ctl, SIOCSIFMTU, &r), EINVAL, "MTU 20");
    r.ifr_mtu = 1500;
    ioctl(ctl, SIOCSIFMTU, &r);
    fails(set_flags("nosuch0", IFF_UP), ENODEV, "an interface that isn't there");
}

// ---- routes ----

static void routes_part(void) {
    set("eth0", SIOCSIFADDR, "0.0.0.0");
    set("eth0", SIOCSIFADDR, "10.9.0.1");
    set("eth0", SIOCSIFNETMASK, "255.255.255.0");
    check(unreachable("8.8.8.8"), "no gateway: 8.8.8.8 is unreachable");
    check(change(SIOCADDRT, "0.0.0.0", "0.0.0.0", "10.9.0.2", RTF_GATEWAY, 0, "eth0") == 0, "a default gateway");
    check(has("0.0.0.0/0.0.0.0 via 10.9.0.2 flags 3 metric 0") && same(source_to("8.8.8.8"), "10.9.0.1"), "...in the table, and used");
    fails(change(SIOCADDRT, "0.0.0.0", "0.0.0.0", "10.9.0.2", RTF_GATEWAY, 0, NULL), EEXIST, "...again");
    fails(change(SIOCADDRT, "10.5.0.0", "255.255.0.0", "77.1.1.1", RTF_GATEWAY, 0, NULL), ENETUNREACH, "a gateway that can't be reached");
    check(change(SIOCDELRT, "0.0.0.0", "0.0.0.0", NULL, 0, 0, NULL) == 0 && unreachable("8.8.8.8"), "...deleted");
    fails(change(SIOCDELRT, "0.0.0.0", "0.0.0.0", NULL, 0, 0, NULL), ESRCH, "...again");
    fails(change(SIOCADDRT, "10.5.0.0", "255.255.0.0", "77.1.1.1", RTF_GATEWAY, 0, NULL), ENETUNREACH, "a gateway with no route to it");
    fails(change(SIOCADDRT, "10.5.0.1", "255.255.0.0", "10.9.0.2", RTF_GATEWAY, 0, NULL), EINVAL, "a destination outside its mask");
    fails(change(SIOCADDRT, "10.5.0.0", "255.0.255.0", "10.9.0.2", RTF_GATEWAY, 0, NULL), EINVAL, "a mask with a hole");
    fails(change(SIOCADDRT, "10.5.0.0", "255.255.0.0", NULL, RTF_GATEWAY, 0, "eth0"), EINVAL, "a gateway not given");
    fails(change(SIOCADDRT, "10.5.0.0", "255.255.0.0", NULL, 0, 0, NULL), ENODEV, "neither gateway nor interface");
    fails(change(SIOCADDRT, "10.5.0.0", "255.255.0.0", NULL, 0, 0, "nosuch0"), ENODEV, "an interface that isn't there");
    check(change(SIOCADDRT, "10.5.0.0", "255.255.0.0", NULL, 0, 0, "eth0") == 0 && has("10.5.0.0/255.255.0.0 via 0.0.0.0 flags 1"), "a network on the wire");
    check(same(source_to("10.5.1.1"), "10.9.0.1") && unreachable("10.6.1.1"), "...only it");
    check(change(SIOCADDRT, "44.4.4.4", "0.0.0.0", "10.9.0.3", RTF_GATEWAY | RTF_HOST, 0, NULL) == 0 && has("44.4.4.4/255.255.255.255 via 10.9.0.3 flags 7"),
          "one host, by a gateway");
    check(same(source_to("44.4.4.4"), "10.9.0.1") && unreachable("44.4.4.5"), "...only it");
    check(change(SIOCADDRT, "0.0.0.0", "0.0.0.0", "10.9.0.2", RTF_GATEWAY, 11, NULL) == 0 && has("0.0.0.0/0.0.0.0 via 10.9.0.2 flags 3 metric 10"),
          "a default gateway with metric 10");
    check(change(SIOCADDRT, "0.0.0.0", "0.0.0.0", "10.9.0.4", RTF_GATEWAY, 6, NULL) == 0, "...and one with 5");
    routes();
    char *five = strstr(table, "metric 5"), *ten = strstr(table, "metric 10");
    check(five && ten && five < ten, "...the lower metric comes first");
    check(change(SIOCDELRT, "0.0.0.0", "0.0.0.0", "10.9.0.2", RTF_GATEWAY, 0, NULL) == 0 && !has("metric 10") && has("metric 5"), "deleting by gateway");
    check(set("eth0", SIOCSIFADDR, "10.9.0.8") == 0 && routes() == 1, "a new address: the old one's routes are gone");
    // Without an address: a route by interface, and everyone's broadcast.
    set("eth0", SIOCSIFADDR, "0.0.0.0");
    check(change(SIOCADDRT, "255.255.255.255", "0.0.0.0", NULL, RTF_HOST, 0, "eth0") == 0 && same(source_to("255.255.255.255"), "0.0.0.0"),
          "a route with no address: from 0.0.0.0");
    fails(change(99999, "0.0.0.0", "0.0.0.0", NULL, 0, 0, NULL), ENOTTY, "a request there isn't");
}

// ---- packet sockets ----

static struct sockaddr_ll link_to(int index, uint16_t protocol, const char *mac) {
    struct sockaddr_ll a = {.sll_family = AF_PACKET, .sll_protocol = htons(protocol), .sll_ifindex = index, .sll_halen = 6};
    memcpy(a.sll_addr, mac, 6);
    return a;
}
static int waiting(int s, int ms) {
    struct pollfd p = {s, POLLIN, 0};
    return poll(&p, 1, ms) == 1 ? p.revents : 0;
}
static void drain(int s) {
    char b[2000];
    while (recv(s, b, sizeof b, MSG_DONTWAIT) >= 0) {}
}
static void packet_part(void) {
    set("eth0", SIOCSIFADDR, "10.9.0.1");
    set("eth0", SIOCSIFNETMASK, "255.255.255.0");
    int lo = index_of("lo"), eth = index_of("eth0");
    static unsigned char b[2000];
    fails(socket(AF_PACKET, SOCK_STREAM, htons(ETH_P_IP)), ESOCKTNOSUPPORT, "SOCK_STREAM");
    int s = socket(AF_PACKET, SOCK_DGRAM | SOCK_CLOEXEC, htons(ETH_P_IP));
    check(s >= 0, "socket(AF_PACKET, SOCK_DGRAM, ETH_P_IP)");
    int v = 0;
    socklen_t len = sizeof v;
    check(getsockopt(s, SOL_SOCKET, SO_TYPE, &v, &len) == 0 && v == SOCK_DGRAM, "SO_TYPE");
    check(getsockopt(s, SOL_SOCKET, SO_DOMAIN, &v, &len) == 0 && v == AF_PACKET, "SO_DOMAIN");
    struct sockaddr_ll a = link_to(eth, ETH_P_IP, "\0\0\0\0\0\0"), from;
    fails(bind(s, SA(a), 12), EINVAL, "bind with a short address");
    a.sll_family = AF_INET;
    fails(bind(s, SA(a), sizeof a), EINVAL, "bind with another family");
    a = link_to(4321, ETH_P_IP, "\0\0\0\0\0\0");
    fails(bind(s, SA(a), sizeof a), ENODEV, "bind to an interface that isn't there");
    len = sizeof from;
    check(getsockname(s, SA(from), &len) == 0 && len == 12 && from.sll_family == AF_PACKET && from.sll_ifindex == 0 && from.sll_protocol == htons(ETH_P_IP),
          "getsockname, unbound");
    a = link_to(eth, ETH_P_IP, "\0\0\0\0\0\0");
    check(bind(s, SA(a), sizeof a) == 0, "bind to eth0");
    len = sizeof from;
    struct ifreq r = req("eth0");
    ioctl(ctl, SIOCGIFHWADDR, &r);
    check(getsockname(s, SA(from), &len) == 0 && len == 18 && from.sll_ifindex == eth && from.sll_hatype == ARPHRD_ETHER && from.sll_halen == 6 &&
              memcmp(from.sll_addr, r.ifr_hwaddr.sa_data, 6) == 0,
          "getsockname: eth0 and its address");
    len = sizeof from;
    fails(getpeername(s, SA(from), &len), EOPNOTSUPP, "getpeername");
    fails(connect(s, SA(a), sizeof a), EOPNOTSUPP, "connect");
    fails(listen(s, 1), EOPNOTSUPP, "listen");
    fails(shutdown(s, SHUT_RD), EOPNOTSUPP, "shutdown");
    drain(s);
    fails(recv(s, b, sizeof b, MSG_DONTWAIT), EAGAIN, "recv, nothing there");
    // Nothing for the loopback comes to a socket on eth0; to one on lo it does.
    int l = socket(AF_PACKET, SOCK_DGRAM, htons(ETH_P_IP)), raw = socket(AF_PACKET, SOCK_RAW, htons(ETH_P_ALL));
    a = link_to(lo, ETH_P_IP, "\0\0\0\0\0\0");
    bind(l, SA(a), sizeof a);
    a = link_to(lo, ETH_P_ALL, "\0\0\0\0\0\0");
    bind(raw, SA(a), sizeof a);
    int u = socket(AF_INET, SOCK_DGRAM, 0), w = socket(AF_INET, SOCK_DGRAM, 0);
    struct sockaddr_in me = at("127.0.0.1", 7001);
    bind(w, SA(me), sizeof me);
    drain(l);
    drain(raw);
    sendto(u, "tapped", 6, 0, SA(me), sizeof me);
    check(waiting(l, 1000) == POLLIN && waiting(s, 50) == 0, "a datagram on lo: a socket there sees it, one on eth0 doesn't");
    len = sizeof from;
    memset(&from, 0x55, sizeof from);
    ssize_t n = recvfrom(l, b, sizeof b, 0, SA(from), &len);
    check(n == 34 && b[0] == 0x45 && memcmp(b + 28, "tapped", 6) == 0, "...from its IP header on");
    check(len == 20 && from.sll_protocol == htons(ETH_P_IP) && from.sll_ifindex == lo && from.sll_hatype == ARPHRD_LOOPBACK && from.sll_pkttype == PACKET_HOST &&
              from.sll_halen == 6,
          "...with where it came from");
    check(waiting(l, 50) == 0, "...once");
    len = sizeof from;
    n = recvfrom(raw, b, sizeof b, 0, SA(from), &len);
    check(n == 48 && b[12] == 8 && b[13] == 0 && b[14] == 0x45 && from.sll_pkttype == PACKET_OUTGOING, "SOCK_RAW, ETH_P_ALL: going out, Ethernet header and all");
    n = recvfrom(raw, b, sizeof b, 0, SA(from), &len);
    check(n == 48 && from.sll_pkttype == PACKET_HOST, "...and coming in");
    drain(raw);
    sendto(u, "again", 5, 0, SA(me), sizeof me);
    waiting(l, 1000);
    struct iovec v1 = {b, 10};
    struct msghdr m = {.msg_name = &from, .msg_namelen = sizeof from, .msg_iov = &v1, .msg_iovlen = 1};
    check(recvmsg(l, &m, MSG_PEEK) == 10 && (m.msg_flags & MSG_TRUNC) && m.msg_namelen == 20, "a short buffer: MSG_TRUNC");
    check(recv(l, b, 10, MSG_TRUNC) == 33, "...asked for, the whole length");
    // Sending: a whole UDP datagram into the loopback, from elsewhere.
    close(w);
    w = socket(AF_INET, SOCK_DGRAM, 0);
    me = at("10.9.0.1", 7001);
    bind(w, SA(me), sizeof me);
    unsigned char d[32] = {0x45, 0, 0, 32, 0, 1, 0, 0, 64, 17, 0, 0, 10, 9, 0, 7, 10, 9, 0, 1, 0x1b, 0x5a, 0x1b, 0x59, 0, 12, 0, 0, 'm', 'a', 'd', 'e'};
    unsigned sum = 0;
    for (int i = 0; i < 20; i += 2) sum += d[i] << 8 | d[i + 1];
    sum = ~((sum & 0xffff) + (sum >> 16));
    d[10] = sum >> 8;
    d[11] = sum;
    a = link_to(lo, ETH_P_IP, "\0\0\0\0\0\0");
    check(sendto(l, d, 32, 0, SA(a), sizeof a) == 32 && waiting(w, 1000) == POLLIN && recv(w, b, sizeof b, 0) == 4 && memcmp(b, "made", 4) == 0,
          "sendto: a hand-made datagram arrives");
    d[12] = 127, d[14] = 0, d[15] = 1;
    sum = 0;
    d[10] = d[11] = 0;
    for (int i = 0; i < 20; i += 2) sum += d[i] << 8 | d[i + 1];
    sum = ~((sum & 0xffff) + (sum >> 16));
    d[10] = sum >> 8;
    d[11] = sum;
    sendto(l, d, 32, 0, SA(a), sizeof a);
    check(waiting(w, 60) == 0, "...one that says it's from 127.9.0.1 doesn't");
    fails(sendto(l, d, 32, 0, SA(a), 10), EINVAL, "...with a short address");
    a.sll_ifindex = 4321;
    fails(sendto(l, d, 32, 0, SA(a), sizeof a), ENXIO, "...to an interface that isn't there");
    int x = socket(AF_PACKET, SOCK_DGRAM, 0);
    fails(send(x, d, 32, 0), ENXIO, "send, unbound");
    sendto(u, "none", 4, 0, SA(me), sizeof me);
    check(waiting(x, 60) == 0, "protocol 0 receives nothing");
    a = link_to(eth, 0x88b5, "\xff\xff\xff\xff\xff\xff");
    fails(sendto(x, b, 1501, 0, SA(a), sizeof a), EMSGSIZE, "more than the MTU");
    check(sendto(x, b, 1500, 0, SA(a), sizeof a) == 1500, "...the MTU goes");
    close(x);
    int one = 1;
    fails(setsockopt(l, SOL_PACKET, 99, &one, sizeof one), ENOPROTOOPT, "an unknown option");
    // The wire: an ARP request goes out for an address nobody has.
    x = socket(AF_PACKET, SOCK_DGRAM, htons(ETH_P_ALL));
    a = link_to(eth, ETH_P_ALL, "\0\0\0\0\0\0");
    bind(x, SA(a), sizeof a);
    drain(x);
    struct sockaddr_in nobody = at("10.9.0.99", 9);
    sendto(u, "hello", 5, 0, SA(nobody), sizeof nobody);
    int seen = 0;
    while (!seen && waiting(x, 500)) {
        len = sizeof from;
        n = recvfrom(x, b, sizeof b, 0, SA(from), &len);
        seen = from.sll_protocol == htons(ETH_P_ARP) && from.sll_pkttype == PACKET_OUTGOING && n >= 28 && b[7] == 1 && memcmp(b + 14, "\x0a\x09\0\1", 4) == 0 &&
               memcmp(b + 24, "\x0a\x09\0\x63", 4) == 0;
    }
    check(seen, "ETH_P_ALL on eth0 sees the ARP request go out");
    // Down.
    int f = flags_of("eth0");
    set_flags("eth0", f & ~IFF_UP);
    check((waiting(x, 1000) & POLLERR) != 0, "the interface goes down: POLLERR");
    fails(recv(x, b, sizeof b, 0), ENETDOWN, "...recv");
    a = link_to(eth, ETH_P_IP, "\xff\xff\xff\xff\xff\xff");
    fails(sendto(x, d, 32, 0, SA(a), sizeof a), ENETDOWN, "...sendto");
    set_flags("eth0", f);
    close(x);
    close(raw);
    close(l);
    close(s);
    close(u);
    close(w);
}

// ---- SO_BINDTODEVICE ----

static void device_part(void) {
    set("eth0", SIOCSIFADDR, "10.9.0.1");
    set("eth0", SIOCSIFNETMASK, "255.255.255.0");
    int s = socket(AF_INET, SOCK_DGRAM, 0), on = 1;
    char name[IFNAMSIZ] = "x";
    socklen_t len = sizeof name;
    check(getsockopt(s, SOL_SOCKET, SO_BINDTODEVICE, name, &len) == 0 && len == 0, "SO_BINDTODEVICE: none at first");
    fails(setsockopt(s, SOL_SOCKET, SO_BINDTODEVICE, "nosuch0", 8), ENODEV, "...one that isn't there");
    check(setsockopt(s, SOL_SOCKET, SO_BINDTODEVICE, "eth0", 5) == 0, "...eth0");
    len = sizeof name;
    check(getsockopt(s, SOL_SOCKET, SO_BINDTODEVICE, name, &len) == 0 && len == 5 && same(name, "eth0"), "...read back");
    setsockopt(s, SOL_SOCKET, SO_REUSEADDR, &on, sizeof on);
    struct sockaddr_in any = at("0.0.0.0", 7010), lo = at("127.0.0.1", 7010);
    int plain = socket(AF_INET, SOCK_DGRAM, 0), l = socket(AF_INET, SOCK_DGRAM, 0), other = socket(AF_INET, SOCK_DGRAM, 0);
    check(bind(s, SA(any), sizeof any) == 0, "bind to port 7010");
    fails(bind(plain, SA(any), sizeof any), EADDRINUSE, "...not without a device too");
    setsockopt(l, SOL_SOCKET, SO_BINDTODEVICE, "lo", 3);
    check(bind(l, SA(any), sizeof any) == 0, "...on another device it's free");
    sendto(other, "in", 2, 0, SA(lo), sizeof lo);
    check(waiting(l, 1000) == POLLIN && waiting(s, 50) == 0, "a datagram on lo goes to the one on lo");
    // Bound to a device, everyone's broadcast needs no route or address.
    set("eth0", SIOCSIFADDR, "0.0.0.0");
    setsockopt(s, SOL_SOCKET, SO_BROADCAST, &on, sizeof on);
    setsockopt(other, SOL_SOCKET, SO_BROADCAST, &on, sizeof on);
    struct sockaddr_in all = at("255.255.255.255", 7011), far = at("8.8.8.8", 53);
    fails(sendto(other, "x", 1, 0, SA(all), sizeof all), ENETUNREACH, "a broadcast with no address");
    check(sendto(s, "x", 1, 0, SA(all), sizeof all) == 1, "...bound to eth0 it goes");
    check(sendto(s, "x", 1, 0, SA(far), sizeof far) == 1, "...as does anything: it's taken to be on the wire");
    check(setsockopt(s, SOL_SOCKET, SO_BINDTODEVICE, "", 0) == 0, "unbound again");
    fails(sendto(s, "x", 1, 0, SA(all), sizeof all), ENETUNREACH, "...it doesn't go");
    close(s);
    close(plain);
    close(l);
    close(other);
}

int main(int argc, char **argv) {
    static const struct { const char *name; void (*run)(void); } parts[] = {
        {"names", names_part}, {"address", address_part}, {"flags", flags_part}, {"routes", routes_part}, {"packet", packet_part}, {"device", device_part},
    };
    ctl = socket(AF_INET, SOCK_DGRAM, 0);
    char ip[20], mask[20], gateway[20] = "";
    strcpy(ip, get("eth0", SIOCGIFADDR));
    strcpy(mask, get("eth0", SIOCGIFNETMASK));
    routes();
    char *via = strstr(table, "0.0.0.0/0.0.0.0 via ");
    if (via) sscanf(via + 20, "%19s", gateway);
    for (unsigned i = 0; i < sizeof parts / sizeof parts[0]; i++) {
        int chosen = argc < 2;
        for (int a = 1; a < argc; a++) chosen |= same(argv[a], parts[i].name);
        if (chosen) parts[i].run();
    }
    set("eth0", SIOCSIFADDR, "0.0.0.0");
    if (ip[0] >= '0' && ip[0] <= '9') {
        set("eth0", SIOCSIFADDR, ip);
        set("eth0", SIOCSIFNETMASK, mask);
        if (gateway[0]) change(SIOCADDRT, "0.0.0.0", "0.0.0.0", gateway, RTF_GATEWAY, 0, NULL);
    }
    puts(failures ? "iftest: FAILED" : "iftest: OK");
    return failures != 0;
}
