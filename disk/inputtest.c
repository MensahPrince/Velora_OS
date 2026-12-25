// inputtest: the screen, the keyboard and the mouse as programs with windows
// use them (/dev/fb0, /dev/input/event*, and the console's KD requests).
// Their numbers are Linux's, from linux/fb.h, linux/input.h and linux/kd.h,
// which musl doesn't have.
//
// inputtest          checks what needs nobody at the keyboard
// inputtest watch N  prints N events of the mouse and the keyboard
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/sysmacros.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>
#include <pthread.h>

static int failed;
static void check(const char *what, int right) {
    if (!right) {
        failed = 1;
        printf("inputtest: %-60s FAILED (errno %d)\n", what, errno);
    }
}

struct event { uint64_t seconds, micros; uint16_t kind, code; int32_t value; };
#define EVIOCGVERSION 0x80044501
#define EVIOCGID 0x80084502
#define EVIOCGREP 0x80084503
#define EVIOCGNAME(n) _IOC(_IOC_READ, 'E', 6, n)
#define EVIOCGUNIQ(n) _IOC(_IOC_READ, 'E', 8, n)
#define EVIOCGPROP(n) _IOC(_IOC_READ, 'E', 9, n)
#define EVIOCGKEY(n) _IOC(_IOC_READ, 'E', 0x18, n)
#define EVIOCGBIT(kind, n) _IOC(_IOC_READ, 'E', 0x20 + (kind), n)
#define EVIOCGABS(way) _IOC(_IOC_READ, 'E', 0x40 + (way), 24)
#define EVIOCGRAB 0x40044590
#define EVIOCSCLOCKID 0x400445a0
#define FBIOGET_VSCREENINFO 0x4600
#define FBIOPUT_VSCREENINFO 0x4601
#define FBIOGET_FSCREENINFO 0x4602
#define KDSETMODE 0x4B3A
#define KDGETMODE 0x4B3B
#define KDGKBMODE 0x4B44
#define KDSKBMODE 0x4B45

static int bit(const unsigned char *bits, int number) { return bits[number / 8] >> number % 8 & 1; }

static long free_memory(void) {
    char line[128];
    long kilobytes = -1;
    FILE *file = fopen("/proc/meminfo", "r");
    while (file && fgets(line, sizeof line, file)) {
        sscanf(line, "MemFree: %ld", &kilobytes);
    }
    if (file) fclose(file);
    return kilobytes;
}

