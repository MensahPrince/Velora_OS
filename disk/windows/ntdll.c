// ============================================================
// ntdll.c
// Velora's ntdll.dll: the lowest of a Windows program's DLLs. It makes the
// system calls, and it's what gets a program ready to run.
//
// The kernel maps the program and this, and starts LdrInitializeThunk here.
// That loads the DLLs the program names, and the ones those name; corrects
// the addresses in any that couldn't have the place they were made for;
// fills in where each function they import is; calls each DLL's own start;
// and then starts the program.
//
// All this is in the program's own address space, with no more rights than
// it has. A broken file can only break its own process.
//
// Written from Microsoft's description of the PE format, and from learning
// how Wine and ReactOS go about it. No code is theirs.
// ============================================================

#define BUILDING_NTDLL
#include "nt.h"

// ------------------------------------------------------------
// System calls. The numbers are Velora's (src/personality/windows/mod.rs).
// ------------------------------------------------------------

// `syscall` overwrites RCX, so the first argument goes in R10. The others are
// where the caller put them.
#define SYSTEM_CALL(name, number)                                                                                                \
    __asm__(".globl " #name "\n" #name ":\n"                                                                                     \
            "    movq %rcx, %r10\n"                                                                                              \
            "    movl $" #number ", %eax\n"                                                                                      \
            "    syscall\n"                                                                                                      \
            "    ret\n")

SYSTEM_CALL(NtTerminateProcess, 0);
SYSTEM_CALL(NtWriteFile, 1);
SYSTEM_CALL(NtProtectVirtualMemory, 2);
// Find the DLL called `name` and map it.
SYSTEM_CALL(NtVeloraMapDll, 3);
SYSTEM_CALL(NtAllocateVirtualMemory, 4);
SYSTEM_CALL(NtFreeVirtualMemory, 5);
SYSTEM_CALL(NtQueryVirtualMemory, 6);
NTSTATUS WINAPI NtVeloraMapDll(const UNICODE_STRING *name, BYTE **base);

#define THIS_PROCESS ((HANDLE)-1)

// ------------------------------------------------------------
// Errors
// ------------------------------------------------------------

// The thread's last error is in its block.
DWORD WINAPI RtlGetLastWin32Error(void) {
    DWORD error;
    __asm__("movl %%gs:0x68, %0" : "=r"(error));
    return error;
}

void WINAPI RtlSetLastWin32Error(DWORD error) {
    __asm__ volatile("movl %0, %%gs:0x68" : : "r"(error));
}

DWORD WINAPI RtlNtStatusToDosError(NTSTATUS status) {
    switch (status) {
    case STATUS_SUCCESS: return 0;
    case STATUS_OBJECT_NAME_NOT_FOUND: return 2;    // ERROR_FILE_NOT_FOUND
    case STATUS_FILE_IS_A_DIRECTORY:
    case STATUS_ALREADY_COMMITTED:
    case STATUS_ACCESS_DENIED: return 5;            // ERROR_ACCESS_DENIED
    case STATUS_INVALID_HANDLE: return 6;           // ERROR_INVALID_HANDLE
    case STATUS_NO_MEMORY: return 8;                // ERROR_NOT_ENOUGH_MEMORY
    case STATUS_NOT_SUPPORTED: return 50;           // ERROR_NOT_SUPPORTED
    case STATUS_INFO_LENGTH_MISMATCH: return 24;    // ERROR_BAD_LENGTH
    case STATUS_INVALID_INFO_CLASS:
    case STATUS_INVALID_PAGE_PROTECTION:
    case STATUS_UNABLE_TO_FREE_VM:
    case STATUS_INVALID_PARAMETER: return 87;       // ERROR_INVALID_PARAMETER
    case STATUS_PIPE_BROKEN: return 109;            // ERROR_BROKEN_PIPE
    case STATUS_DISK_FULL: return 112;              // ERROR_DISK_FULL
    case STATUS_INVALID_IMAGE_FORMAT: return 193;   // ERROR_BAD_EXE_FORMAT
    case STATUS_CONFLICTING_ADDRESSES:
    case STATUS_NOT_COMMITTED:
    case STATUS_FREE_VM_NOT_AT_BASE:
    case STATUS_MEMORY_NOT_ALLOCATED: return 487;   // ERROR_INVALID_ADDRESS
    case STATUS_ACCESS_VIOLATION: return 998;       // ERROR_NOACCESS
    case STATUS_IO_DEVICE_ERROR: return 1117;       // ERROR_IO_DEVICE
    case STATUS_COMMITMENT_LIMIT: return 1455;      // ERROR_COMMITMENT_LIMIT
    default: return 317;                            // ERROR_MR_MID_NOT_FOUND: no number for it
    }
}

