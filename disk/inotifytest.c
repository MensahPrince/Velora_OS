// inotifytest: inotify against Linux: what each call that touches a file
// reports, to a watch on the file and to one on its directory, in what
// order; watches' flags; how events are read, joined together, polled and
// lost. Prints one line per check and "inotifytest: OK" if every one
// passed; `inotifytest NAME` runs one part.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/inotify.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <sys/wait.h>
#include <unistd.h>

static int failures;

static void check(int ok, const char *what) {
    printf("inotifytest: %-56s %s\n", what, ok ? "ok" : "FAILED");
    fflush(stdout);
    if (!ok) failures++;
}

static int err_of(long r) { return r < 0 ? errno : 0; }

// The events waiting, as text: "wd:NAME+NAME name" each, then "; ".
static unsigned cookies[64];
static int count;
static char *events(int fd) {
    static char text[8192];
    static const struct { unsigned bit; const char *name; } names[] = {
        {IN_ACCESS, "ACCESS"}, {IN_MODIFY, "MODIFY"}, {IN_ATTRIB, "ATTRIB"}, {IN_CLOSE_WRITE, "CLOSE_WRITE"},
        {IN_CLOSE_NOWRITE, "CLOSE_NOWRITE"}, {IN_OPEN, "OPEN"}, {IN_MOVED_FROM, "MOVED_FROM"}, {IN_MOVED_TO, "MOVED_TO"},
        {IN_CREATE, "CREATE"}, {IN_DELETE, "DELETE"}, {IN_DELETE_SELF, "DELETE_SELF"}, {IN_MOVE_SELF, "MOVE_SELF"},
        {IN_Q_OVERFLOW, "Q_OVERFLOW"}, {IN_IGNORED, "IGNORED"}, {IN_ISDIR, "ISDIR"},
    };
    static char buf[65536] __attribute__((aligned(8)));
    int at = 0;
    count = 0;
    text[0] = 0;
    for (;;) {
        ssize_t n = read(fd, buf, sizeof buf);
        if (n <= 0) break;
        for (char *p = buf; p < buf + n;) {
            struct inotify_event *e = (void *)p;
            if (count < 64) cookies[count] = e->cookie;
            count++;
            if (at < 8000) {
                at += sprintf(text + at, "%d:", e->wd);
                const char *plus = "";
                for (unsigned i = 0; i < sizeof names / sizeof names[0]; i++) {
                    if (e->mask & names[i].bit) at += sprintf(text + at, "%s%s", plus, names[i].name), plus = "+";
                }
                at += sprintf(text + at, "%s%.100s; ", e->len ? " " : "", e->len ? e->name : "");
            }
            p += sizeof *e + e->len;
        }
    }
    if (at >= 2) text[at - 2] = 0;
    return text;
}

static void expect(int fd, const char *want, const char *what) {
    char *got = events(fd);
    int ok = strcmp(got, want) == 0;
    check(ok, what);
    if (!ok) printf("    wanted: %s\n       got: %s\n", want, got);
}

static void put(const char *path, const char *text) {
    int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    if (*text) write(fd, text, strlen(text));
    close(fd);
}

// An instance watching directory "d" as 1, for everything.
static int watching(const char *path, unsigned mask) {
    int fd = inotify_init1(IN_NONBLOCK | IN_CLOEXEC);
    if (inotify_add_watch(fd, path, mask) != 1) check(0, "watching");
    return fd;
}

