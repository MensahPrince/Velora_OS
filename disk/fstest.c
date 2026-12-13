// fstest: the file fixes from the first audit (crashes_audit_1.md,
// item 4). renameat2's flags (RENAME_NOREPLACE, RENAME_EXCHANGE, and
// EINVAL for the rest); empty paths, `.`, `..` and `/` as the last part;
// getdents64's d_off (telldir/seekdir) and the `.` and `..` entries;
// rename's errno for a missing or non-directory parent; and the small
// ones: unlinkat's flags, O_CREAT on a directory, fstat of /dev/null, and
// a trailing slash on a file. Works in a directory `fstest.d` it makes
// and removes. Prints one line per check and "fstest: OK" if every one
// passed; `fstest NAME` runs one part.
#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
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

int main(int argc, char **argv) {
    static const struct { const char *name; void (*run)(void); } parts[] = {
        {"rename", rename_part}, {"dots", dots_part}, {"dirents", dirents_part},
        {"errors", errors_part}, {"small", small_part},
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
