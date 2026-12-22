# Networking, sixth round: HTTPS

`curl` works, with certificates checked. This branch, `feat/https`, builds it, and gives the kernel a real `vfork`.

```
~ # curl -sS https://example.com/ | head -c 40
~ # curl -sSLO https://curl.se/download/curl-8.24.0.tar.xz
~ # curl https://expired.badssl.com/
curl: (60) mbedTLS: The certificate validity has expired
```

## Getting it

`scripts/build-curl.sh` builds curl 8.24.0 with mbedTLS 4.1.2, static, with `musl-gcc`, and fetches Mozilla's certificates (the bundle of 2026-12-03). All three downloads are checked against their published SHA-256 sums. It puts them at `disk/curl` and `disk/cacert.pem`, which aren't in git. `build.rs` then copies them onto the disk as `/bin/curl` and `/etc/ssl/certs/ca-certificates.crt`. Without them the disk is built as before, with no `curl`.

- mbedTLS rather than BearSSL: it's still maintained, has TLS 1.3, and curl still supports it.
- The certificates are as old as the bundle. For newer ones, change the date and the sum in the script.

## How it was checked

The same `curl` ran the same requests on Linux and on Velora, with the same results (but for the size of GitHub's front page, which changes):

- **Sites:** example.com, Cloudflare, Google, and GitHub through a redirect; with TLS 1.3 only and with TLS 1.2 at most; RSA and elliptic-curve certificates.
- **Refused, as they should be:** badssl.com's expired, wrong-host, self-signed and untrusted-root certificates. With `-k` the self-signed one loads.
- **Whole downloads:** a 6.5 MB and a 3 MB archive, and four files at once (`curl -Z`), all with the right SHA-256 sum.
- **Sending:** a 200 KB upload and a form.
- **Again and again:** 25 connections in a row, all good. A host that isn't there times out as told.
- **Everything else:** `cargo test` and all the other test programs pass, and Neovim still runs commands.

It isn't fast: 6.5 MB took 4.6 seconds on Velora, in QEMU without KVM, and 1.2 on the Linux host.

## Found on the way: vfork

curl needed nothing from the kernel. BusyBox's `wget https://...` always failed with "Connection reset by peer", though, and works on Linux.

`vfork` was a plain `fork`: the child got a copy of the memory, and the parent didn't wait. BusyBox tries `openssl` first, in a `vfork` child, which sets a variable if there's no such program. The parent never saw it, and took the connection for one that `openssl` was handling.

Now the child of `vfork`, or of `clone` with CLONE_VM, runs in the parent's own memory, and with CLONE_VFORK the parent waits until the child calls `execve` or ends. `posix_spawn` uses this too. `proctest` has 17 new checks for it (`/proctest vfork`), which pass on Linux as well; the old kernel fails them. Memory in use stays the same over 2,000 of them.

- **Memory:** the two use one page table, as threads do. Whoever leaves it last frees it. The heap's end and the `mmap` bookkeeping follow the page table, not just the process.
- **Waiting:** only a signal that ends the parent cuts the wait short. The handlers of others run after.

## Where it falls short

- **BusyBox's `wget` doesn't check certificates,** and says so. Use `curl` for anything that matters.
- `curl` has no HTTP/2 and no IPv6, as they need another library and the kernel's IPv6. (Compression came with `git.md`'s zlib.)
- `clone` with CLONE_VM but not CLONE_THREAD still copies the descriptors, directory and signal handlers, even with CLONE_FILES, CLONE_FS or CLONE_SIGHAND.
