/*
 * filetest.c — exercises the file and directory syscalls through ordinary
 * libc calls: mkdir, creating and writing a file, reading it back, seeking,
 * stat, listing a directory, chdir/getcwd, rename, unlink, rmdir, plus
 * uname and the clock. Prints "filetest: OK" only if every check passed,
 * and cleans up after itself either way.
 */
#include <dirent.h>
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
    CHECK(found && count == 1);

    CHECK(unlink("renamed.txt") == 0);
    CHECK(chdir("..") == 0);
    CHECK(rmdir("/ftest") == 0);
    CHECK(stat("/ftest", &st) != 0);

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
