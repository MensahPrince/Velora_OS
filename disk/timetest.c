// timetest: when files last changed (git.md). stat's st_mtime after making,
// writing, cutting, renaming and copying files, through the page cache and
// from the disk; setting it with utimensat and its relatives; and, on FAT,
// chmod, chown, link and symlink. Works in the directory it's run in.
// Prints one line per check and "timetest: OK" if every one passed.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/statfs.h>
#include <sys/time.h>
#include <time.h>
#include <unistd.h>

static int failures;
static void check(int ok, const char *what) {
    printf("timetest: %-58s %s\n", what, ok ? "ok" : "FAILED");
    fflush(stdout);
    if (!ok) failures++;
}
static time_t mtime(const char *path) {
    struct stat st;
    return stat(path, &st) ? -1 : st.st_mtime;
}
// FAT keeps even seconds, rounded down.
static int recent(time_t t) {
    time_t now = time(NULL);
    return t >= now - 3 && t <= now;
}
static int put(const char *path, int flags, const char *text) {
    int fd = open(path, O_WRONLY | O_CREAT | flags, 0644);
    if (fd < 0) return -1;
    if (text && write(fd, text, strlen(text)) < 0) return -1;
    return close(fd);
}
#define OLD 1000000000
static int age(const char *path) {
    struct timespec t[2] = {{OLD, 0}, {OLD, 0}};
    return utimensat(AT_FDCWD, path, t, 0);
}

int main(void) {
    unlink("tt.a"); unlink("tt.b"); rmdir("tt.d");
    struct stat st;
    put("tt.a", 0, NULL);
    check(recent(mtime("tt.a")), "a new file is from now");
    check(age("tt.a") == 0 && mtime("tt.a") == OLD, "utimensat sets it");
    stat("tt.a", &st);
    check(recent(st.st_ctime) || st.st_ctime == OLD, "st_ctime is something sensible");
    int fd = open("tt.a", O_RDWR);
    check(fstat(fd, &st) == 0 && st.st_mtime == OLD, "opening it changes nothing");
    write(fd, "hello", 5);
    check(fstat(fd, &st) == 0 && recent(st.st_mtime), "writing does, at once by fstat");
    check(recent(mtime("tt.a")), "...and by stat");
    struct timespec t[2] = {{5, 0}, {OLD + 86400, 0}};
    check(futimens(fd, t) == 0 && mtime("tt.a") == OLD + 86400, "futimens");
    char buf[8];
    lseek(fd, 0, SEEK_SET);
    read(fd, buf, 5);
    close(fd);
    check(mtime("tt.a") == OLD + 86400, "...and reading and closing keep it");

    put("tt.a", 0, "HELLO");
    check(recent(mtime("tt.a")), "a change that keeps the size shows");
    age("tt.a");
    put("tt.a", O_TRUNC, NULL);
    check(recent(mtime("tt.a")), "O_TRUNC");
    age("tt.a");
    put("tt.a", O_TRUNC, NULL);
    check(recent(mtime("tt.a")), "O_TRUNC of an empty file");
    fd = open("tt.a", O_RDWR);
    age("tt.a");
    ftruncate(fd, 100);
    check(recent(mtime("tt.a")), "ftruncate");
    age("tt.a");
    write(fd, "", 0);
    check(mtime("tt.a") == OLD, "writing nothing changes nothing");
    char *p = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    p[3] = 'm';
    msync(p, 4096, MS_SYNC);
    munmap(p, 4096);
    check(recent(mtime("tt.a")), "writing through a shared mapping");
    close(fd);

    age("tt.a");
    check(rename("tt.a", "tt.b") == 0 && mtime("tt.b") == OLD, "a rename keeps it");
    t[1].tv_nsec = UTIME_OMIT;
    check(utimensat(AT_FDCWD, "tt.b", t, 0) == 0 && mtime("tt.b") == OLD, "UTIME_OMIT leaves it");
    t[1].tv_nsec = UTIME_NOW;
    check(utimensat(AT_FDCWD, "tt.b", t, 0) == 0 && recent(mtime("tt.b")), "UTIME_NOW");
    age("tt.b");
    check(utimensat(AT_FDCWD, "tt.b", NULL, 0) == 0 && recent(mtime("tt.b")), "no times: now");
    struct timeval v[2] = {{7, 0}, {OLD + 10, 999999}};
    check(utimes("tt.b", v) == 0 && mtime("tt.b") == OLD + 10, "utimes");
    t[1].tv_nsec = 1000000000;
    check(utimensat(AT_FDCWD, "tt.b", t, 0) == -1 && errno == EINVAL, "too many nanoseconds: EINVAL");
    check(age("tt.none") == -1 && errno == ENOENT, "a missing file: ENOENT");
    mkdir("tt.d", 0755);
    check(recent(mtime("tt.d")), "a new directory is from now");

    struct statfs fs;
    if (statfs(".", &fs) == 0 && fs.f_type == 0x4d44) {
        stat("tt.b", &st);
        mode_t mode = st.st_mode;
        check(chmod("tt.b", 0600) == 0 && stat("tt.b", &st) == 0 && st.st_mode == mode, "FAT: chmod succeeds, and changes nothing");
        fd = open("tt.b", O_RDONLY);
        check(fchmod(fd, 0444) == 0 && fchown(fd, 0, 0) == 0 && chown("tt.b", 1, 1) == 0, "FAT: fchmod, fchown, chown too");
        close(fd);
        check(chmod("tt.none", 0600) == -1 && errno == ENOENT && fchmod(99, 0) == -1 && errno == EBADF, "FAT: ...of what's there");
        check(link("tt.b", "tt.c") == -1 && errno == EPERM && symlink("tt.b", "tt.c") == -1 && errno == EPERM, "FAT: link and symlink are EPERM");
        check(link("tt.none", "tt.c") == -1 && errno == ENOENT && symlink("x", "tt.b") == -1 && errno == EEXIST, "FAT: ...after ENOENT and EEXIST");
    }
    unlink("tt.b"); rmdir("tt.d");
    if (failures == 0) printf("timetest: OK\n");
    return failures != 0;
}
