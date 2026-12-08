/*
 * memtest.c — a heavier Linux program: exercises the kernel's brk and
 * mmap (through musl's malloc), checks every byte it gets back, frees and
 * reallocates, and prints floating-point results (SSE, so per-thread FPU
 * state has to work). Prints "memtest: OK" only if every check passed.
 */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <math.h>

#define BLOCKS 64

static int check(unsigned char *p, size_t n, unsigned char v) {
    for (size_t i = 0; i < n; i++)
        if (p[i] != v) return 0;
    return 1;
}

int main(void) {
    unsigned char *blocks[BLOCKS];
    size_t sizes[BLOCKS];
    int ok = 1;

    /* Small and large: musl serves small ones from the brk heap and
     * large ones (over ~128 KiB) with their own mmap. */
    for (int round = 0; round < 3; round++) {
        for (int i = 0; i < BLOCKS; i++) {
            sizes[i] = (i % 8 == 7) ? 200000 + i * 1000 : 16 + i * 97;
            blocks[i] = malloc(sizes[i]);
            if (!blocks[i]) { printf("memtest: malloc(%lu) failed\n", sizes[i]); return 1; }
            memset(blocks[i], i + round, sizes[i]);
        }
        for (int i = 0; i < BLOCKS; i++) {
            if (!check(blocks[i], sizes[i], (unsigned char)(i + round))) {
                printf("memtest: block %d corrupted in round %d\n", i, round);
                ok = 0;
            }
            free(blocks[i]);
        }
    }

    double total = 0;
    for (int i = 1; i <= 1000; i++) total += 1.0 / i;
    printf("memtest: harmonic(1000) = %.6f, sqrt(2) = %.9f\n", total, sqrt(2.0));

    printf(ok ? "memtest: OK\n" : "memtest: FAILED\n");
    return !ok;
}
