// ============================================================
// heap.c
// The heaps of ntdll.dll: what HeapAlloc, and so malloc, is made of.
//
// A heap is made of segments: addresses reserved at once, given memory from
// the bottom up as it's needed. A segment is filled with chunks, one right
// after the other, each beginning with a header. Those not in use are in
// lists by size, and two are never next to each other: they become one. Each
// segment ends in a header that's always in use, so nothing looks past it.
//
// A block of half a megabyte or more is no part of that. It gets memory of
// its own, which goes back to the system when it's freed.
//
// A chunk in use says which heap's it is, so a pointer that isn't a block's,
// is another heap's or was freed already is refused, not believed. That
// catches mistakes. It's no defence against a program that means harm, which
// only has itself to harm.
// ============================================================

#define BUILDING_NTDLL
#include "nt.h"

#define THIS_PROCESS ((HANDLE)-1)
#define ALIGNMENT 16
#define PAGE 0x1000
#define LARGE 0x80000         // blocks from here on get memory of their own
#define STEP 0x40000          // memory is added to a segment this much at a time
#define SEGMENT 0x400000      // the first segment; each is twice the last,
#define SEGMENT_MOST 0x4000000 // up to this
#define TOO_MUCH 0x7FFFFFFF0000

typedef struct CHUNK CHUNK;
struct CHUNK {
    ULONG64 size;  // of all of it, with this header; the lowest bits are flags
    DWORD unused;  // how much of its end the program didn't ask for
    DWORD mark;    // whose it is, if it's in use
    // Only in one that's free, and then its size is in its last 8 bytes too.
    CHUNK *next, *previous;
};
enum { USED = 1, BEFORE_USED = 2, IS_LARGE = 4, FLAGS = 15 };
#define HEADER 16
#define SMALLEST 48

typedef struct SEGMENT_HEADER {
    struct SEGMENT_HEADER *next;
    BYTE *committed, *end; // how far it has memory, and how far it could
    ULONG64 unused;
} SEGMENT_HEADER;

// Before the chunk of a large block.
typedef struct LARGE_HEADER {
    struct LARGE_HEADER *next, *previous;
} LARGE_HEADER;

// Lists for each size up to 1008 bytes, and then four for each doubling.
#define EXACT 64
#define LISTS (EXACT + 4 * 11)

typedef struct {
    SEGMENT_HEADER first; // the segment this is in
    DWORD magic, flags;
    BOOL fixed; // it can't get more than its first segment
    volatile int locked;
    ULONG64 next_segment;
    SEGMENT_HEADER *segments;
    LARGE_HEADER *large;
    ULONG64 filled[2]; // a bit for each list with something in it
    CHUNK *lists[LISTS];
} HEAP;
#define MAGIC 0x70616548

static ULONG64 size_of(const CHUNK *chunk) { return chunk->size & ~(ULONG64)FLAGS; }
static CHUNK *after(const CHUNK *chunk, ULONG64 size) { return (CHUNK *)((BYTE *)chunk + size); }
static ULONG64 round_up(ULONG64 value, ULONG64 to) { return (value + to - 1) & ~(to - 1); }

static DWORD mark_of(const HEAP *heap, const CHUNK *chunk) {
    return (DWORD)((ULONG64)heap >> 16) * 31 ^ (DWORD)((ULONG64)chunk >> 4) ^ 0x5A17C0DE;
}

static HEAP *heap_of(HANDLE handle) {
    HEAP *heap = handle;
    return heap && !((ULONG64)heap & 0xFFFF) && heap->magic == MAGIC ? heap : NULL;
}

static void lock(HEAP *heap, DWORD flags) {
    if (!((flags | heap->flags) & HEAP_NO_SERIALIZE)) {
        while (__sync_lock_test_and_set(&heap->locked, 1)) {
            __asm__ volatile("pause");
        }
    }
}

static void unlock_heap(HEAP *heap, DWORD flags) {
    if (!((flags | heap->flags) & HEAP_NO_SERIALIZE)) {
        __sync_lock_release(&heap->locked);
    }
}

static void failed(NTSTATUS status) { RtlSetLastWin32Error(RtlNtStatusToDosError(status)); }

static void *get_memory(void *address, ULONG64 size, DWORD type, DWORD heap_flags) {
    DWORD protection = heap_flags & HEAP_CREATE_ENABLE_EXECUTE ? PAGE_EXECUTE_READWRITE : PAGE_READWRITE;
    return NtAllocateVirtualMemory(THIS_PROCESS, &address, 0, &size, type, protection) ? NULL : address;
}

