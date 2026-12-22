// locktest: fcntl's record locks (src/locks.rs): ranges, who may share
// what, splitting and joining, F_GETLK, what gives them up (closing any
// descriptor, exit, not fork or exec), waiting, deadlocks, and the F_OFD_
// kind. Works on a file `locktest.f` it makes and removes. Prints one line
// per check and "locktest: OK" if every one passed; `locktest NAME` runs
// one part. (`flock` is in fstest.) It all passes on Linux too.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/file.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static int failures;

static void check(int ok, const char *what) {
    printf("locktest: %-58s %s\n", what, ok ? "ok" : "FAILED");
    fflush(stdout);
    if (!ok) failures++;
}

static int op(int fd, int cmd, int type, int whence, long start, long len) {
    struct flock l = {.l_type = type, .l_whence = whence, .l_start = start, .l_len = len};
    return fcntl(fd, cmd, &l) == 0 ? 0 : errno;
}
static int set(int fd, int type, long start, long len) { return op(fd, F_SETLK, type, SEEK_SET, start, len); }

static int fresh(void) {
    int fd = open("locktest.f", O_RDWR | O_CREAT | O_TRUNC, 0644);
    write(fd, "0123456789", 10);
    return fd;
}

// What a child process finds when it asks for a lock: "R 5+10 pid" and so
// on for what's in the way, "free" for nothing.
static char seen[100];
static pid_t asker_parent;
static const char *others(int type, long start, long len) {
    int ends[2];
    pipe(ends);
    asker_parent = getpid();
    if (fork() == 0) {
        int fd = open("locktest.f", O_RDWR);
        struct flock l = {.l_type = type, .l_whence = SEEK_SET, .l_start = start, .l_len = len};
        char text[100];
        if (fcntl(fd, F_GETLK, &l) != 0) {
            snprintf(text, sizeof text, "error %d", errno);
        } else if (l.l_type == F_UNLCK) {
            strcpy(text, "free");
        } else {
            snprintf(text, sizeof text, "%c %ld+%ld%s", l.l_type == F_RDLCK ? 'R' : 'W', (long)l.l_start, (long)l.l_len,
                     l.l_pid == asker_parent ? "" : l.l_pid == -1 ? " open" : " other");
        }
        write(ends[1], text, strlen(text) + 1);
        _exit(0);
    }
    close(ends[1]);
    memset(seen, 0, sizeof seen);
    read(ends[0], seen, sizeof seen - 1);
    close(ends[0]);
    wait(NULL);
    return seen;
}
#define SEEN(type, start, len, want, what) \
    do { \
        const char *got = others(type, start, len); \
        check(strcmp(got, want) == 0, what); \
        if (strcmp(got, want)) printf("    got \"%s\", not \"%s\"\n", got, want); \
    } while (0)

static void ranges_part(void) {
    int fd = fresh();
    check(set(fd, F_WRLCK, 10, 10) == 0, "a lock on bytes 10 to 19");
    SEEN(F_RDLCK, 0, 0, "W 10+10", "another process sees it, and whose it is");
    SEEN(F_WRLCK, 0, 10, "free", "...and that what's before it is free");
    SEEN(F_WRLCK, 20, 0, "free", "...and after");
    SEEN(F_WRLCK, 19, 1, "W 10+10", "...but not its last byte");
    check(set(fd, F_RDLCK, 10, 10) == 0, "its owner can change it to a shared one");
    SEEN(F_RDLCK, 10, 1, "free", "...which others can share");
    SEEN(F_WRLCK, 10, 1, "R 10+10", "...but not write under");
    set(fd, F_WRLCK, 0, 100);
    check(set(fd, F_UNLCK, 40, 20) == 0, "unlocking the middle");
    SEEN(F_WRLCK, 0, 0, "W 0+40", "...leaves what's before");
    SEEN(F_WRLCK, 40, 0, "W 60+40", "...and after");
    SEEN(F_WRLCK, 40, 20, "free", "...and nothing between");
    set(fd, F_WRLCK, 40, 20);
    SEEN(F_WRLCK, 50, 1, "W 0+100", "filling it joins them");
    set(fd, F_RDLCK, 30, 10);
    SEEN(F_WRLCK, 35, 1, "R 30+10", "a shared piece in an exclusive one");
    SEEN(F_RDLCK, 35, 100, "W 40+60", "...stands between two of the other kind");
    set(fd, F_UNLCK, 0, 0);
    SEEN(F_WRLCK, 0, 0, "free", "unlocking everything");

    set(fd, F_WRLCK, 5, 0);
    SEEN(F_RDLCK, 1000000, 1, "W 5+0", "length 0 is to the end, however far");
    set(fd, F_UNLCK, 0, 0);
    lseek(fd, 4, SEEK_SET);
    op(fd, F_SETLK, F_WRLCK, SEEK_CUR, 2, 3);
    SEEN(F_WRLCK, 0, 0, "W 6+3", "from the current position");
    set(fd, F_UNLCK, 0, 0);
    op(fd, F_SETLK, F_WRLCK, SEEK_END, -3, 1);
    SEEN(F_WRLCK, 0, 0, "W 7+1", "from the end");
    set(fd, F_UNLCK, 0, 0);
    set(fd, F_WRLCK, 10, -4);
    SEEN(F_WRLCK, 0, 0, "W 6+4", "a negative length is what's before");
    close(fd);
}

