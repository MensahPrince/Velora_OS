// ============================================================
// wincrt.c
// The C library of Windows programs, msvcrt.dll. Built with MinGW, whose
// startup code asks for it as every such program's does. printf is the
// library's own here, not the one MinGW puts in programs: winwords.c has that.
//
//   wincrt.exe              checks what can be checked inside
//   wincrt.exe args A B     the arguments, one on each line
//   wincrt.exe lines        what's typed or piped in, by the line
//   wincrt.exe binary       the bytes of the input, as they come
//   wincrt.exe text         the same as C has them
//   wincrt.exe out N        N lines, with printf
//   wincrt.exe sleep N      N milliseconds
//   wincrt.exe end HOW      exit, return, quick, process, abort, assert, signal
// ============================================================

#define __USE_MINGW_ANSI_STDIO 0
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <float.h>
#include <io.h>
#include <limits.h>
#include <locale.h>
#include <math.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <windows.h>

static int failed, passed;

static void check(const char *what, int right) {
    if (right) {
        passed++;
    } else {
        failed++;
        printf("FAIL  %s\n", what);
    }
}

// ------------------------------------------------------------
// printf
// ------------------------------------------------------------

static void same(int line, const char *want, const char *format, ...) {
    char got[600];
    va_list arguments;
    va_start(arguments, format);
    memset(got, '~', sizeof got);
    int count = vsprintf(got, format, arguments);
    va_end(arguments);
    if (strcmp(got, want) || count != (int)strlen(want)) {
        failed++;
        printf("FAIL  line %d: \"%s\" gave %d [%s], not [%s]\n", line, format, count, got, want);
    } else {
        passed++;
    }
}
#define SAME(want, ...) same(__LINE__, want, __VA_ARGS__)

#pragma GCC diagnostic ignored "-Wformat"
#pragma GCC diagnostic ignored "-Wformat-extra-args"
#pragma GCC diagnostic ignored "-Walloc-size"
#pragma GCC diagnostic ignored "-Wstringop-truncation"

static void whole_numbers(void) {
    SAME("plain", "plain");
    SAME("", "");
    SAME("100%", "%d%%", 100);
    SAME("0 1 -1", "%d %i %d", 0, 1, -1);
    SAME("-2147483648 2147483647", "%d %d", INT_MIN, INT_MAX);
    SAME("4294967295", "%u", -1);
    SAME("-9223372036854775808", "%I64d", LLONG_MIN);
    SAME("18446744073709551615", "%llu", ULLONG_MAX);
    SAME("-1 4294967295", "%ld %lu", -1L, -1L); // a long is 32 bits
    SAME("1", "%I32d", 0x100000001LL);
    SAME("4294967297", "%Id", 0x100000001LL);
    SAME("4464 -1", "%hd %hd", 70000, 65535);
    SAME("   42|42   |00042", "%5d|%-5d|%05d", 42, 42, 42);
    SAME("+42| 42|+42", "%+d|% d|%+ d", 42, 42, 42);
    SAME("-0042|  -42", "%05d|%5d", -42, -42);
    SAME("  042|042  ", "%5.3d|%-5.3d", 42, 42);
    SAME("  042", "%05.3d", 42); // zeros give way to a precision
    SAME("|     ", "%.0d|%5.0d", 0, 0);
    SAME("   42|42   ", "%*d|%*d", 5, 42, -5, 42);
    SAME("042|42", "%.*d|%.*d", 3, 42, -3, 42);
    SAME("ff FF 0xff 0XFF 0", "%x %X %#x %#X %#x", 255, 255, 255, 255, 0);
    SAME("0x0000ff|    0xff", "%#08x|%#8x", 255, 255);
    SAME("17 017 0 017", "%o %#o %#o %#.3o", 15, 15, 0, 15);
    SAME("1777777777777777777777", "%llo", ULLONG_MAX);
    SAME("+00000042", "%+.8I64d", 42LL);
    SAME("0000000000000039 00007F0000000000", "%p %p", (void *)57, (void *)0x7F0000000000);
    SAME("  0X0000000000000039", "%#020p", (void *)57);
    SAME("1 2 3 4 5 6 7 8 9", "%d %d %d %d %d %d %d %d %d", 1, 2, 3, 4, 5, 6, 7, 8, 9);
}

