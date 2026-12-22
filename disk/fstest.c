// fstest: the file fixes from the first audit (crashes_audit_1.md,
// item 4). renameat2's flags (RENAME_NOREPLACE, RENAME_EXCHANGE, and
// EINVAL for the rest); empty paths, `.`, `..` and `/` as the last part;
// getdents64's d_off (telldir/seekdir) and the `.` and `..` entries;
// rename's errno for a missing or non-directory parent; and the small
// ones: unlinkat's flags, O_CREAT on a directory, fstat of /dev/null, and
// a trailing slash on a file. Then flock and sendfile. Works in a directory `fstest.d` it makes
// and removes. Prints one line per check and "fstest: OK" if every one
// passed; `fstest NAME` runs one part.
#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/eventfd.h>
#include <sys/sendfile.h>
#include <sys/socket.h>
#include <sys/file.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#ifndef RENAME_NOREPLACE
#define RENAME_NOREPLACE 1
#define RENAME_EXCHANGE 2
#endif

static int failures;

static void check(int ok, const char *what) {
    printf("fstest: %-56s %s\n", what, ok ? "ok" : "FAILED");
    fflush(stdout);
    if (!ok) failures++;
}

// errno of a call that failed, or 0 if it didn't.
static int err_of(long r) { return r < 0 ? errno : 0; }

static long rename2(const char *from, const char *to, unsigned flags) {
    return syscall(SYS_renameat2, AT_FDCWD, from, AT_FDCWD, to, flags);
}

static void put(const char *path, const char *text) {
    int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    write(fd, text, strlen(text));
    close(fd);
}

// The file's contents (up to 63 bytes), or "" if it can't be read.
static const char *get(const char *path) {
    static char buf[64];
    buf[0] = 0;
    int fd = open(path, O_RDONLY);
    if (fd < 0) return buf;
    long n = read(fd, buf, sizeof buf - 1);
    buf[n > 0 ? n : 0] = 0;
    close(fd);
    return buf;
}

static int is_dir(const char *path) {
    struct stat st;
    return stat(path, &st) == 0 && S_ISDIR(st.st_mode);
}

// ---- renameat2's flags ----

static void rename_part(void) {
    put("a", "A");
    put("b", "B");
    check(err_of(rename2("a", "b", RENAME_NOREPLACE)) == EEXIST, "RENAME_NOREPLACE onto a file is EEXIST");
    check(strcmp(get("b"), "B") == 0 && strcmp(get("a"), "A") == 0, "and neither file changed");
    check(rename2("a", "c", RENAME_NOREPLACE) == 0 && strcmp(get("c"), "A") == 0, "RENAME_NOREPLACE onto nothing renames");

    int fd = open("b", O_RDONLY);
    check(rename2("c", "b", RENAME_EXCHANGE) == 0, "RENAME_EXCHANGE of two files");
    check(strcmp(get("b"), "A") == 0 && strcmp(get("c"), "B") == 0, "their contents swapped names");
    char buf[8] = {0};
    check(read(fd, buf, 7) == 1 && buf[0] == 'B', "a descriptor open on one follows it");
    close(fd);
    check(err_of(rename2("b", "nothing", RENAME_EXCHANGE)) == ENOENT, "RENAME_EXCHANGE with nothing there is ENOENT");

    mkdir("d", 0755);
    put("d/inner", "I");
    check(rename2("d", "b", RENAME_EXCHANGE) == 0, "RENAME_EXCHANGE of a directory and a file");
    check(is_dir("b") && !is_dir("d") && strcmp(get("b/inner"), "I") == 0 && strcmp(get("d"), "A") == 0,
          "the directory and the file swapped");
    check(err_of(rename2("b", "b/inner", RENAME_EXCHANGE)) == EINVAL, "RENAME_EXCHANGE with its own child is EINVAL");

    check(err_of(rename2("c", "d", 8)) == EINVAL, "an unknown flag is EINVAL");
    check(err_of(rename2("c", "d", RENAME_NOREPLACE | RENAME_EXCHANGE)) == EINVAL, "NOREPLACE with EXCHANGE is EINVAL");
    check(strcmp(get("c"), "B") == 0 && strcmp(get("d"), "A") == 0, "and nothing was renamed");
    unlink("b/inner");
    rmdir("b");
    unlink("c");
    unlink("d");
}

