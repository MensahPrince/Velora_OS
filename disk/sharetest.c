// sharetest: memory shared through a descriptor (memfd_create), as desktop
// programs share the pictures of their windows. The same on Linux.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef F_ADD_SEALS
#define F_ADD_SEALS 1033
#define F_GET_SEALS 1034
#endif
enum { SEAL = 1, SHRINK = 2, GROW = 4, WRITE = 8, FUTURE = 16 };

static int failed;
static void check(const char *what, int right) {
    if (!right) {
        failed = 1;
        printf("FAILED: %s (errno %d)\n", what, errno);
    }
}
#define FAILS(call, with) (errno = 0, (call) == -1 && errno == (with))

static void send_fd(int socket, int fd) {
    char byte = 'x', room[CMSG_SPACE(sizeof(int))] = {0};
    struct iovec data = {&byte, 1};
    struct msghdr message = {.msg_iov = &data, .msg_iovlen = 1, .msg_control = room, .msg_controllen = sizeof room};
    struct cmsghdr *head = CMSG_FIRSTHDR(&message);
    head->cmsg_level = SOL_SOCKET;
    head->cmsg_type = SCM_RIGHTS;
    head->cmsg_len = CMSG_LEN(sizeof(int));
    memcpy(CMSG_DATA(head), &fd, sizeof(int));
    check("send a descriptor", sendmsg(socket, &message, 0) == 1);
}

static int receive_fd(int socket) {
    char byte, room[CMSG_SPACE(sizeof(int))];
    struct iovec data = {&byte, 1};
    struct msghdr message = {.msg_iov = &data, .msg_iovlen = 1, .msg_control = room, .msg_controllen = sizeof room};
    int fd = -1;
    if (recvmsg(socket, &message, 0) == 1 && CMSG_FIRSTHDR(&message)) memcpy(&fd, CMSG_DATA(CMSG_FIRSTHDR(&message)), sizeof(int));
    return fd;
}

static long free_memory(void) {
    char text[512] = {0};
    int fd = open("/proc/meminfo", O_RDONLY);
    if (read(fd, text, sizeof text - 1) < 0) return 0;
    close(fd);
    char *at = strstr(text, "MemFree:");
    return at ? atol(at + 8) : 0;
}

static void as_a_file(void) {
    int fd = memfd_create("window", MFD_CLOEXEC);
    check("make one", fd >= 0);
    check("closes on exec", fcntl(fd, F_GETFD) == 1);
    struct stat about;
    check("it's an empty file", fstat(fd, &about) == 0 && S_ISREG(about.st_mode) && about.st_size == 0 && about.st_nlink == 0);
    char name[64] = {0}, path[32];
    snprintf(path, sizeof path, "/proc/self/fd/%d", fd);
    check("its name", readlink(path, name, sizeof name - 1) > 0 && !strcmp(name, "/memfd:window (deleted)"));
    check("write", write(fd, "hello", 5) == 5);
    check("grow", ftruncate(fd, 10000) == 0 && lseek(fd, 0, SEEK_END) == 10000);
    char bytes[16];
    memset(bytes, 1, sizeof bytes);
    check("read", pread(fd, bytes, 10, 0) == 10 && !memcmp(bytes, "hello\0\0\0\0\0", 10));
    check("read at the end", pread(fd, bytes, 16, 9990) == 10 && bytes[0] == 0);
    check("write over a page's end", pwrite(fd, "across", 6, 4093) == 6 && pread(fd, bytes, 6, 4093) == 6 && !memcmp(bytes, "across", 6));
    check("shrink and grow: zeros", ftruncate(fd, 2) == 0 && ftruncate(fd, 6000) == 0 && pread(fd, bytes, 5, 0) == 5 && !memcmp(bytes, "he\0\0\0", 5) &&
        pread(fd, bytes, 6, 4093) == 6 && !memcmp(bytes, "\0\0\0\0\0\0", 6));
    check("sync", fsync(fd) == 0);
    close(fd);
    char longest[251];
    memset(longest, 'a', sizeof longest);
    longest[250] = 0;
    check("a name too long", FAILS(memfd_create(longest, 0), EINVAL));
    longest[249] = 0;
    fd = memfd_create(longest, 0);
    check("the longest name", fd >= 0);
    close(fd);
    check("unknown flags", FAILS(memfd_create("x", 0x800), EINVAL));
    check("no name", FAILS(memfd_create(NULL, 0), EFAULT));
}