static void errors_part(void) {
    int fd = fresh(), reader = open("locktest.f", O_RDONLY), writer = open("locktest.f", O_WRONLY);
    check(set(reader, F_WRLCK, 0, 1) == EBADF, "an exclusive lock needs it open for writing: EBADF");
    check(set(writer, F_RDLCK, 0, 1) == EBADF, "a shared one for reading: EBADF");
    check(set(reader, F_RDLCK, 0, 1) == 0 && set(writer, F_WRLCK, 0, 1) == 0, "...and either will do for its own");
    check(set(99, F_RDLCK, 0, 1) == EBADF, "not open: EBADF");
    check(set(fd, 7, 0, 1) == EINVAL, "no such kind: EINVAL");
    check(op(fd, F_SETLK, F_RDLCK, 9, 0, 1) == EINVAL, "no such whence: EINVAL");
    check(set(fd, F_RDLCK, -1, 1) == EINVAL, "before the start: EINVAL");
    check(set(fd, F_RDLCK, 3, -4) == EINVAL, "...by a negative length: EINVAL");
    check(set(fd, F_RDLCK, 0x7fffffffffffffff, 2) == EOVERFLOW, "past the last byte there can be: EOVERFLOW");
    check(op(fd, F_GETLK, F_UNLCK, SEEK_SET, 0, 1) == EINVAL, "F_GETLK for F_UNLCK: EINVAL");
    check(fcntl(fd, F_SETLK, (void *)8) == -1 && errno == EFAULT, "a bad pointer: EFAULT");
    struct flock l = {.l_type = F_WRLCK, .l_whence = SEEK_CUR, .l_start = 3, .l_len = 9, .l_pid = 77};
    check(fcntl(fd, F_GETLK, &l) == 0 && l.l_type == F_UNLCK && l.l_whence == SEEK_CUR && l.l_start == 3 && l.l_len == 9 && l.l_pid == 77,
          "F_GETLK with nothing in the way changes only the kind");
    close(fd), close(reader), close(writer);
}

static void close_part(void) {
    int a = fresh(), b = open("locktest.f", O_RDONLY);
    set(a, F_WRLCK, 0, 5);
    check(set(b, F_RDLCK, 3, 5) == 0, "a process's own locks never stop it");
    SEEN(F_WRLCK, 0, 0, "W 0+3", "...whichever descriptor they came by");
    close(b);
    SEEN(F_WRLCK, 0, 0, "free", "closing any descriptor of the file gives them all up");
    set(a, F_WRLCK, 0, 5);
    b = open("locktest.f", O_RDONLY);
    int other = open("/dev/null", O_RDONLY);
    dup2(other, b);
    SEEN(F_WRLCK, 0, 0, "free", "...so does dup2 over one");
    close(b), close(other);
    set(a, F_WRLCK, 0, 5);
    if (fork() == 0) {
        int fd = open("locktest.f", O_RDWR);
        int no = set(a, F_WRLCK, 0, 5) == EAGAIN && set(fd, F_RDLCK, 4, 1) == EAGAIN;
        close(a);
        _exit(no);
    }
    int status;
    wait(&status);
    check(WEXITSTATUS(status) == 1, "a forked child doesn't have them: EAGAIN");
    SEEN(F_WRLCK, 0, 0, "W 0+5", "...and its closing doesn't touch its parent's");
    if (fork() == 0) {
        set(a, F_RDLCK, 50, 5);
        _exit(0);
    }
    wait(NULL);
    SEEN(F_WRLCK, 50, 0, "free", "exiting gives them up");
    close(a);

    // Through execve: this program again, holding a lock.
    pid_t child = fork();
    if (child == 0) {
        int fd = open("locktest.f", O_RDWR);
        set(fd, F_WRLCK, 0, 5);
        execl("/proc/self/exe", "locktest", "--hold", (char *)NULL);
        execl("/locktest", "locktest", "--hold", (char *)NULL);
        _exit(1);
    }
    usleep(400000);
    SEEN(F_WRLCK, 0, 0, "W 0+5 other", "execve keeps them");
    kill(child, SIGKILL);
    waitpid(child, NULL, 0);
    SEEN(F_WRLCK, 0, 0, "free", "being killed gives them up");
}

