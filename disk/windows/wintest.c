// ============================================================
// wintest.c
// Checks how Velora loads and runs Windows programs. One line for each
// check, and the exit code is how many failed. It asks nothing that's only
// true on Velora, so Wine should pass it as well.
//
//   wintest.exe            the checks
//   wintest.exe args ...   print the command line
//   wintest.exe exit N     end with code N
//   wintest.exe return N   the same, by returning from the start
//   wintest.exe crash      write to memory that's only for reading
//   wintest.exe execute    run data
//   wintest.exe spin       check GS for a while, against other programs
//   wintest.exe forever    run until something ends it
//   wintest.exe much       write 1,000,000 bytes
// ============================================================

#include "nt.h"

__declspec(dllimport) HANDLE WINAPI GetStdHandle(DWORD which);
__declspec(dllimport) BOOL WINAPI WriteFile(HANDLE file, const void *buffer, DWORD length, DWORD *written, void *overlapped);
__declspec(dllimport) NORETURN void WINAPI ExitProcess(DWORD code);
__declspec(dllimport) DWORD WINAPI GetLastError(void);
__declspec(dllimport) void WINAPI SetLastError(DWORD error);
__declspec(dllimport) WCHAR *WINAPI GetCommandLineW(void);

__declspec(dllimport) int one_data;
__declspec(dllimport) int *one_pointer;
__declspec(dllimport) int one_sum(void);
__declspec(dllimport) int one_started(void);
__declspec(dllimport) int one_by_number(void);
__declspec(dllimport) int one_forward(void);
__declspec(dllimport) int one_forward_number(void);
__declspec(dllimport) int two_value(void);

static int failed;

static void print(const char *text) {
    DWORD length = 0, written;
    while (text[length]) {
        length++;
    }
    WriteFile(GetStdHandle(-11), text, length, &written, NULL);
}

static void check(const char *what, BOOL right) {
    print(right ? "ok    " : "FAIL  ");
    print(what);
    print("\n");
    failed += !right;
}

static ULONG64 gs(DWORD offset) {
    ULONG64 value;
    __asm__ volatile("movq %%gs:(%1), %0" : "=r"(value) : "r"((ULONG64)offset));
    return value;
}

// What the compiler calls before making a stack frame of more than a page
// (its size is in RAX): touch each page on the way down, those the thread's
// block says are new.
__asm__(".globl __chkstk\n__chkstk:\n"
        "    pushq %rcx\n    pushq %rax\n"
        "    leaq 24(%rsp), %rcx\n"
        "    subq %rax, %rcx\n"
        "    movq %gs:0x10, %rax\n"
        "1:  cmpq %rax, %rcx\n    jae 2f\n"
        "    subq $0x1000, %rax\n    testb $0, (%rax)\n    jmp 1b\n"
        "2:  popq %rax\n    popq %rcx\n    ret\n");

__attribute__((noinline)) static int big_frame(int depth) {
    volatile char block[100000];
    for (int i = 0; i < (int)sizeof block; i += 1000) {
        block[i] = depth;
    }
    int below = depth ? big_frame(depth - 1) : 0;
    return below + block[99000];
}

static int initialized = 12345;
static int zeros[5000];
static const int constant = 42;
static int *volatile pointer = &initialized;

// The registers a function has to leave alone, across a system call.
static BOOL registers_survive(void) {
    ULONG64 ok;
    __asm__ volatile("movq $0x1111, %%rbx\n movq $0x2222, %%rdi\n movq $0x3333, %%rsi\n movq $0x4444, %%r12\n"
                     "movq $0x5555, %%r15\n movq $0x6666, %%rax\n movq %%rax, %%xmm6\n"
                     "movq $-1, %%rcx\n xorl %%edx, %%edx\n xorl %%r8d, %%r8d\n xorl %%r9d, %%r9d\n"
                     "subq $0x60, %%rsp\n movq $0, 0x20(%%rsp)\n call *%1\n addq $0x60, %%rsp\n"
                     "movq %%xmm6, %%rax\n xorq $0x6666, %%rax\n"
                     "xorq $0x1111, %%rbx\n orq %%rbx, %%rax\n xorq $0x2222, %%rdi\n orq %%rdi, %%rax\n"
                     "xorq $0x3333, %%rsi\n orq %%rsi, %%rax\n xorq $0x4444, %%r12\n orq %%r12, %%rax\n"
                     "xorq $0x5555, %%r15\n orq %%r15, %%rax\n"
                     : "=&a"(ok)
                     : "r"(NtProtectVirtualMemory)
                     : "rbx", "rcx", "rdx", "rsi", "rdi", "r8", "r9", "r10", "r11", "r12", "r15", "xmm0", "xmm1", "xmm2", "xmm3",
                       "xmm4", "xmm5", "xmm6", "memory", "cc");
    return ok == 0;
}

static __declspec(align(4096)) char pages[3 * 4096];