// ------------------------------------------------------------
// Saying what's wrong. A program that can't start should say why.
// ------------------------------------------------------------

static char message[1024];
static DWORD message_length;

static void say(const char *text) {
    while (*text && message_length < sizeof message) {
        message[message_length++] = *text++;
    }
}

static void say_number(DWORD number, DWORD base) {
    char digits[12];
    int at = sizeof digits - 1;
    digits[at] = 0;
    do {
        digits[--at] = "0123456789abcdef"[number % base];
        number /= base;
    } while (number);
    say(digits + at);
}

NORETURN static void give_up(NTSTATUS status) {
    say("\n");
    IO_STATUS_BLOCK done;
    NtWriteFile(peb()->ProcessParameters->StandardError, NULL, NULL, NULL, &done, message, message_length, NULL, NULL);
    NtTerminateProcess(THIS_PROCESS, status);
    __builtin_trap();
}

// ------------------------------------------------------------
// Images
// ------------------------------------------------------------

#define MAX_MODULES 64
#define NAME_LENGTH 64

typedef struct {
    BYTE *base;
    BYTE *optional; // its optional header
    char name[NAME_LENGTH];
} MODULE;

// In the order they were loaded: ntdll, the program, and its DLLs.
static MODULE modules[MAX_MODULES];
static int module_count;
// The DLLs, each after the ones it needs: the order they start in.
static MODULE *starting[MAX_MODULES];
static int starting_count;

extern BYTE __ImageBase[]; // the linker's: where this DLL is

static WORD word(const BYTE *at) { return *(const WORD *)at; }
static DWORD dword(const BYTE *at) { return *(const DWORD *)at; }

// Entries of the optional header's table of what else is in the image.
enum { EXPORTS = 0, IMPORTS = 1, RELOCATIONS = 5, THREAD_LOCALS = 9 };

// Entry `which`: its address, or NULL if the image has none, and its size.
static BYTE *directory(const MODULE *module, DWORD which, DWORD *size) {
    if (which >= dword(module->optional + 108)) {
        return NULL;
    }
    const BYTE *entry = module->optional + 112 + which * 8;
    *size = dword(entry + 4);
    return dword(entry) && *size ? module->base + dword(entry) : NULL;
}

static char lower(char c) { return c >= 'A' && c <= 'Z' ? c + ('a' - 'A') : c; }

// DLL names are the same in capitals or not.
static BOOL same_name(const char *a, const char *b) {
    while (*a && lower(*a) == lower(*b)) {
        a++;
        b++;
    }
    return *a == *b;
}

static BOOL same(const char *a, const char *b) {
    while (*a && *a == *b) {
        a++;
        b++;
    }
    return *a == *b;
}

static MODULE *add_module(BYTE *base, const char *name) {
    if (module_count == MAX_MODULES) {
        say(name);
        say(": too many DLLs");
        give_up(STATUS_NO_MEMORY);
    }
    MODULE *module = &modules[module_count++];
    module->base = base;
    module->optional = base + dword(base + 0x3C) + 24;
    int i = 0;
    for (; name[i] && i < NAME_LENGTH - 1; i++) {
        module->name[i] = name[i];
    }
    module->name[i] = 0;
    return module;
}

// Let every section of `module` be written, or give each the protection its
// header says again.
static void unlock(const MODULE *module, BOOL writable) {
    const BYTE *file_header = module->optional - 20;
    const BYTE *section = module->optional + word(file_header + 16);
    for (int i = 0; i < word(file_header + 2); i++, section += 40) {
        DWORD flags = dword(section + 36);
        void *address = module->base + dword(section + 12);
        ULONG64 size = dword(section + 8) ? dword(section + 8) : dword(section + 16);
        if (flags >> 31 || !size) {
            continue; // always writable, or nothing there
        }
        // PAGE_READWRITE; PAGE_EXECUTE_READ and PAGE_READONLY
        DWORD old, protection = writable ? 0x04 : flags & 0x20000000 ? 0x20 : 0x02;
        NTSTATUS status = NtProtectVirtualMemory(THIS_PROCESS, &address, &size, protection, &old);
        if (status) {
            say(module->name);
            say(": can't change its memory's protection");
            give_up(status);
        }
    }
}

