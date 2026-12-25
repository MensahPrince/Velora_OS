# Bastion, a whole Neovim setup

Bastion is a NvChad setup with 38 plugins, a file tree, a terminal, a git panel with a commit graph, and completion. Running it on Velora is a good test of `git`, pipes, terminals and Neovim together. This is branch `feat/bastion`: what Velora lacked for it.

## Setting it up

The virtual machine needs **1 GB of memory** for this: the plugins are downloaded all at once. With 512 MB two of them ran out of it, and with 256 MB they didn't finish in 110 seconds. The usual 256 MB disk has room.

```
~ # git clone git@github.com:YOU/nvim-config.git ~/.config/nvim
~ # cd ~/.config/nvim
~ # nvim --headless "+Lazy! restore" +qa
~ # git checkout lazy-lock.json
~ # nvim --headless "+Lazy! restore" +qa
~ # nvim
```

A private repository needs a key GitHub knows (`ssh-keygen`, see `ssh.md`). The second round is for the plugins that NvChad brings: the first installs their newest versions rather than the pinned ones, on any system. All of it took about 45 seconds.

Velora has no C compiler, `make`, `bash` or Node, and its programs use musl. So a setup has to do without what needs those: here, building tree-sitter parsers, avante, the language servers Mason installs, and blink.cmp's downloaded matcher (it has one in Lua too).

## What was wrong

- **`tar xzf` failed almost every time** (38 of 40). `sendfile` from an empty pipe said it had copied one byte, so `tar` lost its place. Now it refuses pipes, sockets and the like, as Linux does, and programs read them instead.
- **The kernel's memory allocator was slow.** It looked through one list of every free piece each time, and with many programs and files that was about 60% of all the work. Blocks up to 4 KiB now have a list for each size (`src/allocator.rs`). Installing the plugins went from 101 seconds to about 45 (whole run, start to power off: 107 to 51).
- **`git submodule` was missing,** and `git clone --recurse-submodules` needs it. `scripts/build-git.sh` builds it now.
- **`/proc/self/exe` was missing:** how a program finds out where it is. `/proc/PID/cwd` came with it.
- **Neovim is at `/usr/local/bin/nvim` now,** beside its other files, with a link in `/bin`. Plugin managers look for its parsers from there.

## Tests

- **`fstest sendfile`** (15 checks) and **`proctest exe`** (10), both new, pass on Linux and Velora, and unpacking the same archive 40 times now works every time.
- **Bastion:** installed from nothing with 1 GB of memory; then the start screen, finding a file, the workspace, highlighting, completion, autosave and the git panel, looked at in screenshots.
- **Everything else:** all 31 test programs and `cargo test` pass, and `e2fsck` found the disks sound.

**Not tried:** cloning the private repository itself from GitHub on Velora (a copy was used), and pushing from the git panel.

## Where it falls short

- ~~**No inotify,** so the file tree and git panel have to be refreshed by hand.~~ Velora has it now (`inotify.md`), and the file tree refreshes by itself.
- **No language servers or formatters,** and highlighting only for the languages Neovim comes with: C, Lua, Markdown, Vim and a few more.
- **Icons are squares:** the console's font has none.
- **`mremap` and `statx` are missing.** musl does without, by copying and by `fstatat`.
- **Memory for small blocks** stays set aside for them, so the kernel's heap doesn't shrink after a busy time.
