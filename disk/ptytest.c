// ptytest: pseudo-terminals (pty.md): opening and unlocking them,
// /dev/pts, what goes through them each way, hanging up at either end,
// poll and epoll, controlling terminals and job control, and a shell on
// one. Prints one line per check and "ptytest: OK" if every one passed.
// `ptytest NAME` runs one part. Needs /dev/pts and a shell.
#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pty.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/sysmacros.h>
#include <sys/wait.h>
#include <termios.h>
#include <time.h>
#include <unistd.h>

#ifndef TIOCGPTPEER
#define TIOCGPTPEER 0x5441
#endif
#ifndef TIOCGPTLCK
#define TIOCGPTLCK 0x80045439
#endif

static int *failures; // shared with the children
#define CHECK(ok, what) check((errno = 0, ok), what)
#define FAILS(call, error, what) CHECK((call) == -1 && errno == (error), what)
static void check(int ok, const char *what) {
    int e = errno;
    printf("ptytest: %-66s %s", what, ok ? "ok\n" : "FAILED");
    if (!ok) printf(" (%s)\n", strerror(e)), ++*failures;
    fflush(stdout);
}
static void ms(int n) { struct timespec t = {n / 1000, n % 1000 * 1000000L}; nanosleep(&t, NULL); }

static char name[64];
// A new pty, unlocked, its terminal's name in `name`.
static int master(void) {
    int m = open("/dev/ptmx", O_RDWR | O_NOCTTY), n = -1, off = 0;
    if (m < 0 || ioctl(m, TIOCSPTLCK, &off) || ioctl(m, TIOCGPTN, &n)) return -1;
    snprintf(name, sizeof name, "/dev/pts/%d", n);
    return m;
}
static int pair(int *slave) {
    int m = master();
    *slave = open(name, O_RDWR | O_NOCTTY);
    return m;
}
static void raw(int fd) {
    struct termios t;
    tcgetattr(fd, &t);
    cfmakeraw(&t);
    tcsetattr(fd, TCSANOW, &t);
}
static char got[70000];
// What can be read from `fd` within `wait` ms of the last of it.
static const char *all(int fd, int wait) {
    size_t n = 0;
    struct pollfd p = {fd, POLLIN, 0};
    while (n < sizeof got - 1 && poll(&p, 1, wait) > 0 && p.revents & POLLIN) {
        ssize_t r = read(fd, got + n, sizeof got - 1 - n);
        if (r <= 0) break;
        n += r;
    }
    got[n] = 0;
    return got;
}
static int shows(int fd, const char *text) { return !strcmp(all(fd, 60), text); }
static int gets_line(int fd, const char *text) {
    ssize_t n = read(fd, got, sizeof got - 1);
    got[n < 0 ? 0 : n] = 0;
    return n == (ssize_t)strlen(text) && !strcmp(got, text);
}
// (Linux handles what's typed a moment later.)
static int type(int fd, const char *text) {
    int ok = write(fd, text, strlen(text)) == (ssize_t)strlen(text);
    ms(5);
    return ok;
}
static int events(int fd) {
    struct pollfd p = {fd, POLLIN | POLLOUT, 0};
    poll(&p, 1, 0);
    return p.revents;
}
static int listed(const char *path) {
    DIR *d = opendir("/dev/pts");
    struct dirent *e;
    int found = 0;
    while (d && (e = readdir(d))) found |= !strcmp(e->d_name, strrchr(path, '/') + 1);
    if (d) closedir(d);
    return found;
}

// ---- Opening them.

