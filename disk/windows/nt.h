// ============================================================
// nt.h
// What Velora's Windows DLLs share: Windows' types, by its names, and the
// few functions of ntdll.dll that kernel32.dll uses.
//
// These are built with clang for Windows, with no C library and none of
// Microsoft's headers. src/personality/windows/mod.rs is the other side.
// ============================================================

#pragma once

typedef unsigned char BYTE;
typedef unsigned short WORD;
typedef unsigned int DWORD; // `long` on Windows, which is 32 bits too
typedef unsigned long long ULONG64;
typedef int BOOL;
typedef unsigned short WCHAR;
typedef void *HANDLE;
typedef DWORD NTSTATUS;

#define NULL ((void *)0)
#define TRUE 1
#define FALSE 0
#define WINAPI __stdcall
#define NORETURN __declspec(noreturn)

#define STATUS_SUCCESS 0u
#define STATUS_ACCESS_VIOLATION 0xC0000005u
#define STATUS_INVALID_HANDLE 0xC0000008u
#define STATUS_INVALID_PARAMETER 0xC000000Du
#define STATUS_NO_MEMORY 0xC0000017u
#define STATUS_INVALID_SYSTEM_SERVICE 0xC000001Cu
#define STATUS_ACCESS_DENIED 0xC0000022u
#define STATUS_OBJECT_NAME_NOT_FOUND 0xC0000034u
#define STATUS_INVALID_IMAGE_FORMAT 0xC000007Bu
#define STATUS_DISK_FULL 0xC000007Fu
#define STATUS_FILE_IS_A_DIRECTORY 0xC00000BAu
#define STATUS_NOT_SUPPORTED 0xC00000BBu
#define STATUS_DLL_NOT_FOUND 0xC0000135u
#define STATUS_ORDINAL_NOT_FOUND 0xC0000138u
#define STATUS_ENTRYPOINT_NOT_FOUND 0xC0000139u
#define STATUS_DLL_INIT_FAILED 0xC0000142u
#define STATUS_PIPE_BROKEN 0xC000014Bu
#define STATUS_IO_DEVICE_ERROR 0xC0000185u

typedef struct {
    WORD Length; // in bytes, without the NUL
    WORD MaximumLength;
    WCHAR *Buffer;
} UNICODE_STRING;

typedef struct {
    ULONG64 Status;
    ULONG64 Information;
} IO_STATUS_BLOCK;

// The parts of the parameters used here.
typedef struct {
    BYTE unused1[0x20];
    HANDLE StandardInput; // 0x20
    HANDLE StandardOutput;
    HANDLE StandardError;
    BYTE unused2[0x60 - 0x38];
    UNICODE_STRING ImagePathName; // 0x60
    UNICODE_STRING CommandLine;   // 0x70
    WCHAR *Environment;           // 0x80
} PARAMETERS;

typedef struct {
    BYTE unused1[0x10];
    BYTE *ImageBaseAddress; // 0x10
    void *Ldr;
    PARAMETERS *ProcessParameters; // 0x20
} PEB;

// The process's block, from the thread's, which GS points at.
static inline PEB *peb(void) {
    PEB *found;
    __asm__("movq %%gs:0x60, %0" : "=r"(found));
    return found;
}

#ifdef BUILDING_NTDLL
#define NTAPI_FUNCTION
#else
#define NTAPI_FUNCTION __declspec(dllimport)
#endif

NTAPI_FUNCTION NTSTATUS WINAPI NtWriteFile(HANDLE file, HANDLE event, void *apc, void *apc_context, IO_STATUS_BLOCK *status,
                                           const void *buffer, DWORD length, void *offset, void *key);
NTAPI_FUNCTION NTSTATUS WINAPI NtTerminateProcess(HANDLE process, NTSTATUS status);
NTAPI_FUNCTION NTSTATUS WINAPI NtProtectVirtualMemory(HANDLE process, void **address, ULONG64 *size, DWORD protection, DWORD *old);
NTAPI_FUNCTION NORETURN void WINAPI RtlExitUserProcess(NTSTATUS status);
NTAPI_FUNCTION DWORD WINAPI RtlNtStatusToDosError(NTSTATUS status);
NTAPI_FUNCTION DWORD WINAPI RtlGetLastWin32Error(void);
NTAPI_FUNCTION void WINAPI RtlSetLastWin32Error(DWORD error);
