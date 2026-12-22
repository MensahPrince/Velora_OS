// usertest: users and permissions (users.md): changing ids and groups,
// capabilities, who may open, make, remove, rename and change files,
// set-user-ID programs, signals between users, what else is root's, and
// chroot.
// Run it as root (on Linux: unshare --map-auto -r), in a directory other
// users can reach. Prints one line per check and "usertest: OK" if every
// one passed. `usertest NAME` runs one part.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <grp.h>
#include <linux/capability.h>
#include <linux/random.h>
#include <netinet/in.h>
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/auxv.h>
#include <sys/fsuid.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/resource.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

enum { ANN = 1000, BOB = 1001, TEAM = 2000 };

static int *failures; // shared with the children
static const char *self;
#define CHECK(ok, what) check((errno = 0, ok), what)
#define FAILS(call, error, what) CHECK((call) == -1 && errno == (error), what)
static void check(int ok, const char *what) {
    printf("usertest: %-66s %s", what, ok ? "ok\n" : "FAILED");
    if (!ok) printf(" (%s)\n", strerror(errno)), ++*failures;
    fflush(stdout);
}
static int opens(const char *path, int flags) {
    int fd = open(path, flags);
    if (fd < 0) return -1;
    close(fd);
    return 0;
}
static int put(const char *path, mode_t mode) {
    int fd = open(path, O_CREAT | O_WRONLY | O_TRUNC, 0600);
    if (fd < 0 || write(fd, "text", 4) != 4) return -1;
    close(fd);
    return chmod(path, mode);
}
static struct stat st;
static mode_t mode(const char *path) { return lstat(path, &st) ? 0 : st.st_mode & 07777; }
static int ids(uid_t r, uid_t e, uid_t s) {
    uid_t a, b, c;
    return getresuid(&a, &b, &c) == 0 && a == r && b == e && c == s;
}
static int gids(gid_t r, gid_t e, gid_t s) {
    gid_t a, b, c;
    return getresgid(&a, &b, &c) == 0 && a == r && b == e && c == s;
}
// The calls themselves: the C library's change every thread.
static int raw(long number, long a, long b, long c) { return syscall(number, a, b, c); }
static unsigned long long caps(int which) {
    struct __user_cap_header_struct header = {_LINUX_CAPABILITY_VERSION_3, 0};
    struct __user_cap_data_struct data[2];
    if (syscall(SYS_capget, &header, data)) return 1ULL << 63;
    unsigned lo = which ? data[0].permitted : data[0].effective, hi = which ? data[1].permitted : data[1].effective;
    return lo | (unsigned long long)hi << 32;
}
static void become(uid_t uid, gid_t gid, int team) {
    gid_t groups[] = {TEAM};
    if (setgroups(team, groups) || setgid(gid) || setuid(uid)) puts("usertest: can't become another user"), ++*failures, _exit(1);
}
// Run `f` as user `uid`, in group TEAM too if `team`.
static void as(uid_t uid, int team, void (*f)(void)) {
    fflush(stdout);
    pid_t pid = fork();
    if (pid == 0) {
        become(uid, uid, team);
        f();
        fflush(stdout);
        _exit(0);
    }
    int status;
    waitpid(pid, &status, 0);
    if (status) check(0, "a part run as another user ended by itself");
}
// Run this program again as `path --report`; what it prints.
static const char *report(const char *path) {
    static char out[200];
    int p[2];
    pipe(p);
    if (fork() == 0) {
        dup2(p[1], 1);
        execl(path, path, "--report", (char *)NULL);
        dprintf(1, "exec: %s", strerror(errno));
        _exit(1);
    }
    close(p[1]);
    int n = 0, r;
    while ((r = read(p[0], out + n, sizeof out - 1 - n)) > 0) n += r;
    out[n] = 0;
    close(p[0]);
    wait(NULL);
    return out;
}
static int copy_self(const char *to, uid_t uid, gid_t gid, mode_t mode) {
    char buf[8192];
    int in = open(self, O_RDONLY), out = open(to, O_CREAT | O_WRONLY | O_TRUNC, 0700), n;
    while ((n = read(in, buf, sizeof buf)) > 0) write(out, buf, n);
    close(in);
    close(out);
    return chown(to, uid, gid) || chmod(to, mode);
}

// ---- Ids.

