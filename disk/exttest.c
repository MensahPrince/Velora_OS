// exttest: what the ext2 filesystem brings (ext2.md): permissions and the
// umask, owners, symbolic and hard links, device files, FIFOs, times to the
// nanosecond, files still open after they're deleted, and sparse files.
// Works in the directory it's run in, as root. Prints one line per check
// and "exttest: OK" if every one passed.
#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/statfs.h>
#include <sys/syscall.h>
#include <sys/sysmacros.h>
#include <sys/time.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static int failures;
static struct stat st;
#define CHECK(ok, what) check((errno = 0, ok), what)
#define FAILS(call, error, what) CHECK((call) == -1 && errno == (error), what)
static void check(int ok, const char *what) {
    printf("exttest: %-62s %s", what, ok ? "ok\n" : "FAILED");
    if (!ok) printf(" (%s)\n", strerror(errno)), failures++;
    fflush(stdout);
}
static mode_t mode(const char *path) { return lstat(path, &st) ? 0 : st.st_mode; }
static int links(const char *path) { return lstat(path, &st) ? -1 : (int)st.st_nlink; }
static ino_t ino(const char *path) { return lstat(path, &st) ? 0 : st.st_ino; }
static int put(const char *path, const char *text) {
    int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    return fd < 0 || write(fd, text, strlen(text)) < 0 || close(fd) ? -1 : 0;
}
static int holds(const char *path, const char *text) {
    char buf[256] = {0};
    int fd = open(path, O_RDONLY);
    if (fd < 0) return 0;
    ssize_t n = read(fd, buf, sizeof buf - 1);
    close(fd);
    return n == (ssize_t)strlen(text) && strcmp(buf, text) == 0;
}
static int points(const char *path, const char *target) {
    char buf[1024];
    ssize_t n = readlink(path, buf, sizeof buf);
    return n == (ssize_t)strlen(target) && memcmp(buf, target, n) == 0;
}
static int run(const char *path) {
    pid_t child = fork();
    int status;
    if (child == 0) { execl(path, path, (char *)NULL); _exit(errno); }
    waitpid(child, &status, 0);
    return WIFEXITED(status) ? WEXITSTATUS(status) : -1;
}
static int type_of(const char *name) { // as the directory says
    DIR *d = opendir(".");
    struct dirent *e;
    int type = -1;
    while ((e = readdir(d))) if (!strcmp(e->d_name, name)) type = e->d_type;
    closedir(d);
    return type;
}

static void modes(void) {
    umask(022);
    put("a", "text");
    CHECK(mode("a") == 0100644, "a new file has the mode asked for, less the umask");
    CHECK(umask(077) == 022 && umask(077) == 077, "umask gives the old one back");
    close(open("b", O_CREAT | O_WRONLY, 0666)); mkdir("d", 0777);
    CHECK(mode("b") == 0100600 && mode("d") == 040700, "...and applies to files and directories");
    if (fork() == 0) { close(open("c", O_CREAT | O_WRONLY, 0666)); umask(0); _exit(0); }
    wait(NULL);
    CHECK(mode("c") == 0100600 && umask(022) == 077, "a child has its parent's umask, and its own to change");
    CHECK(chmod("a", 06755) == 0 && mode("a") == 0106755, "chmod, set-user-ID and set-group-ID too");
    CHECK(chmod("d", 01777) == 0 && mode("d") == 041777, "chmod of a directory, sticky");
    int fd = open("a", O_RDONLY);
    CHECK(fchmod(fd, 0400) == 0 && fstat(fd, &st) == 0 && st.st_mode == 0100400, "fchmod");
    CHECK(fchown(fd, 12, 34) == 0 && fstat(fd, &st) == 0 && st.st_uid == 12 && st.st_gid == 34, "fchown");
    close(fd);
    CHECK(chown("a", 56, -1) == 0 && mode("a") && st.st_uid == 56 && st.st_gid == 34, "chown, of the owner only");
    // In a container on Linux, there may not be that many users.
    CHECK((chown("a", 100000, 99999) == 0 && mode("a") && st.st_uid == 100000 && st.st_gid == 99999) || errno == EINVAL, "...past 16 bits");
    chmod("a", 06755);
    CHECK(chown("a", 0, 0) == 0 && mode("a") == 0100755, "...takes set-user-ID and set-group-ID off");
    CHECK((fd = open("b", O_WRONLY | O_CREAT, 0777)) >= 0 && mode("b") == 0100600, "O_CREAT leaves an existing file's mode alone");
    close(fd);
    chmod("a", 0);
    CHECK(access("a", R_OK | W_OK) == 0, "root may read and write anything");
    FAILS(access("a", X_OK), EACCES, "...but not run what nobody can: access");
    FAILS(access("a", 8), EINVAL, "access with a mode there isn't: EINVAL");
    put("s", "#!/bin/sh\nexit 7\n");
    CHECK(run("./s") == EACCES, "exec without an execute bit: EACCES");
    chmod("s", 0100);
    CHECK(run("./s") == 7, "...with one, it runs");
    mkdir("g", 0755); chown("g", 0, 50); chmod("g", 02755); mkdir("g/d", 0755); put("g/f", "");
    CHECK(mode("g/d") == 042755 && st.st_gid == 50, "a set-group-ID directory gives its group and the bit to directories");
    CHECK(mode("g/f") == 0100644 && st.st_gid == 50, "...and its group to files");
    FAILS(chmod("none", 0600), ENOENT, "chmod of nothing: ENOENT");
    FAILS(fchmod(99, 0600), EBADF, "fchmod of nothing: EBADF");
}