static void give_back(void *address) {
    ULONG64 size = 0;
    NtFreeVirtualMemory(THIS_PROCESS, &address, &size, MEM_RELEASE);
}

// ------------------------------------------------------------
// The lists of free chunks
// ------------------------------------------------------------

static int list_of(ULONG64 size) {
    if (size < EXACT * ALIGNMENT) {
        return size / ALIGNMENT;
    }
    int top = 63 - __builtin_clzll(size); // 10 or more
    int list = EXACT + (top - 10) * 4 + (int)(size >> (top - 2) & 3);
    return list < LISTS ? list : LISTS - 1;
}

static void put_in_list(HEAP *heap, CHUNK *chunk) {
    int list = list_of(size_of(chunk));
    chunk->previous = NULL;
    chunk->next = heap->lists[list];
    if (chunk->next) {
        chunk->next->previous = chunk;
    }
    heap->lists[list] = chunk;
    heap->filled[list / 64] |= 1ull << list % 64;
}

static void take_from_list(HEAP *heap, CHUNK *chunk) {
    int list = list_of(size_of(chunk));
    if (chunk->next) {
        chunk->next->previous = chunk->previous;
    }
    if (chunk->previous) {
        chunk->previous->next = chunk->next;
    } else {
        heap->lists[list] = chunk->next;
        if (!chunk->next) {
            heap->filled[list / 64] &= ~(1ull << list % 64);
        }
    }
}

// A free chunk of at least `size`, still in its list.
static CHUNK *find(const HEAP *heap, ULONG64 size) {
    int list = list_of(size);
    // In this list some may be too small, in the later ones none is.
    for (CHUNK *chunk = heap->lists[list]; chunk; chunk = chunk->next) {
        if (size_of(chunk) >= size) {
            return chunk;
        }
    }
    for (int from = list + 1; from < LISTS; from = (from / 64 + 1) * 64) {
        ULONG64 filled = heap->filled[from / 64] >> from % 64;
        if (filled) {
            return heap->lists[from + __builtin_ctzll(filled)];
        }
    }
    return NULL;
}

// Make `size` bytes at `chunk` a free chunk, together with any free one on
// either side. What's before it says so in `flags`.
static CHUNK *make_free(HEAP *heap, CHUNK *chunk, ULONG64 size, ULONG64 flags) {
    CHUNK *next = after(chunk, size);
    if (!(next->size & USED)) {
        take_from_list(heap, next);
        size += size_of(next);
    }
    if (!(flags & BEFORE_USED)) {
        ULONG64 before = ((ULONG64 *)chunk)[-1];
        chunk->mark = 0; // this header is now in the middle of one
        chunk = (CHUNK *)((BYTE *)chunk - before);
        take_from_list(heap, chunk);
        size += before;
    }
    chunk->size = size | BEFORE_USED; // or it would have been joined to that
    chunk->mark = 0;
    next = after(chunk, size);
    ((ULONG64 *)next)[-1] = size;
    next->size &= ~(ULONG64)BEFORE_USED;
    put_in_list(heap, chunk);
    return chunk;
}

// Put a chunk of `size` into use that has `have`, and give back the rest if
// that's enough for a chunk.
static void use(HEAP *heap, CHUNK *chunk, ULONG64 have, ULONG64 size, ULONG64 asked, ULONG64 before) {
    if (have - size < SMALLEST) {
        size = have;
        after(chunk, size)->size |= BEFORE_USED;
    }
    chunk->size = size | USED | before;
    chunk->unused = size - HEADER - asked;
    chunk->mark = mark_of(heap, chunk);
    if (have > size) {
        make_free(heap, after(chunk, size), have - size, BEFORE_USED);
    }
}

// ------------------------------------------------------------
// Segments
// ------------------------------------------------------------

// The header that ends the memory a segment has.
static CHUNK *end_of(const SEGMENT_HEADER *segment) { return (CHUNK *)(segment->committed - HEADER); }

// Where a segment's first chunk is.
static CHUNK *first_chunk(const HEAP *heap, const SEGMENT_HEADER *segment) {
    ULONG64 taken = segment == &heap->first ? sizeof(HEAP) : sizeof(SEGMENT_HEADER);
    return (CHUNK *)((BYTE *)segment + round_up(taken, ALIGNMENT));
}