static void calls_part(void) {
    int fd = inotify_init1(IN_NONBLOCK | IN_CLOEXEC);
    check(fd >= 0 && fcntl(fd, F_GETFD) == FD_CLOEXEC && (fcntl(fd, F_GETFL) & (O_NONBLOCK | O_ACCMODE)) == (O_NONBLOCK | O_RDONLY),
          "inotify_init1: close-on-exec, non-blocking, read-only");
    check(err_of(inotify_init1(1)) == EINVAL, "a flag there isn't: EINVAL");
    int plain = syscall(SYS_inotify_init);
    check(plain >= 0 && fcntl(plain, F_GETFD) == 0 && !(fcntl(plain, F_GETFL) & O_NONBLOCK), "inotify_init: neither");
    char link[64] = "", path[64];
    sprintf(path, "/proc/self/fd/%d", fd);
    readlink(path, link, sizeof link - 1);
    check(strstr(link, "inotify") != NULL, "/proc/self/fd says it's inotify");

    check(inotify_add_watch(fd, "d", IN_CREATE) == 1 && inotify_add_watch(fd, "d/f", IN_MODIFY) == 2, "watches are numbered from 1");
    check(inotify_add_watch(fd, "../inotifytest.dir/d", IN_DELETE) == 1, "the same directory again is the same watch");
    check(inotify_rm_watch(fd, 2) == 0 && inotify_add_watch(fd, "d/f", IN_MODIFY) == 3, "a number isn't used again");
    check(err_of(inotify_rm_watch(fd, 2)) == EINVAL && err_of(inotify_rm_watch(fd, -1)) == EINVAL, "removing one there isn't: EINVAL");
    check(err_of(inotify_add_watch(fd, "d", 0)) == EINVAL, "watching for nothing: EINVAL");
    check(err_of(inotify_add_watch(fd, "nothing", IN_CREATE)) == ENOENT && err_of(inotify_add_watch(fd, "", IN_CREATE)) == ENOENT,
          "a path that isn't there: ENOENT");
    check(err_of(inotify_add_watch(fd, "d/f/x", IN_CREATE)) == ENOTDIR, "through a file: ENOTDIR");
    check(err_of(inotify_add_watch(fd, (char *)1, IN_CREATE)) == EFAULT, "a bad pointer: EFAULT");
    check(err_of(inotify_add_watch(99, "d", IN_CREATE)) == EBADF && err_of(inotify_rm_watch(99, 1)) == EBADF, "no such descriptor: EBADF");
    int file = open("d/f", O_RDONLY);
    check(err_of(inotify_add_watch(file, "d", IN_CREATE)) == EINVAL && err_of(inotify_rm_watch(file, 1)) == EINVAL, "one that isn't inotify: EINVAL");
    close(file);
    check(err_of(inotify_add_watch(fd, "d/f", IN_MODIFY | IN_ONLYDIR)) == ENOTDIR, "IN_ONLYDIR: ENOTDIR for a file");
    check(err_of(inotify_add_watch(fd, "d", IN_CREATE | IN_MASK_CREATE)) == EEXIST, "IN_MASK_CREATE: EEXIST if it's watched");
    check(err_of(inotify_add_watch(fd, "d", IN_CREATE | IN_MASK_CREATE | IN_MASK_ADD)) == EINVAL, "...with IN_MASK_ADD: EINVAL");
    events(fd);
    put("d/new", "");
    expect(fd, "", "watching again changed what for");
    inotify_add_watch(fd, "d", IN_CREATE | IN_MASK_ADD);
    unlink("d/new");
    put("d/new", "");
    expect(fd, "1:DELETE new; 1:CREATE new", "...and IN_MASK_ADD adds to it");
    unlink("d/new");
    char byte;
    check(err_of(write(fd, "x", 1)) == EBADF, "write: EBADF");
    events(fd);
    check(err_of(read(fd, &byte, 1)) == EAGAIN, "read with nothing waiting: EAGAIN");
    check(inotify_add_watch(fd, "/proc/self/status", IN_MODIFY) > 0, "something in /proc can be watched");
    close(plain);
    close(fd);
}