static void open_part(void) {
    int m = open("/dev/ptmx", O_RDWR | O_NOCTTY), n = -1, v = 0;
    CHECK(m >= 0, "open /dev/ptmx");
    CHECK(ioctl(m, TIOCGPTN, &n) == 0 && n >= 0, "TIOCGPTN: its number");
    snprintf(name, sizeof name, "/dev/pts/%d", n);
    struct stat st;
    CHECK(stat(name, &st) == 0 && S_ISCHR(st.st_mode), "/dev/pts/N is there");
    CHECK(major(st.st_rdev) == 136 && (int)minor(st.st_rdev) == n && st.st_uid == geteuid(), "...its device is 136:N, and it's ours");
    CHECK((st.st_mode & 0607) == 0600, "...and nobody else's to read");
    CHECK(listed(name), "...and listed");
    CHECK(ioctl(m, TIOCGPTLCK, &v) == 0 && v == 1, "TIOCGPTLCK: locked");
    FAILS(open(name, O_RDWR | O_NOCTTY), EIO, "opening it while locked: EIO");
    v = 0;
    CHECK(ioctl(m, TIOCSPTLCK, &v) == 0 && ioctl(m, TIOCGPTLCK, &v) == 0 && v == 0, "TIOCSPTLCK unlocks it");
    fcntl(m, F_SETFL, O_NONBLOCK);
    FAILS(read(m, got, 1), EAGAIN, "reading from the master: nothing yet");
    fcntl(m, F_SETFL, 0);
    int s = open(name, O_RDWR | O_NOCTTY);
    CHECK(s >= 0 && isatty(s) && isatty(m), "then it opens, and both ends are terminals");
    struct stat fst;
    CHECK(fstat(s, &fst) == 0 && fst.st_rdev == st.st_rdev && fst.st_ino == st.st_ino && fst.st_dev == st.st_dev, "fstat and stat agree");
    CHECK(ttyname(s) && !strcmp(ttyname(s), name), "ttyname");
    CHECK(ptsname(m) && !strcmp(ptsname(m), name), "ptsname");
    CHECK(chmod(name, 0600) == 0 && fstat(s, &fst) == 0 && (fst.st_mode & 0777) == 0600, "chmod");
    CHECK(fchmod(s, 0622) == 0 && stat(name, &st) == 0 && (st.st_mode & 0777) == 0622, "fchmod");
    int s2 = ioctl(m, TIOCGPTPEER, O_RDWR | O_NOCTTY);
    CHECK(s2 >= 0 && fstat(s2, &fst) == 0 && fst.st_rdev == st.st_rdev, "TIOCGPTPEER opens it from the master");
    FAILS(ioctl(s, TIOCGPTN, &n), ENOTTY, "TIOCGPTN on the terminal: ENOTTY");
    CHECK(unlink(name) == -1 && (errno == EPERM || errno == EACCES), "unlink: EPERM (EACCES if not root)");
    FAILS(open(name, O_RDWR | O_CREAT | O_EXCL, 0600), EEXIST, "O_EXCL: EEXIST");
    FAILS(lseek(s, 0, SEEK_SET), ESPIPE, "lseek: ESPIPE");
    int other = master();
    CHECK(other >= 0 && strcmp(name, ptsname(m)), "another gets another number");
    close(other);
    FAILS(open(name, O_RDWR | O_NOCTTY), ENOENT, "closed, it's gone: ENOENT");
    CHECK(!listed(name), "...and not listed");
    int again = master();
    CHECK(again >= 0 && access(name, F_OK) == 0, "...and its number is used again");
    close(again);
    chdir("/dev/pts");
    CHECK(stat("../null", &st) == 0 && st.st_rdev == makedev(1, 3) && stat(".", &st) == 0 && S_ISDIR(st.st_mode), "/dev/pts as the current directory");
    chdir("/");
    close(s), close(s2), close(m);
}

// ---- What goes through.