static void devices(void) {
    int keyboard = open("/dev/input/event0", O_RDONLY | O_NONBLOCK), mouse = open("/dev/input/event1", O_RDONLY | O_NONBLOCK);
    check("the keyboard and the mouse can be opened", keyboard >= 0 && mouse >= 0);
    struct stat what;
    check("they're the devices they should be", !fstat(mouse, &what) && S_ISCHR(what.st_mode) && what.st_rdev == makedev(13, 65));
    unsigned version = 0;
    unsigned short id[4];
    unsigned repeat[2];
    char name[64];
    check("version", ioctl(keyboard, EVIOCGVERSION, &version) == 0 && version == 0x10001);
    check("identity", ioctl(keyboard, EVIOCGID, id) == 0 && id[0] == 0x11);
    int length = ioctl(keyboard, EVIOCGNAME(sizeof name), name);
    check("name", length > 1 && (int)strlen(name) == length - 1);
    memset(name, 'x', sizeof name);
    check("a name cut short", ioctl(keyboard, EVIOCGNAME(3), name) == 3 && name[3] == 'x');
    check("no serial number", ioctl(keyboard, EVIOCGUNIQ(8), name) < 0 && errno == ENOENT);
    check("repeating: the keyboard", ioctl(keyboard, EVIOCGREP, repeat) == 0 && repeat[0] >= 250);
    check("repeating: not the mouse", ioctl(mouse, EVIOCGREP, repeat) < 0 && errno == ENOSYS);
    unsigned char kinds[8] = {0}, keys[96] = {0}, buttons[96] = {0}, ways[8] = {0}, props[8];
    check("the keyboard's kinds", ioctl(keyboard, EVIOCGBIT(0, sizeof kinds), kinds) == 8 && bit(kinds, 1) && !bit(kinds, 2));
    check("the mouse's kinds", ioctl(mouse, EVIOCGBIT(0, sizeof kinds), kinds) == 8 && bit(kinds, 1) && bit(kinds, 2));
    check("keys", ioctl(keyboard, EVIOCGBIT(1, sizeof keys), keys) == 96 && bit(keys, 1) && bit(keys, 30) && bit(keys, 103) && !bit(keys, 0x110));
    check("buttons", ioctl(mouse, EVIOCGBIT(1, sizeof buttons), buttons) == 96 && bit(buttons, 0x110) && bit(buttons, 0x112) && !bit(buttons, 30));
    check("directions", ioctl(mouse, EVIOCGBIT(2, sizeof ways), ways) == 8 && ways[0] == 0x43 && ways[1] == 0x19);
    check("a kind there isn't", ioctl(mouse, EVIOCGBIT(0x1e, sizeof ways), ways) < 0 && errno == EINVAL);
    check("properties", ioctl(mouse, EVIOCGPROP(sizeof props), props) == 8);
    check("a bad address", ioctl(mouse, EVIOCGPROP(8), (void *)8) < 0 && errno == EFAULT);
    memset(buttons, 0xff, sizeof buttons);
    check("no button is down", ioctl(mouse, EVIOCGKEY(sizeof buttons), buttons) == 96 && !bit(buttons, 0x110));
    int tablet = open("/dev/input/event2", O_RDONLY | O_NONBLOCK), place[6] = {9, 9, 9, 9, 9, 9};
    check("the tablet's kinds", ioctl(tablet, EVIOCGBIT(0, sizeof kinds), kinds) == 8 && kinds[0] == 0xf);
    check("its ways", ioctl(tablet, EVIOCGBIT(3, sizeof ways), ways) == 8 && ways[0] == 3 && !ways[1]);
    check("how far they go", ioctl(tablet, EVIOCGABS(1), place) == 0 && place[1] == 0 && place[2] == 32767 && !place[3] && !place[5]);
    check("not the mouse's", ioctl(mouse, EVIOCGABS(1), place) < 0 && errno == EINVAL);
    close(tablet);
    int clock = CLOCK_MONOTONIC;
    check("the clock", ioctl(mouse, EVIOCSCLOCKID, &clock) == 0);
    clock = CLOCK_PROCESS_CPUTIME_ID;
    check("not that one", ioctl(mouse, EVIOCSCLOCKID, &clock) < 0 && errno == EINVAL);

    struct event events[4];
    check("nothing to read: EAGAIN", read(mouse, events, sizeof events) < 0 && errno == EAGAIN);
    check("room for less than one: EINVAL", read(mouse, events, 23) < 0 && errno == EINVAL);
    struct pollfd polled = {mouse, POLLIN, 0};
    check("poll waits", poll(&polled, 1, 20) == 0);
    int watcher = epoll_create1(0);
    struct epoll_event wanted = {EPOLLIN, {0}}, found;
    check("epoll takes it", !epoll_ctl(watcher, EPOLL_CTL_ADD, mouse, &wanted) && epoll_wait(watcher, &found, 1, 20) == 0);
    close(watcher);

    int other = open("/dev/input/event1", O_RDONLY);
    check("one can have it alone", !ioctl(mouse, EVIOCGRAB, 1));
    check("only one", ioctl(other, EVIOCGRAB, 1) < 0 && errno == EBUSY);
    check("and who hasn't can't give it back", ioctl(other, EVIOCGRAB, 0) < 0 && errno == EINVAL);
    check("giving it back", !ioctl(mouse, EVIOCGRAB, 0) && !ioctl(other, EVIOCGRAB, 1));
    close(other); // which gives it back too
    check("closing gives it back", !ioctl(mouse, EVIOCGRAB, 1));
    close(mouse);
    close(keyboard);

    long before = free_memory();
    for (int i = 0; i < 2000; i++) close(open("/dev/input/event1", O_RDONLY));
    check("opening it 2000 times loses nothing", free_memory() > before - 400);
}

