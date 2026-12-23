// ============================================================
// winmemory.c
// Checks the memory Windows programs ask for: VirtualAlloc and the others,
// and the heap. Wine 11.0 passes all but four, for two faults of its own: see
// windows.md.
//
//   winmemory.exe          the checks
//   winmemory.exe crash    read memory that's reserved, not committed
//   winmemory.exe freed    read memory that was released
//   winmemory.exe wrong    give the system calls addresses that are no good
//                          (only for Velora: in Wine these end the program)
// ============================================================

#include "check.h"

__declspec(dllimport) void *WINAPI VirtualAlloc(void *address, ULONG64 size, DWORD type, DWORD protection);
__declspec(dllimport) BOOL WINAPI VirtualFree(void *address, ULONG64 size, DWORD type);
__declspec(dllimport) BOOL WINAPI VirtualProtect(void *address, ULONG64 size, DWORD protection, DWORD *old);
__declspec(dllimport) ULONG64 WINAPI VirtualQuery(const void *address, MEMORY_BASIC_INFORMATION *information, ULONG64 length);
__declspec(dllimport) HANDLE WINAPI GetProcessHeap(void);
__declspec(dllimport) HANDLE WINAPI HeapCreate(DWORD flags, ULONG64 at_first, ULONG64 most);
__declspec(dllimport) BOOL WINAPI HeapDestroy(HANDLE heap);
__declspec(dllimport) void *WINAPI HeapAlloc(HANDLE heap, DWORD flags, ULONG64 size);
__declspec(dllimport) void *WINAPI HeapReAlloc(HANDLE heap, DWORD flags, void *block, ULONG64 size);
__declspec(dllimport) BOOL WINAPI HeapFree(HANDLE heap, DWORD flags, void *block);
__declspec(dllimport) ULONG64 WINAPI HeapSize(HANDLE heap, DWORD flags, const void *block);
__declspec(dllimport) BOOL WINAPI HeapValidate(HANDLE heap, DWORD flags, const void *block);
__declspec(dllimport) WCHAR *WINAPI GetCommandLineW(void);

#define ERROR_INVALID_PARAMETER 87
#define ERROR_INVALID_ADDRESS 487

static BYTE own[3 * 4096];

// Whether the page at `address` is what's said, for `size` from there on.
static BOOL looks(const void *address, const void *base, ULONG64 size, DWORD state, DWORD protection, DWORD first, DWORD type) {
    MEMORY_BASIC_INFORMATION is;
    return VirtualQuery(address, &is, sizeof is) == sizeof is && is.BaseAddress == address && is.AllocationBase == base &&
           is.RegionSize == size && is.State == state && is.Protect == protection && is.AllocationProtect == first && is.Type == type;
}

static BOOL refused(BOOL result, DWORD error) { return !result && GetLastError() == error; }

static BOOL all(const BYTE *at, ULONG64 count, BYTE value) {
    for (ULONG64 i = 0; i < count; i++) {
        if (at[i] != value) {
            return FALSE;
        }
    }
    return TRUE;
}

static void fill(BYTE *at, ULONG64 count, BYTE value) {
    for (ULONG64 i = 0; i < count; i++) {
        ((volatile BYTE *)at)[i] = value;
    }
}