static void data_part(void) {
    int s, m = pair(&s);
    struct termios t;
    CHECK(tcgetattr(s, &t) == 0 && t.c_lflag & ICANON && t.c_lflag & ECHO && t.c_oflag & ONLCR && t.c_iflag & ICRNL, "it starts with the usual settings");
    write(s, "one\ntwo", 7);
    CHECK(shows(m, "one\r\ntwo"), "output: newlines get a carriage return");
    type(m, "hello\r");
    CHECK(gets_line(s, "hello\n"), "input: a line, Enter as a newline");
    CHECK(shows(m, "hello\r\n"), "...and echoed");
    type(m, "ab\177c\027word\r");
    CHECK(gets_line(s, "word\n"), "Backspace and Ctrl+W edit it");
    CHECK(shows(m, "ab\b \bc\b \b\b \bword\r\n"), "...and what's shown");
    type(m, "x\ty\004");
    CHECK(gets_line(s, "x\ty"), "Ctrl+D ends a line");
    type(m, "\004");
    CHECK(read(s, got, 10) == 0, "...and by itself is end of file");
    all(m, 60);
    int n = -1;
    type(m, "abc");
    CHECK(ioctl(s, FIONREAD, &n) == 0 && n == 0, "an unfinished line can't be read");
    type(m, "\r");
    CHECK(ioctl(s, FIONREAD, &n) == 0 && n == 4, "...a finished one can: FIONREAD");
    CHECK(ioctl(m, FIONREAD, &n) == 0 && n == 5, "FIONREAD on the master");
    CHECK(tcflush(s, TCIFLUSH) == 0 && ioctl(s, FIONREAD, &n) == 0 && n == 0, "tcflush throws it away");
    all(m, 60);
    char line[4001];
    memset(line, 'l', 4000);
    line[4000] = '\r';
    CHECK(write(m, line, 4001) == 4001 && read(s, got, sizeof got) == 4001 && got[3999] == 'l' && got[4000] == '\n', "a line of 4000 characters");
    all(m, 60);
    // Settings, from either end.
    tcgetattr(s, &t);
    t.c_iflag |= IUTF8;
    tcsetattr(s, TCSANOW, &t);
    type(m, "a\303\251\177\r");
    CHECK(gets_line(s, "a\n"), "IUTF8: Backspace takes a whole character");
    CHECK(shows(m, "a\303\251\b \b\r\n"), "...on the screen too");
    t.c_oflag |= XTABS;
    tcsetattr(s, TCSANOW, &t);
    write(s, "ab\tc\n\t", 6);
    CHECK(shows(m, "ab      c\r\n        "), "XTABS: tabs as spaces");
    write(s, "\n", 1), all(m, 60);
    t.c_oflag = 0;
    CHECK(tcsetattr(m, TCSANOW, &t) == 0 && tcgetattr(s, &t) == 0 && t.c_oflag == 0, "the master changes the terminal's settings");
    write(s, "a\nb\t", 4);
    CHECK(shows(m, "a\nb\t"), "without OPOST output is left alone");
    // Ctrl+S.
    type(m, "\023");
    fcntl(s, F_SETFL, O_NONBLOCK);
    FAILS(write(s, "held", 4), EAGAIN, "Ctrl+S holds output back");
    CHECK(!(events(s) & POLLOUT), "...and poll knows");
    type(m, "\021");
    CHECK(write(s, "free", 4) == 4 && shows(m, "free"), "...until Ctrl+Q");
    CHECK(tcflow(s, TCOOFF) == 0 && write(s, "x", 1) == -1 && errno == EAGAIN && tcflow(s, TCOON) == 0 && write(s, "x", 1) == 1, "tcflow does the same");
    all(m, 60);
    // Raw, and a lot of it.
    fcntl(s, F_SETFL, 0);
    raw(s);
    type(m, "\003\004\r");
    CHECK(gets_line(s, "\003\004\r"), "raw: every byte as it is");
    CHECK(shows(m, ""), "...and not echoed");
    fcntl(s, F_SETFL, O_NONBLOCK);
    FAILS(read(s, got, 1), EAGAIN, "nothing typed, O_NONBLOCK: EAGAIN");
    int total = 0, r;
    while ((r = write(s, got, 1000)) > 0 && total < 1000000) total += r;
    CHECK(r == -1 && total >= 4096, "output nobody reads fills up");
    CHECK(!(events(s) & POLLOUT), "...and there's no room, says poll");
    CHECK(tcflush(s, TCOFLUSH) == 0, "tcflush of the output");
    all(m, 60);
    fcntl(s, F_SETFL, 0);
    static unsigned char big[60000];
    for (int i = 0; i < 60000; i++) big[i] = i * 7 + i / 251;
    for (int back = 0; back < 2; back++) {
        int from = back ? m : s, to = back ? s : m, bad = 0;
        pid_t pid = fork();
        if (pid == 0) _exit(write(from, big, sizeof big) != sizeof big);
        for (total = 0; total < 60000 && (r = read(to, got, 5000)) > 0; total += r) bad |= memcmp(got, big + total, r);
        waitpid(pid, &r, 0);
        CHECK(total == 60000 && !bad && r == 0, back ? "...and to it" : "60,000 bytes from the terminal, waiting for room");
    }
    close(s), close(m);
}

// ---- Hanging up.