static void texts(void) {
    SAME("a b", "%c %s", 'a', "b");
    SAME("    a|a    |0000a", "%5c|%-5c|%05c", 'a', 'a', 'a');
    SAME("   ab|ab   |000ab", "%5s|%-5s|%05s", "ab", "ab", "ab");
    SAME("ab|   ab|", "%.2s|%5.2s|%.0s", "abc", "abc", "abc");
    SAME("abc", "%.3s", (char[]){'a', 'b', 'c'}); // has no end
    SAME("(null) (nu", "%s %.3s", NULL, NULL);
    SAME("wide|wi|  w", "%ls|%.2S|%3wc", L"wide", L"wide", L'w');
    SAME("thin", "%hs", "thin");
    SAME("y", "%y", 1); // no such letter
    SAME("", "%");
}

static void fractions(void) {
    SAME("0.000000 1.500000 -1.500000", "%f %f %f", 0.0, 1.5, -1.5);
    SAME("-0.000000", "%f", -0.0);
    SAME("1 2 3 -1", "%.0f %.0f %.0f %.0f", 0.5, 1.5, 2.5, -0.5); // a half goes up
    SAME("0 0 1", "%.0f %.0f %.0f", 0.49, 0.05, 0.95);
    SAME("0.13 0.38", "%.2f %.2f", 0.125, 0.375);
    SAME("10.00 9.99 100", "%.2f %.2f %.0f", 9.999, 9.994, 99.5);
    SAME("0.01 0.00", "%.2f %.2f", 0.006, 0.004);
    SAME("3.|3.0", "%#.0f|%.1f", 3.0, 3.0);
    SAME("    3.14|3.14    |00003.14|+3.14", "%8.2f|%-8.2f|%08.2f|%+.2f", 3.14159, 3.14159, 3.14159, 3.14159);
    SAME("-0003.14", "%08.2f", -3.14159);
    SAME("0.33333333333333331000", "%.20f", 1.0 / 3); // 17 digits, then zeros
    SAME("37.8662615745371", "%.13f", 37.866261574537077);
    SAME("100000000000000000000.0", "%.1f", 1e20);
    SAME("123456789012345680000", "%.0f", 123456789012345678901.0);
    SAME("1.797693e+308 2.225074e-308 4.940656e-324", "%e %e %e", DBL_MAX, DBL_MIN, 4.9406564584124654e-324);
    SAME("4.9406564584124654e-324", "%.16e", 4.9406564584124654e-324);
    SAME("0.000000e+000 1.000000e+005 1E-005", "%e %e %.0E", 0.0, 1e5, 1e-5);
    SAME("1.0e+010", "%.1e", 9.99e9);
    SAME("0.0001 1e-005 100000 1e+006", "%g %g %g %g", 1e-4, 1e-5, 1e5, 1e6);
    SAME("0 1.5 1.23457 1.23457E+008", "%g %g %g %G", 0.0, 1.5, 1.23456789, 123456789.0);
    SAME("1.50000 8.e+008 8e+008", "%#g %#1.1g %.1g", 1.5, 789456123.0, 789456123.0);
    SAME("1e+001 10", "%.1g %.2g", 9.9, 9.99);
    SAME("0.1 0.10000000000000001", "%.15g %.17g", 0.1, 0.1);
    SAME("1.#INF00 -1.#INF00 -1.#IND00", "%f %f %f", INFINITY, -INFINITY, -NAN);
    SAME("1.#QNAN0", "%f", NAN);
    SAME("1.#INF 1.#J 1.#INF00e+000", "%g %.2f %e", INFINITY, INFINITY, INFINITY);
    SAME("0000001.#J", "%010.2lf", INFINITY);
    SAME("2 0.5 7", "%g %g %d", 2.0, 0.5, 7);
    char big[400];
    check("the largest number has 309 digits", sprintf(big, "%.0f", DBL_MAX) == 309);
    check("and starts with the right ones", !strncmp(big, "1797693134862315700000", 22));
}