// Add memory to a segment, enough for a free chunk of `size`.
static BOOL extend(HEAP *heap, SEGMENT_HEADER *segment, ULONG64 size) {
    CHUNK *end = end_of(segment);
    if (!(end->size & BEFORE_USED)) {
        size -= ((ULONG64 *)end)[-1]; // that much is there; it isn't enough, or it'd have been found
    }
    ULONG64 more = round_up(size, PAGE), left = segment->end - segment->committed;
    if (more > left) {
        return FALSE;
    }
    if (more < STEP) {
        more = STEP < left ? STEP : left;
    }
    if (!get_memory(segment->committed, more, MEM_COMMIT, heap->flags)) {
        return FALSE;
    }
    segment->committed += more;
    end_of(segment)->size = USED;
    make_free(heap, end, more, end->size & BEFORE_USED);
    return TRUE;
}

// Memory for a segment of `size`, with the first of it committed, or NULL.
static SEGMENT_HEADER *new_segment(ULONG64 size, ULONG64 commit, DWORD heap_flags) {
    SEGMENT_HEADER *segment = get_memory(NULL, size, MEM_RESERVE, heap_flags);
    if (segment && !get_memory(segment, commit, MEM_COMMIT, heap_flags)) {
        give_back(segment);
        return NULL;
    }
    if (segment) {
        segment->committed = (BYTE *)segment + commit;
        segment->end = (BYTE *)segment + size;
    }
    return segment;
}

static void add_segment(HEAP *heap, SEGMENT_HEADER *segment) {
    CHUNK *chunk = first_chunk(heap, segment);
    segment->next = heap->segments;
    heap->segments = segment;
    end_of(segment)->size = USED;
    make_free(heap, chunk, (BYTE *)end_of(segment) - (BYTE *)chunk, BEFORE_USED);
}

static BOOL grow(HEAP *heap, ULONG64 size) {
    for (SEGMENT_HEADER *segment = heap->segments; segment; segment = segment->next) {
        if (extend(heap, segment, size)) {
            return TRUE;
        }
    }
    if (heap->fixed) {
        return FALSE;
    }
    // Room for the largest chunk there is, whatever the headers take.
    SEGMENT_HEADER *segment = new_segment(heap->next_segment, round_up(size + PAGE, STEP), heap->flags);
    if (!segment) {
        return FALSE;
    }
    if (heap->next_segment < SEGMENT_MOST) {
        heap->next_segment *= 2;
    }
    add_segment(heap, segment);
    return TRUE;
}

// If `chunk`, which is free, is all there is in a segment that isn't the
// first, the segment goes.
static void drop_if_empty(HEAP *heap, CHUNK *chunk) {
    for (SEGMENT_HEADER **at = &heap->segments; *at; at = &(*at)->next) {
        SEGMENT_HEADER *segment = *at;
        if (segment != &heap->first && chunk == first_chunk(heap, segment)) {
            if (after(chunk, size_of(chunk)) == end_of(segment)) {
                take_from_list(heap, chunk);
                *at = segment->next;
                give_back(segment);
            }
            return;
        }
    }
}

// ------------------------------------------------------------
// Large blocks
// ------------------------------------------------------------

static void *allocate_large(HEAP *heap, DWORD flags, ULONG64 asked) {
    ULONG64 before = round_up(sizeof(LARGE_HEADER), ALIGNMENT);
    ULONG64 size = round_up(before + HEADER + asked, PAGE);
    LARGE_HEADER *large = get_memory(NULL, size, MEM_RESERVE | MEM_COMMIT, heap->flags);
    if (!large) {
        return NULL;
    }
    CHUNK *chunk = (CHUNK *)((BYTE *)large + before);
    chunk->size = (size - before) | USED | IS_LARGE;
    chunk->unused = size - before - HEADER - asked;
    chunk->mark = mark_of(heap, chunk);
    lock(heap, flags);
    large->next = heap->large;
    if (large->next) {
        large->next->previous = large;
    }
    heap->large = large;
    unlock_heap(heap, flags);
    return (BYTE *)chunk + HEADER;
}

static void free_large(HEAP *heap, DWORD flags, CHUNK *chunk) {
    LARGE_HEADER *large = (LARGE_HEADER *)((BYTE *)chunk - round_up(sizeof(LARGE_HEADER), ALIGNMENT));
    lock(heap, flags);
    if (large->next) {
        large->next->previous = large->previous;
    }
    if (large->previous) {
        large->previous->next = large->next;
    } else {
        heap->large = large->next;
    }
    unlock_heap(heap, flags);
    give_back(large);
}

// ------------------------------------------------------------
// What programs call
// ------------------------------------------------------------

