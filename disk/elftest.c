// elftest: the ELF loading and execve fixes from the first audit
// (elf_audit_1.md). Arguments and environment strings as long and as
// many as Linux takes, and E2BIG past its limits; argc never 0; `#!`
// scripts nested five deep (ELOOP past that) and the `#!` line's edge
// cases; EACCES for what isn't executable; the ELF header and PT_INTERP
// checks; a program with 200 MiB of BSS (`bigbss`, next to this one);
// the auxiliary vector; and ignored signals' flags and mask across exec.
// Prints one line per check and "elftest: OK" if every one passed;
// `elftest NAME` runs one part (args, scripts, elf, auxv, signals).
//
// Run it by its full path (/elftest): it runs itself again, and runs
// `bigbss` from the same directory. It writes its scripts and test files
// in the current directory.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/auxv.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>
#include <cpuid.h>

#ifndef AT_EXECFN
#define AT_EXECFN 31
#endif
#ifndef AT_HWCAP2
#define AT_HWCAP2 26
#endif

static int failures;
static const char *self;
static char base[512]; // the current directory, "" for "/"

static void check(int ok, const char *what) {
    printf("elftest: %-58s %s\n", what, ok ? "ok" : "FAILED");
    fflush(stdout);
    if (!ok) failures++;
}

// A path in the current directory.
static char *here(const char *name) {
    static char paths[16][600];
    static int next;
    char *path = paths[next++ % 16];
    snprintf(path, 600, "%s/%s", base, name);
    return path;
}

// Run `path` with `argv` and `envp` in a child. Gives -errno if execve
// failed, otherwise the child's exit status (or 256 + a signal).
static int run(const char *path, char *const argv[], char *const envp[]) {
    int report[2];
    pipe2(report, O_CLOEXEC);
    pid_t child = fork();
    if (child == 0) {
        close(report[0]);
        execve(path, argv, envp);
        int error = errno;
        write(report[1], &error, sizeof error);
        _exit(127);
    }
    close(report[1]);
    int error = 0;
    long got = read(report[0], &error, sizeof error);
    close(report[0]);
    int status;
    waitpid(child, &status, 0);
    if (got == sizeof error) return -error;
    return WIFEXITED(status) ? WEXITSTATUS(status) : 256 + WTERMSIG(status);
}

// Write a file, executable (0755) or not (0644). Velora has no chmod and
// goes by the name, so its result isn't checked.
static void put_file(const char *path, const void *data, size_t len, int executable) {
    unlink(path);
    int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, executable ? 0755 : 0644);
    write(fd, data, len);
    close(fd);
    chmod(path, executable ? 0755 : 0644);
}

static void put_script(const char *path, const char *text) {
    put_file(path, text, strlen(text), 1);
}

// ---- what the child does, chosen by ELFTEST_MODE ----

static int child_main(int argc, char **argv, const char *mode) {
    if (strcmp(mode, "argc") == 0) return argc == atoi(getenv("ELFTEST_N")) ? 0 : 1;
    if (strcmp(mode, "len") == 0) return argc > 1 && strlen(argv[1]) == strtoul(getenv("ELFTEST_N"), 0, 10) ? 0 : 1;
    if (strcmp(mode, "env") == 0) {
        const char *long_value = getenv("ELFTEST_LONG");
        return long_value && strlen(long_value) == strtoul(getenv("ELFTEST_N"), 0, 10) ? 0 : 1;
    }
    if (strcmp(mode, "noargv") == 0) return argc == 1 && argv[0] && argv[0][0] == 0 && argv[1] == NULL ? 0 : 1;
    if (strcmp(mode, "dump") == 0) {
        // Every argument on a line of its own, into ELFTEST_OUT.
        FILE *out = fopen(getenv("ELFTEST_OUT"), "w");
        for (int i = 0; i < argc; i++) fprintf(out, "%s\n", argv[i]);
        fclose(out);
        return 0;
    }
    if (strcmp(mode, "auxv") == 0) {
        int result = 0;
        const char *execfn = (const char *)getauxval(AT_EXECFN);
        if (!execfn || strcmp(execfn, getenv("ELFTEST_PATH")) != 0) result |= 1;
        const char *platform = (const char *)getauxval(AT_PLATFORM);
        if (!platform || strcmp(platform, "x86_64") != 0) result |= 2;
        if (getauxval(AT_CLKTCK) != 100) result |= 4;
        unsigned a, b, c, d;
        __cpuid(1, a, b, c, d);
        if (getauxval(AT_HWCAP) != d) result |= 8;
        errno = 0;
        getauxval(AT_HWCAP2);
        if (errno != 0) result |= 16;
        if (getauxval(AT_PAGESZ) != 4096) result |= 32;
        return result;
    }
    if (strcmp(mode, "signals") == 0) {
        int result = 0;
        struct sigaction old;
        sigaction(SIGUSR1, NULL, &old);
        if (old.sa_handler != SIG_IGN) result |= 1;
        if (old.sa_flags & (SA_RESTART | SA_NODEFER)) result |= 2;
        if (sigismember(&old.sa_mask, SIGUSR2)) result |= 4;
        sigaction(SIGUSR2, NULL, &old);
        if (old.sa_handler != SIG_DFL) result |= 8;
        return result;
    }
    return 99;
}

