// ============================================================
// wininput.c
// Checks reading: files, pipes, and what's typed at the console. What it
// reads is its standard input, so each kind is a run of its own. It asks
// nothing that's only true on Velora.
//
//   printf 'hello, file\n' > f; wininput.exe file < f
//   printf 'hello, pipe\n' | wininput.exe pipe
//   wininput.exe null < /dev/null
//   wininput.exe closed <&-        (an invalid handle)
//   wininput.exe writeonly 0> f
//   wininput.exe typed             asks for lines and keys; not redirected
//   wininput.exe cat               copy the input to the output
//   wininput.exe units N           ReadConsoleW, N at a time, shown as numbers
//   wininput.exe say               WriteConsoleW, to the screen
// ============================================================

#include "check.h"

__declspec(dllimport) NORETURN void WINAPI ExitProcess(DWORD code);
__declspec(dllimport) WCHAR *WINAPI GetCommandLineW(void);
__declspec(dllimport) BOOL WINAPI ReadFile(HANDLE file, void *buffer, DWORD length, DWORD *count, void *overlapped);
__declspec(dllimport) DWORD WINAPI GetFileType(HANDLE file);
__declspec(dllimport) BOOL WINAPI GetConsoleMode(HANDLE file, DWORD *mode);
__declspec(dllimport) BOOL WINAPI SetConsoleMode(HANDLE file, DWORD mode);
__declspec(dllimport) BOOL WINAPI ReadConsoleW(HANDLE file, void *buffer, DWORD length, DWORD *count, void *control);
__declspec(dllimport) BOOL WINAPI ReadConsoleA(HANDLE file, void *buffer, DWORD length, DWORD *count, void *control);
__declspec(dllimport) BOOL WINAPI WriteConsoleW(HANDLE file, const void *buffer, DWORD length, DWORD *written, void *reserved);
__declspec(dllimport) BOOL WINAPI FlushConsoleInputBuffer(HANDLE file);

#define BAD ((void *)0x10)

static HANDLE in;
static char bytes[70000];
static WCHAR units[1000];
static DWORD count;

static BOOL same(const char *text, DWORD length) {
    DWORD i = 0;
    for (; text[i]; i++) {
        if (i >= length || bytes[i] != text[i]) {
            return FALSE;
        }
    }
    return i == length;
}

static BOOL same_units(const char *text, DWORD length) {
    DWORD i = 0;
    for (; text[i]; i++) {
        if (i >= length || units[i] != text[i]) {
            return FALSE;
        }
    }
    return i == length;
}

static BOOL fails(BOOL result, DWORD error) {
    return !result && GetLastError() == error;
}

static BOOL reads(DWORD length, const char *text) {
    count = 12345;
    return ReadFile(in, bytes, length, &count, NULL) && same(text, count);
}

static BOOL reads_units(DWORD length, const char *text) {
    count = 12345;
    return ReadConsoleW(in, units, length, &count, NULL) && same_units(text, count);
}

static void no_console(void) {
    DWORD mode;
    check("it has no console mode", fails(GetConsoleMode(in, &mode), 6));
    check("nor can it be given one", fails(SetConsoleMode(in, 7), 6));
    check("ReadConsoleW isn't for it", fails(ReadConsoleW(in, units, 5, &count, NULL), 6));
}

static void bad_buffers(void) {
    count = 12345;
    check("a bad buffer is refused", fails(ReadFile(in, BAD, 5, &count, NULL), 998) && count == 0);
    check("so is one that's only for reading", fails(ReadFile(in, (void *)"constant", 5, &count, NULL), 998));
    check("and a bad status block",
          NtReadFile(in, NULL, NULL, NULL, BAD, bytes, 5, NULL, NULL) == STATUS_ACCESS_VIOLATION);
    check("reading nothing works", ReadFile(in, bytes, 0, &count, NULL) && count == 0);
}

static void file(void) {
    IO_STATUS_BLOCK status;
    check("it's a file", GetFileType(in) == 1);
    check("and by its number", GetFileType((HANDLE)(ULONG64)(DWORD)-10) == 1);
    no_console();
    bad_buffers();
    check("nothing was lost to that", reads(5, "hello"));
    check("the rest, less than asked", reads(sizeof bytes, ", file\n"));
    check("at the end it works, with nothing", reads(5, ""));
    check("which ntdll calls the end",
          NtReadFile(in, NULL, NULL, NULL, &status, bytes, 5, NULL, NULL) == STATUS_END_OF_FILE);
}

static void piped(void) {
    check("it's a pipe", GetFileType(in) == 3);
    no_console();
    bad_buffers();
    check("nothing was lost to that", reads(5, "hello"));
    check("the rest, less than asked", reads(sizeof bytes, ", pipe\n"));
    check("at the end the pipe is broken", fails(ReadFile(in, bytes, 5, &count, NULL), 109) && count == 0);
    check("and stays so", fails(ReadFile(in, bytes, 5, &count, NULL), 109));
}

static void null_device(void) {
    check("it's a device", GetFileType(in) == 2);
    no_console();
    check("it's at its end", reads(5, ""));
}

static void closed(void) {
    check("it has no type", GetFileType(in) == 0 && GetLastError() == 6);
    no_console();
    check("it can't be read", fails(ReadFile(in, bytes, 5, &count, NULL), 6));
}