static void reserving(void) {
    BYTE *base = VirtualAlloc(NULL, 0xFFFC, MEM_RESERVE, PAGE_READONLY), *at;
    DWORD old;
    check("reserve: at a multiple of 64 KiB", base && !((ULONG64)base & 0xFFFF));
    check("query: reserved", looks(base, base, 0x10000, MEM_RESERVE, 0, PAGE_READONLY, MEM_PRIVATE));
    check("protect: what's only reserved is refused", refused(VirtualProtect(base, 0xFFFC, PAGE_READONLY, &old), ERROR_INVALID_ADDRESS));
    at = VirtualAlloc(base + 0x2010, 0x1000, MEM_COMMIT, PAGE_READWRITE);
    check("commit: whole pages, all it touches", at == base + 0x2000);
    check("query: committed", looks(base + 0x2000, base, 0x2000, MEM_COMMIT, PAGE_READWRITE, PAGE_READONLY, MEM_PRIVATE));
    check("query: reserved, up to that", looks(base, base, 0x2000, MEM_RESERVE, 0, PAGE_READONLY, MEM_PRIVATE));
    check("query: reserved, after that", looks(base + 0x4000, base, 0xC000, MEM_RESERVE, 0, PAGE_READONLY, MEM_PRIVATE));
    check("commit: it's zeros", all(base + 0x2000, 0x2000, 0));
    fill(base + 0x2000, 0x2000, 0x55);
    at = VirtualAlloc(base + 0x1000, 0x4000, MEM_COMMIT, PAGE_READWRITE);
    check("commit: over some that is already", at == base + 0x1000 && all(base + 0x2000, 0x2000, 0x55) && all(base + 0x4000, 0x1000, 0));
    check("commit: again, with another protection", VirtualAlloc(base + 0x3000, 1, MEM_COMMIT, PAGE_READONLY) == base + 0x3000 &&
              looks(base + 0x3000, base, 0x1000, MEM_COMMIT, PAGE_READONLY, PAGE_READONLY, MEM_PRIVATE) && base[0x3000] == 0x55);
    check("protect: part of it isn't committed", refused(VirtualProtect(base + 0x4000, 0x2000, PAGE_READONLY, &old), ERROR_INVALID_ADDRESS));
    check("protect: the old one comes back", VirtualProtect(base + 0x3000, 1, PAGE_NOACCESS, &old) && old == PAGE_READONLY);
    check("query: no access", looks(base + 0x3000, base, 0x1000, MEM_COMMIT, PAGE_NOACCESS, PAGE_READONLY, MEM_PRIVATE));
    check("protect: what was in it is still there", VirtualProtect(base + 0x3000, 1, PAGE_READWRITE, &old) && old == PAGE_NOACCESS && base[0x3FFF] == 0x55);
    check("decommit", VirtualFree(base + 0x2000, 0x1000, MEM_DECOMMIT) &&
              looks(base + 0x2000, base, 0x1000, MEM_RESERVE, 0, PAGE_READONLY, MEM_PRIVATE));
    check("decommit: what isn't committed is fine", VirtualFree(base + 0x2000, 0x1000, MEM_DECOMMIT));
    check("decommit: committed again, it's zeros", VirtualAlloc(base + 0x2000, 0x1000, MEM_COMMIT, PAGE_READWRITE) && all(base + 0x2000, 0x1000, 0));
    at = VirtualAlloc(base, 0x1000, MEM_RESERVE, PAGE_READWRITE);
    check("reserve: a place that's taken is refused", refused(at != NULL, ERROR_INVALID_ADDRESS));
    check("commit: past the end is refused", refused(VirtualAlloc(base + 0xF000, 0x2000, MEM_COMMIT, PAGE_READWRITE) != NULL, ERROR_INVALID_ADDRESS));
    check("release: with a size is refused", refused(VirtualFree(base, 0x10000, MEM_RELEASE), ERROR_INVALID_PARAMETER));
    check("release: not from the start is refused", refused(VirtualFree(base + 0x1000, 0, MEM_RELEASE), ERROR_INVALID_ADDRESS));
    check("free: neither kind is refused", refused(VirtualFree(base, 0x1000, 0), ERROR_INVALID_PARAMETER));
    check("decommit: all of it, with no size", VirtualFree(base, 0, MEM_DECOMMIT) &&
              looks(base, base, 0x10000, MEM_RESERVE, 0, PAGE_READONLY, MEM_PRIVATE));
    check("release", VirtualFree(base, 0, MEM_RELEASE));
    MEMORY_BASIC_INFORMATION is;
    check("query: free", VirtualQuery(base, &is, sizeof is) && is.State == MEM_FREE && !is.AllocationBase && is.Protect == PAGE_NOACCESS && !is.Type);
    check("release: twice is refused", refused(VirtualFree(base, 0, MEM_RELEASE), ERROR_INVALID_ADDRESS));
    check("reserve: there again, by address", VirtualAlloc(base + 0x1234, 0x1000, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) == base &&
              looks(base, base, 0x3000, MEM_COMMIT, PAGE_READWRITE, PAGE_READWRITE, MEM_PRIVATE) && all(base, 0x3000, 0));
    VirtualFree(base, 0, MEM_RELEASE);
}