static unsigned changing[40], fixed[20];
#define WIDTH changing[0]
#define HEIGHT changing[1]
#define PITCH fixed[12]

static int mode(int console) {
    int now = -1;
    return ioctl(console, KDGETMODE, &now) ? -1 : now;
}

static void *spin(void *forever) {
    while (forever) sched_yield();
    return NULL;
}

// A process that takes the screen, and ends in one of these ways.
static void taking(int console, int way) {
    int ready[2];
    char byte;
    if (pipe(ready)) return;
    pid_t child = fork();
    if (!child) {
        pthread_t thread;
        if (ioctl(console, KDSETMODE, 1) || ioctl(console, KDSKBMODE, 4)) _exit(1);
        for (int i = 0; i < 2; i++) pthread_create(&thread, NULL, spin, &child + 1);
        if (write(ready[1], "", 1) != 1) _exit(1);
        if (way == 0) _exit(0);
        if (way == 1) *(volatile char *)8 = 1;
        for (;;) pause();
    }
    check("it took the screen", read(ready[0], &byte, 1) == 1);
    if (way == 2) {
        check("which is one process's", mode(console) == 1 && ioctl(console, KDSETMODE, 1) < 0 && errno == EBUSY);
        kill(child, SIGKILL);
    }
    waitpid(child, NULL, 0);
    int typed = 0;
    check("the text is back", mode(console) == 0);
    check("so is the terminal's keyboard", !ioctl(console, KDGKBMODE, &typed) && typed == 3);
    close(ready[0]);
    close(ready[1]);
}