static void buffers(void) {
    char room[8];
    memset(room, '~', 8);
    check("_snprintf with room", _snprintf(room, 8, "%s", "abc") == 3 && !strcmp(room, "abc"));
    memset(room, '~', 8);
    check("_snprintf that just fits has no end", _snprintf(room, 3, "%s", "abc") == 3 && !memcmp(room, "abc~", 4));
    memset(room, '~', 8);
    check("_snprintf with too little gives -1", _snprintf(room, 3, "%s", "abcdef") == -1 && !memcmp(room, "abc~", 4));
    check("_snprintf into nothing counts", _snprintf(NULL, 0, "%d", 12345) == 5);
    check("_scprintf counts", _scprintf("%d %s", 12345, "abc") == 9);
}

// ------------------------------------------------------------
// The rest
// ------------------------------------------------------------

static void strings(void) {
    char room[32];
    const char *text = "one two one";
    check("strlen", strlen(text) == 11 && strlen("") == 0);
    check("strcmp", !strcmp("a", "a") && strcmp("a", "b") < 0 && strcmp("b", "a") > 0 && strcmp("a", "ab") < 0 && strcmp("\xFF", "a") > 0);
    check("strncmp", !strncmp("abc", "abd", 2) && strncmp("abc", "abd", 3) < 0 && !strncmp("a", "b", 0));
    check("_stricmp", !_stricmp("HeLLo", "hEllO") && _stricmp("a", "B") < 0 && !_strnicmp("ABx", "aby", 2));
    check("strcpy and strcat", !strcmp(strcat(strcpy(room, "one"), " two"), "one two"));
    memset(room, '~', sizeof room);
    strncpy(room, "ab", 4);
    check("strncpy fills up", !memcmp(room, "ab\0\0~", 5));
    strncpy(room, text, 3);
    check("strncpy cuts off", !memcmp(room, "one\0~", 5));
    check("strchr", strchr(text, 'o') == text && strchr(text, 0) == text + 11 && !strchr(text, 'x'));
    check("strrchr", strrchr(text, 'o') == text + 8 && !strrchr(text, 'x'));
    check("strstr", strstr(text, "two") == text + 4 && strstr(text, "") == text && !strstr(text, "three") && !strstr("", "a"));
    check("strspn and the like", strspn(text, "eno") == 3 && strcspn(text, " ") == 3 && strpbrk(text, "wt") == text + 4 && !strpbrk(text, "x"));
    check("memchr", memchr(text, 't', 11) == text + 4 && !memchr(text, 't', 4));
    check("memcmp", !memcmp("ab", "ab", 2) && memcmp("ab", "ac", 2) < 0);
    memcpy(room, "0123456789", 11);
    memmove(room + 2, room, 8);
    check("memmove over itself", !strcmp(room, "0101234567"));
    char *copy = _strdup(text);
    check("_strdup", copy && copy != text && !strcmp(copy, text));
    free(copy);
    check("wide ones", wcslen(L"four") == 4 && !wcscmp(L"a", L"a") && wcscmp(L"a", L"b") < 0);
}

