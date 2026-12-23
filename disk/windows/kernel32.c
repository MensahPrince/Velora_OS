// ============================================================
// kernel32.c
// Velora's kernel32.dll: the functions Windows programs call for the most
// basic things. Each is made of ntdll.dll's. There are only a few so far; a
// program that needs another is told which (see ntdll.c).
// ============================================================

#include "nt.h"

#define INVALID_HANDLE_VALUE ((HANDLE)-1)
#define ERROR_INVALID_HANDLE 6
#define ERROR_NOT_SUPPORTED 50
#define ERROR_INVALID_PARAMETER 87
#define THIS_PROCESS ((HANDLE)-1)

DWORD WINAPI GetLastError(void) { return RtlGetLastWin32Error(); }

void WINAPI SetLastError(DWORD error) { RtlSetLastWin32Error(error); }

NORETURN void WINAPI ExitProcess(DWORD code) { RtlExitUserProcess(code); }

WCHAR *WINAPI GetCommandLineW(void) { return peb()->ProcessParameters->CommandLine.Buffer; }

HANDLE WINAPI GetStdHandle(DWORD which) {
    PARAMETERS *parameters = peb()->ProcessParameters;
    switch ((int)which) {
    case -10: return parameters->StandardInput;
    case -11: return parameters->StandardOutput;
    case -12: return parameters->StandardError;
    }
    SetLastError(ERROR_INVALID_HANDLE);
    return INVALID_HANDLE_VALUE;
}

BOOL WINAPI WriteFile(HANDLE file, const void *buffer, DWORD length, DWORD *written, void *overlapped) {
    if (written) {
        *written = 0;
    }
    if (overlapped) {
        SetLastError(ERROR_NOT_SUPPORTED); // going on while it's written
        return FALSE;
    }
    DWORD total = 0;
    do {
        IO_STATUS_BLOCK done;
        NTSTATUS status = NtWriteFile(file, NULL, NULL, NULL, &done, (const BYTE *)buffer + total, length - total, NULL, NULL);
        if (status) {
            SetLastError(RtlNtStatusToDosError(status));
            return FALSE;
        }
        // Less than was asked if it was interrupted: then the rest.
        total += done.Information;
        if (written) {
            *written = total;
        }
    } while (total < length);
    return TRUE;
}

// ------------------------------------------------------------
// Memory. (HeapAlloc and most of the others are ntdll.dll's, by another
// name: see kernel32.def.)
// ------------------------------------------------------------

// Whether it worked. If not, that's the last error.
static BOOL worked(NTSTATUS status) {
    if (status) {
        SetLastError(RtlNtStatusToDosError(status));
    }
    return !status;
}

void *WINAPI VirtualAlloc(void *address, ULONG64 size, DWORD type, DWORD protection) {
    return worked(NtAllocateVirtualMemory(THIS_PROCESS, &address, 0, &size, type, protection)) ? address : NULL;
}

BOOL WINAPI VirtualFree(void *address, ULONG64 size, DWORD type) {
    if (type == MEM_RELEASE && size) {
        SetLastError(ERROR_INVALID_PARAMETER); // always all of it
        return FALSE;
    }
    return worked(NtFreeVirtualMemory(THIS_PROCESS, &address, &size, type));
}

BOOL WINAPI VirtualProtect(void *address, ULONG64 size, DWORD protection, DWORD *old) {
    return worked(NtProtectVirtualMemory(THIS_PROCESS, &address, &size, protection, old));
}

ULONG64 WINAPI VirtualQuery(const void *address, MEMORY_BASIC_INFORMATION *information, ULONG64 length) {
    ULONG64 returned;
    return worked(NtQueryVirtualMemory(THIS_PROCESS, address, 0, information, length, &returned)) ? returned : 0;
}

HANDLE WINAPI GetProcessHeap(void) { return peb()->ProcessHeap; }

HANDLE WINAPI HeapCreate(DWORD flags, ULONG64 at_first, ULONG64 most) {
    return RtlCreateHeap(flags, NULL, most, at_first, NULL, NULL);
}

BOOL WINAPI HeapDestroy(HANDLE heap) {
    if (RtlDestroyHeap(heap)) {
        SetLastError(ERROR_INVALID_HANDLE);
        return FALSE;
    }
    return TRUE;
}

typedef struct {
    WORD ProcessorArchitecture, Reserved;
    DWORD PageSize;
    ULONG64 MinimumApplicationAddress, MaximumApplicationAddress;
    ULONG64 ActiveProcessorMask;
    DWORD NumberOfProcessors, ProcessorType, AllocationGranularity;
    WORD ProcessorLevel, ProcessorRevision;
} SYSTEM_INFO;

void WINAPI GetSystemInfo(SYSTEM_INFO *information) {
    // One x86-64 processor, which is all Velora uses.
    *information = (SYSTEM_INFO){9, 0, 0x1000, 0x10000, 0x7FFFFFFEFFFF, 1, 1, 8664, 0x10000, 6, 0};
}
