# Unix-domain sockets

Neovim's server and plugin channels, libuv's child-process pipes and many daemons talk over Unix-domain sockets. Velora had none, so `socket()` was ENOSYS. This branch, `feat/sockets`, adds AF_UNIX sockets, written against Linux's `net/unix/af_unix.c`, `net/socket.c` and `net/core/scm.c` (read as reference only). There's no network yet, so every other family is EAFNOSUPPORT.

New syscalls: `socket` (41), `connect` (42), `accept` (43), `sendto` (44), `recvfrom` (45), `sendmsg` (46), `recvmsg` (47), `shutdown` (48), `bind` (49), `listen` (50), `getsockname` (51), `getpeername` (52), `socketpair` (53), `setsockopt` (54), `getsockopt` (55) and `accept4` (288). `read`, `write`, `readv`, `writev`, `poll`, `select`, `epoll`, `fstat` and FIONREAD work on sockets too.

## How it was checked

`disk/sockettest.c` has 156 checks in seven parts: create, pair, stream, dgram, seqpacket, rights and block. `sockettest NAME` runs one part.

- **On Linux:** all 156 pass, four runs, one of them pinned to one CPU. The first run there showed three expectations of mine were wrong, and the kernel follows what Linux did:
  - Closing a socket with unread data resets its peer (ECONNRESET).
  - `shutdown` on an unconnected socket succeeds.
  - A 24-byte control buffer holds two descriptors, not one.
- **On the old kernel:** 153 fail, since every call is ENOSYS.
- **On the fixed kernel:** all 156 pass, three full runs plus one run of each part. `cargo test` passes. So do all 20 other test programs, elftest, epolltest, proctest and ttytest among them.

## How it works

A socket is a new kind of open file (`file::Object::Socket`) holding a `socket::Core`: its receive queue, its name, its connection state, its shutdown bits, a pending error, and its buffer accounting.

- **Kinds:** SOCK_STREAM, SOCK_DGRAM (and SOCK_RAW, which Linux turns into DGRAM) and SOCK_SEQPACKET.
- **Names:** a path bind makes a file there (EADDRINUSE if one exists). FAT can't mark a file as a socket, so a table of bound names says which files are sockets' (`stat` shows S_IFSOCK), keyed by the file's canonical name. `unlink` forgets the path. Abstract names (a leading NUL) live only in the table, one namespace per kind. A bind with just the family picks a five-hex-digit abstract name, as Linux's autobind.
- **Connecting:** as on Linux, `connect` completes at once. The server's end is made then and waits in the listener's queue, so the client can write before `accept`. `listen(n)` takes n+1 waiting connections. A closed listener resets the clients still waiting.
- **Flow control:** what a socket has sent and the other end hasn't read counts against its SO_SNDBUF (208 KiB). A stream goes out in pieces of at most sndbuf/2 − 64 bytes. A datagram receiver holds at most 11 messages from sockets not connected to it.
- **Closing:** the peer sees both directions shut, plus ECONNRESET if this end left data unread or was never accepted. SIGPIPE comes with EPIPE unless MSG_NOSIGNAL is set.
- **Control messages:** SCM_RIGHTS passes up to 253 descriptors; what doesn't fit the receiver's buffer is closed and MSG_CTRUNC set. MSG_CMSG_CLOEXEC works. SCM_CREDENTIALS is delivered with SO_PASSCRED. SO_PEERCRED gives the peer's credentials.
- **Poll:** Linux's `unix_poll` and `unix_dgram_poll` rules, with POLLRDHUP and EPOLLRDHUP added to `poll` and epoll.
- **Locks and memory:** sockets are only touched under the kernel's page table, and user memory through stack buffers. No thread holds two sockets' locks at once.

## Where it differs from Linux

- There's no garbage collector for sockets that only reach themselves in flight (a socket sent over itself and then closed stays allocated).
- Buffer accounting counts payload bytes, without Linux's per-buffer overhead.
- SO_RCVTIMEO, SO_SNDTIMEO and SO_LINGER are accepted and read back as zero. Several other options are only stored.
- ~~Credentials are always uid and gid 0, since Velora has no users.~~ They're the real ones since `users.md`.

## Still missing for Neovim

Still to do: `signalfd`/`timerfd` if libuv's build wants them, `sched_getaffinity`, `inotify`, more than 32 descriptors a process, a static musl build of Neovim, and room for it on the disk image.
