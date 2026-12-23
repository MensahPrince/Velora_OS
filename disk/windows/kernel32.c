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