static void ids_as_ann(void) {
    CHECK(ids(ANN, ANN, ANN) && gids(ANN, ANN, ANN) && geteuid() == ANN && getegid() == ANN, "setuid and setgid by root set all three");
    CHECK(caps(0) == 0 && caps(1) == 0, "...and take the capabilities");
    FAILS(raw(SYS_setuid, 0, 0, 0), EPERM, "no way back: setuid");
    FAILS(raw(SYS_setreuid, 0, -1, 0), EPERM, "...setreuid");
    FAILS(raw(SYS_setresuid, -1, 0, -1), EPERM, "...setresuid");
    FAILS(raw(SYS_setgid, 0, 0, 0), EPERM, "...setgid");
    FAILS(raw(SYS_setresgid, -1, -1, BOB), EPERM, "...setresgid");
    FAILS(raw(SYS_setgroups, 0, 0, 0), EPERM, "...setgroups");
    CHECK(raw(SYS_setuid, ANN, 0, 0) == 0 && raw(SYS_setresuid, ANN, -1, ANN) == 0, "its own id is fine");
    gid_t groups[4];
    CHECK(getgroups(0, NULL) == 1 && getgroups(4, groups) == 1 && groups[0] == TEAM, "getgroups");
    CHECK(raw(SYS_setfsuid, 0, 0, 0) == ANN && raw(SYS_setfsuid, -1, 0, 0) == ANN, "setfsuid to root does nothing");
}
static void ids_part(void) {
    CHECK(ids(0, 0, 0) && gids(0, 0, 0), "it starts as root");
    as(ANN, 1, ids_as_ann);
    if (fork() == 0) {
        CHECK(raw(SYS_setresuid, -1, ANN, -1) == 0 && ids(0, ANN, 0), "setresuid of the effective id only");
        CHECK(caps(0) == 0 && caps(1) != 0, "...keeps the permitted capabilities");
        CHECK(raw(SYS_setresuid, -1, 0, -1) == 0 && ids(0, 0, 0) && caps(0) == caps(1), "...and comes back");
        CHECK(raw(SYS_setreuid, ANN, BOB, 0) == 0 && ids(ANN, BOB, BOB), "setreuid sets the saved id to the effective one");
        CHECK(raw(SYS_setuid, ANN, 0, 0) == 0 && ids(ANN, ANN, BOB), "setuid between the real and saved ids");
        CHECK(raw(SYS_setreuid, -1, BOB, 0) == 0 && ids(ANN, BOB, BOB), "setreuid to the saved one");
        CHECK(raw(SYS_setreuid, BOB, ANN, 0) == 0 && ids(BOB, ANN, ANN), "setreuid swaps");
        _exit(0);
    }
    wait(NULL);
    if (fork() == 0) {
        CHECK(raw(SYS_setregid, -1, TEAM, 0) == 0 && gids(0, TEAM, TEAM), "setregid");
        CHECK(raw(SYS_setresgid, ANN, BOB, -1) == 0 && gids(ANN, BOB, TEAM), "setresgid");
        FAILS(raw(SYS_setuid, -1, 0, 0), EINVAL, "setuid(-1): EINVAL");
        FAILS(raw(SYS_setgid, -1, 0, 0), EINVAL, "setgid(-1): EINVAL");
        gid_t groups[3] = {30, 10, 20};
        CHECK(setgroups(3, groups) == 0 && getgroups(3, groups) == 3 && groups[0] == 10 && groups[2] == 30, "setgroups; they come back in order");
        FAILS(getgroups(2, groups), EINVAL, "too little room for them: EINVAL");
        FAILS(getgroups(-1, groups), EINVAL, "a negative count: EINVAL");
        FAILS(raw(SYS_setgroups, 100000, (long)groups, 0), EINVAL, "too many: EINVAL");
        CHECK(raw(SYS_setfsuid, ANN, 0, 0) == 0 && raw(SYS_setfsuid, -1, 0, 0) == ANN && ids(0, 0, 0), "setfsuid changes just that");
        CHECK(!(caps(0) & 1 << CAP_DAC_OVERRIDE) && caps(0) & 1 << CAP_KILL, "...and takes the capabilities about files");
        _exit(0);
    }
    wait(NULL);
}

// ---- Capabilities.