static void refusals(void) {
    check("alloc: no size is refused", refused(VirtualAlloc(NULL, 0, MEM_RESERVE, PAGE_NOACCESS) != NULL, ERROR_INVALID_PARAMETER));
    check("alloc: no protection is refused", refused(VirtualAlloc(NULL, 0x1000, MEM_COMMIT, 0) != NULL, ERROR_INVALID_PARAMETER));
    check("alloc: two protections are refused", refused(VirtualAlloc(NULL, 0x1000, MEM_COMMIT, 0x12) != NULL, ERROR_INVALID_PARAMETER));
    check("alloc: copy-on-write is refused", refused(VirtualAlloc(NULL, 0x1000, MEM_COMMIT, PAGE_WRITECOPY) != NULL, ERROR_INVALID_PARAMETER));
    check("alloc: no type is refused", refused(VirtualAlloc(NULL, 0x1000, 0, PAGE_READWRITE) != NULL, ERROR_INVALID_PARAMETER));
    check("alloc: the lowest addresses are refused", refused(VirtualAlloc((void *)0x1000, 0x1000, MEM_RESERVE, PAGE_READWRITE) != NULL, ERROR_INVALID_PARAMETER));
    check("alloc: more than there are addresses for is refused", !VirtualAlloc(NULL, 0x7FFFFFFFFFFFFFFF, MEM_RESERVE, PAGE_READWRITE));
    check("alloc: a size that wraps around is refused", !VirtualAlloc((void *)0x100000, ~0ull, MEM_RESERVE, PAGE_READWRITE));
    MEMORY_BASIC_INFORMATION is;
    SetLastError(0);
    check("query: too little room is ERROR_BAD_LENGTH", !VirtualQuery(own, &is, sizeof is - 1) && GetLastError() == 24);
}

static void images(void) {
    MEMORY_BASIC_INFORMATION is;
    ULONG64 page = (ULONG64)own + 0xFFF & ~0xFFFull;
    check("query: the program's own data", VirtualQuery((void *)page, &is, sizeof is) && is.AllocationBase == peb()->ImageBaseAddress &&
              is.State == MEM_COMMIT && is.Type == MEM_IMAGE && is.AllocationProtect == 0x80);
    check("query: its code", VirtualQuery((void *)images, &is, sizeof is) && is.Protect == PAGE_EXECUTE_READ && is.Type == MEM_IMAGE);
    check("free: a program's image is refused", refused(VirtualFree(peb()->ImageBaseAddress, 0, MEM_RELEASE), ERROR_INVALID_PARAMETER));
    int local = 0;
    check("query: the stack", VirtualQuery(&local, &is, sizeof is) && is.State == MEM_COMMIT && is.Protect == PAGE_READWRITE && is.Type == MEM_PRIVATE);
}