static void screen(void) {
    int file = open("/dev/fb0", O_RDWR), console = open("/dev/tty1", O_RDWR | O_NOCTTY);
    if (file < 0 && errno == ENXIO) {
        printf("inputtest: text mode, so there are no pixels to check\n");
        return;
    }
    check("the screen can be opened", file >= 0);
    check("its size", !ioctl(file, FBIOGET_VSCREENINFO, changing) && !ioctl(file, FBIOGET_FSCREENINFO, fixed));
    check("makes sense", WIDTH >= 640 && HEIGHT >= 400 && changing[6] == 32 && PITCH >= WIDTH * 4 && fixed[6] == PITCH * HEIGHT);
    check("the same again is fine", !ioctl(file, FBIOPUT_VSCREENINFO, changing));
    changing[0]++;
    check("another size isn't", ioctl(file, FBIOPUT_VSCREENINFO, changing) < 0 && errno == EINVAL);
    changing[0]--;
    check("it isn't a terminal", !isatty(file) && errno == ENOTTY);
    size_t size = (PITCH * (size_t)HEIGHT + 4095) & ~4095ul;
    check("not past its end", mmap(NULL, size + 4096, 3, MAP_SHARED, file, 0) == MAP_FAILED && errno == EINVAL);
    check("nor from there", mmap(NULL, 4096, 3, MAP_SHARED, file, size) == MAP_FAILED && errno == EINVAL);
    check("nor so far that it wraps", mmap(NULL, 8192, 3, MAP_SHARED, file, -4096l) == MAP_FAILED);
    check("nor as a copy", mmap(NULL, 4096, 3, MAP_PRIVATE, file, 0) == MAP_FAILED);
    int read_only = open("/dev/fb0", O_RDONLY);
    check("not to write, if it's open to read", mmap(NULL, 4096, 3, MAP_SHARED, read_only, 0) == MAP_FAILED && errno == EACCES);
    void *seen = mmap(NULL, 4096, 1, MAP_SHARED, read_only, 0);
    check("but to look", seen != MAP_FAILED && mprotect(seen, 4096, 3) < 0 && errno == EACCES);
    munmap(seen, 4096);
    close(read_only);

    long before = free_memory();
    check("taking the screen", !ioctl(console, KDSETMODE, 1) && mode(console) == 1);
    unsigned *pixels = mmap(NULL, size, 3, MAP_SHARED, file, 0);
    check("its pixels", pixels != MAP_FAILED);
    if (pixels != MAP_FAILED) {
        size_t count = size / 4;
        for (size_t i = 0; i < count; i++) pixels[i] = (unsigned)i * 2654435761u >> 8;
        size_t right = 0;
        for (size_t i = 0; i < count; i += 97) right += (pixels[i] & 0xffffff) == (unsigned)i * 2654435761u >> 8;
        check("hold what's written", right == (count + 96) / 97);
        pid_t child = fork();
        if (!child) {
            pixels[5] = 0x123456;
            pixels[count - 1] = 0x654321;
            _exit(0);
        }
        waitpid(child, NULL, 0);
        check("are the same for a child", (pixels[5] & 0xffffff) == 0x123456 && (pixels[count - 1] & 0xffffff) == 0x654321);
        // From the kernel, too.
        int zero = open("/dev/zero", O_RDONLY);
        check("can be read into", read(zero, pixels, 4096) == 4096 && !(pixels[5] & 0xffffff));
        close(zero);
        check("protected, and again", !mprotect(pixels, size, 1) && !mprotect(pixels, size, 3));
        pixels[7] = 7;
        check("madvise leaves them", !madvise(pixels, 4096, MADV_DONTNEED) && (pixels[7] & 0xffffff) == 7);
        check("part of it goes", !munmap(pixels + 1024, size / 2 & ~4095ul));
        munmap(pixels, size);
        for (int i = 0; i < 30; i++) {
            pixels = mmap(NULL, size, 3, MAP_SHARED, file, 0);
            if (!(child = fork())) _exit(0);
            waitpid(child, NULL, 0);
            munmap(pixels, size);
        }
    }
    printf("this is written while the screen is taken\n");
    check("giving it back", !ioctl(console, KDSETMODE, 0) && mode(console) == 0);
    check("no memory was lost or found", labs(free_memory() - before) < 400);
    check("no such mode", ioctl(console, KDSETMODE, 9) < 0 && errno == EINVAL);
    int ends[2];
    check("only the console has modes", !pipe(ends) && ioctl(ends[0], KDSETMODE, 1) < 0 && errno == ENOTTY);
    for (int way = 0; way < 3; way++) taking(console, way);
    close(file);
    close(console);
}

static int watch(int count) {
    struct pollfd both[2] = {{open("/dev/input/event0", O_RDONLY), POLLIN, 0}, {open("/dev/input/event1", O_RDONLY), POLLIN, 0}};
    int console = open("/dev/tty1", O_RDWR | O_NOCTTY), clock = CLOCK_MONOTONIC;
    ioctl(console, KDSKBMODE, 4);
    ioctl(both[1].fd, EVIOCSCLOCKID, &clock);
    printf("watching\n");
    fflush(stdout);
    while (count > 0) {
        poll(both, 2, -1);
        for (int i = 0; i < 2; i++) {
            struct event events[16];
            if (!both[i].revents) continue;
            ssize_t got = read(both[i].fd, events, sizeof events);
            for (int j = 0; j < got / (int)sizeof *events && count > 0; j++, count--) {
                struct timespec now;
                clock_gettime(i ? CLOCK_MONOTONIC : CLOCK_REALTIME, &now);
                long late = (now.tv_sec - (long)events[j].seconds) * 1000 + now.tv_nsec / 1000000 - (long)events[j].micros / 1000;
                printf("%s %d %d %d%s\n", i ? "mouse" : "key", events[j].kind, events[j].code, events[j].value, late < 0 || late > 500 ? " at the WRONG time" : "");
            }
        }
        fflush(stdout);
    }
    return 0;
}

int main(int argc, char **argv) {
    setvbuf(stdout, NULL, _IOLBF, 0);
    if (argc == 3 && !strcmp(argv[1], "watch")) return watch(atoi(argv[2]));
    devices();
    screen();
    printf("inputtest: %s\n", failed ? "FAILED" : "OK");
    return failed;
}
