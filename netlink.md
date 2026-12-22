# Networking, fifth round: netlink

`ip` works. This branch, `feat/netlink`, adds the sockets that `ip`, `getifaddrs()` and `if_nameindex()` use, and the `/proc/net` files that `netstat` reads.

```
~ # ip addr show eth0
2: eth0: <BROADCAST,MULTICAST,UP,LOWER_UP> mtu 1500 qdisc noqueue state UP qlen 1000
    link/ether 52:54:00:12:34:56 brd ff:ff:ff:ff:ff:ff
    inet 10.0.2.15/24 brd 10.0.2.255 scope global eth0
       valid_lft forever preferred_lft forever
```

It was written against Linux's own code, read as reference only (`rtnetlink.c`, `devinet.c`, `fib_frontend.c`, `fib_semantics.c`, `route.c`).

## What works now

- **`ip addr`, `ip link`, `ip route`, `ip neigh`, `ip rule`:** showing, and for the first three changing. `ip route get ADDRESS` says how a packet would go.
- **Several addresses on an interface,** up to 8. The first in a network is the primary one; deleting it takes the others in that network along, as Linux does by default.
- **Routes with more to them:** a source address, a protocol and scope, several to one network, and ones that refuse (`unreachable`, `prohibit`, `blackhole`).
- **Notices:** a program can listen for changes to interfaces, addresses, routes and neighbours, however they're made.
- **Permanent neighbours,** through netlink (BusyBox's `ip neigh` can only show them).
- **`netstat`,** from `/proc/net/tcp`, `udp`, `raw` and `unix`; and `arp`, from `/proc/net/arp`. The `tcp6`, `udp6` and `raw6` files are there and empty.

## How it was checked

`disk/nltest.c` has 127 checks in eight parts: socket, link, addr, route, neigh, notify, libc and proc. It changes eth0's settings, and puts them back.

- **On Linux:** all 127 pass, in the kind of namespace `iftest` uses, with `promote_secondaries` off (the kernel's default, which some distributions change).
- **On Velora:** all 127 pass, 36 runs out of 36.
- **BusyBox's `ip`:** 36 commands gave the same output and exit code on Velora and Linux, but for the hardware address, the flags of the kind of card, and `ip rule add`, which Velora refuses.
- **With a real Linux peer** on a tap device: three addresses on eth0, in two networks, each answered pings and ARP, one a TCP connection. A deleted one stopped answering.
- **Without a card:** `ip` shows `lo`, and nothing crashes.
- **Everything else:** `cargo test` and all the other test programs pass.

## Found on the way

A closed UDP socket could keep its port for a moment, so binding the port again failed with EADDRINUSE. The network thread holds every socket while it looks through them, and if it was interrupted there a closed one still counted. It was there before this branch: 34 of 6,000 binds of a freed port failed in a loop made to provoke it. A socket is now off the list as soon as its last descriptor closes, and none of 12,000 fail.

## How it works

- **`src/net/netlink.rs`:** reads the requests and writes the answers. A request is answered while it's being sent, so the whole answer is queued when `send` returns. A list is queued in pieces of at most 3.5 KB.
- **`src/net/iface.rs`:** still has the settings; it now keeps a list of addresses, and tells netlink of each change. The local table isn't stored: it's worked out from the addresses.
- Netlink sockets are another kind of the sockets in `inet.rs`, as packet sockets are.

## Where it differs from Linux

- Only NETLINK_ROUTE. Other netlink protocols are EPROTONOSUPPORT.
- These are refused with EOPNOTSUPP: making, deleting and renaming interfaces, changing the hardware address or queue length, addresses with a far end or a lifetime, routing tables other than main, several gateways to one route, route metrics such as `mtu`, and changing the rules.
- A change to a neighbour is only told to listeners if a program made it, not when ARP learns one.
- `NETLINK_PKTINFO` isn't there, and `NETLINK_EXT_ACK` is accepted but errors come without a text.
- In `/proc/net`, the inode numbers are 0, so `netstat -p` can't name programs.
- On the loopback, a connection may reach the listener a moment after `connect` returns; on Linux it's there already. A non-blocking `accept` straight after `connect` can so give EAGAIN. That's TCP's, and not new.