static void hangup_part(void) {
    int s, m = pair(&s), n;
    write(s, "last", 4);
    close(s);
    CHECK(events(m) & POLLHUP && events(m) & POLLIN, "terminal closed: the master has POLLHUP, and what's left");
    CHECK(read(m, got, 10) == 4 && !memcmp(got, "last", 4), "...which it can read");
    FAILS(read(m, got, 10), EIO, "...and then EIO");
    CHECK(type(m, "early\r") && gets_line(m, "early\r\n"), "typing on it still works, and is echoed");
    s = open(name, O_RDWR | O_NOCTTY);
    CHECK(s >= 0 && !(events(m) & POLLHUP), "opened again, it's as before");
    CHECK(gets_line(s, "early\n"), "...with what was typed");
    CHECK(write(s, "x", 1) == 1 && read(m, got, 10) == 1, "...and works");
    int s2 = dup(s);
    close(s);
    CHECK(!(events(m) & POLLHUP), "a copy keeps it open");
    pid_t pid = fork();
    if (pid == 0) {
        close(m);
        _exit(read(s2, got, 10) != -1 || errno != EIO);
    }
    ms(50);
    close(m);
    waitpid(pid, &n, 0);
    CHECK(n == 0, "master closed: a waiting read gets EIO");
    CHECK(read(s2, got, 10) == 0, "...the next one end of file");
    FAILS(write(s2, "x", 1), EIO, "writing: EIO");
    struct termios t;
    FAILS(tcgetattr(s2, &t), EIO, "tcgetattr: EIO");
    CHECK((events(s2) & (POLLIN | POLLOUT | POLLHUP | POLLERR)) == (POLLIN | POLLOUT | POLLHUP | POLLERR), "poll: everything");
    FAILS(open(name, O_RDWR | O_NOCTTY), ENOENT, "and its name is gone");
    close(s2);
}

// ---- poll and epoll.

static void poll_part(void) {
    int s, m = pair(&s);
    raw(s);
    CHECK(events(m) == POLLOUT && events(s) == POLLOUT, "idle: both ends can be written");
    write(s, "x", 1);
    CHECK(events(m) == (POLLIN | POLLOUT), "output: the master can read");
    type(m, "y");
    CHECK(events(s) == (POLLIN | POLLOUT), "input: the terminal can");
    read(m, got, 10), read(s, got, 10);
    int e = epoll_create1(0);
    struct epoll_event ev = {EPOLLIN | EPOLLET, {0}}, out[4];
    epoll_ctl(e, EPOLL_CTL_ADD, m, &ev);
    CHECK(epoll_wait(e, out, 4, 0) == 0, "epoll on the master: nothing");
    pid_t pid = fork();
    if (pid == 0) ms(50), write(s, "z", 1), _exit(0);
    CHECK(epoll_wait(e, out, 4, 2000) == 1 && out[0].events == EPOLLIN, "...output wakes it");
    CHECK(epoll_wait(e, out, 4, 0) == 0, "...once, edge-triggered");
    write(s, "z", 1);
    CHECK(epoll_wait(e, out, 4, 1000) == 1, "...and more again");
    waitpid(pid, NULL, 0);
    read(m, got, 10);
    close(s);
    CHECK(epoll_wait(e, out, 4, 1000) == 1 && out[0].events & EPOLLHUP, "...and hanging up");
    close(e), close(m);
}

// ---- Controlling terminals and job control.