static void memory(void) {
    char *block = malloc(100);
    check("malloc", block && ((size_t)block & 15) == 0);
    memset(block, 7, 100);
    block = realloc(block, 100000);
    check("realloc keeps what's there", block && block[0] == 7 && block[99] == 7);
    free(block);
    char *zeros = calloc(1000, 3);
    int clean = zeros != NULL;
    for (int i = 0; i < 3000; i++) {
        clean &= !zeros[i];
    }
    check("calloc", clean);
    free(zeros);
    free(NULL);
    errno = 0;
    volatile size_t huge = (size_t)-1 / 2;
    void *volatile nothing = malloc(huge);
    check("too much says ENOMEM", !nothing && errno == ENOMEM);
    errno = 0;
    void *volatile none = calloc(huge, 4); // or GCC leaves the call out
    check("calloc that overflows", !none && errno == ENOMEM);
    char *some = realloc(NULL, 10);
    check("realloc of nothing, and to nothing", some && !realloc(some, 0));
    check("malloc(0) gives a block", (some = malloc(0)) != NULL);
    free(some);
}

static int caught;
static void catch(int number) {
    caught = number;
}

static void others(int argc, char **argv) {
    check("argv ends", argc >= 1 && argv[0] && !argv[argc]);
    check("getenv", getenv("PATH") && getenv("Path") == getenv("PATH") && !getenv("NO_SUCH_THING") && !getenv("PAT"));
    check("environ", _environ && _environ[0] && strchr(_environ[0], '='));
    SetLastError(1234);
    errno = 5;
    check("errno leaves the last error", errno == 5 && GetLastError() == 1234);
    check("strerror", !strcmp(strerror(0), "No error") && !strcmp(strerror(2), "No such file or directory") && !strcmp(strerror(22), "Invalid argument"));
    check("strerror of no such error", !strcmp(strerror(-1), "Unknown error") && !strcmp(strerror(1000), "Unknown error"));
    struct lconv *c = localeconv();
    check("localeconv", !strcmp(c->decimal_point, ".") && !*c->thousands_sep && c->frac_digits == CHAR_MAX);
    check("setlocale", !strcmp(setlocale(LC_ALL, NULL), "C") && setlocale(LC_ALL, "C") && !setlocale(LC_ALL, "xx_nowhere"));
    check("signal", signal(SIGTERM, catch) == SIG_DFL && !raise(SIGTERM) && caught == SIGTERM);
    check("a handler is for once", signal(SIGTERM, SIG_IGN) == SIG_DFL && !raise(SIGTERM) && signal(SIGTERM, SIG_DFL) == SIG_IGN);
    errno = 0;
    check("no such signal", signal(99, catch) == SIG_ERR && errno == EINVAL);
    check("the streams' numbers", _fileno(stdin) == 0 && _fileno(stdout) == 1 && _fileno(stderr) == 2);
    errno = 0;
    check("no such descriptor", _write(77, "x", 1) == -1 && errno == EBADF);
    check("reading from the output", fgetc(stdout) == EOF && ferror(stdout) && !feof(stdout));
    clearerr(stdout);
    check("clearerr", !ferror(stdout));
    check("writing to the input", fputc('x', stdin) == EOF && ferror(stdin));
    clearerr(stdin);
    check("ungetc", ungetc('x', stdin) == 'x' && fgetc(stdin) == 'x' && ungetc(EOF, stdin) == EOF);
}

