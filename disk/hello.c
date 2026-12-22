/*
 * hello.c — a real Linux program: C, linked statically against musl libc
 * with musl-gcc (see build.rs). Nothing in it knows
 * about Velora: it runs here because the kernel implements the Linux
 * syscall interface (src/personality/linux/mod.rs).
 *
 * It exercises printf (writev), stderr, argv from the initial stack, and
 * reading a file from the disk through fopen/fgets (open/read/close).
 */
#include <stdio.h>
#include <unistd.h>

int main(int argc, char **argv) {
    printf("hello from a real Linux binary (musl libc), pid %d\n", getpid());
    for (int i = 0; i < argc; i++)
        printf("  argv[%d] = \"%s\"\n", i, argv[i]);

    FILE *f = fopen("/docs/a long file name.txt", "r");
    if (f) {
        char line[128];
        if (fgets(line, sizeof line, f))
            printf("  fopen/fgets: %s", line);
        fclose(f);
    } else {
        fprintf(stderr, "  fopen failed\n");
    }
    return 0;
}