static void lots(void) {
    BYTE *big = VirtualAlloc(NULL, 1ull << 36, MEM_RESERVE, PAGE_READWRITE);
    check("reserve: 64 GB", big != NULL);
    check("query: 64 GB", looks(big, big, 1ull << 36, MEM_RESERVE, 0, PAGE_READWRITE, MEM_PRIVATE));
    check("commit: at its end", VirtualAlloc(big + (1ull << 36) - 1, 1, MEM_COMMIT, PAGE_READWRITE) == big + (1ull << 36) - 4096);
    big[(1ull << 36) - 1] = 1;
    check("query: 64 GB, up to a page at the end", looks(big, big, (1ull << 36) - 4096, MEM_RESERVE, 0, PAGE_READWRITE, MEM_PRIVATE));
    VirtualFree(big, 0, MEM_RELEASE);

    // More in all than the machine has, one after the other.
    BOOL right = TRUE;
    for (int i = 0; i < 40 && right; i++) {
        BYTE *some = VirtualAlloc(NULL, 16 << 20, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE);
        right = some != NULL;
        for (int at = 0; right && at < 16 << 20; at += 4096) {
            right &= !some[at];
            some[at] = 1;
        }
        right = right && VirtualFree(some, 0, MEM_RELEASE);
    }
    check("release: gives the memory back", right);

    static BYTE *many[500];
    for (int i = 0; i < 500; i++) {
        many[i] = VirtualAlloc(NULL, 1, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE);
        right = right && many[i] && !((ULONG64)many[i] & 0xFFFF);
        if (right) {
            *(int *)many[i] = i;
        }
    }
    for (int i = 0; i < 500; i++) {
        right = right && *(int *)many[i] == i && VirtualFree(many[i], 0, MEM_RELEASE);
    }
    check("alloc: 500 at once, each its own 64 KiB", right);

    BYTE *code = VirtualAlloc(NULL, 4096, MEM_COMMIT, PAGE_EXECUTE_READWRITE);
    code[0] = 0xB8, code[1] = 42, code[2] = code[3] = code[4] = 0, code[5] = 0xC3; // mov $42, %eax; ret
    check("alloc: code made while running", ((int (*)(void))code)() == 42);
    VirtualFree(code, 0, MEM_RELEASE);
}

static void heap_calls(void) {
    HANDLE heap = HeapCreate(0, 0, 0);
    check("heap: made, at a multiple of 64 KiB", heap && !((ULONG64)heap & 0xFFFF) && heap != GetProcessHeap());
    BYTE *a = HeapAlloc(heap, 0, 0);
    check("heap: a block of nothing", a && HeapSize(heap, 0, a) == 0 && HeapValidate(heap, 0, a));
    check("heap: made much too large is refused", !HeapReAlloc(heap, 0, a, ~0ull) && !HeapReAlloc(heap, 0, a, ~0ull - 7) && HeapValidate(heap, 0, a));
    check("heap: much too much is refused", !HeapAlloc(heap, 0, ~0ull) && !HeapAlloc(heap, 0, ~0ull - 40));
    check("heap: freed", HeapFree(heap, 0, a) && !HeapValidate(heap, 0, a));
    check("heap: freeing nothing works", HeapFree(heap, 0, NULL));
    check("heap: making nothing larger doesn't", !HeapReAlloc(heap, 0, NULL, 1));
    a = HeapAlloc(heap, 0, 13);
    fill(a, 13, 7);
    a = HeapReAlloc(heap, HEAP_ZERO_MEMORY, a, 3000);
    check("heap: made larger, with zeros", a && HeapSize(heap, 0, a) == 3000 && all(a, 13, 7) && all(a + 13, 2987, 0));
    BYTE *b = HeapAlloc(heap, 0, 100); // in the way
    BYTE *c = HeapReAlloc(heap, HEAP_REALLOC_IN_PLACE_ONLY, a, 20);
    check("heap: made smaller, where it is", c == a && HeapSize(heap, 0, a) == 20 && all(a, 13, 7));
    check("heap: too large for where it is", !HeapReAlloc(heap, HEAP_REALLOC_IN_PLACE_ONLY, a, 300000) && HeapSize(heap, 0, a) == 20);
    a = HeapReAlloc(heap, HEAP_ZERO_MEMORY, a, 3000000);
    check("heap: made very large", a && HeapSize(heap, 0, a) == 3000000 && all(a, 13, 7) && all(a + 20, 2999980, 0) && !((ULONG64)a & 15));
    fill(a + 1000, 100, 9);
    a = HeapReAlloc(heap, 0, a, 1100);
    check("heap: and small again", a && HeapSize(heap, 0, a) == 1100 && all(a, 13, 7) && all(a + 1000, 100, 9));
    check("heap: all of it is right", HeapValidate(heap, 0, NULL) && HeapValidate(GetProcessHeap(), 0, NULL));
    check("heap: another heap's block isn't its own", !HeapValidate(GetProcessHeap(), 0, b) && !HeapValidate(heap, 0, own + 64));
    check("heap: ended", HeapDestroy(heap));

    heap = HeapCreate(0, 0, 100000);
    a = HeapAlloc(heap, 0, 50000);
    check("heap: one that can't grow", heap && a && !HeapAlloc(heap, 0, 90000) && HeapValidate(heap, 0, NULL));
    check("heap: ended too", HeapFree(heap, 0, a) && HeapDestroy(heap));
}