static void symlinks(void) {
    put("t", "target");
    CHECK(symlink("t", "l") == 0 && points("l", "t") && holds("l", "target"), "symlink, readlink, reading through it");
    CHECK(mode("l") == 0120777 && st.st_size == 1 && stat("l", &st) == 0 && S_ISREG(st.st_mode), "lstat sees the link, stat the file");
    char buf[4] = "zzz";
    symlink("abcdef", "l2");
    CHECK(readlink("l2", buf, 3) == 3 && !memcmp(buf, "abc", 3), "readlink cuts off at the buffer");
    FAILS(syscall(SYS_readlink, "l2", buf, 0), EINVAL, "readlink with no buffer: EINVAL");
    FAILS(readlink("t", buf, 3), EINVAL, "readlink of a file: EINVAL");
    char name[201] = {0};
    memset(name, 'n', 200);
    CHECK(symlink(name, "long") == 0 && points("long", name) && mode("long") && st.st_size == 200, "a target too long for the inode");
    FAILS(symlink("t", "l"), EEXIST, "symlink over a link: EEXIST");
    FAILS(symlink("", "e"), ENOENT, "an empty target: ENOENT");
    FAILS(open("l2", O_RDONLY), ENOENT, "a link to nothing: ENOENT");
    CHECK(access("l2", F_OK) == -1 && faccessat(AT_FDCWD, "l2", F_OK, AT_SYMLINK_NOFOLLOW) == 0, "...though the link is there");
    CHECK(put("l2", "made") == 0 && holds("abcdef", "made"), "creating through it makes its target");
    symlink("nothing", "l3");
    FAILS(open("l3", O_CREAT | O_EXCL | O_WRONLY, 0644), EEXIST, "O_EXCL doesn't: EEXIST");
    FAILS(mkdir("l3", 0755), EEXIST, "nor does mkdir: EEXIST");
    FAILS(open("l", O_RDONLY | O_NOFOLLOW), ELOOP, "O_NOFOLLOW: ELOOP");
    symlink("y", "x"); symlink("x", "y");
    FAILS(open("x", O_RDONLY), ELOOP, "a loop: ELOOP");
    CHECK(unlink("x") == 0 && unlink("y") == 0 && unlink("l2") == 0 && access("abcdef", F_OK) == 0, "unlink removes the link only");
    mkdir("dir", 0755); mkdir("dir/sub", 0755); put("dir/f", "in dir"); put("top", "beside");
    symlink("dir/sub", "ds"); symlink("dir", "dl");
    CHECK(holds("dl/f", "in dir") && holds("ds/../f", "in dir"), "links on the way; .. is the target's parent");
    char full[512], here[512];
    getcwd(here, sizeof here);
    CHECK(chdir("ds") == 0 && getcwd(full, sizeof full) && !strcmp(full + strlen(here), "/dir/sub"), "chdir through one; getcwd gives the real path");
    CHECK(holds("../../top", "beside"), "...which .. goes by");
    chdir(here);
    snprintf(full, sizeof full, "%s/dir/f", here);
    symlink(full, "abs");
    CHECK(holds("abs", "in dir"), "an absolute target");
    CHECK(lstat("dl/", &st) == 0 && S_ISDIR(st.st_mode), "lstat with a slash follows it");
    CHECK(rmdir("dl") == -1 && errno == ENOTDIR && rmdir("dl/") == -1 && errno == ENOTDIR, "rmdir doesn't: ENOTDIR");
    FAILS(unlink("l/"), ENOTDIR, "unlink of a link with a slash: ENOTDIR");
    CHECK(rename("dl", "dl2") == 0 && points("dl2", "dir") && access("dir/f", F_OK) == 0, "rename moves the link");
    CHECK(rename("t", "l") == 0 && mode("l") == 0100644 && access("t", F_OK) == -1, "...and replaces one, not its target");
    symlink("l", "k");
    chmod("k", 0600);
    CHECK(mode("l") == 0100600 && mode("k") == 0120777, "chmod goes through");
    CHECK(lchown("k", 5, 6) == 0 && mode("k") && st.st_uid == 5 && mode("l") && st.st_uid == 0, "lchown doesn't");
    CHECK(truncate("k", 2) == 0 && holds("l", "ta"), "truncate goes through");
    CHECK(type_of("k") == DT_LNK && type_of("l") == DT_REG && type_of("dir") == DT_DIR, "directories say what's what");
    struct timespec old[2] = {{5, 0}, {6, 0}};
    CHECK(utimensat(AT_FDCWD, "k", old, AT_SYMLINK_NOFOLLOW) == 0 && mode("k") && st.st_mtime == 6 && mode("l") && st.st_mtime != 6, "utimensat of the link itself");
    FAILS(openat(AT_FDCWD, "k", O_RDONLY | O_DIRECTORY), ENOTDIR, "O_DIRECTORY on a link to a file: ENOTDIR");
    CHECK(symlink("/proc/version", "v") == 0 && access("v", R_OK) == 0 && stat("v", &st) == 0 && S_ISREG(st.st_mode), "a link into /proc");
}