// `block`'s chunk, or NULL if it isn't one of the heap's that's in use.
static CHUNK *chunk_of(const HEAP *heap, const void *block) {
    if (!block || (ULONG64)block % ALIGNMENT) {
        return NULL;
    }
    CHUNK *chunk = (CHUNK *)((BYTE *)block - HEADER);
    return chunk->size & USED && chunk->mark == mark_of(heap, chunk) ? chunk : NULL;
}

static ULONG64 asked_of(const CHUNK *chunk) { return size_of(chunk) - HEADER - chunk->unused; }

static ULONG64 chunk_size(ULONG64 asked) {
    ULONG64 size = round_up(asked + HEADER, ALIGNMENT);
    return size < SMALLEST ? SMALLEST : size;
}

// `most` is the size it can't get past, or 0. The memory's address and the
// lock can't be chosen.
HANDLE WINAPI RtlCreateHeap(DWORD flags, void *address, ULONG64 most, ULONG64 at_first, void *its_lock, void *parameters) {
    if (address || its_lock || most > TOO_MUCH || at_first > TOO_MUCH) {
        failed(address || its_lock ? STATUS_NOT_SUPPORTED : STATUS_NO_MEMORY);
        return NULL;
    }
    if (most && most < at_first) {
        most = at_first;
    }
    ULONG64 commit = round_up(at_first ? at_first : 1, 0x10000);
    // Its own header comes on top of what was asked for.
    ULONG64 size = round_up(most ? most + PAGE : at_first + SEGMENT, 0x10000);
    HEAP *heap = (HEAP *)new_segment(size, commit, flags);
    if (!heap) {
        failed(STATUS_NO_MEMORY);
        return NULL;
    }
    heap->magic = MAGIC;
    heap->flags = flags & (HEAP_NO_SERIALIZE | HEAP_CREATE_ENABLE_EXECUTE);
    heap->fixed = most != 0;
    heap->next_segment = SEGMENT;
    add_segment(heap, &heap->first);
    return heap;
}

// NULL if it worked, or else the heap.
HANDLE WINAPI RtlDestroyHeap(HANDLE handle) {
    HEAP *heap = heap_of(handle);
    if (!heap || handle == peb()->ProcessHeap) {
        return handle;
    }
    heap->magic = 0;
    for (LARGE_HEADER *large = heap->large, *next; large; large = next) {
        next = large->next;
        give_back(large);
    }
    for (SEGMENT_HEADER *segment = heap->segments, *next; segment; segment = next) {
        next = segment->next;
        if (segment != &heap->first) {
            give_back(segment);
        }
    }
    give_back(heap);
    return NULL;
}

void *WINAPI RtlAllocateHeap(HANDLE handle, DWORD flags, ULONG64 asked) {
    HEAP *heap = heap_of(handle);
    if (!heap) {
        failed(STATUS_INVALID_HANDLE);
        return NULL;
    }
    BYTE *block = NULL;
    if (asked >= LARGE) {
        if (asked < TOO_MUCH && !heap->fixed) {
            block = allocate_large(heap, flags, asked); // new, so zeros already
        }
    } else {
        ULONG64 size = chunk_size(asked);
        lock(heap, flags);
        CHUNK *chunk = find(heap, size);
        if (!chunk && grow(heap, size)) {
            chunk = find(heap, size);
        }
        if (chunk) {
            take_from_list(heap, chunk);
            use(heap, chunk, size_of(chunk), size, asked, chunk->size & BEFORE_USED);
            block = (BYTE *)chunk + HEADER;
        }
        unlock_heap(heap, flags);
        if (block && flags & HEAP_ZERO_MEMORY) {
            __builtin_memset(block, 0, asked);
        }
    }
    if (!block) {
        failed(STATUS_NO_MEMORY);
    }
    return block;
}

BOOL WINAPI RtlFreeHeap(HANDLE handle, DWORD flags, void *block) {
    if (!block) {
        return TRUE;
    }
    HEAP *heap = heap_of(handle);
    CHUNK *chunk = heap ? chunk_of(heap, block) : NULL;
    if (!chunk) {
        failed(STATUS_INVALID_PARAMETER);
        return FALSE;
    }
    if (chunk->size & IS_LARGE) {
        free_large(heap, flags, chunk);
        return TRUE;
    }
    lock(heap, flags);
    drop_if_empty(heap, make_free(heap, chunk, size_of(chunk), chunk->size));
    unlock_heap(heap, flags);
    return TRUE;
}