static DWORD random_state = 12345;
static DWORD random_number(void) { return (random_state = random_state * 1103515245 + 12345) >> 8; }

// Blocks of all sizes, allocated, resized and freed in no order. Each is
// filled with its own number, which has to be there still.
static void heap_storm(HANDLE heap, int rounds, const char *what) {
    static BYTE *blocks[600];
    static ULONG64 sizes[600];
    BOOL right = TRUE;
    for (int i = 0; i < rounds && right; i++) {
        int which = random_number() % 600;
        BYTE value = which % 251 + 1;
        BYTE *block = blocks[which];
        DWORD kind = random_number() % 100;
        ULONG64 size = random_number() % (kind < 70 ? 200 : kind < 98 ? 5000 : 800000);
        if (block && !(all(block, sizes[which] < 300 ? sizes[which] : 300, value) && HeapSize(heap, 0, block) == sizes[which] &&
                       (!sizes[which] || block[sizes[which] - 1] == value))) {
            right = FALSE;
        } else if (!block || random_number() % 3 == 0) {
            BOOL zero = random_number() % 2;
            BYTE *new = block ? HeapReAlloc(heap, zero ? HEAP_ZERO_MEMORY : 0, block, size) : HeapAlloc(heap, zero ? HEAP_ZERO_MEMORY : 0, size);
            ULONG64 kept = block ? sizes[which] < size ? sizes[which] : size : 0;
            right = new && !((ULONG64)new & 15) && all(new, kept < 300 ? kept : 300, value) && (!zero || all(new + kept, size - kept, 0));
            if (right) {
                fill(new, size, value);
                blocks[which] = new;
                sizes[which] = size;
            }
        } else {
            right = HeapFree(heap, 0, block);
            blocks[which] = NULL;
        }
        if (i % 500 == 0) {
            right = right && HeapValidate(heap, 0, NULL);
        }
    }
    for (int i = 0; i < 600; i++) {
        right = right && (!blocks[i] || HeapFree(heap, 0, blocks[i]));
        blocks[i] = NULL;
    }
    check(what, right && HeapValidate(heap, 0, NULL));
}

// Changes to 64 pages in no order, and what each page should be after them.
static void page_storm(void) {
    enum { PAGES = 64 };
    static const DWORD kinds[] = {PAGE_NOACCESS, PAGE_READONLY, PAGE_READWRITE, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE};
    DWORD now[PAGES] = {0}; // each page's protection, or 0 if it's only reserved
    BYTE holds[PAGES] = {0};
    BYTE *base = VirtualAlloc(NULL, PAGES * 4096, MEM_RESERVE, PAGE_READWRITE);
    BOOL right = base != NULL;
    for (int i = 0; i < 5000 && right; i++) {
        int from = random_number() % PAGES, count = random_number() % 12 + 1;
        count = from + count > PAGES ? PAGES - from : count;
        DWORD kind = kinds[random_number() % 5], old;
        BYTE *at = base + from * 4096;
        BOOL whole = TRUE;
        for (int page = from; page < from + count; page++) {
            whole &= now[page] != 0;
        }
        switch (random_number() % 3) {
        case 0:
            right = VirtualAlloc(at, count * 4096, MEM_COMMIT, kind) == at;
            break;
        case 1:
            right = VirtualFree(at, count * 4096, MEM_DECOMMIT);
            kind = 0;
            break;
        default:
            right = VirtualProtect(at, count * 4096, kind, &old) == whole && (!whole || old == now[from]);
            if (!whole) {
                continue;
            }
        }
        for (int page = from; page < from + count; page++) {
            now[page] = kind;
            holds[page] = kind ? holds[page] : 0;
        }
        for (int page = 0; page < PAGES && right; page++) {
            int same = page;
            while (same < PAGES && now[same] == now[page]) {
                same++;
            }
            BYTE *here = base + page * 4096;
            right = looks(here, base, (same - page) * 4096, now[page] ? MEM_COMMIT : MEM_RESERVE, now[page], PAGE_READWRITE, MEM_PRIVATE);
            if (right && now[page] > PAGE_NOACCESS) {
                right = here[77] == holds[page];
                if (now[page] == PAGE_READWRITE || now[page] == PAGE_EXECUTE_READWRITE) {
                    here[77] = holds[page] = i % 255 + 1;
                }
            }
        }
    }
    check("pages: 5,000 changes to 64 of them", right && VirtualFree(base, 0, MEM_RELEASE));
}