static volatile sig_atomic_t seen[65];
static void note(int sig) { seen[sig]++; }
static void watch(int sig) {
    struct sigaction a = {.sa_handler = note};
    sigaction(sig, &a, NULL);
}
static int wait_for(int sig) {
    for (int i = 0; i < 200 && !seen[sig]; i++) ms(10);
    return seen[sig];
}
static void session_leader(int m) {
    char tty[64];
    int n;
    strcpy(tty, name);
    FAILS(open("/dev/tty", O_RDWR), ENXIO, "a new session has no /dev/tty: ENXIO");
    int s = open(tty, O_RDWR | O_NOCTTY);
    FAILS(open("/dev/tty", O_RDWR), ENXIO, "...nor by opening one with O_NOCTTY");
    FAILS(tcgetpgrp(s), ENOTTY, "tcgetpgrp: ENOTTY");
    FAILS(tcgetsid(s), ENOTTY, "tcgetsid: ENOTTY");
    CHECK(ioctl(s, TIOCSCTTY, 0) == 0 && ioctl(s, TIOCSCTTY, 0) == 0, "TIOCSCTTY makes it the controlling terminal");
    CHECK(tcgetpgrp(s) == getpid() && tcgetsid(s) == getpid(), "...of this session and group");
    CHECK(tcgetpgrp(m) == getpid(), "...which the master sees too");
    CHECK((n = open("/dev/tty", O_RDWR)) >= 0 && write(n, "via tty", 7) == 7 && shows(m, "via tty"), "/dev/tty is it");
    close(n);
    int s2, m2 = pair(&s2);
    FAILS(ioctl(s2, TIOCSCTTY, 0), EPERM, "a second one: EPERM");
    close(s2), close(m2);
    // Keys that send signals.
    watch(SIGINT), watch(SIGQUIT), watch(SIGWINCH), watch(SIGHUP), watch(SIGCONT);
    signal(SIGTTOU, SIG_IGN);
    type(m, "lost"), type(m, "\003");
    CHECK(wait_for(SIGINT), "Ctrl+C: SIGINT");
    CHECK(shows(m, "lost^C"), "...shown as ^C");
    CHECK(ioctl(s, FIONREAD, &n) == 0 && n == 0, "...and what was typed is gone");
    type(m, "\034");
    CHECK(wait_for(SIGQUIT), "Ctrl+\\: SIGQUIT");
    struct winsize w = {40, 132, 0, 0}, now = {0};
    CHECK(ioctl(m, TIOCSWINSZ, &w) == 0 && wait_for(SIGWINCH), "a new size from the master: SIGWINCH");
    CHECK(ioctl(s, TIOCGWINSZ, &now) == 0 && now.ws_row == 40 && now.ws_col == 132, "...and TIOCGWINSZ has it");
    seen[SIGWINCH] = 0;
    ioctl(m, TIOCSWINSZ, &w);
    ms(30);
    CHECK(!seen[SIGWINCH], "...the same size again: none");
    // A background job.
    pid_t job = fork();
    if (job == 0) {
        setpgid(0, 0);
        signal(SIGTTIN, SIG_DFL), signal(SIGCONT, SIG_DFL);
        ms(50);
        _exit(!gets_line(s, "for the job\n"));
    }
    setpgid(job, job);
    CHECK(waitpid(job, &n, WUNTRACED) == job && WIFSTOPPED(n) && WSTOPSIG(n) == SIGTTIN, "a background read: SIGTTIN");
    CHECK(tcsetpgrp(s, job) == 0 && tcgetpgrp(m) == job, "tcsetpgrp");
    seen[SIGINT] = 0;
    kill(-job, SIGCONT);
    type(m, "for the job\r");
    CHECK(waitpid(job, &n, 0) == job && n == 0, "...in the foreground it reads");
    tcsetpgrp(s, getpid());
    job = fork();
    if (job == 0) {
        setpgid(0, 0);
        signal(SIGINT, SIG_DFL), signal(SIGTSTP, SIG_DFL);
        for (;;) pause();
    }
    setpgid(job, job);
    tcsetpgrp(s, job);
    ms(30);
    type(m, "\032");
    CHECK(waitpid(job, &n, WUNTRACED) == job && WIFSTOPPED(n) && WSTOPSIG(n) == SIGTSTP, "Ctrl+Z stops the foreground job");
    kill(-job, SIGCONT);
    type(m, "\003");
    CHECK(waitpid(job, &n, 0) == job && WIFSIGNALED(n) && WTERMSIG(n) == SIGINT && !seen[SIGINT], "Ctrl+C ends it, and only it");
    tcsetpgrp(s, getpid());
    FAILS(tcsetpgrp(s, 999999), ESRCH, "tcsetpgrp of no group: ESRCH");
    all(m, 60);
    // Giving it up, and getting it back by opening it.
    seen[SIGHUP] = seen[SIGCONT] = 0;
    CHECK(ioctl(s, TIOCNOTTY) == 0 && wait_for(SIGHUP) && wait_for(SIGCONT), "TIOCNOTTY: SIGHUP and SIGCONT");
    FAILS(open("/dev/tty", O_RDWR), ENXIO, "...and no /dev/tty");
    n = open(tty, O_RDWR);
    CHECK(n >= 0 && tcgetsid(n) == getpid(), "opening it without O_NOCTTY takes it back");
    close(n);
    // The far end hangs up.
    seen[SIGHUP] = seen[SIGCONT] = 0;
    close(m);
}
static void session_part(void) {
    int m = master(), n;
    pid_t pid = fork();
    if (pid == 0) {
        setsid();
        session_leader(m);
        _exit(0);
    }
    waitpid(pid, &n, 0);
    if (n) CHECK(0, "the session's leader ended by itself");
    close(m);
    // The master's owner goes: SIGHUP for the leader, then for its job.
    int s, report[2];
    m = pair(&s);
    pipe(report);
    pid = fork();
    if (pid == 0) {
        close(m);
        setsid();
        ioctl(s, TIOCSCTTY, 0);
        watch(SIGHUP);
        signal(SIGTTOU, SIG_IGN);
        pid_t job = fork();
        if (job == 0) {
            setpgid(0, 0);
            tcsetpgrp(s, getpid());
            write(report[1], "r", 1);
            wait_for(SIGHUP);
            write(report[1], seen[SIGHUP] ? "j" : "-", 1);
            _exit(0);
        }
        wait_for(SIGHUP);
        write(report[1], seen[SIGHUP] ? "l" : "-", 1);
        ms(50);
        _exit(0);
    }
    close(s), close(report[1]);
    read(report[0], got, 1);
    close(m);
    CHECK(read(report[0], got, 1) == 1 && got[0] == 'l', "master closed: the session's leader gets SIGHUP");
    CHECK(read(report[0], got, 1) == 1 && got[0] == 'j', "...and the foreground job when the leader ends");
    waitpid(pid, NULL, 0);
    close(report[0]);
}