static void files_part(void) {
    int fd = watching("d", IN_ALL_EVENTS);
    check(inotify_add_watch(fd, "d/f", IN_ALL_EVENTS) == 2, "a directory, and a file in it");
    char buf[16];
    int f = open("d/f", O_RDWR);
    expect(fd, "1:OPEN f; 2:OPEN", "open: the directory's first, then the file's");
    read(f, buf, 2);
    expect(fd, "1:ACCESS f; 2:ACCESS", "read");
    pread(f, buf, 2, 0);
    expect(fd, "1:ACCESS f; 2:ACCESS", "pread");
    lseek(f, 0, SEEK_END);
    read(f, buf, 2);
    expect(fd, "", "read at the end");
    write(f, "abc", 3);
    expect(fd, "1:MODIFY f; 2:MODIFY", "write");
    pwrite(f, "abc", 3, 0);
    expect(fd, "1:MODIFY f; 2:MODIFY", "pwrite");
    ftruncate(f, 2);
    expect(fd, "1:MODIFY f; 2:MODIFY", "ftruncate");
    fchmod(f, 0600);
    expect(fd, "1:ATTRIB f; 2:ATTRIB", "fchmod");
    fchown(f, getuid(), getgid());
    expect(fd, "1:ATTRIB f; 2:ATTRIB", "fchown");
    futimens(f, NULL);
    expect(fd, "1:ATTRIB f; 2:ATTRIB", "futimens");
    struct stat st;
    fstat(f, &st), stat("d/f", &st), access("d/f", R_OK);
    expect(fd, "", "stat and access");
    int again = dup(f);
    close(f);
    expect(fd, "", "close, with another descriptor for it");
    close(again);
    expect(fd, "1:CLOSE_WRITE f; 2:CLOSE_WRITE", "the last close, after opening it to write");
    close(open("d/f", O_RDONLY));
    expect(fd, "1:OPEN f; 2:OPEN; 1:CLOSE_NOWRITE f; 2:CLOSE_NOWRITE", "...and to read");
    truncate("d/f", 1);
    expect(fd, "1:MODIFY f; 2:MODIFY", "truncate");
    chmod("d/f", 0644);
    expect(fd, "1:ATTRIB f; 2:ATTRIB", "chmod");
    struct timespec accessed[2] = {{1, 0}, {0, UTIME_OMIT}}, modified[2] = {{0, UTIME_OMIT}, {1, 0}};
    utimensat(AT_FDCWD, "d/f", accessed, 0);
    expect(fd, "1:ACCESS f; 2:ACCESS", "setting only when it was used");
    utimensat(AT_FDCWD, "d/f", modified, 0);
    expect(fd, "1:MODIFY f; 2:MODIFY", "...or only when it changed");
    f = open("d/f", O_WRONLY | O_TRUNC);
    expect(fd, "1:OPEN f; 2:OPEN; 1:MODIFY f; 2:MODIFY", "O_TRUNC");
    char *vectors = "xy";
    write(f, vectors, 0);
    expect(fd, "", "writing nothing");
    close(f);
    events(fd);
    chmod("d", 0755);
    expect(fd, "1:ATTRIB+ISDIR", "chmod of the directory itself");
    symlink("f", "d/l");
    expect(fd, "1:CREATE l", "symlink");
    close(open("d/l", O_RDONLY));
    expect(fd, "1:OPEN f; 2:OPEN; 1:CLOSE_NOWRITE f; 2:CLOSE_NOWRITE", "opened by a link, it's the file's own name");
    check(inotify_add_watch(fd, "d/l", IN_ALL_EVENTS) == 2, "watching a link watches the file");
    check(inotify_add_watch(fd, "d/l", IN_ALL_EVENTS | IN_DONT_FOLLOW) == 3, "...unless IN_DONT_FOLLOW");
    unlink("d/l");
    expect(fd, "3:ATTRIB; 3:DELETE_SELF; 3:IGNORED; 1:DELETE l", "removing the link");
    close(fd);
}