static int got_uid;
static void *own_ids(void *arg) {
    raw(SYS_setresuid, ANN, ANN, ANN);
    return getuid() == ANN ? arg : NULL;
}
static void *see_uid(void *arg) {
    while (!*(volatile int *)arg) usleep(1000);
    return getuid() == ANN && geteuid() == ANN ? arg : NULL;
}
static void caps_part(void) {
    if (fork() == 0) {
        struct __user_cap_header_struct header = {_LINUX_CAPABILITY_VERSION_3, 0};
        struct __user_cap_data_struct data[2];
        syscall(SYS_capget, &header, data);
        data[0].effective &= ~(1 << CAP_CHOWN);
        CHECK(syscall(SYS_capset, &header, data) == 0 && !(caps(0) & 1), "capset gives one up");
        put("cf", 0600);
        FAILS(chown("cf", ANN, -1), EPERM, "...and without CAP_CHOWN even root can't chown");
        data[0].effective |= 1 << CAP_CHOWN;
        CHECK(syscall(SYS_capset, &header, data) == 0 && chown("cf", ANN, -1) == 0, "...until it takes it back");
        data[0].permitted &= ~(1 << CAP_CHOWN);
        FAILS(syscall(SYS_capset, &header, data), EPERM, "effective ones must be permitted: EPERM");
        data[0].effective &= ~(1 << CAP_CHOWN);
        syscall(SYS_capset, &header, data);
        data[0].permitted |= 1 << CAP_CHOWN;
        FAILS(syscall(SYS_capset, &header, data), EPERM, "given up from both, it's gone: EPERM");
        header.version = 1;
        FAILS(syscall(SYS_capget, &header, data), EINVAL, "an unknown version: EINVAL");
        CHECK(header.version == _LINUX_CAPABILITY_VERSION_3, "...with the right one");
        _exit(0);
    }
    wait(NULL);
    if (fork() == 0) {
        CHECK(prctl(PR_SET_KEEPCAPS, 1) == 0 && prctl(PR_GET_KEEPCAPS) == 1, "PR_SET_KEEPCAPS");
        raw(SYS_setuid, ANN, 0, 0);
        CHECK(caps(0) == 0 && caps(1) != 0, "...keeps the permitted ones past setuid");
        _exit(0);
    }
    wait(NULL);
    CHECK(prctl(PR_CAPBSET_READ, CAP_KILL) == 1, "PR_CAPBSET_READ");
    FAILS(prctl(PR_CAPBSET_READ, 63), EINVAL, "...of one there isn't: EINVAL");
    if (fork() == 0) {
        pthread_t t;
        void *ok;
        pthread_create(&t, NULL, own_ids, &got_uid);
        pthread_join(t, &ok);
        CHECK(ok && getuid() == 0, "the system call changes one thread");
        int go = 0;
        pthread_create(&t, NULL, see_uid, &go);
        setuid(ANN);
        go = 1;
        pthread_join(t, &ok);
        CHECK(ok != NULL, "the C library's setuid, all of them");
        _exit(0);
    }
    wait(NULL);
}

// ---- Files.