static void between_programs(void) {
    enum { SIZE = 3 * 4096 + 100 };
    int pair[2], back[2];
    check("socketpair", socketpair(AF_UNIX, SOCK_STREAM, 0, pair) == 0 && pipe(back) == 0);
    pid_t child = fork();
    if (child == 0) {
        // One that shows what another draws.
        int fd = receive_fd(pair[1]);
        struct stat about;
        unsigned char *seen = fstat(fd, &about) == 0 ? mmap(NULL, about.st_size, PROT_READ, MAP_SHARED, fd, 0) : MAP_FAILED;
        close(fd);
        char byte = seen != MAP_FAILED && about.st_size == SIZE && seen[0] == 11 && seen[SIZE - 1] == 22 && seen[5000] == 0;
        if (write(back[1], &byte, 1) != 1 || read(pair[1], &byte, 1) != 1) _exit(1);
        byte = seen[5000] == 33;
        if (write(back[1], &byte, 1) != 1) _exit(1);
        _exit(0);
    }
    int fd = memfd_create("pixels", MFD_CLOEXEC | MFD_ALLOW_SEALING);
    check("size", ftruncate(fd, SIZE) == 0);
    unsigned char *pixels = mmap(NULL, SIZE, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    check("map", pixels != MAP_FAILED);
    pixels[0] = 11;
    pixels[SIZE - 1] = 22;
    send_fd(pair[0], fd);
    char byte = 0;
    check("the other sees it", read(back[0], &byte, 1) == 1 && byte == 1);
    pixels[5000] = 33;
    check("tell it", write(pair[0], "x", 1) == 1);
    check("and what comes later", read(back[0], &byte, 1) == 1 && byte == 1);
    int status;
    check("it ends well", waitpid(child, &status, 0) == child && status == 0);
    check("read what was drawn", pread(fd, &byte, 1, 5000) == 1 && byte == 33);
    check("write, and see it drawn", pwrite(fd, "\54", 1, 6000) == 1 && pixels[6000] == 44);
    unsigned char *own = mmap(NULL, SIZE, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
    check("a copy of one's own", own != MAP_FAILED && own[0] == 11 && (own[0] = 99) && pixels[0] == 11);
    munmap(own, SIZE);
    close(fd);
    check("it's there without the descriptor", pixels[0] == 11);
    munmap(pixels, SIZE);
    close(pair[0]), close(pair[1]), close(back[0]), close(back[1]);
}

static void seals(void) {
    int fd = memfd_create("plain", 0);
    check("not to be sealed", fcntl(fd, F_GET_SEALS) == SEAL && FAILS(fcntl(fd, F_ADD_SEALS, SHRINK), EPERM));
    close(fd);
    fd = memfd_create("sealed", MFD_ALLOW_SEALING);
    check("none at first", fcntl(fd, F_GET_SEALS) == 0 && ftruncate(fd, 8192) == 0);
    check("one that isn't there", FAILS(fcntl(fd, F_ADD_SEALS, 0x4000), EINVAL));
    check("no shrinking", fcntl(fd, F_ADD_SEALS, SHRINK) == 0 && FAILS(ftruncate(fd, 4096), EPERM) && ftruncate(fd, 12288) == 0);
    check("no growing", fcntl(fd, F_ADD_SEALS, GROW) == 0 && FAILS(ftruncate(fd, 20000), EPERM) && ftruncate(fd, 12288) == 0 && FAILS(pwrite(fd, "x", 1, 12288), EPERM));
    check("both there", fcntl(fd, F_GET_SEALS) == (SHRINK | GROW));
    char *mapped = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    mapped[0] = 1;
    check("in use", FAILS(fcntl(fd, F_ADD_SEALS, WRITE), EBUSY));
    munmap(mapped, 4096);
    check("no writing", fcntl(fd, F_ADD_SEALS, WRITE) == 0 && FAILS(pwrite(fd, "x", 1, 0), EPERM));
    errno = 0;
    check("nor by mapping", mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0) == MAP_FAILED && errno == EPERM);
    mapped = mmap(NULL, 4096, PROT_READ, MAP_SHARED, fd, 0);
    check("reading", mapped != MAP_FAILED && mapped[0] == 1);
    check("not made writable either", FAILS(mprotect(mapped, 4096, PROT_READ | PROT_WRITE), EACCES));
    munmap(mapped, 4096);
    check("the last one", fcntl(fd, F_ADD_SEALS, SEAL) == 0 && FAILS(fcntl(fd, F_ADD_SEALS, SHRINK), EPERM));
    close(fd);
    int pipes[2];
    check("only on these", pipe(pipes) == 0 && FAILS(fcntl(pipes[0], F_GET_SEALS), EINVAL));
    close(pipes[0]), close(pipes[1]);
}

static void nothing_lost(void) {
    long before = 0;
    for (int i = 0; i < 60; i++) {
        if (i == 10) before = free_memory();
        int fd = memfd_create("big", 0);
        check("big", ftruncate(fd, 1 << 20) == 0);
        char *mapped = mmap(NULL, 1 << 20, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
        for (int at = 0; at < 1 << 20; at += 4096) mapped[at] = i;
        if (fork() == 0) {
            mapped[4096] = 7;
            _exit(0);
        }
        wait(NULL);
        check("a child shares it", mapped[4096] == 7);
        if (i % 3 == 0) ftruncate(fd, 4096);
        if (i % 2) munmap(mapped, 1 << 20), close(fd);
        else close(fd), munmap(mapped, 1 << 20);
    }
    // (Others are at work too: 50 MiB went through here.)
    check("all memory comes back", before - free_memory() < 20480);
}

int main(void) {
    as_a_file();
    between_programs();
    seals();
    nothing_lost();
    puts(failed ? "sharetest: FAILED" : "sharetest: OK");
    return failed;
}
