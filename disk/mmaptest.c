// mmaptest: checks file-backed and shared mmap against read()/write().
// Prints one line per check and "mmaptest: OK" if every one passed.
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <unistd.h>

static int failures;

static void check(int ok, const char *what) {
    printf("mmaptest: %-44s %s\n", what, ok ? "ok" : "FAILED");
    if (!ok) failures++;
}

// The first `n` bytes of `path`, read with read().
static int read_file(const char *path, char *buf, int n) {
    int fd = open(path, O_RDONLY);
    if (fd < 0) return -1;
    int got = read(fd, buf, n);
    close(fd);
    return got;
}

int main(void) {
    const char *path = "/mmap.dat";
    char buf[9000];

    // A file two and a bit pages long, with a different byte on each page.
    int fd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0644);
    memset(buf, 'a', 4096);
    memset(buf + 4096, 'b', 4096);
    memset(buf + 8192, 'c', 100);
    write(fd, buf, 8292);

    // Private, read-only: sees what write() put there.
    char *p = mmap(0, 8292, PROT_READ, MAP_PRIVATE, fd, 0);
    check(p != MAP_FAILED && p[0] == 'a' && p[4096] == 'b' && p[8291] == 'c', "private mapping reads the file");
    check(p != MAP_FAILED && p[8292] == 0 && p[12287] == 0, "tail of the last page is zeros");

    // A later write() through the descriptor shows in the mapping: both
    // are the page cache's page until someone copies it.
    pwrite(fd, "W", 1, 10);
    check(p[10] == 'W', "write() seen through a private mapping");
    munmap(p, 8292);

    // Private, writable: the program's writes stay its own.
    char *q = mmap(0, 8292, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
    q[0] = 'X';
    read_file(path, buf, 10);
    check(q[0] == 'X' && buf[0] == 'a', "private write doesn't reach the file");

    // An offset: the second page on its own.
    char *r = mmap(0, 4096, PROT_READ, MAP_PRIVATE, fd, 4096);
    check(r != MAP_FAILED && r[0] == 'b' && r[4095] == 'b', "mapping at an offset");
    check(mmap(0, 4096, PROT_READ, MAP_PRIVATE, fd, 100) == MAP_FAILED, "unaligned offset refused");

    // Shared, writable: writes reach the file, seen by read() at once.
    char *s = mmap(0, 8292, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    memcpy(s + 4096, "shared", 6);
    pread(fd, buf, 6, 4096);
    check(memcmp(buf, "shared", 6) == 0, "shared write seen by read()");

    // A fork child writing to the shared mapping: the parent sees it.
    pid_t child = fork();
    if (child == 0) {
        memcpy(s + 100, "child", 5);
        q[1] = 'Y'; // its copy of the private page, not the parent's
        _exit(0);
    }
    waitpid(child, 0, 0);
    check(memcmp(s + 100, "child", 5) == 0, "fork child's shared write seen by parent");
    check(q[1] == 'a', "fork child's private write stays its own");

    // Shared anonymous memory works across fork too.
    int *counter = mmap(0, 4096, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    *counter = 1;
    child = fork();
    if (child == 0) {
        *counter = 42;
        _exit(0);
    }
    waitpid(child, 0, 0);
    check(*counter == 42, "shared anonymous memory across fork");

    // msync, then the file on the disk has it: reopen and read.
    msync(s, 8292, MS_SYNC);
    munmap(s, 8292);
    close(fd);
    read_file(path, buf, 8292);
    check(memcmp(buf + 4096, "shared", 6) == 0 && memcmp(buf + 100, "child", 5) == 0, "shared writes in the file after close");

    // A shared writable mapping needs a descriptor open for writing.
    fd = open(path, O_RDONLY);
    check(mmap(0, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0) == MAP_FAILED, "shared write mapping needs O_RDWR");
    // A mapping outlives its descriptor.
    char *t = mmap(0, 4096, PROT_READ, MAP_SHARED, fd, 0);
    close(fd);
    check(t != MAP_FAILED && t[0] == 'a' && t[10] == 'W', "mapping still readable after close");

    printf("mmaptest: %s\n", failures ? "FAILED" : "OK");
    return failures != 0;
}
