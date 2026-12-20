// bigbss: a program with 200 MiB of zero-initialised data (BSS), which
// elftest runs. Linux maps BSS as zero pages that take memory only once
// touched, so this starts on a machine with less memory to spare; it
// touches three pages, checks they read as zero and keep what's written,
// and that it's using less than 32 MiB (/proc/self/statm's resident
// pages), and exits 0.
#include <stdio.h>

#define SIZE (200u << 20)

static unsigned char big[SIZE];

int main(void) {
    unsigned offsets[] = {0, SIZE / 2, SIZE - 1};
    for (unsigned i = 0; i < 3; i++) {
        if (big[offsets[i]] != 0) return 1;
        big[offsets[i]] = (unsigned char)(i + 1);
    }
    for (unsigned i = 0; i < 3; i++) {
        if (big[offsets[i]] != i + 1) return 2;
    }
    unsigned long size, resident;
    FILE *statm = fopen("/proc/self/statm", "r");
    if (!statm || fscanf(statm, "%lu %lu", &size, &resident) != 2) return 3;
    fclose(statm);
    return resident * 4096 < (32u << 20) ? 0 : 4;
}
