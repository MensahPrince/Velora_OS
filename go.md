# Go and Rust programs

Can Velora run programs written in Go and Rust, and Go itself? This is branch `feat/go`: trying it, and fixing what was wrong.

| What | Before | Now |
|---|---|---|
| A small Go program (goroutines, garbage collection, running a command, HTTPS) | crashed at random | works |
| Six Go programs that work the garbage collector, 8 runs each | mostly crashed; reading many files, 0 of 6 | 48 of 48 |
| `go build` on Velora, of a program with HTTPS in it | a crash or a false "deadlock" | 65 seconds the first time, about 2 after a change |
| A Rust program (threads, files, commands, names, panics) | not tried | works |

## What was wrong

- **`madvise` said yes and did nothing.** With MADV_DONTNEED a program gives memory back, and Linux promises it reads as zeros afterwards. Go's allocator hands it out again as new memory without clearing it, so its objects had old data in them. Now the memory really is given back (`memory::discard_user_pages`). Advice that promises something else Velora doesn't do, such as MADV_WIPEONFORK, is refused, so programs do without.
- **`mmap` took memory for every page at once,** touched or not. Private anonymous memory now gets a page when it's first touched, as a program's BSS already did. One mapping larger than all the memory there is, is still ENOMEM.
- **`fallocate` was missing.** Go's linker takes EOPNOTSUPP for an answer, which is what Linux's own ext2 gives, but not ENOSYS.

## Putting Go on Velora

Go's own download for Linux works as it is, being statically linked. It needs a bigger disk than the usual 256 MB (it was tried on 1.5 GB) and was given 1.5 GB of memory. There's no C compiler, so cgo is off:

```
~ # tar xzf go1.26.5.linux-amd64.tar.gz -C /usr/local
~ # export PATH=$PATH:/usr/local/go/bin HOME=/root CGO_ENABLED=0
~ # go build hello.go
```

Rust programs built elsewhere for `x86_64-unknown-linux-musl` run. Rust's compiler on Velora itself hasn't been tried: it's a much bigger download, and it needs a linker.

## Tests

- **`vmtest madvise`** (22 checks) and **`fstest fallocate`** (6), both new, pass on Linux and Velora. On the kernel before, `vmtest madvise` failed.
- **Everything else:** all the test programs and `cargo test` pass, and `e2fsck` found the disks sound.

`vmtest munmap` sometimes fails on the Linux it's compared with: it measures the whole system's free memory, which other programs change too.

## Where it falls short

- **A file's private page isn't restored** by MADV_DONTNEED: if the program wrote to it, it keeps what was written, where on Linux it's the file's again. Nothing says which file a page came from.
- **Memory the disk cache holds isn't given to programs that run out.** Installing Bastion's plugins with 512 MB still fails for a few of them.
- **`waitid`, `pidfd_open` and `copy_file_range`** aren't there. Go tries them and does without.
