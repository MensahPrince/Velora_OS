# Networking, third round: TCP

Velora can now open and accept TCP connections. This branch, `feat/tcp`, adds our own TCP (not the `smoltcp` crate), and BusyBox's `wget`, `nc` and `httpd` work with it.

```
~ # wget -O /tmp.htm http://example.com/
Connecting to example.com (104.20.23.154:80)
'/tmp.htm' saved
```

It was written against RFC 9293 and Linux's own code, read as reference only (`net/ipv4/tcp.c`, `tcp_input.c`, `tcp_output.c`, `tcp_timer.c`, `af_inet.c`).

## How it was checked

`disk/tcptest.c` has 185 checks in eight parts: listen, connect, data, bulk, close, options, poll and route. `tcptest wire` fetches a page from example.com, and runs only when named.

- **On Linux:** all 185 pass, in the same kind of network namespace as `nettest`.
- **On the old kernel:** there are no TCP sockets; nearly every check fails.
- **On Velora:** all 185 pass, and wire passes.
- **Against a real Linux:** Velora on a tap device, with Linux's TCP at the other end. `tcptest serve` and `tcptest fetch` moved 5 MB each way, with each end as client, and every byte was compared. No segment had a bad checksum, and Linux retransmitted nothing.
- **With losses:** the same with 1 MB, 5% of packets dropped in each direction, a 10 ms delay and some reordering. Everything arrived intact. Most transfers took 1 to 5 seconds and the slowest 16; Linux to Linux over the same kind of link, without SACK, took from under 1 to 27.
- **BusyBox:** 3 MB from `httpd` with `wget`, over 127.0.0.1 and 10.0.2.15, is the same file. A line through `nc` arrives.
- **DNS over TCP:** QEMU's resolver answers a query.
- **Without a card:** TCP over the loopback works.
- **Everything else:** `cargo test` and all the other test programs pass.

## Found on the way

- **Full connections could panic the kernel.** About a hundred connections whose readers don't read filled the 16 MiB heap. All TCP buffers now share a budget: past 2 MiB each connection may hold 16 KiB, past 4 MiB 2 KiB, and past 6 MiB incoming data is dropped, to be sent again. 200 full connections hold about 4.5 MB, and nothing is lost. `tcptest bulk` checks 150.
- **The loopback queue had no limit.** It now drops packets past 2 MiB, as Linux does when its backlog is full. This is for UDP and ping too.
- **Four faults found by rereading the code,** which no test here provokes: closing a socket while both ends were opening at once could panic; a late "fragmentation needed" could start a retransmission that never ended; data on a crossing SYN was a byte off; and two confused ends could have acknowledged each other for ever.

`sendfile` was also wrong when the output took only part of what was read: the rest was skipped. The file's offset now goes back to where the output stopped.

## How it works

`src/net/tcp.rs` has the protocol. A TCP socket is an `inet.rs` socket with a control block (`Tcb`); addresses, ports and common options are shared with UDP.

- **Who does what:** the "net" kernel thread handles incoming segments and, every 50 ms, timers. Programs send from their own system calls.
- **Closing:** a connection goes on after its last descriptor is closed, until what's left is sent and the FINs are exchanged. TIME_WAIT lasts 60 seconds, for at most 1024 connections. Closing with data unread, or with SO_LINGER of 0, sends a reset.
- **Listening:** the backlog counts connections being opened and those waiting for `accept`. When it's full a SYN is dropped, and the peer tries again.
- **Sending:** window scaling, Nagle's algorithm, TCP_NODELAY, TCP_CORK and MSG_MORE, retransmission timed by the measured round trip (RFC 6298), fast retransmit with NewReno, slow start and congestion avoidance, and zero window probes.
- **Receiving:** segments that arrive early are kept, and acknowledgements are delayed by 40 ms or two segments.
- **Resets** are believed only with exactly the next sequence number (RFC 5961).
- **Options:** keepalive, TCP_MAXSEG, TCP_USER_TIMEOUT, TCP_SYNCNT, SO_RCVLOWAT, timeouts in both directions, TCP_INFO, and SIOCOUTQ.

## Where it differs from Linux

- No SACK, timestamps, ECN, fast open or SYN cookies. With several losses in one window it recovers more slowly than Linux.
- No urgent data: MSG_OOB sends an ordinary byte, and receiving it is EINVAL.
- Buffers are 128 KiB each way and don't grow, which limits speed over long, fast paths.
- The timers run every 50 ms, so a delayed acknowledgement can take up to 90 ms.
- SO_LINGER with a time doesn't make `close` wait. TCP_DEFER_ACCEPT is kept and read back, and changes nothing.
- The only congestion control is "reno" (Linux's default is cubic).
- SO_BINDTODEVICE works (see `dhcp.md`), but two connections that differ only in it can't share their ports and addresses.
- There's no `/proc/net/tcp`, so no `netstat`.