static void hardlinks(void) {
    put("h", "one");
    CHECK(link("h", "i") == 0 && ino("h") == ino("i") && links("h") == 2, "link: the same inode, twice");
    CHECK(put("i", "two") == 0 && holds("h", "two"), "a change through one name shows through the other");
    CHECK(unlink("h") == 0 && links("i") == 1 && holds("i", "two"), "removing one leaves the other");
    FAILS(link("none", "j"), ENOENT, "link to nothing: ENOENT");
    put("j", "");
    FAILS(link("i", "j"), EEXIST, "link over something: EEXIST");
    mkdir("hd", 0755);
    FAILS(link("hd", "hd2"), EPERM, "link to a directory: EPERM");
    symlink("i", "il");
    CHECK(link("il", "il2") == 0 && ino("il2") == ino("il"), "link to a symbolic link links the link");
    CHECK(linkat(AT_FDCWD, "il", AT_FDCWD, "i2", AT_SYMLINK_FOLLOW) == 0 && ino("i2") == ino("i"), "...or with AT_SYMLINK_FOLLOW its target");
    CHECK(rename("i", "i2") == 0 && links("i") == 2, "renaming one name to another of the same does nothing");
    CHECK(links("hd") == 2 && mkdir("hd/s", 0755) == 0 && links("hd") == 3, "a subdirectory counts as a name of its parent");
    mkdir("he", 0755);
    CHECK(rename("hd/s", "he/s") == 0 && links("hd") == 2 && links("he") == 3 && ino("he/s/..") == ino("he"), "...and moves with it");
}