// ---- empty paths, `.`, `..` and `/` ----

static void dots_part(void) {
    check(err_of(open("", O_RDONLY)) == ENOENT, "open of an empty path is ENOENT");
    struct stat st;
    check(err_of(stat("", &st)) == ENOENT, "stat of an empty path is ENOENT");
    check(err_of(mkdir("", 0755)) == ENOENT, "mkdir of an empty path is ENOENT");
    check(err_of(unlink("")) == ENOENT, "unlink of an empty path is ENOENT");
    check(err_of(chdir("")) == ENOENT, "chdir to an empty path is ENOENT");

    mkdir("e", 0755);
    chdir("e");
    check(err_of(rmdir("")) == ENOENT, "rmdir of an empty path is ENOENT");
    check(err_of(rmdir(".")) == EINVAL, "rmdir of . is EINVAL");
    check(err_of(rmdir("..")) == ENOTEMPTY, "rmdir of .. is ENOTEMPTY");
    check(err_of(unlink(".")) == EISDIR, "unlink of . is EISDIR");
    check(err_of(rename(".", "x")) == EBUSY, "rename of . is EBUSY");
    chdir("..");
    check(is_dir("e"), "the directory is still there");
    check(err_of(rename("e", "e/..")) == EBUSY, "rename onto .. is EBUSY");
    check(err_of(rmdir("/")) == EBUSY, "rmdir of / is EBUSY");
    check(rmdir("e") == 0, "and it can still be removed by name");
}

// ---- getdents64: d_off and the `.` and `..` entries ----

static void dirents_part(void) {
    mkdir("g", 0755);
    const char *names[] = {"one", "two", "three", "four", "five"};
    char path[32];
    for (int i = 0; i < 5; i++) {
        snprintf(path, sizeof path, "g/%s", names[i]);
        put(path, "x");
    }
    DIR *dir = opendir("g");
    int count = 0, dot = 0, dotdot = 0;
    struct dirent *entry;
    while ((entry = readdir(dir))) {
        count++;
        dot |= strcmp(entry->d_name, ".") == 0 && entry->d_type == DT_DIR;
        dotdot |= strcmp(entry->d_name, "..") == 0 && entry->d_type == DT_DIR;
    }
    check(count == 7 && dot && dotdot, "a directory lists ., .. and its five files");

    struct stat self;
    stat("g", &self);
    rewinddir(dir);
    while ((entry = readdir(dir)) && strcmp(entry->d_name, ".") != 0) {}
    check(entry && entry->d_ino == self.st_ino, ". has the directory's inode number");

    rewinddir(dir);
    readdir(dir);
    readdir(dir);
    long position = telldir(dir);
    char third[64];
    entry = readdir(dir);
    snprintf(third, sizeof third, "%s", entry ? entry->d_name : "");
    readdir(dir);
    readdir(dir);
    seekdir(dir, position);
    entry = readdir(dir);
    check(entry && strcmp(entry->d_name, third) == 0, "seekdir to a telldir position reads the same entry");
    closedir(dir);

    // d_off is where to go on from: lseek there and the next entry follows.
    int fd = open("g", O_RDONLY | O_DIRECTORY);
    char buf[512];
    long n = syscall(SYS_getdents64, fd, buf, sizeof buf);
    struct dirent *first = (struct dirent *)buf;
    struct dirent *second = (struct dirent *)(buf + first->d_reclen);
    char want[64];
    snprintf(want, sizeof want, "%s", second->d_name);
    lseek(fd, first->d_off, SEEK_SET);
    n = syscall(SYS_getdents64, fd, buf, sizeof buf);
    check(n > 0 && strcmp(((struct dirent *)buf)->d_name, want) == 0, "lseek to an entry's d_off goes on after it");
    close(fd);

    for (int i = 0; i < 5; i++) {
        snprintf(path, sizeof path, "g/%s", names[i]);
        unlink(path);
    }
    rmdir("g");
}