// ---- A shell on one.

static void shell_part(void) {
    int m, n;
    struct winsize w = {30, 100, 0, 0};
    pid_t pid = forkpty(&m, NULL, NULL, &w);
    if (pid == 0) {
        execl("/bin/sh", "sh", "-c", "test -t 0 && tty; stty size; read x; echo \"got $x\"; exec sleep 30", (char *)NULL);
        _exit(1);
    }
    CHECK(pid > 0, "forkpty");
    snprintf(name, sizeof name, "%s\r\n30 100\r\n", ptsname(m));
    CHECK(!strcmp(all(m, 1500), name), "a shell on it knows its name and size");
    type(m, "typed\r");
    CHECK(!strcmp(all(m, 500), "typed\r\ngot typed\r\n"), "...and reads what's typed");
    type(m, "\003");
    CHECK(waitpid(pid, &n, 0) == pid && WIFSIGNALED(n) && WTERMSIG(n) == SIGINT, "Ctrl+C ends it");
    close(m);
}

// ---- /proc/<pid>/fd.

static void proc_part(void) {
    int s, m = pair(&s), p[2];
    char path[64], to[200];
    snprintf(path, sizeof path, "/proc/self/fd/%d", s);
    ssize_t n = readlink(path, to, sizeof to - 1);
    to[n < 0 ? 0 : n] = 0;
    CHECK(!strcmp(to, name), "/proc/self/fd/N names the terminal");
    struct stat st;
    CHECK(lstat(path, &st) == 0 && S_ISLNK(st.st_mode) && stat(path, &st) == 0 && S_ISCHR(st.st_mode), "...as a symbolic link to it");
    int again = open(path, O_RDWR | O_NOCTTY);
    CHECK(again >= 0 && write(again, "x", 1) == 1 && read(m, got, 9) == 1, "...which opens it");
    close(again);
    pipe(p);
    snprintf(path, sizeof path, "/proc/%d/fd/%d", getpid(), p[0]);
    n = readlink(path, to, sizeof to - 1);
    CHECK(n > 6 && !memcmp(to, "pipe:[", 6), "a pipe has a name of its own");
    close(p[0]), close(p[1]);
    FAILS(readlink(path, to, sizeof to), ENOENT, "a closed one isn't there: ENOENT");
    DIR *d = opendir("/proc/self/fd");
    struct dirent *e;
    int found = 0;
    while (d && (e = readdir(d))) found += atoi(e->d_name) == s && e->d_type == DT_LNK;
    CHECK(found == 1, "/proc/self/fd lists them");
    if (d) closedir(d);
    close(s), close(m);
}

int main(int argc, char **argv) {
    static const struct { const char *name; void (*run)(void); } parts[] = {
        {"open", open_part}, {"data", data_part}, {"hangup", hangup_part}, {"poll", poll_part},
        {"session", session_part}, {"shell", shell_part}, {"proc", proc_part},
    };
    failures = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    for (unsigned i = 0; i < sizeof parts / sizeof parts[0]; i++) {
        if (argc > 1 && strcmp(argv[1], parts[i].name)) continue;
        parts[i].run();
    }
    if (*failures == 0) printf("ptytest: OK\n");
    return *failures != 0;
}