static void deleted(void) {
    int fd = open("gone", O_RDWR | O_CREAT, 0644);
    write(fd, "still here", 10);
    CHECK(unlink("gone") == 0 && fstat(fd, &st) == 0 && st.st_nlink == 0, "a file deleted while open has no names left");
    char buf[16] = {0};
    CHECK(pwrite(fd, "S", 1, 0) == 1 && pread(fd, buf, 16, 0) == 10 && !strcmp(buf, "Still here"), "...but can still be read and written");
    put("gone", "new");
    CHECK(fstat(fd, &st) == 0 && ino("gone") && pread(fd, buf, 5, 0) == 5 && !memcmp(buf, "Still", 5), "a new one by its name is another file");
    struct statfs before, after;
    static char block[1 << 16];
    memset(block, 'x', sizeof block);
    for (int i = 0; i < 32; i++) write(fd, block, sizeof block);
    fsync(fd);
    sync();
    statfs(".", &before);
    close(fd);
    sync();
    statfs(".", &after);
    if (before.f_type == 0xef53) CHECK((after.f_bfree - before.f_bfree) * before.f_bsize >= 2 << 20, "closing it gives its room back");
    fd = open("rep", O_RDWR | O_CREAT, 0644);
    write(fd, "old", 3);
    put("rep2", "new");
    CHECK(rename("rep2", "rep") == 0 && pread(fd, buf, 3, 0) == 3 && !memcmp(buf, "old", 3) && holds("rep", "new"), "nor does replacing one by rename disturb it");
    close(fd);
}

static void times(void) {
    struct timespec now, set[2] = {{1000000001, 123456789}, {1000000002, 987654321}};
    put("w", "x");
    CHECK(utimensat(AT_FDCWD, "w", set, 0) == 0 && stat("w", &st) == 0 && !memcmp(&st.st_atim, &set[0], sizeof *set) && !memcmp(&st.st_mtim, &set[1], sizeof *set), "both times, to the nanosecond");
    clock_gettime(CLOCK_REALTIME, &now);
    CHECK(now.tv_sec - st.st_ctime <= 2, "...and st_ctime is when that was");
    set[1].tv_sec = 5000000000;
    CHECK(utimensat(AT_FDCWD, "w", set, 0) == 0 && stat("w", &st) == 0 && st.st_mtime == 5000000000, "a time in 2128");
    set[1].tv_sec = -1000;
    CHECK(utimensat(AT_FDCWD, "w", set, 0) == 0 && stat("w", &st) == 0 && st.st_mtime == -1000, "a time in 1969");
    struct timespec changed = st.st_ctim;
    usleep(20000);
    chmod("w", 0600);
    stat("w", &st);
    CHECK(st.st_mtime == -1000 && (st.st_ctim.tv_sec > changed.tv_sec || st.st_ctim.tv_nsec > changed.tv_nsec), "chmod changes st_ctime only");
    mkdir("td", 0755);
    set[1].tv_sec = 1000;
    utimensat(AT_FDCWD, "td", set, 0);
    put("td/f", "");
    CHECK(stat("td", &st) == 0 && now.tv_sec - st.st_mtime <= 0, "a new file changes its directory's time");
    utimensat(AT_FDCWD, "td", set, 0);
    put("td/f", "more");
    CHECK(stat("td", &st) == 0 && st.st_mtime == 1000, "...writing to one doesn't");
    unlink("td/f");
    CHECK(stat("td", &st) == 0 && st.st_mtime != 1000, "...removing one does");
}