static void files_as_bob(void) {
    FAILS(opens("a600", O_RDONLY), EACCES, "another's private file: EACCES");
    CHECK(opens("a644", O_RDONLY) == 0, "a public one can be read");
    FAILS(opens("a644", O_WRONLY), EACCES, "...but not written: EACCES");
    FAILS(opens("a644", O_RDONLY | O_TRUNC), EACCES, "...nor cut with O_TRUNC");
    FAILS(truncate("a644", 0), EACCES, "...or truncate");
    CHECK(opens("team", O_RDWR) == 0, "a group's file, by a member");
    FAILS(opens("nogroup", O_RDONLY), EACCES, "the group's bits count for a member, though others have more");
    FAILS(opens("closed/f", O_RDONLY), EACCES, "a file in a directory it can't search");
    FAILS(stat("closed/f", &st), EACCES, "...can't even be looked at");
    FAILS(stat("closed/none", &st), EACCES, "...nor found missing");
    CHECK(stat("closed", &st) == 0, "...though the directory can");
    FAILS(opens("closed", O_RDONLY | O_DIRECTORY), EACCES, "...but not read");
    FAILS(chdir("closed"), EACCES, "...nor entered");
    CHECK(stat("search/f", &st) == 0 && opens("search", O_RDONLY) == -1 && errno == EACCES, "a directory to search but not list");
    FAILS(opens("list/f", O_RDONLY), EACCES, "...and to list but not search");
    FAILS(open("new", O_CREAT | O_WRONLY, 0644), EACCES, "making a file where it can't write: EACCES");
    FAILS(mkdir("new", 0755), EACCES, "...a directory");
    FAILS(mkdir("a644", 0755), EEXIST, "...one that's there: EEXIST");
    FAILS(symlink("x", "new"), EACCES, "...a symbolic link");
    // (EPERM where Linux's fs.protected_hardlinks is on.)
    CHECK(link("a644", "new") == -1 && (errno == EACCES || errno == EPERM), "...a hard link");
    FAILS(mkfifo("new", 0644), EACCES, "...a FIFO");
    FAILS(unlink("a644"), EACCES, "removing one: EACCES");
    FAILS(rmdir("closed"), EACCES, "...a directory");
    FAILS(rename("a644", "open/x"), EACCES, "...moving one away");
    FAILS(rename("open/ann", "x"), EACCES, "...or into there");
    FAILS(chmod("a644", 0666), EPERM, "chmod of another's file: EPERM");
    FAILS(chown("a644", BOB, -1), EPERM, "chown of it: EPERM");
    CHECK(chown("a644", -1, -1) == 0, "...that changes nothing is fine");
    FAILS(utimensat(AT_FDCWD, "a644", NULL, 0), EACCES, "touching it: EACCES");
    struct timespec t[2] = {{5, 0}, {5, 0}};
    FAILS(utimensat(AT_FDCWD, "a666", t, 0), EPERM, "setting the time of one it can write: EPERM");
    CHECK(utimensat(AT_FDCWD, "a666", NULL, 0) == 0, "...but to now is fine");
    CHECK(unlink("open/ann") == 0, "another's file in a directory for everybody can be removed");
    FAILS(unlink("sticky/ann"), EPERM, "...unless it's sticky: EPERM");
    FAILS(rename("sticky/ann", "sticky/bob"), EPERM, "...nor renamed: EPERM");
    CHECK(put("sticky/bob", 0600) == 0, "...where it can make its own");
    FAILS(rename("sticky/bob", "sticky/ann"), EPERM, "...but not replace another's");
    CHECK(unlink("sticky/bob") == 0, "...and remove it");
    CHECK(mknod("open/dev", S_IFCHR | 0666, 0x103) == -1 && errno == EPERM && mkfifo("open/fifo", 0666) == 0, "devices are root's to make; FIFOs aren't");
    // Its own files.
    umask(0);
    int fd = open("open/bob", O_CREAT | O_RDWR | O_EXCL, 0400);
    CHECK(fd >= 0 && write(fd, "x", 1) == 1 && lstat("open/bob", &st) == 0 && st.st_uid == BOB && st.st_gid == BOB, "a file it makes is its own, whatever its mode");
    close(fd);
    FAILS(opens("open/bob", O_WRONLY), EACCES, "...which counts from then on");
    CHECK(chmod("open/bob", 0777) == 0 && mode("open/bob") == 0777, "the owner can chmod it");
    CHECK(chown("open/bob", -1, TEAM) == 0 && lstat("open/bob", &st) == 0 && st.st_gid == TEAM, "...give it to a group it's in");
    FAILS(chown("open/bob", -1, ANN), EPERM, "...but no other");
    FAILS(chown("open/bob", ANN, -1), EPERM, "...nor to somebody else");
    CHECK(chmod("open/bob", 06777) == 0 && mode("open/bob") == 06777, "set-user-ID on its own file");
    fd = open("open/bob", O_WRONLY);
    write(fd, "y", 1);
    close(fd);
    CHECK(mode("open/bob") == 0777, "...goes when it's written to");
    chmod("open/bob", 04777);
    CHECK(truncate("open/bob", 0) == 0 && mode("open/bob") == 0777, "...or truncated");
    CHECK(mkdir("setgid/d", 0755) == 0 && lstat("setgid/d", &st) == 0 && st.st_gid == ANN && st.st_mode & S_ISGID, "a directory in a set-group-ID one gets its group");
    CHECK(put("setgid/f", 02755) == 0 && mode("setgid/f") == 0755, "...in another's group, no set-group-ID by chmod");
    symlink("/", "open/ln");
    CHECK(lstat("open/ln", &st) == 0 && st.st_uid == BOB, "a link it makes is its own");
    mkdir("open/mine", 0555);
    CHECK(rename("open/mine", "open/moved") == 0, "renaming its own read-only directory");
    FAILS(rename("open/moved", "sticky/moved"), EACCES, "...but not moving it, which writes to it");
    rmdir("open/moved");
}
static void files_after_chdir(void) {
    CHECK(opens("f", O_RDONLY) == 0, "already in a directory, the way there doesn't matter");
    FAILS(opens("../inner/f", O_RDONLY), EACCES, "...unless it's taken");
}
static void access_as_ann(void) {
    CHECK(access("a600", R_OK | W_OK) == 0 && access("a600", X_OK) == -1 && errno == EACCES, "access as the owner");
}
static void files_part(void) {
    umask(022);
    put("a600", 0600); put("a644", 0644); put("a666", 0666); put("team", 0660); put("nogroup", 0604);
    chown("a600", ANN, ANN); chown("a644", ANN, ANN); chown("a666", ANN, ANN);
    chown("team", ANN, TEAM); chown("nogroup", ANN, TEAM);
    mkdir("closed", 0700); mkdir("search", 0711); mkdir("list", 0744); mkdir("open", 0777); mkdir("sticky", 0777); mkdir("setgid", 0777);
    chmod("open", 0777); chmod("sticky", 01777);
    chown("setgid", ANN, ANN); chmod("setgid", 02777);
    put("closed/f", 0666); put("search/f", 0666); put("list/f", 0666); put("open/ann", 0644); put("sticky/ann", 0666);
    chown("open/ann", ANN, ANN); chown("sticky/ann", ANN, ANN);
    as(BOB, 1, files_as_bob);
    CHECK(opens("a600", O_RDWR) == 0 && opens("closed/f", O_RDWR) == 0, "root may do it all");
    as(ANN, 0, access_as_ann);
    mkdir("closed/inner", 0755); put("closed/inner/f", 0644);
    chdir("closed/inner");
    as(BOB, 0, files_after_chdir);
    chdir("../..");
    if (fork() == 0) {
        raw(SYS_setresuid, ANN, 0, 0);
        CHECK(opens("closed/f", O_RDONLY) == 0 && access("closed/f", R_OK) == -1 && errno == EACCES, "access asks for the real user");
        CHECK(faccessat(AT_FDCWD, "closed/f", R_OK, AT_EACCESS) == 0, "...with AT_EACCESS the effective one");
        raw(SYS_setfsuid, BOB, 0, 0);
        FAILS(opens("a600", O_RDONLY), EACCES, "setfsuid decides about files");
        _exit(0);
    }
    wait(NULL);
}