static long now_ms(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec * 1000 + t.tv_nsec / 1000000;
}
static void on_alarm(int sig) { (void)sig; }

static void wait_part(void) {
    int fd = fresh(), ends[2];
    pipe(ends);
    if (fork() == 0) {
        set(fd, F_WRLCK, 0, 10);
        write(ends[1], "x", 1);
        usleep(200000);
        set(fd, F_UNLCK, 0, 5);
        usleep(200000);
        _exit(0);
    }
    char c;
    read(ends[0], &c, 1);
    long start = now_ms();
    check(op(fd, F_SETLKW, F_WRLCK, SEEK_SET, 0, 3) == 0 && now_ms() - start >= 100, "F_SETLKW waits for an unlock");
    check(op(fd, F_SETLKW, F_WRLCK, SEEK_SET, 5, 3) == 0 && now_ms() - start >= 300, "...and for an exit");
    wait(NULL);
    set(fd, F_UNLCK, 0, 0);

    pid_t child = fork();
    if (child == 0) {
        set(fd, F_WRLCK, 0, 10);
        write(ends[1], "x", 1);
        pause();
    }
    read(ends[0], &c, 1);
    struct sigaction action = {.sa_handler = on_alarm};
    sigaction(SIGALRM, &action, NULL);
    ualarm(100000, 0);
    check(op(fd, F_SETLKW, F_WRLCK, SEEK_SET, 0, 3) == EINTR, "a signal ends the wait: EINTR");
    kill(child, SIGKILL);
    waitpid(child, NULL, 0);

    // Four processes adding to one number, 100 times each.
    pwrite(fd, "0         ", 10, 0);
    for (int i = 0; i < 4; i++) {
        if (fork() == 0) {
            for (int j = 0; j < 100; j++) {
                char text[16] = {0};
                op(fd, F_SETLKW, F_WRLCK, SEEK_SET, 0, 10);
                pread(fd, text, 10, 0);
                if (j % 10 == 0) usleep(1000);
                int len = snprintf(text, sizeof text, "%d", atoi(text) + 1);
                pwrite(fd, text, len, 0);
                set(fd, F_UNLCK, 0, 10);
            }
            _exit(0);
        }
    }
    while (wait(NULL) > 0) {}
    char text[16] = {0};
    pread(fd, text, 10, 0);
    check(atoi(text) == 400, "four processes taking turns lose nothing");
    close(fd), close(ends[0]), close(ends[1]);
}

static void deadlock_part(void) {
    // The child has byte 1 and waits for byte 0; the parent has 0 and asks
    // for 1.
    int fd = fresh(), ends[2];
    pipe(ends);
    set(fd, F_WRLCK, 0, 1);
    pid_t child = fork();
    if (child == 0) {
        set(fd, F_WRLCK, 1, 1);
        write(ends[1], "x", 1);
        _exit(op(fd, F_SETLKW, F_WRLCK, SEEK_SET, 0, 1));
    }
    char c;
    read(ends[0], &c, 1);
    usleep(200000);
    check(op(fd, F_SETLKW, F_WRLCK, SEEK_SET, 1, 1) == EDEADLK, "waiting for each other: EDEADLK");
    check(set(fd, F_WRLCK, 1, 1) == EAGAIN, "...but only EAGAIN without waiting");
    set(fd, F_UNLCK, 0, 1);
    int status;
    waitpid(child, &status, 0);
    check(WEXITSTATUS(status) == 0, "...and the other one gets its lock");
    check(op(fd, F_SETLKW, F_WRLCK, SEEK_SET, 0, 2) == 0, "nothing is left of it afterwards");

    // Three in a ring.
    set(fd, F_UNLCK, 0, 0);
    set(fd, F_WRLCK, 0, 1);
    for (int i = 1; i < 3; i++) {
        if (fork() == 0) {
            set(fd, F_WRLCK, i, 1);
            write(ends[1], "x", 1);
            usleep(100000);
            _exit(op(fd, F_SETLKW, F_WRLCK, SEEK_SET, (i + 1) % 3, 1));
        }
        read(ends[0], &c, 1);
    }
    usleep(300000);
    check(op(fd, F_SETLKW, F_WRLCK, SEEK_SET, 1, 1) == EDEADLK, "three waiting in a ring: EDEADLK");
    close(fd);
    int bad = 0;
    while (wait(&status) > 0) bad |= WEXITSTATUS(status);
    check(!bad, "...and the others go on once it lets go");
    close(ends[0]), close(ends[1]);
}

