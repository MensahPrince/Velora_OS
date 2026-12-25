// hometest.c
// A program whose root is a directory in /apps (src/fs.rs, apps.md): its own
// files are there, and a person's, the devices and /tmp are Velora's. Only for
// Velora: Linux has nothing like it.

#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

static int bad;
#define CHECK(ok, what) do { int o_ = !!(ok); printf("%s %s\n", o_ ? "ok  " : "FAIL", what); bad += !o_; } while (0)

static void put(const char *path, const char *text) {
    int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    if (fd < 0 || write(fd, text, strlen(text)) != (ssize_t)strlen(text)) printf("(%s: %s)\n", path, strerror(errno));
    close(fd);
}
static int has(const char *path, const char *text) {
    char all[200] = "";
    int fd = open(path, O_RDONLY);
    if (fd < 0) return 0;
    ssize_t n = read(fd, all, sizeof all - 1);
    close(fd);
    return n == (ssize_t)strlen(text) && !strcmp(all, text);
}
static int is_at(const char *path) {
    char cwd[300];
    return getcwd(cwd, sizeof cwd) && !strcmp(cwd, path);
}

static void inside(void) {
    struct stat a, b;
    char link[300] = "";
    CHECK(is_at("/tmp/hometest"), "the current directory is still seen");
    CHECK(has("mine", "velora"), "...and read");
    CHECK(has("/etc/own", "source") && has("/tmp/hometest/mine", "velora"), "its own /etc, and Velora's /tmp");
    CHECK(access("/etc/passwd", F_OK) == -1 && errno == ENOENT, "Velora's /etc/passwd isn't there");
    CHECK(access("/busybox", F_OK) == -1 && access("/apps", F_OK) == -1, "nor its programs, nor /apps");
    CHECK(has("/tmp/hometest/../../etc/own", "source"), ".. from what's shared is its own root");
    CHECK(has("/etc/../tmp/hometest/mine", "velora"), "...and back");
    CHECK(has("/../../tmp/hometest/mine", "velora"), "...and .. from the root stays there");
    CHECK(chdir("/tmp") == 0 && is_at("/tmp") && chdir("..") == 0 && is_at("/") && has("etc/own", "source"), "the same step by step");
    CHECK(chdir("tmp/hometest") == 0 && is_at("/tmp/hometest"), "a relative path into it");
    CHECK(has("/tmp/hometest/absolute", "source"), "an absolute link in /tmp starts at its own root");
    CHECK(has("/totmp/mine", "velora"), "a link of its own into /tmp");
    put("/tmp/hometest/new", "app"), put("/etc/new", "app");
    CHECK(rename("/tmp/hometest/new", "/tmp/hometest/newer") == 0 && has("/tmp/hometest/newer", "app"), "making and renaming a file");
    CHECK(access("/dev/null", W_OK) == 0 && stat("/dev/tty", &a) == 0 && S_ISCHR(a.st_mode), "devices");
    CHECK(readlink("/proc/self/exe", link, sizeof link - 1) > 0, "/proc");
    CHECK(stat("/dev", &a) == 0 && stat("/dev/.", &b) == 0 && a.st_ino == b.st_ino && a.st_ino != 0, "/dev is one directory");
    CHECK(has("/etc/resolv.conf", "source") == 0, "/etc/resolv.conf is Velora's");
    CHECK(has("/etc/tmp/own", "source"), "a directory called tmp elsewhere is its own");
    DIR *root = opendir("/");
    int found = 0;
    for (struct dirent *entry; root && (entry = readdir(root));) found += !strcmp(entry->d_name, "etc") || !strcmp(entry->d_name, "apps");
    CHECK(found == 1, "a list of / is its own");
    CHECK(mkdir("/deep", 0755) == 0 && mkdir("/deep/tmp", 0755) == 0 && chroot("/deep") == 0 && chdir("/") == 0, "a root in that root");
    CHECK(access("/tmp/hometest", F_OK) == -1 && errno == ENOENT, "...shares nothing");
}

int main(void) {
    system("rm -rf /apps/hometest /tmp/hometest");
    mkdir("/apps", 0755), mkdir("/apps/hometest", 0755), mkdir("/apps/hometest/etc", 0755), mkdir("/apps/hometest/etc/tmp", 0755);
    mkdir("/tmp/hometest", 0755);
    put("/apps/hometest/etc/own", "source"), put("/apps/hometest/etc/tmp/own", "source"), put("/apps/hometest/etc/resolv.conf", "source");
    put("/tmp/hometest/mine", "velora");
    symlink("/etc/own", "/tmp/hometest/absolute"), symlink("/tmp/hometest", "/apps/hometest/totmp");
    CHECK(chdir("/tmp/hometest") == 0, "start");
    fflush(stdout);
    int status = -1;
    if (fork() == 0) {
        CHECK(chroot("/apps/hometest") == 0, "chroot");
        inside();
        fflush(stdout);
        _exit(bad);
    }
    wait(&status);
    bad += WEXITSTATUS(status);
    CHECK(has("/apps/hometest/etc/new", "app") && access("/etc/new", F_OK) == -1, "what it wrote in /etc is in its own");
    CHECK(has("/tmp/hometest/newer", "app"), "what it wrote in /tmp is in Velora's");
    if (fork() == 0) {
        CHECK(chroot("/apps") == 0 && chdir("/") == 0 && access("/tmp", F_OK) == -1, "/apps itself as a root shares nothing");
        fflush(stdout);
        _exit(bad);
    }
    wait(&status);
    bad += WEXITSTATUS(status);
    system("rm -rf /apps/hometest /tmp/hometest");
    printf(bad ? "hometest: %d FAILED\n" : "hometest: all OK\n", bad);
    return bad != 0;
}