// ---- Set-user-ID programs.

static void exec_as_bob(void) {
    CHECK(!strcmp(report("./plain"), "uid 1001 1001 1001 gid 1001 1001 1001 caps 0 secure 0"), "an ordinary program runs as its user");
    CHECK(!strcmp(report("./suid"), "uid 1001 0 0 gid 1001 1001 1001 caps 1 secure 1"), "a set-user-ID one as its owner, root");
    CHECK(!strcmp(report("./suidann"), "uid 1001 1000 1000 gid 1001 1001 1001 caps 0 secure 1"), "...or somebody else");
    CHECK(!strcmp(report("./sgid"), "uid 1001 1001 1001 gid 1001 2000 2000 caps 0 secure 1"), "a set-group-ID one in its group");
    CHECK(!strcmp(report("./sgidx"), "exec: Permission denied") , "without permission to run: EACCES");
    CHECK(!strcmp(report("./script"), "uid 1001 1001 1001 gid 1001 1001 1001 caps 0 secure 0"), "a script's own bit does nothing");
    CHECK(prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) == 0 && prctl(PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0) == 1, "PR_SET_NO_NEW_PRIVS");
    CHECK(!strcmp(report("./suid"), "uid 1001 1001 1001 gid 1001 1001 1001 caps 0 secure 0"), "...and the bits do nothing");
    FAILS(prctl(PR_SET_NO_NEW_PRIVS, 0, 0, 0, 0), EINVAL, "...for good");
}
static void exec_part(void) {
    copy_self("plain", 0, 0, 0755); copy_self("suid", 0, 0, 04755); copy_self("suidann", ANN, 0, 04755);
    copy_self("sgid", 0, TEAM, 02755); copy_self("sgidx", 0, 0, 0750);
    int fd = open("script", O_CREAT | O_WRONLY, 0755);
    char here[400], line[500];
    getcwd(here, sizeof here);
    write(fd, line, snprintf(line, sizeof line, "#!%s/plain --report\n", here));
    close(fd);
    chmod("script", 04755);
    CHECK(!strcmp(report("./plain"), "uid 0 0 0 gid 0 0 0 caps 1 secure 0"), "root's programs have its capabilities");
    as(BOB, 0, exec_as_bob);
    if (fork() == 0) {
        raw(SYS_setresuid, 0, ANN, 0);
        CHECK(!strcmp(report("./plain"), "uid 0 1000 1000 gid 0 0 0 caps 0 secure 1"), "execve sets the saved id to the effective one");
        _exit(0);
    }
    wait(NULL);
}