static void kernel(void) {
    CRITICAL_SECTION section;
    InitializeCriticalSection(&section);
    EnterCriticalSection(&section);
    check("a critical section again", TryEnterCriticalSection(&section) && section.RecursionCount == 2);
    LeaveCriticalSection(&section);
    LeaveCriticalSection(&section);
    check("and free", section.LockCount == -1 && !section.OwningThread);
    DeleteCriticalSection(&section);

    WCHAR wide[16];
    char bytes[16];
    const char *text = "\xC3\xA9\xE2\x82\xAC\xF0\x9F\x98\x80"; // é € and a face
    check("UTF-8 to UTF-16", MultiByteToWideChar(CP_UTF8, 0, text, -1, wide, 16) == 5 && !wcscmp(wide, L"\u00E9\u20AC\U0001F600"));
    check("counted", MultiByteToWideChar(CP_UTF8, 0, text, -1, NULL, 0) == 5 && MultiByteToWideChar(CP_UTF8, 0, text, 2, NULL, 0) == 1);
    check("and back", WideCharToMultiByte(CP_UTF8, 0, wide, -1, bytes, 16, NULL, NULL) == 10 && !strcmp(bytes, text));
    check("too little room", !MultiByteToWideChar(CP_UTF8, 0, text, -1, wide, 2) && GetLastError() == ERROR_INSUFFICIENT_BUFFER);
    check("bad UTF-8", MultiByteToWideChar(CP_UTF8, 0, "a\xFF", -1, wide, 16) == 3 && wide[1] == 0xFFFD);
    check("bad UTF-8 refused", !MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, "a\xFF", -1, wide, 16) && GetLastError() == ERROR_NO_UNICODE_TRANSLATION);
    check("half a pair", WideCharToMultiByte(CP_UTF8, 0, L"\xD800", 1, bytes, 16, NULL, NULL) == 3 && !memcmp(bytes, "\xEF\xBF\xBD", 3));
    check("no length", !MultiByteToWideChar(CP_UTF8, 0, text, 0, wide, 16) && GetLastError() == ERROR_INVALID_PARAMETER);
    void *mine = (void *)kernel;
    void *before = SetUnhandledExceptionFilter(mine);
    check("SetUnhandledExceptionFilter", SetUnhandledExceptionFilter(before) == mine);
    Sleep(0);
    Sleep(20);
    check("Sleep comes back", 1);
}

// ------------------------------------------------------------
// Parts to run on their own
// ------------------------------------------------------------

static void first(void) {
    printf("called last\n");
}

static void second(void) {
    printf("called first\n");
}

static int end(const char *how) {
    atexit(first);
    atexit(second);
    printf("to be written at the end\n");
    if (!strcmp(how, "exit")) {
        exit(7);
    } else if (!strcmp(how, "quick")) {
        _exit(8);
    } else if (!strcmp(how, "process")) {
        ExitProcess(9);
    } else if (!strcmp(how, "abort")) {
        abort();
    } else if (!strcmp(how, "assert")) {
        assert(!"this is so");
    } else if (!strcmp(how, "signal")) {
        raise(SIGTERM);
    }
    return 10;
}

int main(int argc, char **argv) {
    const char *part = argc > 1 ? argv[1] : "";
    if (!strcmp(part, "args")) {
        for (int i = 2; i < argc; i++) {
            printf("[%s]\n", argv[i]);
        }
    } else if (!strcmp(part, "lines")) {
        char line[16];
        while (fgets(line, sizeof line, stdin)) {
            line[strcspn(line, "\n")] = 0;
            printf("line [%s]\n", line);
        }
        printf("end %d, error %d\n", !!feof(stdin), !!ferror(stdin));
    } else if (!strcmp(part, "binary") || !strcmp(part, "text")) {
        if (part[0] == 'b') {
            _setmode(0, _O_BINARY);
        }
        int c;
        while ((c = getchar()) != EOF) {
            printf("%02X ", c);
        }
        printf("\n");
    } else if (!strcmp(part, "out")) {
        int lines = 0;
        for (const char *c = argc > 2 ? argv[2] : ""; *c; c++) {
            lines = lines * 10 + *c - '0';
        }
        for (int i = 0; i < lines; i++) {
            if (printf("line %d of %d\n", i, lines) < 0) {
                perror("printf");
                return 1;
            }
        }
        if (fflush(stdout)) {
            perror("fflush");
            return 1;
        }
    } else if (!strcmp(part, "sleep")) {
        DWORD length = 0;
        for (const char *c = argc > 2 ? argv[2] : ""; *c; c++) {
            length = length * 10 + *c - '0';
        }
        Sleep(length);
        printf("slept\n");
    } else if (!strcmp(part, "end")) {
        return end(argc > 2 ? argv[2] : "return");
    } else {
        whole_numbers();
        texts();
        fractions();
        buffers();
        strings();
        memory();
        others(argc, argv);
        kernel();
        printf("%d passed, %d failed\n", passed, failed);
        return failed != 0;
    }
    return 0;
}