static void sparse(void) {
    int fd = open("sp", O_RDWR | O_CREAT, 0644);
    char buf[8192];
    CHECK(pwrite(fd, "end", 3, 5LL << 30) == 3 && fstat(fd, &st) == 0 && st.st_size == (5LL << 30) + 3, "a file of 5 GiB");
    fsync(fd);
    fstat(fd, &st);
    CHECK(st.st_blocks > 0 && st.st_blocks < 2048, "...that takes next to no room");
    memset(buf, 1, sizeof buf);
    int zeros = pread(fd, buf, sizeof buf, 3LL << 30) == sizeof buf;
    for (size_t i = 0; i < sizeof buf; i++) zeros &= !buf[i];
    CHECK(zeros, "...and reads as zeros in between");
    CHECK(pread(fd, buf, 9, 5LL << 30) == 3 && !memcmp(buf, "end", 3), "...up to what was written");
    ftruncate(fd, 10);
    pwrite(fd, "0123456789", 10, 0); ftruncate(fd, 4); ftruncate(fd, 10);
    CHECK(pread(fd, buf, 10, 0) == 10 && !memcmp(buf, "0123\0\0\0\0\0\0", 10), "cut and grown again, the end is zeros");
    ftruncate(fd, 0); fsync(fd); ftruncate(fd, 100000);
    char *p = mmap(NULL, 100000, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    p[50000] = 'm';
    msync(p, 100000, MS_SYNC);
    CHECK(pread(fd, buf, 1, 50000) == 1 && buf[0] == 'm', "writing to a hole through mmap");
    munmap(p, 100000);
    close(fd);
}

static void nodes(void) {
    char buf[8] = "xxxxxxx";
    CHECK(mkfifo("p", 0640) == 0 && mode("p") == 010640 && type_of("p") == DT_FIFO, "mkfifo");
    FAILS(open("p", O_WRONLY | O_NONBLOCK), ENXIO, "opening it to write, nobody reading, O_NONBLOCK: ENXIO");
    int r = open("p", O_RDONLY | O_NONBLOCK);
    CHECK(r >= 0 && read(r, buf, 8) == 0, "...to read, it opens; empty with no writer is the end");
    struct pollfd pf = {r, POLLIN, 0};
    CHECK(poll(&pf, 1, 0) == 0, "...but it isn't hung up yet");
    int w = open("p", O_WRONLY | O_NONBLOCK);
    CHECK(w >= 0 && write(w, "hi", 2) == 2 && read(r, buf, 8) == 2 && !memcmp(buf, "hi", 2), "what one writes the other reads");
    CHECK(read(r, buf, 8) == -1 && errno == EAGAIN, "empty with a writer: EAGAIN");
    close(w);
    CHECK(poll(&pf, 1, 0) == 1 && pf.revents == POLLHUP, "the writer gone: POLLHUP");
    close(r);
    if (fork() == 0) {
        usleep(100000);
        w = open("p", O_WRONLY);
        write(w, "late", 4);
        _exit(0);
    }
    r = open("p", O_RDONLY); // waits for the child
    CHECK(r >= 0 && read(r, buf, 8) == 4 && !memcmp(buf, "late", 4), "opening to read waits for a writer");
    close(r);
    wait(NULL);
    if (fork() == 0) {
        usleep(100000);
        r = open("p", O_RDONLY);
        _exit(read(r, buf, 8) == 5 ? 0 : 1);
    }
    w = open("p", O_WRONLY);
    write(w, "early", 5);
    close(w);
    int status;
    wait(&status);
    CHECK(status == 0, "...and to write for a reader");
    r = open("p", O_RDWR);
    CHECK(r >= 0 && write(r, "both", 4) == 4 && read(r, buf, 8) == 4, "opening for both waits for nobody");
    close(r);
    signal(SIGALRM, SIG_IGN);
    struct sigaction act = {.sa_handler = (void (*)(int))abs};
    sigaction(SIGALRM, &act, NULL);
    struct itimerval timer = {{0, 0}, {0, 100000}};
    setitimer(ITIMER_REAL, &timer, NULL);
    FAILS(open("p", O_RDONLY), EINTR, "a signal ends the wait: EINTR");
    if (mknod("null", S_IFCHR | 0666, makedev(1, 3)) == 0) { // not in a container
        CHECK(mode("null") == 0020644 && st.st_rdev == makedev(1, 3) && type_of("null") == DT_CHR, "mknod of a device");
        int fd = open("null", O_RDWR);
        if (fd >= 0 || errno != EACCES) { // EACCES: a filesystem mounted nodev
            CHECK(fd >= 0 && write(fd, "x", 1) == 1 && read(fd, buf, 1) == 0, "...which works as that device");
            CHECK(fstat(fd, &st) == 0 && st.st_rdev == makedev(1, 3) && st.st_ino == ino("null"), "...and is the file it was opened by");
            close(fd);
            mknod("no", S_IFCHR | 0666, makedev(250, 77));
            FAILS(open("no", O_RDONLY), ENXIO, "a device there isn't: ENXIO");
        }
    }
    CHECK(stat("/dev/null", &st) == 0 && st.st_mode == 0020666 && st.st_rdev == makedev(1, 3), "/dev/null is a file in /dev");
    CHECK(mknod("plain", 0600, 0) == 0 && mode("plain") == 0100600, "mknod without a type makes a file");
    struct sockaddr_un name = {AF_UNIX, "sock"};
    int s = socket(AF_UNIX, SOCK_STREAM, 0), c = socket(AF_UNIX, SOCK_STREAM, 0);
    CHECK(bind(s, (void *)&name, sizeof name) == 0 && mode("sock") == 0140755 && type_of("sock") == DT_SOCK, "binding a socket makes a socket file");
    listen(s, 1);
    link("sock", "sock2");
    strcpy(name.sun_path, "sock2");
    CHECK(connect(c, (void *)&name, sizeof name) == 0, "...found by any of its names");
    close(c); close(s);
    FAILS(open("sock", O_RDONLY), ENXIO, "opening it: ENXIO");
    c = socket(AF_UNIX, SOCK_STREAM, 0);
    FAILS(connect(c, (void *)&name, sizeof name), ECONNREFUSED, "nobody listening: ECONNREFUSED");
    close(c);
}

static void directories(void) {
    char name[300];
    int made = 0, found = 0;
    mkdir("many", 0755);
    chdir("many");
    for (int i = 0; i < 400; i++) {
        snprintf(name, sizeof name, "file-with-a-longer-name-%d", i);
        made += close(open(name, O_CREAT | O_WRONLY, 0644)) == 0;
    }
    DIR *d = opendir(".");
    while (readdir(d)) found++;
    CHECK(made == 400 && found == 402, "400 files in one directory");
    unlink("file-with-a-longer-name-7");
    rewinddir(d);
    for (found = 0; readdir(d);) found++;
    CHECK(found == 401, "rewinddir looks again");
    closedir(d);
    CHECK(access("FILE-WITH-A-LONGER-NAME-9", F_OK) == -1 && errno == ENOENT, "capitals matter");
    memset(name, 'q', 255); name[255] = 0;
    CHECK(mkdir(name, 0755) == 0 && rmdir(name) == 0, "a name of 255 bytes");
    chdir("..");
    FAILS(rmdir("many"), ENOTEMPTY, "rmdir with files in it: ENOTEMPTY");
    chdir("many");
    for (int i = 0; i < 400; i++) {
        snprintf(name, sizeof name, "file-with-a-longer-name-%d", i);
        unlink(name);
    }
    chdir("..");
    CHECK(rmdir("many") == 0, "...and without");
    struct statfs fs;
    CHECK(statfs(".", &fs) == 0 && fs.f_files > 0 && fs.f_ffree > 0 && fs.f_ffree < fs.f_files && fs.f_bfree <= fs.f_blocks, "statfs counts blocks and inodes");
}

// Fill the disk: only when asked for ("exttest full"), on a small one.
static void full(void) {
    static char block[1 << 16];
    struct statfs fs;
    int fd = open("big", O_RDWR | O_CREAT, 0644);
    long long total = 0;
    ssize_t n;
    memset(block, 'f', sizeof block);
    while ((n = write(fd, block, sizeof block)) > 0) total += n;
    CHECK(n == -1 && errno == ENOSPC, "a full disk: ENOSPC");
    fstat(fd, &st);
    CHECK(st.st_size == total && fsync(fd) == 0, "...with everything before that written");
    CHECK(put("t1", "x") == -1 && errno == ENOSPC, "...by any file");
    CHECK(mkdir("t2", 0755) == -1 && errno == ENOSPC && access("t2", F_OK) == -1, "...or directory, which isn't half made");
    statfs(".", &fs);
    CHECK(fs.f_bfree == 0, "...and nothing is free");
    printf("exttest: wrote %lld MiB\n", total >> 20);
    unlink("big"); close(fd); unlink("t1");
    CHECK(put("t1", "x") == 0, "deleting it makes room");
}

int main(int argc, char **argv) {
    system("rm -rf et.dir");
    mkdir("et.dir", 0755);
    chdir("et.dir");
    if (argc > 1) full();
    else modes(), symlinks(), hardlinks(), deleted(), times(), sparse(), nodes(), directories();
    chdir("..");
    CHECK(system("rm -rf et.dir") == 0 && access("et.dir", F_OK) == -1, "rm -rf");
    if (failures == 0) printf("exttest: OK\n");
    return failures != 0;
}