// ---- Signals and other processes.

static volatile siginfo_t got;
static void on_usr1(int sig, siginfo_t *info, void *uc) { (void)sig, (void)uc; got = *info; }
static pid_t roots, anns;
static void signals_as_bob(void) {
    FAILS(kill(roots, SIGTERM), EPERM, "kill of root's process: EPERM");
    FAILS(kill(roots, 0), EPERM, "...even with no signal");
    FAILS(kill(anns, SIGTERM), EPERM, "...and of another user's");
    FAILS(kill(-anns, SIGTERM), EPERM, "...and of its group");
    FAILS(syscall(SYS_tkill, anns, SIGTERM), EPERM, "...and tkill");
    FAILS(kill(999999, 0), ESRCH, "nobody: ESRCH");
    CHECK(kill(anns, SIGCONT) == 0, "SIGCONT is fine within a session");
    CHECK(kill(getpid(), 0) == 0, "itself is fine");
    CHECK(kill(getppid(), 0) == -1 && errno == EPERM, "its parent, root, isn't");
    pid_t other = fork();
    if (other == 0) { pause(); _exit(0); }
    int status;
    CHECK(kill(other, SIGTERM) == 0 && waitpid(other, &status, 0) == other && WTERMSIG(status) == SIGTERM, "its own process");
    struct rlimit limit;
    CHECK(prlimit(anns, RLIMIT_NOFILE, NULL, &limit) == -1 && errno == EPERM, "another's limits: EPERM");
    getrlimit(RLIMIT_NOFILE, &limit);
    limit.rlim_max++;
    FAILS(setrlimit(RLIMIT_NOFILE, &limit), EPERM, "raising its own hard limit: EPERM");
    limit.rlim_max -= 2;
    limit.rlim_cur = 100;
    CHECK(setrlimit(RLIMIT_NOFILE, &limit) == 0, "...lowering it is fine");
    unsigned long cpus = 1;
    FAILS(sched_setaffinity(anns, sizeof cpus, (cpu_set_t *)&cpus), EPERM, "another's CPUs: EPERM");
}
static void signals_part(void) {
    roots = fork();
    if (roots == 0) { pause(); _exit(0); }
    anns = fork();
    if (anns == 0) { setpgid(0, 0); become(ANN, ANN, 0); pause(); _exit(0); }
    usleep(50000);
    as(BOB, 0, signals_as_bob);
    CHECK(kill(anns, 0) == 0 && waitpid(anns, NULL, WNOHANG) == 0, "both are still there");
    CHECK(kill(anns, SIGTERM) == 0 && waitpid(anns, NULL, 0) == anns, "root can end anybody's");
    kill(roots, SIGKILL);
    waitpid(roots, NULL, 0);
    struct sigaction act = {.sa_sigaction = on_usr1, .sa_flags = SA_SIGINFO | SA_RESTART};
    sigaction(SIGUSR1, &act, NULL);
    pid_t me = getpid();
    pid_t child = fork();
    if (child == 0) {
        raw(SYS_setresuid, ANN, 0, 0);
        kill(me, SIGUSR1);
        _exit(0);
    }
    waitpid(child, NULL, 0);
    CHECK(got.si_uid == ANN && got.si_pid == child, "siginfo says which user sent it");
}

// ---- What else is root's.