// An environment for a child: ELFTEST_MODE, ELFTEST_N, and `extra`.
static char **env_for(const char *mode, long n, char *extra) {
    static char mode_var[64], n_var[64];
    static char *env[4];
    snprintf(mode_var, sizeof mode_var, "ELFTEST_MODE=%s", mode);
    snprintf(n_var, sizeof n_var, "ELFTEST_N=%ld", n);
    env[0] = mode_var;
    env[1] = n_var;
    env[2] = extra;
    env[3] = NULL;
    return env;
}

// ---- arguments and environment ----

static void test_args(void) {
    char *argv[3] = {(char *)self, NULL, NULL};

    // One string this long, filled with 'a' and NUL-terminated.
    static char *text;
    if (!text) text = malloc(140000);
    memset(text, 'a', 140000);

    text[300] = 0;
    argv[1] = text;
    check(run(self, argv, env_for("len", 300, NULL)) == 0, "a 300-byte argument");
    memset(text, 'a', 140000);

    text[131071] = 0; // 131072 with its NUL: MAX_ARG_STRLEN
    check(run(self, argv, env_for("len", 131071, NULL)) == 0, "a 131071-byte argument (MAX_ARG_STRLEN with its NUL)");
    text[131071] = 'a';
    text[131072] = 0;
    check(run(self, argv, env_for("len", 131072, NULL)) == -E2BIG, "one byte more: E2BIG");
    memset(text, 'a', 140000);

    static char env_var[400];
    snprintf(env_var, sizeof env_var, "ELFTEST_LONG=%.*s", 300, text);
    argv[1] = NULL;
    check(run(self, argv, env_for("env", 300, env_var)) == 0, "a 300-byte environment string");

    // 1500 arguments.
    static char *many[1501];
    many[0] = (char *)self;
    for (int i = 1; i < 1500; i++) many[i] = "x";
    many[1500] = NULL;
    check(run(self, many, env_for("argc", 1500, NULL)) == 0, "1500 arguments");

    // 20 of 120000 bytes: past 2 MiB.
    static char *huge[22];
    huge[0] = (char *)self;
    text[120000] = 0;
    for (int i = 1; i <= 20; i++) huge[i] = text;
    huge[21] = NULL;
    check(run(self, huge, env_for("argc", 21, NULL)) == -E2BIG, "2.4 MB of arguments: E2BIG");
    memset(text, 'a', 140000);

    // A NULL argv: argc 1, argv[0] "".
    check(run(self, NULL, env_for("noargv", 0, NULL)) == 0, "argv NULL: the program gets argc 1, argv[0] \"\"");

    // A path over 255 bytes (lots of /./).
    static char long_path[1200];
    long_path[0] = 0;
    for (int i = 0; i < 150; i++) strcat(long_path, "/.");
    strcat(long_path, self);
    argv[1] = NULL;
    check(run(long_path, argv, env_for("argc", 1, NULL)) == 0, "a 300-byte path");
}

// ---- scripts ----

static char *read_back(const char *path) {
    static char buf[4096];
    int fd = open(path, O_RDONLY);
    long n = fd < 0 ? 0 : read(fd, buf, sizeof buf - 1);
    if (fd >= 0) close(fd);
    buf[n > 0 ? n : 0] = 0;
    return buf;
}

// Run `path` with one argument "x", the child dumping its argv: the
// dump, or "error N".
static char *dump_of(const char *path) {
    static char result[4096];
    char out_var[700];
    snprintf(out_var, sizeof out_var, "ELFTEST_OUT=%s", here("elft_dump"));
    unlink(here("elft_dump"));
    char *argv[] = {(char *)path, "x", NULL};
    int r = run(path, argv, env_for("dump", 0, out_var));
    if (r != 0) {
        snprintf(result, sizeof result, "error %d", r);
        return result;
    }
    snprintf(result, sizeof result, "%s", read_back(here("elft_dump")));
    return result;
}

static int run_plain(const char *path) {
    char *argv[] = {(char *)path, NULL};
    return run(path, argv, env_for("argc", 1, NULL));
}