// The image isn't where it was made for. A list in it says which places
// hold addresses, and each has to move by as much as the image did.
static void relocate(const MODULE *module, ULONG64 distance) {
    DWORD size;
    const BYTE *block = directory(module, RELOCATIONS, &size);
    const BYTE *end = block + size;
    // A block for each page: its offset, the block's size, and 16 bits for
    // each place, 4 of them what kind it is and 12 where in the page.
    while (block && block + 8 <= end) {
        BYTE *page = module->base + dword(block);
        DWORD block_size = dword(block + 4);
        if (block_size < 8) {
            break;
        }
        for (DWORD at = 8; at + 2 <= block_size; at += 2) {
            WORD place = word(block + at);
            switch (place >> 12) {
            case 0: // only fills up the block
                break;
            case 10: // a 64-bit address
                *(ULONG64 *)(page + (place & 0xFFF)) += distance;
                break;
            default:
                say(module->name);
                say(": has an address of a kind that x86-64 doesn't");
                give_up(STATUS_INVALID_IMAGE_FORMAT);
            }
        }
        block += block_size;
    }
}

static MODULE *load(const char *name, const char *needed_by);

// The function (or variable) `module` exports as `name`, or if that's NULL,
// as number `ordinal`. NULL if there isn't one.
static BYTE *find_export(const MODULE *module, const char *name, DWORD ordinal, int depth) {
    DWORD size;
    const BYTE *exports = directory(module, EXPORTS, &size);
    if (!exports) {
        return NULL;
    }
    DWORD first = dword(exports + 16), functions = dword(exports + 20), names = dword(exports + 24);
    const DWORD *addresses = (const DWORD *)(module->base + dword(exports + 28));
    DWORD index = ordinal - first;
    if (name) {
        const DWORD *name_table = (const DWORD *)(module->base + dword(exports + 32));
        const WORD *indexes = (const WORD *)(module->base + dword(exports + 36));
        // They're in order.
        DWORD low = 0, high = names;
        index = functions;
        while (low < high) {
            DWORD middle = (low + high) / 2;
            const char *here = (const char *)module->base + name_table[middle];
            if (same(here, name)) {
                index = indexes[middle];
                break;
            }
            const char *a = here, *b = name;
            while (*a == *b) {
                a++;
                b++;
            }
            if ((BYTE)*a < (BYTE)*b) {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
    }
    if (index >= functions || !addresses[index]) {
        return NULL;
    }
    BYTE *found = module->base + addresses[index];
    if (found < exports || found >= exports + size) {
        return found;
    }

    // An address within the table itself is the name of the real one, in
    // another DLL: "DLL.Function" or "DLL.#5".
    if (depth == 8) {
        return NULL; // going round in circles
    }
    char dll[NAME_LENGTH];
    const char *forward = (const char *)found;
    int length = 0, dot = -1;
    for (; forward[length]; length++) {
        if (forward[length] == '.') {
            dot = length;
        }
    }
    if (dot < 0 || dot + 5 > NAME_LENGTH) {
        return NULL;
    }
    for (int i = 0; i < dot; i++) {
        dll[i] = forward[i];
    }
    for (int i = 0; i < 5; i++) {
        dll[dot + i] = ".dll"[i];
    }
    const char *function = forward + dot + 1;
    const MODULE *other = load(dll, module->name);
    if (*function != '#') {
        return find_export(other, function, 0, depth + 1);
    }
    DWORD number = 0;
    while (*++function) {
        number = number * 10 + (*function - '0');
    }
    return find_export(other, NULL, number, depth + 1);
}

// Fill in the addresses of everything `module` uses from DLLs.
static void import(const MODULE *module) {
    DWORD size;
    const BYTE *dll = directory(module, IMPORTS, &size);
    // For each DLL: a list of what's wanted, the DLL's name, and the list
    // to put the addresses in, which starts as a copy of the first.
    for (; dll && dword(dll + 12); dll += 20) {
        const char *name = (const char *)module->base + dword(dll + 12);
        const MODULE *from = load(name, module->name);
        BYTE **address = (BYTE **)(module->base + dword(dll + 16));
        const ULONG64 *wanted = dword(dll) ? (const ULONG64 *)(module->base + dword(dll)) : (const ULONG64 *)address;
        for (; *wanted; wanted++, address++) {
            BOOL by_number = *wanted >> 63;
            DWORD number = *wanted & 0xFFFF;
            // Before the name is a guess at where it is in the DLL's list.
            const char *function = by_number ? NULL : (const char *)module->base + (DWORD)*wanted + 2;
            BYTE *found = find_export(from, function, number, 0);
            if (!found) {
                say(module->name);
                say(": needs ");
                if (by_number) {
                    say("function number ");
                    say_number(number, 10);
                } else {
                    say(function);
                }
                say(" from ");
                say(from->name);
                say(", which isn't in it");
                give_up(by_number ? STATUS_ORDINAL_NOT_FOUND : STATUS_ENTRYPOINT_NOT_FOUND);
            }
            *address = found;
        }
    }
}

// Make an image that's been mapped ready to run.
static void prepare(const MODULE *module) {
    DWORD size;
    if (directory(module, THREAD_LOCALS, &size)) {
        say(module->name);
        say(": uses thread-local variables, which Velora doesn't have for Windows programs yet");
        give_up(STATUS_NOT_SUPPORTED);
    }
    ULONG64 distance = (ULONG64)module->base - *(const ULONG64 *)(module->optional + 24);
    unlock(module, TRUE);
    if (distance) {
        relocate(module, distance);
    }
    import(module);
    unlock(module, FALSE);
}

// The DLL called `name`, loaded and prepared if it isn't yet. If two need
// each other, the first is found here before it's quite ready, as on Windows.
static MODULE *load(const char *name, const char *needed_by) {
    for (int i = 0; i < module_count; i++) {
        // The program itself is no DLL, whatever it's called.
        if (i != 1 && same_name(modules[i].name, name)) {
            return &modules[i];
        }
    }
    WCHAR wide[NAME_LENGTH];
    int length = 0;
    for (; name[length] && length < NAME_LENGTH - 1; length++) {
        wide[length] = (BYTE)name[length];
    }
    UNICODE_STRING string = {length * 2, length * 2, wide};
    BYTE *base;
    NTSTATUS status = name[length] ? STATUS_OBJECT_NAME_NOT_FOUND : NtVeloraMapDll(&string, &base);
    if (status) {
        say(needed_by);
        say(": needs ");
        say(name);
        if (status == STATUS_OBJECT_NAME_NOT_FOUND) {
            say(", which isn't here");
            give_up(STATUS_DLL_NOT_FOUND);
        }
        say(", which can't be loaded (error 0x");
        say_number(status, 16);
        say(")");
        give_up(status);
    }
    MODULE *module = add_module(base, name);
    prepare(module);
    starting[starting_count++] = module;
    return module;
}

// ------------------------------------------------------------
// Starting and ending
// ------------------------------------------------------------

typedef BOOL(WINAPI *DLL_START)(BYTE *base, DWORD reason, void *reserved);
enum { PROCESS_DETACH = 0, PROCESS_ATTACH = 1 };

static int started; // how many of `starting` have been

static BOOL call_dll(const MODULE *module, DWORD reason) {
    DWORD entry = dword(module->optional + 16);
    // The last argument says the whole process is starting or ending.
    return !entry || ((DLL_START)(module->base + entry))(module->base, reason, (void *)1);
}

void WINAPI RtlExitUserProcess(NTSTATUS status) {
    // One that ends the process itself, from here, isn't called again.
    while (started > 0) {
        call_dll(starting[--started], PROCESS_DETACH);
    }
    NtTerminateProcess(THIS_PROCESS, status);
    __builtin_trap();
}

// The program's file name, for messages.
static const char *program_name(void) {
    static char name[NAME_LENGTH];
    const UNICODE_STRING *path = &peb()->ProcessParameters->ImagePathName;
    int length = path->Length / 2, from = length;
    while (from > 0 && path->Buffer[from - 1] != '\\') {
        from--;
    }
    for (int i = 0; from + i < length && i < NAME_LENGTH - 1; i++) {
        WCHAR c = path->Buffer[from + i];
        name[i] = c < 128 ? c : '?';
    }
    return name;
}

// Where the process starts.
NORETURN void WINAPI LdrInitializeThunk(void) {
    add_module(__ImageBase, "ntdll.dll");
    peb()->ProcessHeap = RtlCreateHeap(0, NULL, 0, 0, NULL, NULL);
    if (!peb()->ProcessHeap) {
        say("no memory for the program's heap");
        give_up(STATUS_NO_MEMORY);
    }
    const MODULE *program = add_module(peb()->ImageBaseAddress, program_name());
    prepare(program);
    while (started < starting_count) {
        const MODULE *dll = starting[started++];
        if (!call_dll(dll, PROCESS_ATTACH)) {
            say(program->name);
            say(": ");
            say(dll->name);
            say(" couldn't start");
            give_up(STATUS_DLL_INIT_FAILED);
        }
    }
    DWORD(WINAPI * start)(PEB *) = (void *)(program->base + dword(program->optional + 16));
    RtlExitUserProcess(start(peb()));
}

// clang makes calls to these of its own accord.
void *memcpy(void *to, const void *from, ULONG64 count) {
    void *start = to;
    __asm__ volatile("rep movsb" : "+D"(to), "+S"(from), "+c"(count) : : "memory");
    return start;
}

void *memset(void *to, int value, ULONG64 count) {
    void *start = to;
    __asm__ volatile("rep stosb" : "+D"(to), "+c"(count) : "a"(value) : "memory");
    return start;
}