static void protections(void) {
    void *address = pages + 4096 + 10;
    ULONG64 size = 20;
    DWORD old = 0;
    HANDLE self = (HANDLE)-1;
    NTSTATUS status = NtProtectVirtualMemory(self, &address, &size, 0x02, &old);
    check("protect: read-only", status == 0);
    check("protect: address and size come back as whole pages", address == pages + 4096 && size == 4096);
    status = NtProtectVirtualMemory(self, &address, &size, 0x20, &old);
    check("protect: the old protection was read-only", status == 0 && old == 0x02);
    status = NtProtectVirtualMemory(self, &address, &size, 0x04, &old);
    check("protect: the old protection was execute and read", status == 0 && old == 0x20);
    pages[4096] = 1;
    check("protect: writable again", pages[4096] == 1);
    status = NtProtectVirtualMemory(self, &address, &size, 0x03, &old);
    check("protect: two protections at once are refused", status != 0);
    address = (void *)0x10000000000;
    status = NtProtectVirtualMemory(self, &address, &size, 0x04, &old);
    check("protect: memory that isn't there is refused", status != 0);
}

static void writing(void) {
    HANDLE out = GetStdHandle(-11);
    DWORD written = 99;
    SetLastError(0);
    check("write: nothing at all works", WriteFile(out, "", 0, &written, NULL) && written == 0);
    written = 99;
    BOOL result = WriteFile((HANDLE)0x4444, "x", 1, &written, NULL);
    check("write: a bad handle is ERROR_INVALID_HANDLE", !result && GetLastError() == 6);
    check("write: and nothing was written", written == 0);
    result = WriteFile(NULL, "x", 1, &written, NULL);
    check("write: so is no handle", !result && GetLastError() == 6);
    SetLastError(1234);
    check("last error: is what was set", GetLastError() == 1234);
    check("last error: is in the thread's block", (DWORD)gs(0x68) == 1234);
}

static BOOL is(const WCHAR *text, const char *word) {
    while (*word && *text == (BYTE)*word) {
        text++;
        word++;
    }
    return !*word && (!*text || *text == ' ');
}

static const WCHAR *next_word(const WCHAR *text) {
    while (*text && *text != ' ') {
        text++;
    }
    while (*text == ' ') {
        text++;
    }
    return text;
}

static DWORD number(const WCHAR *text) {
    DWORD value = 0;
    while (*text >= '0' && *text <= '9') {
        value = value * 10 + (*text++ - '0');
    }
    return value;
}

// The start itself: note where the stack is, before anything uses it.
__asm__(".globl start\nstart:\n    movq %rsp, %rdx\n    jmp run\n");

int run(PEB *given, ULONG64 stack) {
    int local;
    const WCHAR *line = GetCommandLineW(), *command = next_word(line);
    if (is(command, "args")) {
        for (; *line; line++) {
            char text[2] = {*line < 128 ? *line : '?', 0};
            print(text);
        }
        print("\n");
        return 0;
    }
    if (is(command, "exit")) {
        ExitProcess(number(next_word(command)));
    }
    if (is(command, "return")) {
        return number(next_word(command));
    }
    if (is(command, "crash")) {
        *(volatile int *)&constant = 1;
        return 0;
    }
    if (is(command, "execute")) {
        pages[0] = (char)0xC3; // ret
        ((void (*)(void))pages)();
        return 0;
    }
    if (is(command, "forever")) {
        for (;;) {
            __asm__ volatile("pause");
        }
    }
    if (is(command, "much")) {
        static char block[1000000];
        for (int i = 0; i < (int)sizeof block; i++) {
            block[i] = i % 64 == 63 ? '\n' : 'a' + i % 26;
        }
        DWORD written;
        return !WriteFile(GetStdHandle(-11), block, sizeof block, &written, NULL) || written != sizeof block;
    }
    if (is(command, "spin")) {
        ULONG64 self = gs(0x30);
        for (ULONG64 i = 0; i < 300000000; i++) {
            if (gs(0x30) != self) {
                print("FAIL  GS changed\n");
                return 1;
            }
        }
        print("ok    GS stayed\n");
        return 0;
    }

    check("the thread's block points at itself", *(ULONG64 *)(gs(0x30) + 0x30) == gs(0x30));
    check("the stack is where it says", (ULONG64)&local < gs(0x08) && (ULONG64)&local >= gs(0x10));
    check("the start is given the process's block", given == peb());
    check("the process's block has the program's address", peb()->ImageBaseAddress[0] == 'M' && peb()->ImageBaseAddress[1] == 'Z');
    check("the stack is aligned as after a call", stack % 16 == 8);
    check("data", initialized == 12345 && constant == 42 && *pointer == 12345);
    BOOL all = TRUE;
    for (int i = 0; i < 5000; i++) {
        all &= zeros[i] == 0;
        zeros[i] = i;
    }
    check("data that starts as zeros", all && zeros[4999] == 4999);
    check("3 MB of stack", big_frame(29) == 29 * 30 / 2);
    check("registers survive a system call", registers_survive());

    check("a DLL's function", two_value() == 222);
    check("a DLL's variable", one_data == 111);
    check("an address in a DLL", *one_pointer == 111 && one_pointer == &one_data);
    check("a DLL's table of functions, one from another DLL", one_sum() == 227);
    check("a DLL starts after the one it needs", one_started() == 2);
    check("a function by number", one_by_number() == 77);
    check("a function that's really another DLL's", one_forward() == 222);
    check("the same, by number", one_forward_number() == 99);

    protections();
    writing();
    print(failed ? "wintest: some FAILED\n" : "wintest: all passed\n");
    return failed;
}