static struct sockaddr_un name = {AF_UNIX, "closed.sock"};
static int port(int number) {
    int s = socket(AF_INET, SOCK_STREAM, 0);
    struct sockaddr_in to = {AF_INET, htons(number), {htonl(INADDR_LOOPBACK)}, {0}};
    int r = bind(s, (void *)&to, sizeof to), e = errno;
    close(s);
    errno = e;
    return r;
}
static void rest_as_bob(void) {
    FAILS(socket(AF_INET, SOCK_RAW, IPPROTO_ICMP), EPERM, "a raw socket: EPERM");
    FAILS(socket(AF_PACKET, SOCK_RAW, 0), EPERM, "a packet socket: EPERM");
    FAILS(port(80), EACCES, "a port below 1024: EACCES");
    CHECK(port(8080) == 0, "...above is fine");
    FAILS(syscall(SYS_reboot, 0xfee1dead, 672274793, 0, 0), EPERM, "reboot: EPERM");
    int random = open("/dev/urandom", O_RDONLY), bits;
    CHECK(ioctl(random, RNDGETENTCNT, &bits) == 0, "asking how random /dev/urandom is");
    FAILS(ioctl(random, RNDRESEEDCRNG), EPERM, "...but not reseeding it: EPERM");
    int s = socket(AF_UNIX, SOCK_STREAM, 0);
    FAILS(connect(s, (void *)&name, sizeof name), EACCES, "a socket file it can't write to: EACCES");
    chmod("open.sock", 0);
    strcpy(name.sun_path, "open.sock");
    CHECK(connect(s, (void *)&name, sizeof name) == 0, "...one it can");
    struct ucred cred;
    socklen_t len = sizeof cred;
    CHECK(getsockopt(s, SOL_SOCKET, SO_PEERCRED, &cred, &len) == 0 && cred.uid == 0, "SO_PEERCRED: root's at the other end");
    int pair[2];
    socketpair(AF_UNIX, SOCK_STREAM, 0, pair);
    CHECK(getsockopt(pair[0], SOL_SOCKET, SO_PEERCRED, &cred, &len) == 0 && cred.uid == BOB && cred.gid == BOB, "...its own for a pair");
    union { struct cmsghdr header; char bytes[CMSG_SPACE(sizeof cred)]; } control = {0};
    struct iovec iov = {"x", 1};
    struct msghdr msg = {.msg_iov = &iov, .msg_iovlen = 1, .msg_control = &control, .msg_controllen = sizeof control};
    struct cmsghdr *c = CMSG_FIRSTHDR(&msg);
    c->cmsg_level = SOL_SOCKET; c->cmsg_type = SCM_CREDENTIALS; c->cmsg_len = CMSG_LEN(sizeof cred);
    cred = (struct ucred){getpid(), 0, BOB};
    memcpy(CMSG_DATA(c), &cred, sizeof cred);
    FAILS(sendmsg(pair[0], &msg, 0), EPERM, "saying it's root over a socket: EPERM");
    cred.uid = BOB;
    memcpy(CMSG_DATA(c), &cred, sizeof cred);
    CHECK(sendmsg(pair[0], &msg, 0) == 1, "...the truth is fine");
    CHECK(stat("/proc/self", &st) == 0 && st.st_uid == BOB, "its files in /proc are its own");
    char text[4000] = {0}, *uid;
    int fd = open("/proc/self/status", O_RDONLY);
    read(fd, text, sizeof text - 1);
    uid = strstr(text, "\nUid:\t");
    CHECK(uid && !strncmp(uid, "\nUid:\t1001\t1001\t1001\t1001\n", 26) && strstr(text, "\nGroups:\t2000 \n") && strstr(text, "\nCapEff:\t0000000000000000\n"), "/proc/self/status says who it is");
}
static void rest_part(void) {
    umask(0);
    int s = socket(AF_UNIX, SOCK_STREAM, 0), t = socket(AF_UNIX, SOCK_STREAM, 0);
    bind(s, (void *)&name, sizeof name);
    chmod("closed.sock", 0700);
    listen(s, 4);
    struct sockaddr_un open = {AF_UNIX, "open.sock"};
    bind(t, (void *)&open, sizeof open);
    listen(t, 4);
    as(BOB, 1, rest_as_bob);
}

// ---- A root of its own, and other things a server gives up.