static void test_scripts(void) {
    char text[1024], want[2048];

    snprintf(text, sizeof text, "#!%s  one two  \n", self);
    put_script(here("elft_s1"), text);
    snprintf(want, sizeof want, "%s\none two\n%s\nx\n", self, here("elft_s1"));
    check(strcmp(dump_of(here("elft_s1")), want) == 0, "#! with an argument: interpreter, argument, script, args");

    // Five scripts deep: s5's interpreter is s4, ..., s2's is s1.
    for (int i = 2; i <= 6; i++) {
        char name[16];
        snprintf(name, sizeof name, "elft_s%d", i - 1);
        snprintf(text, sizeof text, "#!%s\n", here(name));
        snprintf(name, sizeof name, "elft_s%d", i);
        put_script(here(name), text);
    }
    snprintf(text, sizeof text, "#!%s\n", self);
    put_script(here("elft_s1"), text);
    snprintf(want, sizeof want, "%s\n%s\n%s\n%s\n%s\n%s\nx\n", self, here("elft_s1"), here("elft_s2"), here("elft_s3"),
             here("elft_s4"), here("elft_s5"));
    char *got = dump_of(here("elft_s5"));
    check(strcmp(got, want) == 0, "a script run by a script, five deep");
    if (strcmp(got, want) != 0) printf("elftest:   (got %.60s)\n", got);
    check(strcmp(dump_of(here("elft_s6")), "error -40") == 0, "six deep: ELOOP");

    put_script(here("elft_empty"), "#!\n");
    check(run_plain(here("elft_empty")) == -ENOEXEC, "#! and nothing: ENOEXEC");
    put_script(here("elft_blank"), "#!    \t \n");
    check(run_plain(here("elft_blank")) == -ENOEXEC, "#! and only spaces: ENOEXEC");
    char cut[400] = "#!/";
    memset(cut + 3, 'a', 300);
    cut[303] = 0;
    put_script(here("elft_cut"), cut);
    check(run_plain(here("elft_cut")) == -ENOEXEC, "an interpreter name cut off at 256 bytes: ENOEXEC");
    put_script(here("elft_missing"), "#!/elft_no_such_interpreter\n");
    check(run_plain(here("elft_missing")) == -ENOENT, "an interpreter that isn't there: ENOENT");

    put_file(here("elft_plain.txt"), "#!/bin/sh\n", 10, 0);
    check(run_plain(here("elft_plain.txt")) == -EACCES, "a file that isn't executable: EACCES");
    mkdir(here("elft_dir"), 0755);
    check(run_plain(here("elft_dir")) == -EACCES, "a directory: EACCES");
    snprintf(text, sizeof text, "#!%s\n", here("elft_plain.txt"));
    put_script(here("elft_badinterp"), text);
    check(run_plain(here("elft_badinterp")) == -EACCES, "an interpreter that isn't executable: EACCES");
}

// ---- the ELF header and PT_INTERP ----

static unsigned char *image;
static long image_len;

static void load_self(void) {
    if (image) return;
    int fd = open(self, O_RDONLY);
    image_len = lseek(fd, 0, SEEK_END);
    image = malloc(image_len + 64);
    pread(fd, image, image_len, 0);
    close(fd);
}

// A copy of this program at `name`, with `patch` applied to the copy.
static const char *patched(const char *name, void (*patch)(unsigned char *, long *)) {
    load_self();
    unsigned char *copy = malloc(image_len + 64);
    memcpy(copy, image, image_len);
    long len = image_len;
    patch(copy, &len);
    put_file(here(name), copy, len, 1);
    free(copy);
    return here(name);
}

static unsigned char *phdr(unsigned char *elf, unsigned type) {
    unsigned long phoff;
    unsigned short phnum;
    memcpy(&phoff, elf + 32, 8);
    memcpy(&phnum, elf + 56, 2);
    for (int i = 0; i < phnum; i++) {
        unsigned char *ph = elf + phoff + i * 56;
        unsigned t;
        memcpy(&t, ph, 4);
        if (t == type) return ph;
    }
    return NULL;
}

// PT_GNU_STACK becomes a PT_INTERP at `offset`, `size` bytes long.
static void make_interp(unsigned char *elf, unsigned long offset, unsigned long size) {
    unsigned char *ph = phdr(elf, 0x6474e551);
    unsigned type = 3;
    memcpy(ph, &type, 4);
    memcpy(ph + 8, &offset, 8);
    memcpy(ph + 32, &size, 8);
}

static void bad_phentsize(unsigned char *elf, long *len) {
    (void)len;
    elf[54] = 57;
}
static void no_phdrs(unsigned char *elf, long *len) {
    (void)len;
    elf[56] = elf[57] = 0;
}
static void interp_too_short(unsigned char *elf, long *len) {
    (void)len;
    make_interp(elf, 0, 1);
}
static void interp_no_nul(unsigned char *elf, long *len) {
    (void)len;
    make_interp(elf, 1, 3); // "ELF"
}
static void interp_past_end(unsigned char *elf, long *len) {
    make_interp(elf, *len + 100, 10);
}
static void interp_missing(unsigned char *elf, long *len) {
    memcpy(elf + *len, "/elft_no_such_loader", 21);
    make_interp(elf, *len, 21);
    *len += 21;
}