static void write_only(void) {
    check("it's a file", GetFileType(in) == 1);
    check("which can't be read", fails(ReadFile(in, bytes, 5, &count, NULL), 5) && count == 0);
}

static ULONG64 clock(void) {
    DWORD low, high;
    __asm__ volatile("rdtsc" : "=a"(low), "=d"(high));
    return (ULONG64)high << 32 | low;
}

static void ask(const char *what) {
    print("type now: ");
    print(what);
    print("\n");
}

static void typed(void) {
    DWORD first, mode;
    check("it's a device", GetFileType(in) == 2);
    check("it has a console mode", GetConsoleMode(in, &first) && (first & 7) == 7);
    ask("hello");
    check("a line ends with CR LF", reads(100, "hello\r\n"));
    ask("abcdef");
    check("a line that doesn't fit", reads(3, "abc"));
    check("goes on", reads(3, "def"));
    check("and ends", reads(3, "\r\n"));
    ask("xyz");
    check("room for all but the end", reads(3, "xyz"));
    check("then its CR", reads(1, "\r"));
    check("then its LF", reads(1, "\n"));
    ask("");
    check("an empty line", reads(100, "\r\n"));
    ask("wide");
    check("ReadConsoleW", reads_units(100, "wide\r\n"));
    ask("four");
    check("room for its CR only", reads_units(5, "four\r"));
    check("then its LF", reads_units(5, "\n"));
    ask("narrow");
    check("ReadConsoleA", ReadConsoleA(in, bytes, 100, &count, NULL) && same("narrow\r\n", count));

    // Single keys: no lines, no echo, and Ctrl+C is one too.
    check("asking for keys", SetConsoleMode(in, first & ~7u));
    check("is what it then says", GetConsoleMode(in, &mode) && mode == (first & ~7u));
    ask("the key q");
    check("a key comes without Enter", reads_units(100, "q"));
    ask("Enter");
    check("Enter is CR", reads_units(100, "\r"));
    ask("Backspace");
    check("Backspace is 8", reads_units(100, "\b"));
    ask("Backspace again");
    check("by ReadFile too", reads(100, "\b"));
    ask("Ctrl+C");
    check("Ctrl+C is 3", reads_units(100, "\3"));
    ask("Ctrl+S");
    check("Ctrl+S is 19", reads_units(100, "\23"));
    check("back to lines", SetConsoleMode(in, first) && GetConsoleMode(in, &mode) && mode == first);
    ask("again");
    check("which work as before", reads(100, "again\r\n"));

    ask("lost, within a few seconds");
    for (ULONG64 start = clock(); clock() - start < 12000000000;) {
    }
    check("forgetting what's been typed", FlushConsoleInputBuffer(in));
    ask("kept");
    check("leaves what comes after", reads(100, "kept\r\n"));
}

static BOOL is(const WCHAR *text, const char *word) {
    while (*word && *text == *word) {
        text++, word++;
    }
    return !*word && (!*text || *text == ' ');
}

static void number(DWORD value) {
    char digits[] = "0000 ";
    for (int i = 3; i >= 0; i--, value >>= 4) {
        digits[i] = "0123456789abcdef"[value & 15];
    }
    print(digits);
}

void start(void) {
    WCHAR *word = GetCommandLineW();
    while (*word && *word != ' ') {
        word++;
    }
    while (*word == ' ') {
        word++;
    }
    in = GetStdHandle(-10);
    if (is(word, "file")) {
        file();
    } else if (is(word, "pipe")) {
        piped();
    } else if (is(word, "null")) {
        null_device();
    } else if (is(word, "closed")) {
        closed();
    } else if (is(word, "writeonly")) {
        write_only();
    } else if (is(word, "typed")) {
        typed();
    } else if (is(word, "cat")) {
        while (ReadFile(in, bytes, sizeof bytes, &count, NULL) && count) {
            DWORD written;
            if (!WriteFile(GetStdHandle(-11), bytes, count, &written, NULL)) {
                ExitProcess(1);
            }
        }
        ExitProcess(0);
    } else if (is(word, "units")) {
        DWORD length = 0;
        for (word += 6; *word >= '0' && *word <= '9'; word++) {
            length = length * 10 + *word - '0';
        }
        while (ReadConsoleW(in, units, length, &count, NULL) && count) {
            for (DWORD i = 0; i < count; i++) {
                number(units[i]);
            }
            print("/\n");
        }
        ExitProcess(0);
    } else if (is(word, "say")) {
        // With a character cut in two, and half of one.
        static const WCHAR text[] = {'<', 0xE9, 0x20AC, 0xD83D, 0xDE00, 0xD800, '>', '\r', '\n'};
        HANDLE out = GetStdHandle(-11);
        DWORD mode, first = 0, second = 0;
        check("the screen has a mode", GetConsoleMode(out, &mode) && (mode & 3) == 3);
        check("writing half of it", WriteConsoleW(out, text, 4, &first, NULL) && first == 4);
        check("and the rest", WriteConsoleW(out, text + 4, 5, &second, NULL) && second == 5);
    } else {
        print("wininput: file, pipe, null, closed, writeonly, typed, cat, units N or say\n");
        ExitProcess(100);
    }
    print(failed ? "wininput: some FAILED\n" : "wininput: all passed\n");
    ExitProcess(failed);
}