// ---- rename's errors ----

static void errors_part(void) {
    put("f", "F");
    check(err_of(rename("f", "nodir/f")) == ENOENT, "rename into a missing directory is ENOENT");
    put("h", "H");
    check(err_of(rename("f", "h/f")) == ENOTDIR, "rename into a file's path is ENOTDIR");
    check(strcmp(get("f"), "F") == 0 && strcmp(get("h"), "H") == 0, "and both files are untouched");
    mkdir("full", 0755);
    put("full/x", "x");
    mkdir("empty", 0755);
    check(err_of(rename("empty", "full")) == ENOTEMPTY, "rename onto a non-empty directory is ENOTEMPTY");
    check(err_of(rename("f", "full")) == EISDIR, "rename of a file onto a directory is EISDIR");
    check(strcmp(get("full/x"), "x") == 0, "and the directory is untouched");
    unlink("full/x");
    rmdir("full");
    rmdir("empty");
    unlink("f");
    unlink("h");
}

// ---- the small ones ----

static void small_part(void) {
    put("f", "F");
    check(err_of(unlinkat(AT_FDCWD, "f", 0x1)) == EINVAL, "unlinkat with an unknown flag is EINVAL");
    check(strcmp(get("f"), "F") == 0, "and the file is still there");

    mkdir("dir", 0755);
    check(err_of(open("dir", O_RDONLY | O_CREAT, 0644)) == EISDIR, "O_CREAT on a directory is EISDIR");
    check(err_of(open("dir", O_RDONLY | O_CREAT | O_EXCL, 0644)) == EEXIST, "O_CREAT|O_EXCL on a directory is EEXIST");
    rmdir("dir");

    struct stat st;
    int fd = open("/dev/null", O_RDWR);
    check(fstat(fd, &st) == 0 && S_ISCHR(st.st_mode), "fstat of /dev/null is a character device");
    close(fd);

    check(err_of(open("f/", O_RDONLY)) == ENOTDIR, "open of a file with a trailing slash is ENOTDIR");
    check(err_of(stat("f/", &st)) == ENOTDIR, "stat of a file with a trailing slash is ENOTDIR");
    check(err_of(stat("f/.", &st)) == ENOTDIR, "stat of file/. is ENOTDIR");
    check(err_of(unlink("f/")) == ENOTDIR, "unlink of a file with a trailing slash is ENOTDIR");
    check(err_of(rename("f/", "g")) == ENOTDIR, "rename of a file with a trailing slash is ENOTDIR");
    check(err_of(rename("f", "g/")) == ENOTDIR, "rename of a file to a name with a slash is ENOTDIR");
    check(err_of(open("new/", O_WRONLY | O_CREAT, 0644)) == EISDIR, "creating a file with a trailing slash is EISDIR");
    check(err_of(stat("new", &st)) == ENOENT, "and nothing was made");
    check(strcmp(get("f"), "F") == 0, "the file is untouched");
    check(mkdir("x/", 0755) == 0 && is_dir("x/") && rmdir("x/") == 0, "a trailing slash on a directory is fine");
    unlink("f");
}

static void on_alarm(int sig) { (void)sig; }

static long now_ms(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec * 1000 + t.tv_nsec / 1000000;
}

