// ============================================================
// locals.h
// What a C library gives a program that has thread-local variables: the start
// and end of them in the file, their number, the functions to call as it
// starts and ends, and the table that says where all that is. The linker finds
// the table by its name.
//
// `callback` is the one function, defined by whoever includes this.
// ============================================================

#pragma once
#include "nt.h"

typedef void(WINAPI *CALLBACK_FUNCTION)(BYTE *base, DWORD reason, void *reserved);

void WINAPI callback(BYTE *base, DWORD reason, void *reserved);

#pragma section(".tls", read, write)
#pragma section(".tls$ZZZ", read, write)
#pragma section(".rdata$T", read)
__declspec(allocate(".tls")) char locals_start = 0;
__declspec(allocate(".tls$ZZZ")) char locals_end = 0;

DWORD _tls_index = 0xFFFF;
const CALLBACK_FUNCTION callbacks[] = {callback, NULL};

typedef struct {
    void *start;
    void *end;
    DWORD *index;
    const CALLBACK_FUNCTION *callbacks;
    DWORD zeros;
    DWORD flags;
} LOCALS;

// The zeros aren't in the file: a big number, to see that they're made.
#define ZEROS 100000
__declspec(allocate(".rdata$T")) const LOCALS _tls_used = {&locals_start, &locals_end, &_tls_index, callbacks, ZEROS, 0};
#pragma comment(linker, "/include:_tls_used")