static void names_part(void) {
    int fd = watching("d", IN_ALL_EVENTS);
    inotify_add_watch(fd, "e", IN_ALL_EVENTS);
    int f = open("d/a", O_WRONLY | O_CREAT | O_EXCL, 0644);
    expect(fd, "1:CREATE a; 1:OPEN a", "making a file");
    close(f);
    events(fd);
    inotify_add_watch(fd, "d/a", IN_ALL_EVENTS);
    link("d/a", "e/b");
    expect(fd, "3:ATTRIB; 2:CREATE b", "link");
    unlink("e/b");
    expect(fd, "3:ATTRIB; 2:DELETE b", "removing one of two names");
    rename("d/a", "d/c");
    expect(fd, "1:MOVED_FROM a; 1:MOVED_TO c; 3:MOVE_SELF", "rename");
    rename("d/c", "e/c");
    expect(fd, "1:MOVED_FROM c; 2:MOVED_TO c; 3:MOVE_SELF", "...to another directory");
    check(count == 3 && cookies[0] && cookies[0] == cookies[1] && cookies[2] == 0, "the two halves have a cookie in common");
    unsigned first = cookies[0];
    rename("e/c", "d/a");
    events(fd);
    check(cookies[0] && cookies[0] != first, "...and each rename its own");

    put("e/old", "x");
    inotify_add_watch(fd, "e/old", IN_ALL_EVENTS);
    events(fd);
    rename("d/a", "e/old");
    expect(fd, "1:MOVED_FROM a; 2:MOVED_TO old; 4:ATTRIB; 3:MOVE_SELF; 4:DELETE_SELF; 4:IGNORED", "rename over another file");
    put("d/a", "");
    inotify_add_watch(fd, "d/a", IN_ALL_EVENTS);
    events(fd);
    syscall(SYS_renameat2, AT_FDCWD, "d/a", AT_FDCWD, "e/old", 2);
    expect(fd, "1:MOVED_FROM a; 2:MOVED_TO old; 5:MOVE_SELF; 2:MOVED_FROM old; 1:MOVED_TO a; 3:MOVE_SELF", "swapping two");
    rename("d/a", "d/a");
    expect(fd, "", "a file to its own name");
    unlink("d/a");
    expect(fd, "3:ATTRIB; 3:DELETE_SELF; 3:IGNORED; 1:DELETE a", "unlink");
    check(err_of(inotify_rm_watch(fd, 3)) == EINVAL, "its watch has gone with it");
    unlink("e/old");
    events(fd);
    mkfifo("d/p", 0644);
    expect(fd, "1:CREATE p", "mkfifo");
    unlink("d/p");
    close(fd);
}

static void directories_part(void) {
    int fd = watching("d", IN_ALL_EVENTS);
    mkdir("d/s", 0755);
    expect(fd, "1:CREATE+ISDIR s", "mkdir");
    check(inotify_add_watch(fd, "d/s", IN_ALL_EVENTS) == 2, "watching it");
    put("d/s/f", "");
    expect(fd, "2:CREATE f; 2:OPEN f; 2:CLOSE_WRITE f", "a file in it is only its own business");
    unlink("d/s/f");
    events(fd);
    int dir = open("d/s", O_RDONLY | O_DIRECTORY);
    expect(fd, "1:OPEN+ISDIR s; 2:OPEN+ISDIR", "opening it");
    char buf[4096];
    syscall(SYS_getdents64, dir, buf, sizeof buf);
    expect(fd, "1:ACCESS+ISDIR s; 2:ACCESS+ISDIR", "listing it");
    close(dir);
    expect(fd, "1:CLOSE_NOWRITE+ISDIR s; 2:CLOSE_NOWRITE+ISDIR", "closing it");
    rename("d/s", "d/t");
    expect(fd, "1:MOVED_FROM+ISDIR s; 1:MOVED_TO+ISDIR t; 2:MOVE_SELF", "renaming it");
    put("d/t/f", "");
    expect(fd, "2:CREATE f; 2:OPEN f; 2:CLOSE_WRITE f", "the watch goes with it");
    unlink("d/t/f");
    events(fd);
    rmdir("d/t");
    expect(fd, "2:DELETE_SELF; 2:IGNORED; 1:DELETE+ISDIR t", "rmdir");
    close(fd);
}