// Give `chunk` room for `asked` where it is, if there is any.
static BOOL resize(HEAP *heap, CHUNK *chunk, ULONG64 asked) {
    ULONG64 have = size_of(chunk);
    if (chunk->size & IS_LARGE) {
        // Within its pages, but not keeping most of them for nothing.
        if (asked > have - HEADER || asked < have / 2) {
            return FALSE;
        }
        chunk->unused = have - HEADER - asked;
        return TRUE;
    }
    if (asked >= LARGE) {
        return FALSE;
    }
    ULONG64 size = chunk_size(asked);
    CHUNK *next = after(chunk, have);
    if (size > have) {
        if (next->size & USED || have + size_of(next) < size) {
            return FALSE;
        }
        take_from_list(heap, next);
        have += size_of(next);
    }
    use(heap, chunk, have, size, asked, chunk->size & BEFORE_USED);
    return TRUE;
}

void *WINAPI RtlReAllocateHeap(HANDLE handle, DWORD flags, void *block, ULONG64 asked) {
    if (!block) {
        return NULL;
    }
    HEAP *heap = heap_of(handle);
    CHUNK *chunk = heap ? chunk_of(heap, block) : NULL;
    if (!chunk) {
        failed(heap ? STATUS_INVALID_PARAMETER : STATUS_INVALID_HANDLE);
        return NULL;
    }
    ULONG64 before = asked_of(chunk);
    lock(heap, flags);
    BOOL resized = resize(heap, chunk, asked);
    unlock_heap(heap, flags);
    if (!resized) {
        if (flags & HEAP_REALLOC_IN_PLACE_ONLY) {
            failed(STATUS_NO_MEMORY);
            return NULL;
        }
        BYTE *moved = RtlAllocateHeap(handle, flags & ~HEAP_ZERO_MEMORY, asked);
        if (!moved) {
            return NULL;
        }
        __builtin_memcpy(moved, block, before < asked ? before : asked);
        RtlFreeHeap(handle, flags, block);
        block = moved;
    }
    if (flags & HEAP_ZERO_MEMORY && asked > before) {
        __builtin_memset((BYTE *)block + before, 0, asked - before);
    }
    return block;
}

// How much was asked for, or the largest number there is if it's no block.
ULONG64 WINAPI RtlSizeHeap(HANDLE handle, DWORD flags, const void *block) {
    HEAP *heap = heap_of(handle);
    CHUNK *chunk = heap ? chunk_of(heap, block) : NULL;
    if (!chunk) {
        failed(STATUS_INVALID_PARAMETER);
        return ~0ull;
    }
    return asked_of(chunk);
}

// Whether every chunk is as it should be, and the lists have the free ones.
static BOOL all_right(const HEAP *heap) {
    ULONG64 free = 0, listed = 0;
    for (const SEGMENT_HEADER *segment = heap->segments; segment; segment = segment->next) {
        const CHUNK *chunk = first_chunk(heap, segment), *end = end_of(segment);
        ULONG64 before = BEFORE_USED;
        while (chunk != end) {
            ULONG64 size = size_of(chunk);
            if (size < SMALLEST || size > (ULONG64)((BYTE *)end - (BYTE *)chunk) || (chunk->size & BEFORE_USED) != before) {
                return FALSE;
            }
            if (chunk->size & USED) {
                if (chunk->mark != mark_of(heap, chunk) || chunk->unused > size - HEADER) {
                    return FALSE;
                }
                before = BEFORE_USED;
            } else {
                if (!before || ((ULONG64 *)after(chunk, size))[-1] != size) {
                    return FALSE; // two in a row, or its two sizes differ
                }
                free++;
                before = 0;
            }
            chunk = after(chunk, size);
        }
        if (end->size != (USED | before)) {
            return FALSE;
        }
    }
    for (int list = 0; list < LISTS; list++) {
        const CHUNK *previous = NULL;
        for (const CHUNK *chunk = heap->lists[list]; chunk; previous = chunk, chunk = chunk->next) {
            if (chunk->size & USED || chunk->previous != previous || list_of(size_of(chunk)) != list || ++listed > free) {
                return FALSE;
            }
        }
        if (!heap->lists[list] != !(heap->filled[list / 64] >> list % 64 & 1)) {
            return FALSE;
        }
    }
    return free == listed;
}

// Check a block, or with none, the whole heap.
BOOL WINAPI RtlValidateHeap(HANDLE handle, DWORD flags, const void *block) {
    HEAP *heap = heap_of(handle);
    if (!heap) {
        return FALSE;
    }
    if (block) {
        return chunk_of(heap, block) != NULL;
    }
    lock(heap, flags);
    BOOL right = all_right(heap);
    unlock_heap(heap, flags);
    return right;
}
