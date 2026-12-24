// ============================================================
// winwords.c
// An ordinary C program, with nothing about Windows in it: it counts the
// words of its input. MinGW builds it as it does any other, with the printf
// that it puts in programs itself.
// ============================================================

#include <ctype.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

struct word {
    struct word *next;
    int count;
    char text[];
};

int main(int argc, char **argv) {
    struct word *words = NULL;
    int total = 0, different = 0;
    char line[1000];
    if (argc > 1) {
        fprintf(stderr, "usage: %s < FILE\n", argv[0]);
        return 2;
    }
    while (fgets(line, sizeof line, stdin)) {
        for (char *at = line; *at;) {
            size_t length = strcspn(at, " \t\r\n.,;:!?\"()");
            if (!length) {
                at++;
                continue;
            }
            struct word *word = words;
            while (word && (strncmp(word->text, at, length) || word->text[length])) {
                word = word->next;
            }
            if (!word) {
                word = calloc(1, sizeof *word + length + 1);
                if (!word) {
                    perror("winwords");
                    return 1;
                }
                memcpy(word->text, at, length);
                word->next = words;
                words = word;
                different++;
            }
            word->count++;
            total++;
            at += length;
        }
    }
    printf("%d words, %d different\n", total, different);
    while (words) {
        struct word *next = words->next;
        if (words->count > 1) {
            printf("%5d  %5.1f%%  %s\n", words->count, 100.0 * words->count / total, words->text);
        }
        free(words);
        words = next;
    }
    return 0;
}
