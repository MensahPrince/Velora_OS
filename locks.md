# Record locks, and room for 256 threads

Two limits that tmux and ssh ran into. This is branch `feat/threads-locks`.

## Record locks

A program can lock part of a file with `fcntl`, so that others asking for the same bytes wait or are told no. Databases use this, and some mail programs. Until now Velora said yes to everybody, which is worse than not having locks: two programs could both believe they had the file to themselves.

They now work as on Linux (`src/locks.rs`, which `flock` moved into as well):

- **Any range of bytes,** shared or exclusive, to a given length or to the end however far the file grows. Locking or unlocking part of a range splits it, and neighbouring ones join up.
- **`F_SETLK`** takes a lock or says no at once, **`F_SETLKW`** waits for it, and **`F_GETLK`** says who's in the way.
- **They belong to the process.** `fork` doesn't copy them, `execve` keeps them, and closing *any* descriptor of the file gives them all up. That last one surprises people, but it's the rule.
- **Deadlocks:** if waiting would mean two processes (or several, in a ring) wait for each other for good, the last one gets EDEADLK instead.
- **The newer kind** (`F_OFD_SETLK` and so on), which belongs to the open file, as `flock`'s does, but locks a range.

## 256 threads

The whole system could run 32 threads, its own included, which a few tmux panes with programs in them used up. It's now 256, and 247 processes fit beside the shell. 256 is as far as Velora's process numbers go: 8 of their bits say which place in the table a process has.

- **The table of threads** has its own memory, set aside at boot. In the kernel's image it would have reached the address where programs are loaded.
- **The kernel's heap grows.** It had 16 MiB, and 256 kernel stacks would fill that alone. It still starts there, and takes more as it's needed, up to 128 MiB. It doesn't give any back, but uses it again.
- **Only the part of the table in use is looked at,** so a system with few threads isn't slower for having room for many.
- **256 ptys** instead of 64, or tmux would have stopped at 64 windows.

## Tests

- **`locktest`** (new): all passing on Linux and Velora.
- **`proctest many`** and **`proctest full`** (new): 150 processes at once, 150 threads at once, and then as many processes as fit, five times over, with as much room each time. Also run with 64 MB and 128 MB of memory (`cargo run` has 128) and with 1 GB.
- **tmux** with 80 windows.
- **Everything else:** all the other test programs and `cargo test` pass, and `e2fsck` found the disk sound.

## Where it falls short

- **When every place is taken,** nothing new can start, not even as root, until something ends. The shell says "can't fork", and a script stops there.
- **No limit per user:** one user's program can take every place.
- **`/proc/locks`** doesn't exist.