static void flock_part(void) {
    int a = open("lock", O_RDWR | O_CREAT, 0644), b = open("lock", O_RDONLY), c = open("lock", O_WRONLY);
    check(flock(a, LOCK_EX) == 0, "flock: an exclusive lock");
    check(flock(a, LOCK_EX | LOCK_NB) == 0, "...again, by the same open file");
    check(err_of(flock(b, LOCK_SH | LOCK_NB)) == EWOULDBLOCK, "...keeps another open file from a shared one");
    check(err_of(flock(b, LOCK_EX | LOCK_NB)) == EWOULDBLOCK, "...and from an exclusive one");
    int other = open("other", O_RDWR | O_CREAT, 0644);
    check(flock(other, LOCK_EX | LOCK_NB) == 0, "another file has its own lock");
    close(other);
    check(flock(b, LOCK_UN) == 0, "LOCK_UN with no lock is fine");
    int copy = dup(a);
    close(a);
    check(err_of(flock(b, LOCK_SH | LOCK_NB)) == EWOULDBLOCK, "a dup keeps the lock after the first is closed");
    close(copy);
    check(flock(b, LOCK_SH | LOCK_NB) == 0, "closing the last gives it up");
    check(flock(c, LOCK_SH | LOCK_NB) == 0, "two can share");
    check(err_of(flock(b, LOCK_EX | LOCK_NB)) == EWOULDBLOCK, "a shared one can't become exclusive beside another");
    check(flock(c, LOCK_EX | LOCK_NB) == 0, "...and is lost by trying");
    check(err_of(flock(c, 0)) == EINVAL && err_of(flock(c, LOCK_SH | LOCK_EX)) == EINVAL, "neither kind, or both: EINVAL");
    check(err_of(flock(99, LOCK_SH)) == EBADF, "not open: EBADF");

    long start = now_ms();
    pid_t child = fork();
    if (child == 0) {
        // It has the lock too, through its copy of c, until it's gone.
        close(b);
        usleep(200000);
        _exit(0);
    }
    close(c);
    check(flock(b, LOCK_EX) == 0 && now_ms() - start >= 150, "waiting for a lock, until its holder exits");
    waitpid(child, NULL, 0);

    int d = open("lock", O_RDWR);
    struct sigaction action = {.sa_handler = on_alarm};
    sigaction(SIGALRM, &action, NULL);
    ualarm(100000, 0);
    check(err_of(flock(d, LOCK_EX)) == EINTR, "a signal ends the wait: EINTR");
    int ends[2];
    pipe(ends);
    check(flock(ends[0], LOCK_EX | LOCK_NB) == 0, "a pipe can be locked");
    close(ends[0]), close(ends[1]), close(b), close(d);

    // Four processes adding to one number, 100 times each.
    int number = open("lock", O_RDWR | O_TRUNC);
    write(number, "0", 1);
    close(number);
    for (int i = 0; i < 4; i++) {
        if (fork() == 0) {
            for (int j = 0; j < 100; j++) {
                char text[16] = {0};
                int fd = open("lock", O_RDWR);
                flock(fd, LOCK_EX);
                read(fd, text, 15);
                if (j % 10 == 0) usleep(1000);
                int len = snprintf(text, sizeof text, "%d", atoi(text) + 1);
                pwrite(fd, text, len, 0);
                close(fd);
            }
            _exit(0);
        }
    }
    while (wait(NULL) > 0) {}
    char text[16] = {0};
    int fd = open("lock", O_RDONLY);
    read(fd, text, 15);
    close(fd);
    check(atoi(text) == 400, "four processes taking turns lose nothing");
    unlink("lock"), unlink("other");
}

// fallocate's checks. Whether it can is up to the filesystem.
static void fallocate_part(void) {
    int fd = open("space", O_RDWR | O_CREAT | O_TRUNC, 0644), p[2];
    long r = err_of(fallocate(fd, 0, 0, 100));
    struct stat st;
    fstat(fd, &st);
    check((r == 0 && st.st_size == 100) || (r == EOPNOTSUPP && st.st_size == 0), "fallocate: the space, or EOPNOTSUPP");
    check(err_of(fallocate(fd, 0, 0, 0)) == EINVAL && err_of(fallocate(fd, 0, -1, 10)) == EINVAL, "no length, or before the start: EINVAL");
    check(err_of(fallocate(fd, 0x40000000, 0, 10)) == EOPNOTSUPP, "a mode there isn't: EOPNOTSUPP");
    int ro = open("space", O_RDONLY);
    check(err_of(fallocate(ro, 0, 0, 10)) == EBADF && err_of(fallocate(99, 0, 0, 10)) == EBADF, "not open for writing: EBADF");
    check(pipe(p) == 0 && err_of(fallocate(p[1], 0, 0, 10)) == ESPIPE, "a pipe: ESPIPE");
    int null = open("/dev/null", O_WRONLY);
    check(err_of(fallocate(null, 0, 0, 10)) == ENODEV, "/dev/null: ENODEV");
    close(fd), close(ro), close(null), close(p[0]), close(p[1]);
    unlink("space");
}

