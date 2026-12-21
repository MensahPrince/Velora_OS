# Networking, second round: UDP and DNS

Velora could ping an address but not a name. This branch, `feat/udp`, adds UDP sockets, and with them DNS: programs look names up through QEMU's resolver.

```
~ # ping -c 1 google.com
PING google.com (172.217.16.238): 56 data bytes
64 bytes from 172.217.16.238: seq=0 ttl=255 time=204.547 ms
```

`nslookup` works too, and so does musl's `getaddrinfo`. As before, it was written against Linux's own code, read as reference only (`net/ipv4/udp.c`, `datagram.c`, `af_inet.c`, `icmp.c`, `net/core/datagram.c`, `net/core/sock.c`).

## A kernel panic found on the way

`bind` or `connect` with a named Unix address, on a descriptor that isn't a socket or isn't open, could panic the kernel. The name was read onto the heap first, and then freed on the EBADF return while the program's page table was in use, which doesn't map the heap. Any program could do it, by accident too: `udptest` did, on the old kernel, when its `socket` call failed and it went on with -1.

Both now look the descriptor up first, which is also Linux's order. `sockettest create` checks it: it panics the old kernel and passes on the fixed one.

## How it was checked

`disk/udptest.c` has 179 checks in seven parts: ports, data, connect, errors, options, cork and route. Two more run only when named: hosts (`/etc/hosts`) and wire (DNS through 10.0.2.3).

- **On Linux:** all 179 pass, in the same kind of network namespace as `nettest` (the command is at the top of `udptest.c`).
- **On the old kernel:** there are no UDP sockets, so nearly every check fails, until it panics as above.
- **On the fixed kernel:** all 179 pass, and hosts and wire pass.
- **On the wire:** QEMU captured what the card sent, and a script that isn't part of Velora checked each UDP datagram's IP checksum, UDP checksum and length. All 18 were right.
- **From outside:** `nslookup example.com 10.0.2.2`, where nothing listens, says "Connection refused": QEMU's ICMP port unreachable reaches the socket.
- **Without a card:** `ping example.com` says "bad address" after 5 seconds (musl's timeout), and UDP over the loopback works.
- **Everything else:** `cargo test` and all the other test programs pass. `elftest` needs QEMU to have more than its default 128 MiB (`-m 256`): it runs a program with 200 MiB of BSS, which Velora refuses with ENOMEM if that's more than all of memory.

One mistake of mine that the test caught: `read` of 0 bytes waited for a datagram. It's 0 at once on Linux, though a `recv` of 0 bytes does wait.

## How it works

UDP is a third kind of socket in `src/net/inet.rs`, beside raw and ping sockets.

- **Ports:** port 0 picks a random free port from 32768 to 60999. Two sockets clash on a port if their addresses are the same or either is 0.0.0.0, unless both have SO_REUSEADDR or both have SO_REUSEPORT. A socket that sends or connects without a port gets one.
- **Who gets a datagram:** a socket bound to the exact address comes before one on 0.0.0.0, then a connected one, then the latest bound. Sockets with SO_REUSEPORT share by a hash of the two ends. A broadcast goes to every socket that matches.
- **Connecting** fixes the peer and the source address, and only the peer's datagrams get in. AF_UNSPEC disconnects, and forgets the address and port unless `bind` gave them.
- **Errors:** an ICMP error is matched to the socket by the datagram it quotes. A connected socket gets the hard ones (port unreachable is ECONNREFUSED) from its next send, receive or SO_ERROR, and `poll` says POLLERR. With IP_RECVERR it gets all of them.
- **MSG_MORE and UDP_CORK** build one datagram from several sends.
- **SO_RCVTIMEO** works, for all IPv4 sockets. It was accepted and ignored before.
- **The files:** `build.rs` puts `/etc/resolv.conf` (`nameserver 10.0.2.3`) and `/etc/hosts` (`localhost` and `velora`) on the disk.

These changed for raw and ping sockets too, to match Linux:

- A send reports a pending error, and is EPIPE after `shutdown(SHUT_WR)`.
- After `shutdown(SHUT_RD)` a receive that doesn't wait is EAGAIN, not 0.
- `getpeername` gives the port connected to, and is ENOTCONN if that's 0.
- Disconnecting forgets the address `connect` chose.
- Velora hears its own broadcasts.
- IP_MTU_DISCOVER and the multicast options start at Linux's defaults and take effect.

## Where it differs from Linux

- Still no fragmentation: more than 1472 bytes of data over the card is EMSGSIZE (65507 over the loopback).
- IP_RECVERR reports the error but keeps no error queue: MSG_ERRQUEUE is always EAGAIN.
- No control messages (IP_PKTINFO, IP_RECVTTL, timestamps), no joining multicast groups, no UDP_SEGMENT or UDP_GRO.
- SO_SNDTIMEO is kept and read back, but sends never wait. SO_RCVTIMEO is still ignored on Unix-domain sockets.
- A program that follows a truncated DNS answer by asking again over TCP can't yet.
- The resolver's address is fixed, until there's DHCP.