static void wrong_addresses(void) {
    HANDLE self = (HANDLE)-1;
    void *bad[] = {NULL, (void *)1, (void *)0x10000000000, (void *)0x7FFFFFFFFFFC, (void *)0x800000000000, (void *)0xFFFF800000000000,
                   (void *)~7ull, (void *)wrong_addresses};
    for (int i = 0; i < 8; i++) {
        void *address = NULL;
        ULONG64 size = 4096;
        DWORD old;
        check("alloc: a bad place for the address", NtAllocateVirtualMemory(self, bad[i], 0, &size, MEM_COMMIT, 4) == STATUS_ACCESS_VIOLATION);
        check("alloc: a bad place for the size", NtAllocateVirtualMemory(self, &address, 0, bad[i], MEM_COMMIT, 4) == STATUS_ACCESS_VIOLATION && !address);
        check("free: a bad place for the address", NtFreeVirtualMemory(self, bad[i], &size, MEM_RELEASE) == STATUS_ACCESS_VIOLATION);
        address = own;
        check("protect: a bad place for the old one", NtProtectVirtualMemory(self, &address, &size, 4, bad[i]) == STATUS_ACCESS_VIOLATION);
        check("query: a bad place for the answer", NtQueryVirtualMemory(self, own, 0, bad[i], 48, NULL) == STATUS_ACCESS_VIOLATION);
        // An address no program can have, itself.
        address = bad[i];
        if (i != 0 && i != 7) {
            check("protect: a bad address", NtProtectVirtualMemory(self, &address, &size, 4, &old) != 0);
            address = bad[i];
            check("free: a bad address", NtFreeVirtualMemory(self, &address, &size, MEM_DECOMMIT) != 0);
            address = bad[i];
            size = ~0ull - 5;
            check("alloc: a bad address and size", NtAllocateVirtualMemory(self, &address, 0, &size, MEM_RESERVE, 4) != 0);
        }
    }
}

int start(void) {
    const WCHAR *line = GetCommandLineW();
    WCHAR last = 0;
    for (; *line; line++) {
        last = *line == ' ' ? last : *line;
    }
    if (last == 'g') { // wrong
        wrong_addresses();
        return failed;
    }
    if (last == 'h' || last == 'd') { // crash, freed
        BYTE *memory = VirtualAlloc(NULL, 4096, last == 'h' ? MEM_RESERVE : MEM_COMMIT, PAGE_READWRITE);
        if (last == 'd') {
            memory[0] = 1;
            VirtualFree(memory, 0, MEM_RELEASE);
        }
        return *(volatile BYTE *)memory & 0;
    }
    reserving();
    refusals();
    images();
    lots();
    page_storm();
    heap_calls();
    heap_storm(GetProcessHeap(), 20000, "heap: 20,000 changes to the process's own");
    HANDLE heap = HeapCreate(HEAP_NO_SERIALIZE, 0, 0);
    heap_storm(heap, 20000, "heap: 20,000 changes to another");
    HeapDestroy(heap);
    print(failed ? "winmemory: some FAILED\n" : "winmemory: all passed\n");
    return failed;
}