static void test_elf(void) {
    check(run_plain(patched("elft_phent", bad_phentsize)) == -ENOEXEC, "e_phentsize not 56: ENOEXEC");
    check(run_plain(patched("elft_nophdr", no_phdrs)) == -ENOEXEC, "no program headers: ENOEXEC");
    check(run_plain(patched("elft_interp1", interp_too_short)) == -ENOEXEC, "a 1-byte PT_INTERP: ENOEXEC");
    check(run_plain(patched("elft_interp2", interp_no_nul)) == -ENOEXEC, "a PT_INTERP with no NUL at its end: ENOEXEC");
    check(run_plain(patched("elft_interp3", interp_past_end)) == -EIO, "a PT_INTERP past the end of the file: EIO");
    check(run_plain(patched("elft_interp4", interp_missing)) == -ENOENT, "a PT_INTERP naming a file that isn't there: ENOENT");

    // bigbss, next to this program.
    char path[600];
    snprintf(path, sizeof path, "%s", self);
    char *slash = strrchr(path, '/');
    strcpy(slash + 1, "bigbss");
    char *argv[] = {path, NULL};
    check(run(path, argv, env_for("none", 0, NULL)) == 0, "200 MiB of BSS: runs, using what it touches");
}

// ---- the auxiliary vector ----

static void test_auxv(void) {
    static char path_var[700];
    snprintf(path_var, sizeof path_var, "ELFTEST_PATH=%s", self);
    char *argv[] = {(char *)self, NULL};
    int r = run(self, argv, env_for("auxv", 0, path_var));
    check(r >= 0 && !(r & 1), "AT_EXECFN: the path it was run by");
    check(r >= 0 && !(r & 2), "AT_PLATFORM: \"x86_64\"");
    check(r >= 0 && !(r & 4), "AT_CLKTCK: 100");
    check(r >= 0 && !(r & 8), "AT_HWCAP: CPUID 1's EDX");
    check(r >= 0 && !(r & 16), "AT_HWCAP2 is there");
    check(r >= 0 && !(r & 32), "AT_PAGESZ: 4096");
}

// ---- signals across exec ----

static void on_usr2(int sig) { (void)sig; }

static void test_signals(void) {
    pid_t child = fork();
    if (child == 0) {
        struct sigaction sa;
        memset(&sa, 0, sizeof sa);
        sa.sa_handler = SIG_IGN;
        sa.sa_flags = SA_RESTART | SA_NODEFER;
        sigaddset(&sa.sa_mask, SIGUSR2);
        sigaction(SIGUSR1, &sa, NULL);
        sa.sa_handler = on_usr2;
        sigaction(SIGUSR2, &sa, NULL);
        char *argv[] = {(char *)self, NULL};
        execve(self, argv, env_for("signals", 0, NULL));
        _exit(127);
    }
    int status;
    waitpid(child, &status, 0);
    int r = WIFEXITED(status) ? WEXITSTATUS(status) : -1;
    check(r >= 0 && r != 127 && !(r & 1), "an ignored signal stays ignored");
    check(r >= 0 && r != 127 && !(r & 2), "and loses its flags");
    check(r >= 0 && r != 127 && !(r & 4), "and its mask");
    check(r >= 0 && r != 127 && !(r & 8), "a handled signal goes back to SIG_DFL");
}

int main(int argc, char **argv) {
    const char *mode = getenv("ELFTEST_MODE");
    if (mode) return child_main(argc, argv, mode);
    self = argv[0];
    if (!self || self[0] != '/') {
        printf("elftest: run me by my full path\n");
        return 1;
    }
    getcwd(base, sizeof base);
    if (strcmp(base, "/") == 0) base[0] = 0;

    struct {
        const char *name;
        void (*run)(void);
    } parts[] = {
        {"args", test_args}, {"scripts", test_scripts}, {"elf", test_elf}, {"auxv", test_auxv}, {"signals", test_signals},
    };
    for (unsigned i = 0; i < sizeof parts / sizeof parts[0]; i++) {
        int chosen = argc < 2;
        for (int a = 1; a < argc; a++) chosen |= strcmp(argv[a], parts[i].name) == 0;
        if (chosen) parts[i].run();
    }
    if (failures) {
        printf("elftest: %d FAILED\n", failures);
        return 1;
    }
    printf("elftest: OK\n");
    return 0;
}