static void open_part(void) {
    int fd = watching("d", IN_ALL_EVENTS);
    int f = open("d/a", O_RDWR | O_CREAT, 0644);
    events(fd);
    rename("d/a", "d/b");
    events(fd);
    write(f, "x", 1);
    expect(fd, "1:MODIFY b", "written after a rename: under its new name");
    rename("d/b", "e/b");
    events(fd);
    write(f, "x", 1);
    expect(fd, "", "moved away: not this directory's any more");
    rename("e/b", "d/b");
    inotify_add_watch(fd, "d/b", IN_ALL_EVENTS);
    events(fd);
    unlink("d/b");
    expect(fd, "2:ATTRIB; 1:DELETE b", "removed while it's open");
    write(f, "x", 1);
    expect(fd, "1:MODIFY b; 2:MODIFY", "...and still written to");
    inotify_add_watch(fd, "d", IN_ALL_EVENTS | IN_EXCL_UNLINK);
    write(f, "x", 1);
    expect(fd, "2:MODIFY", "IN_EXCL_UNLINK: not for the directory");
    close(f);
    expect(fd, "2:CLOSE_WRITE; 2:DELETE_SELF; 2:IGNORED", "the last close is the end of it");
    pid_t pid = fork();
    if (pid == 0) {
        put("d/child", "x");
        _exit(0);
    }
    waitpid(pid, NULL, 0);
    expect(fd, "1:CREATE child; 1:OPEN child; 1:MODIFY child; 1:CLOSE_WRITE child", "another process's doing");
    unlink("d/child");
    close(fd);
}

static void reading_part(void) {
    int fd = watching("d", IN_ALL_EVENTS);
    char buf[256] __attribute__((aligned(8)));
    struct inotify_event *e = (void *)buf;
    int f = open("d/f", O_WRONLY), waiting = -1;
    check(ioctl(fd, FIONREAD, &waiting) == 0 && waiting == 32, "FIONREAD: 16 bytes, and the name in 16 more");
    check(err_of(read(fd, buf, 31)) == EINVAL, "no room for the first: EINVAL");
    check(read(fd, buf, 32) == 32 && e->len == 16 && !strcmp(e->name, "f"), "just enough room");
    write(f, "x", 1), fchmod(f, 0644), close(f);
    check(read(fd, buf, 70) == 64, "only whole events are read");
    check(read(fd, buf, sizeof buf) == 32 && e->mask == IN_CLOSE_WRITE, "and the rest after them");
    put("d/a-name-of-16-byt", ""); // 16 letters, so 17 with the zero
    ioctl(fd, FIONREAD, &waiting);
    check(waiting == 3 * 48, "a name and its zero, up to a multiple of 16");
    unlink("d/a-name-of-16-byt");
    events(fd);

    f = open("d/f", O_WRONLY);
    for (int i = 0; i < 5; i++) write(f, "x", 1);
    expect(fd, "1:OPEN f; 1:MODIFY f", "the same thing again and again is one event");
    write(f, "x", 1), fchmod(f, 0644), write(f, "x", 1);
    expect(fd, "1:MODIFY f; 1:ATTRIB f; 1:MODIFY f", "...but not with another between");
    close(f);
    events(fd);

    inotify_rm_watch(fd, 1);
    expect(fd, "1:IGNORED", "inotify_rm_watch");
    inotify_add_watch(fd, "d", IN_ONESHOT | IN_CREATE);
    put("d/x", ""), put("d/y", "");
    expect(fd, "2:CREATE x; 2:IGNORED", "IN_ONESHOT");
    unlink("d/x"), unlink("d/y");
    close(fd);
}

static void nothing(int s) { (void)s; }