static void root_as_bob(void) {
    FAILS(chroot("jail"), EPERM, "chroot: EPERM");
    CHECK(prctl(PR_GET_DUMPABLE) != 1, "changing user makes a process undumpable");
}
static void in_jail(void) {
    char cwd[300];
    CHECK(getcwd(cwd, sizeof cwd) && !strcmp(cwd, "/"), "getcwd in the new root: /");
    CHECK(opens("/inside", O_RDONLY) == 0 && opens("inside", O_RDONLY) == 0, "paths start there");
    CHECK(opens("/../../inside", O_RDONLY) == 0 && opens("../inside", O_RDONLY) == 0, "...and .. doesn't leave it");
    CHECK(opens("/sub/link", O_RDONLY) == 0, "...nor an absolute symbolic link");
    CHECK(opens("/sub/up", O_RDONLY) == 0, "...nor one with too many ..");
    FAILS(opens("/etc/passwd", O_RDONLY), ENOENT, "what's outside isn't there");
    CHECK(chdir("sub") == 0 && getcwd(cwd, sizeof cwd) && !strcmp(cwd, "/sub"), "chdir in it");
    int dir = open("/sub", O_RDONLY | O_DIRECTORY), fd = openat(dir, "../inside", O_RDONLY);
    CHECK(fd >= 0, "openat from a directory in it");
    close(fd), close(dir);
    CHECK(chroot("/sub") == 0 && chdir("/") == 0 && opens("/link", O_RDONLY) == -1 && errno == ENOENT, "a root within the root");
}
static void root_part(void) {
    mkdir("jail", 0755), mkdir("jail/sub", 0755), put("jail/inside", 0644), put("file", 0644);
    symlink("/inside", "jail/sub/link"), symlink("../../../inside", "jail/sub/up");
    FAILS(chroot("none"), ENOENT, "chroot to nothing: ENOENT");
    FAILS(chroot("file"), ENOTDIR, "...to a file: ENOTDIR");
    as(BOB, 0, root_as_bob);
    fflush(stdout);
    if (fork() == 0) {
        CHECK(chroot("jail") == 0 && opens("file", O_RDONLY) == 0, "chroot leaves the current directory alone");
        CHECK(chdir("/") == 0, "chdir to the new root");
        in_jail();
        _exit(0);
    }
    wait(NULL);
    CHECK(opens("jail/inside", O_RDONLY) == 0, "its parent's root is as it was");
    if (fork() == 0) {
        CHECK(prctl(PR_SET_DUMPABLE, 0) == 0 && prctl(PR_GET_DUMPABLE) == 0, "PR_SET_DUMPABLE");
        int a = open("file", O_RDONLY), b = dup(a), c = dup(a);
        CHECK(syscall(SYS_close_range, b, c, 4) == 0 && fcntl(b, F_GETFD) == FD_CLOEXEC && fcntl(a, F_GETFD) == 0, "close_range with CLOSE_RANGE_CLOEXEC");
        CHECK(syscall(SYS_close_range, b, ~0U, 0) == 0 && fcntl(a, F_GETFD) == 0 && fcntl(b, F_GETFD) == -1 && fcntl(c, F_GETFD) == -1, "...and without, to the end");
        FAILS(syscall(SYS_close_range, 5, 4, 0), EINVAL, "...backwards: EINVAL");
        _exit(0);
    }
    wait(NULL);
}

int main(int argc, char **argv) {
    if (argc > 1 && !strcmp(argv[argc - 1], "--report")) goto report;
    if (argc > 2 && !strcmp(argv[1], "--report")) { // from a script
    report:;
        uid_t r, e, s;
        gid_t gr, ge, gs;
        getresuid(&r, &e, &s);
        getresgid(&gr, &ge, &gs);
        printf("uid %d %d %d gid %d %d %d caps %d secure %lu", r, e, s, gr, ge, gs, caps(0) != 0, getauxval(AT_SECURE));
        return 0;
    }
    static const struct { const char *name; void (*run)(void); } parts[] = {
        {"ids", ids_part}, {"caps", caps_part}, {"files", files_part}, {"exec", exec_part}, {"signals", signals_part}, {"rest", rest_part}, {"root", root_part},
    };
    static char where[400];
    self = realpath(argv[0], where);
    failures = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    for (unsigned i = 0; i < sizeof parts / sizeof parts[0]; i++) {
        if (argc > 1 && strcmp(argv[1], parts[i].name)) continue;
        system("rm -rf ut.dir");
        mkdir("ut.dir", 0755);
        chmod("ut.dir", 0755);
        chdir("ut.dir");
        parts[i].run();
        fflush(stdout);
        chdir("..");
    }
    system("rm -rf ut.dir");
    if (*failures == 0) printf("usertest: OK\n");
    return *failures != 0;
}