// sendfile, from a file and from what isn't one. A pipe with nothing in it yet
// once gave 1, as if a byte had been copied, and tar lost its place.
static void sendfile_part(void) {
    int from = open("from", O_RDWR | O_CREAT | O_TRUNC, 0644), to = open("to", O_RDWR | O_CREAT | O_TRUNC, 0644);
    int p[2], s[2];
    char back[16] = "";
    check(write(from, "0123456789", 10) == 10 && lseek(from, 0, SEEK_SET) == 0 && pipe(p) == 0
        && socketpair(AF_UNIX, SOCK_STREAM, 0, s) == 0, "sendfile: files, a pipe and sockets");
    check(sendfile(to, from, NULL, 4) == 4 && lseek(from, 0, SEEK_CUR) == 4, "from a file, which moves on");
    off_t at = 6;
    check(sendfile(to, from, &at, 100) == 4 && at == 10 && lseek(from, 0, SEEK_CUR) == 4, "...or not, with an offset");
    check(pread(to, back, 16, 0) == 8 && memcmp(back, "01236789", 8) == 0, "...and it's all there");
    check(sendfile(p[1], from, NULL, 100) == 6 && read(p[0], back, 16) == 6 && memcmp(back, "456789", 6) == 0, "to a pipe");
    check(sendfile(to, from, NULL, 100) == 0, "at the end of the file: 0");
    check(err_of(sendfile(to, p[0], NULL, 10)) == EINVAL, "from an empty pipe: EINVAL");
    check(write(p[1], "hello", 5) == 5 && err_of(sendfile(to, p[0], NULL, 10)) == EINVAL, "...and from one with data");
    check(read(p[0], back, 16) == 5 && memcmp(back, "hello", 5) == 0, "...which keeps it");
    at = 0;
    check(err_of(sendfile(to, p[0], &at, 10)) == ESPIPE, "...and ESPIPE with an offset");
    check(err_of(sendfile(to, s[0], NULL, 10)) == EINVAL, "from a socket: EINVAL");
    int dir = open(".", O_RDONLY), event = eventfd(0, EFD_NONBLOCK);
    check(err_of(sendfile(to, dir, NULL, 10)) == EINVAL && err_of(sendfile(to, event, NULL, 10)) == EINVAL, "from a directory or eventfd: EINVAL");
    check(err_of(sendfile(to, p[1], NULL, 10)) == EBADF && err_of(sendfile(to, 99, NULL, 10)) == EBADF, "not open for reading: EBADF");
    check(lseek(to, 0, SEEK_CUR) == 8, "none of which wrote anything");
    close(from), close(to), close(p[0]), close(p[1]), close(s[0]), close(s[1]), close(dir), close(event);
    unlink("from"), unlink("to");
}

int main(int argc, char **argv) {
    static const struct { const char *name; void (*run)(void); } parts[] = {
        {"rename", rename_part}, {"dots", dots_part}, {"dirents", dirents_part},
        {"errors", errors_part}, {"small", small_part}, {"flock", flock_part}, {"sendfile", sendfile_part}, {"fallocate", fallocate_part},
    };
    mkdir("fstest.d", 0755);
    if (chdir("fstest.d") != 0) {
        puts("fstest: can't make fstest.d");
        return 1;
    }
    for (unsigned i = 0; i < sizeof parts / sizeof parts[0]; i++) {
        int chosen = 0;
        for (int a = 1; a < argc; a++) chosen |= strcmp(argv[a], parts[i].name) == 0;
        if (argc < 2 || chosen) parts[i].run();
    }
    chdir("..");
    check(rmdir("fstest.d") == 0, "everything it made is gone");
    puts(failures ? "fstest: FAILED" : "fstest: OK");
    return failures != 0;
}
