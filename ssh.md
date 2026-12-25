# ssh: logging in to other machines, and to Velora

OpenSSH 10.6p2 runs on Velora, both the client and the server. This is branch `feat/ssh`.

## Trying it

`scripts/build-ssh.sh` builds it (after `scripts/build-curl.sh`, whose zlib it uses).

**Out of Velora:**

```
~ # ssh-keygen -t ed25519
~ # ssh me@10.0.2.2
~ # git clone git@github.com:me/project.git
```

10.0.2.2 is the PC that QEMU runs on. For GitHub, the new `/root/.ssh/id_ed25519.pub` has to be added to the account first.

**Into Velora:** the server isn't started at boot. In Velora, give `velora` a password and start it:

```
~ # passwd velora
~ # sshd
```

Then, on the PC (`cargo run` forwards its port 2222 to Velora, for programs on the PC only):

```
$ ssh -p 2222 velora@localhost
```

Root can log in too, but only with a key (in `/root/.ssh/authorized_keys`), not a password.

## What's there

- `ssh`, `scp`, `sftp`, `ssh-keygen`, `ssh-agent`, `ssh-add`, `ssh-keyscan` and `sshd`, with port forwarding and compression.
- `git` over ssh, both ways: Velora can clone from others, and others from Velora.
- `/bin/sshd` is a small script that makes Velora's own key the first time, then starts the server.

## What's new in the kernel

- **`chroot`.** The part of the server that talks to a stranger before they've logged in runs as the user `sshd`, in the empty directory `/var/empty`.
- **`close_range`.**
- **PR_SET_DUMPABLE.** A process that has changed user, or asked for it, can't have its `/proc/<pid>/fd` looked into by others of its user.

Root and `velora` now have `*` for a password in `/etc/shadow`, where they had `!`. No password fits either, but `!` also means the account is locked, and then sshd refuses keys too.

## How it was checked

- **`usertest root`** (new part): `chroot`, `close_range` and the rest, passing on Linux and Velora.
- **From the PC into Velora:** commands and their exit statuses, 3 MB each way unchanged, `scp`, `sftp`, passwords and keys, a changed window size, Ctrl+C, Ctrl+Z and Neovim. A wrong key, a wrong password, root's right password and the user `nobody` were all refused.
- **From Velora to the PC:** commands, `scp`, `sftp`, and `git clone` and `push`.
- **From Velora to itself:** the agent, a forwarded port, compression, and `git`. After 55 logins the free memory was as before, and no process was left over.
- **Everything else:** all the other test programs and `cargo test` pass, and `e2fsck` found the disk sound.

GitHub itself wasn't tried: that needs a key on somebody's account.

## Where it falls short

- **Ed25519 keys only.** It's built without OpenSSL, so RSA and ECDSA keys don't work, nor do servers that have nothing newer.
- **No seccomp,** so the server's unprivileged part is held in only by its user and its empty root.
- **Building the disk again makes a new `fs.img`,** with a new key for Velora the next time `sshd` starts. The PC's `ssh` then warns that the key has changed; `ssh-keygen -R '[localhost]:2222'` on the PC forgets the old one.
- **Two wrong passwords** and the server turns that address away for about 20 seconds. That's OpenSSH's own protection, and through QEMU every login comes from the same address.
- **No log** unless asked for: `sshd -E /tmp/sshd.log`.
- **`chroot` remembers a path,** not a directory: if the new root is renamed while in use, the process loses it.
- **Only one `cargo run` at a time,** since the second can't have port 2222.
