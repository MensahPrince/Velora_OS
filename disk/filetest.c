/*
 * filetest.c — exercises the file and directory syscalls through ordinary
 * libc calls: mkdir, creating and writing a file, reading it back, seeking,
 * stat, listing a directory, chdir/getcwd, rename, unlink, rmdir, plus
 * uname and the clock. Prints "filetest: OK" only if every check passed,
 * and cleans up after itself either way.
 */
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/utsname.h>
#include <time.h>
#include <unistd.h>

static int failures;

#define CHECK(cond)                                         \
    do {                                                    \
        if (!(cond)) {                                      \
            printf("filetest: FAILED: %s (line %d)\n", #cond, __LINE__); \
            failures++;                                     \
        }                                                   \
    } while (0)

int main(void) {
    const char *text = "written by a Linux program on Velora\n";
    char buf[128];
    struct stat st;

    CHECK(mkdir("/ftest", 0755) == 0);
    CHECK(stat("/ftest", &st) == 0 && S_ISDIR(st.st_mode));

    int fd = open("/ftest/note.txt", O_CREAT | O_WRONLY | O_TRUNC, 0644);
    CHECK(fd >= 0);
    CHECK(write(fd, text, strlen(text)) == (ssize_t)strlen(text));
    CHECK(close(fd) == 0);

    CHECK(stat("/ftest/note.txt", &st) == 0 && S_ISREG(st.st_mode) && st.st_size == (off_t)strlen(text));

    fd = open("/ftest/note.txt", O_RDONLY);
    CHECK(fd >= 0);
    ssize_t n = read(fd, buf, sizeof buf - 1);
    CHECK(n == (ssize_t)strlen(text) && memcmp(buf, text, n) == 0);
    CHECK(lseek(fd, 11, SEEK_SET) == 11);
    n = read(fd, buf, 7);
    CHECK(n == 7 && memcmp(buf, "a Linux", 7) == 0);
    CHECK(fstat(fd, &st) == 0 && st.st_size == (off_t)strlen(text));
    close(fd);

    /* Appending through stdio. */
    FILE *f = fopen("/ftest/note.txt", "a");
    CHECK(f != NULL);
    if (f) { fprintf(f, "appended line %d\n", 2); fclose(f); }
    CHECK(stat("/ftest/note.txt", &st) == 0 && st.st_size == (off_t)strlen(text) + 16);

    CHECK(chdir("/ftest") == 0);
    CHECK(getcwd(buf, sizeof buf) && strcmp(buf, "/ftest") == 0);
    CHECK(rename("note.txt", "renamed.txt") == 0);
    CHECK(access("/ftest/renamed.txt", F_OK) == 0);
    CHECK(access("/ftest/note.txt", F_OK) != 0);

    DIR *dir = opendir(".");
    int found = 0, count = 0;
    CHECK(dir != NULL);
    if (dir) {
        struct dirent *e;
        while ((e = readdir(dir))) {
            count++;
            if (strcmp(e->d_name, "renamed.txt") == 0 && e->d_type == DT_REG) found = 1;
        }
        closedir(dir);
    }
    CHECK(found && count == 3); // renamed.txt, and . and .. as on Linux

    CHECK(unlink("renamed.txt") == 0);
    CHECK(chdir("..") == 0);
    CHECK(rmdir("/ftest") == 0);
    CHECK(stat("/ftest", &st) != 0);

    /* The *at calls, relative to an open directory rather than the cwd. */
    CHECK(mkdir("/atdir", 0755) == 0);
    CHECK(mkdir("/atdir/sub", 0755) == 0);
    int dfd = open("/atdir", O_RDONLY | O_DIRECTORY);
    CHECK(dfd >= 0);
    int afd = openat(dfd, "a.txt", O_WRONLY | O_CREAT | O_TRUNC, 0644);
    CHECK(afd >= 0 && write(afd, "at!", 3) == 3 && close(afd) == 0);
    CHECK(stat("/atdir/a.txt", &st) == 0 && st.st_size == 3);
    CHECK(fstatat(dfd, "a.txt", &st, 0) == 0 && st.st_size == 3);
    CHECK(faccessat(dfd, "a.txt", R_OK, 0) == 0);
    CHECK(faccessat(dfd, "missing", R_OK, 0) != 0 && errno == ENOENT);
    CHECK(mkdirat(dfd, "made", 0755) == 0 && stat("/atdir/made", &st) == 0 && S_ISDIR(st.st_mode));
    int sfd = openat(dfd, "sub", O_RDONLY | O_DIRECTORY);
    CHECK(sfd >= 0);
    CHECK(renameat(dfd, "a.txt", sfd, "b.txt") == 0); /* across two dirfds */
    CHECK(stat("/atdir/sub/b.txt", &st) == 0 && stat("/atdir/a.txt", &st) != 0);
    CHECK(fstatat(sfd, "../sub/b.txt", &st, 0) == 0 && st.st_size == 3); /* .. from a dirfd */
    CHECK(fstatat(sfd, "/atdir/made", &st, 0) == 0); /* absolute ignores dirfd */
    CHECK(fstatat(dfd, "", &st, 0) != 0 && errno == ENOENT);
    CHECK(fstatat(dfd, "", &st, AT_EMPTY_PATH) == 0 && S_ISDIR(st.st_mode));
    char link[16];
    CHECK(readlinkat(sfd, "b.txt", link, sizeof link) < 0 && errno == EINVAL);
    CHECK(readlinkat(sfd, "nope", link, sizeof link) < 0 && errno == ENOENT);
    int ffd = openat(sfd, "b.txt", O_RDONLY);
    CHECK(ffd >= 0 && openat(ffd, "x", O_RDONLY) < 0 && errno == ENOTDIR); /* a file isn't a dirfd */
    CHECK(openat(999, "x", O_RDONLY) < 0 && errno == EBADF);
    CHECK(fchdir(ffd) != 0 && errno == ENOTDIR);
    close(ffd);
    char cwd[64];
    CHECK(fchdir(sfd) == 0 && getcwd(cwd, sizeof cwd) && strcmp(cwd, "/atdir/sub") == 0);
    CHECK(chdir("/") == 0);
    CHECK(unlinkat(sfd, "b.txt", 0) == 0 && stat("/atdir/sub/b.txt", &st) != 0);
    CHECK(unlinkat(dfd, "made", 0) != 0); /* a directory needs AT_REMOVEDIR */
    CHECK(unlinkat(dfd, "made", AT_REMOVEDIR) == 0);
    CHECK(unlinkat(dfd, "sub", AT_REMOVEDIR) == 0);
    close(sfd);
    close(dfd);
    CHECK(rmdir("/atdir") == 0);

    struct utsname u;
    CHECK(uname(&u) == 0 && strcmp(u.sysname, "Velora") == 0);
    time_t now = time(NULL);
    CHECK(now > 1700000000); /* after late 2023: the RTC was read */
    struct tm *tm = gmtime(&now);
    printf("filetest: %s %s, UTC time %04d-%02d-%02d %02d:%02d\n", u.sysname, u.machine,
           tm->tm_year + 1900, tm->tm_mon + 1, tm->tm_mday, tm->tm_hour, tm->tm_min);

    printf(failures ? "filetest: %d FAILED\n" : "filetest: OK\n", failures);
    return failures != 0;
}