static int race_fd;
static void *closer(void *arg) {
    (void)arg;
    usleep(100000);
    close(race_fd);
    return NULL;
}

static void ofd_part(void) {
    int a = fresh(), b = open("locktest.f", O_RDWR), copy = dup(a);
    check(op(a, F_OFD_SETLK, F_WRLCK, SEEK_SET, 0, 10) == 0, "an open file's own lock");
    check(op(b, F_OFD_SETLK, F_WRLCK, SEEK_SET, 5, 1) == EAGAIN, "...keeps out the same process's other open file");
    check(op(copy, F_OFD_SETLK, F_RDLCK, SEEK_SET, 0, 5) == 0, "...but not a dup");
    SEEN(F_WRLCK, 7, 1, "W 5+5 open", "F_GETLK gives -1 for its pid");
    check(set(b, F_WRLCK, 5, 1) == EAGAIN, "...and it keeps out the ordinary kind");
    close(open("locktest.f", O_RDONLY));
    SEEN(F_WRLCK, 7, 1, "W 5+5 open", "closing another descriptor leaves it");
    close(a);
    SEEN(F_WRLCK, 7, 1, "W 5+5 open", "...and closing one of two");
    close(copy);
    SEEN(F_WRLCK, 0, 0, "free", "...but not the last");
    struct flock l = {.l_type = F_WRLCK, .l_whence = SEEK_SET, .l_pid = 1};
    check(fcntl(b, F_OFD_SETLK, &l) == -1 && errno == EINVAL, "l_pid has to be 0: EINVAL");
    a = open("locktest.f", O_RDWR);
    check(flock(a, LOCK_EX) == 0 && op(b, F_OFD_SETLK, F_WRLCK, SEEK_SET, 0, 0) == 0, "flock and these don't see each other");

    // Closed by another thread while waiting for the lock.
    close(a), close(b);
    int fd = fresh(), ends[2];
    pipe(ends);
    if (fork() == 0) {
        set(fd, F_WRLCK, 0, 1);
        write(ends[1], "x", 1);
        usleep(300000);
        _exit(0);
    }
    char c;
    read(ends[0], &c, 1);
    pthread_t thread;
    race_fd = fd;
    pthread_create(&thread, NULL, closer, NULL);
    check(op(fd, F_SETLKW, F_WRLCK, SEEK_SET, 0, 1) == EBADF, "closed by another thread meanwhile: EBADF");
    pthread_join(thread, NULL);
    wait(NULL);
    SEEN(F_WRLCK, 0, 0, "free", "...and no lock is left");
    close(ends[0]), close(ends[1]);
}

int main(int argc, char **argv) {
    static const struct { const char *name; void (*run)(void); } parts[] = {
        {"ranges", ranges_part}, {"errors", errors_part}, {"close", close_part},
        {"wait", wait_part}, {"deadlock", deadlock_part}, {"ofd", ofd_part},
    };
    if (argc > 1 && strcmp(argv[1], "--hold") == 0) {
        pause();
        return 0;
    }
    for (unsigned i = 0; i < sizeof parts / sizeof parts[0]; i++) {
        int chosen = 0;
        for (int a = 1; a < argc; a++) chosen |= strcmp(argv[a], parts[i].name) == 0;
        if (argc < 2 || chosen) parts[i].run();
    }
    unlink("locktest.f");
    puts(failures ? "locktest: FAILED" : "locktest: OK");
    return failures != 0;
}