static void waiting_part(void) {
    int fd = watching("d", IN_CREATE);
    struct pollfd p = {fd, POLLIN | POLLOUT, 0};
    check(poll(&p, 1, 0) == 0, "poll: nothing yet");
    int ep = epoll_create1(0);
    struct epoll_event ev = {EPOLLIN | EPOLLET, {.u32 = 7}}, out;
    check(epoll_ctl(ep, EPOLL_CTL_ADD, fd, &ev) == 0 && epoll_wait(ep, &out, 1, 0) == 0, "epoll watches it");
    pid_t pid = fork();
    if (pid == 0) {
        usleep(50000);
        put("d/x", "");
        _exit(0);
    }
    check(epoll_wait(ep, &out, 1, 5000) == 1 && out.data.u32 == 7 && out.events == EPOLLIN, "epoll wakes up for an event");
    check(epoll_wait(ep, &out, 1, 0) == 0, "...edge-triggered, once");
    waitpid(pid, NULL, 0);
    put("d/y", "");
    check(epoll_wait(ep, &out, 1, 0) == 1, "...and again for the next");
    check(poll(&p, 1, 0) == 1 && p.revents == POLLIN, "poll: to read, never to write");
    events(fd);
    check(poll(&p, 1, 0) == 0, "all read: nothing");
    unlink("d/x"), unlink("d/y");
    close(ep);

    fcntl(fd, F_SETFL, 0);
    pid = fork();
    if (pid == 0) {
        usleep(50000);
        put("d/x", "");
        _exit(0);
    }
    char buf[256];
    check(read(fd, buf, sizeof buf) == 32, "read waits for one");
    waitpid(pid, NULL, 0);
    unlink("d/x");
    struct sigaction action = {.sa_handler = nothing};
    sigaction(SIGALRM, &action, NULL);
    struct itimerval soon = {{0, 0}, {0, 50000}};
    setitimer(ITIMER_REAL, &soon, NULL);
    check(err_of(read(fd, buf, sizeof buf)) == EINTR, "a signal ends the wait");
    close(fd);
}

static void overflow_part(void) {
    int fd = watching("d", IN_ATTRIB | IN_MODIFY);
    int f = open("d/f", O_WRONLY);
    for (int i = 0; i < 9000; i++) write(f, "x", 1), fchmod(f, 0644), lseek(f, 0, SEEK_SET);
    close(f);
    char *text = events(fd);
    (void)text;
    check(count == 16385, "16384 events are kept, and one that says some were lost");
    if (count != 16385) printf("    got %d\n", count);
    chmod("d/f", 0644);
    expect(fd, "1:ATTRIB f", "it goes on after that");
    close(fd);
    int n = 0, many[200];
    while (n < 200 && (many[n] = inotify_init()) >= 0) n++;
    check(n > 50 && n < 200 && errno == EMFILE, "so many instances for a user, then EMFILE");
    while (n > 0) close(many[--n]);
    check((n = inotify_init()) >= 0, "closed, there's room again");
    close(n);
}

int main(int argc, char **argv) {
    static const struct { const char *name; void (*run)(void); } parts[] = {
        {"calls", calls_part}, {"files", files_part}, {"names", names_part}, {"directories", directories_part},
        {"open", open_part}, {"reading", reading_part}, {"waiting", waiting_part}, {"overflow", overflow_part},
    };
    umask(022);
    system("rm -rf inotifytest.dir");
    if (mkdir("inotifytest.dir", 0755) != 0 || chdir("inotifytest.dir") != 0) return 2;
    for (unsigned i = 0; i < sizeof parts / sizeof parts[0]; i++) {
        int chosen = 0;
        for (int a = 1; a < argc; a++) chosen |= strcmp(argv[a], parts[i].name) == 0;
        if (argc > 1 && !chosen) continue;
        mkdir("d", 0755), mkdir("e", 0755);
        put("d/f", "hello");
        parts[i].run();
        unlink("d/f");
        check(rmdir("d") == 0 && rmdir("e") == 0, "everything it made is gone");
    }
    chdir("..");
    rmdir("inotifytest.dir");
    puts(failures ? "inotifytest: FAILED" : "inotifytest: OK");
    return failures != 0;
}
