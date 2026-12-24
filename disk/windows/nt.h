// ============================================================
// nt.h
// What the Windows test programs share: Windows' types, by its names, and
// the few functions of ntdll.dll that they use.
//
// These are built with clang for Windows, with no C library and none of
// Microsoft's headers. Velora's own DLLs are in Rust, in dlls/.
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
#define STATUS_INVALID_INFO_CLASS 0xC0000003u
#define STATUS_INFO_LENGTH_MISMATCH 0xC0000004u
#define STATUS_INVALID_HANDLE 0xC0000008u
#define STATUS_INVALID_PARAMETER 0xC000000Du
#define STATUS_END_OF_FILE 0xC0000011u
#define STATUS_NO_MEMORY 0xC0000017u
#define STATUS_CONFLICTING_ADDRESSES 0xC0000018u
#define STATUS_UNABLE_TO_FREE_VM 0xC000001Au
#define STATUS_INVALID_SYSTEM_SERVICE 0xC000001Cu
#define STATUS_ALREADY_COMMITTED 0xC0000021u
#define STATUS_ACCESS_DENIED 0xC0000022u
#define STATUS_NOT_COMMITTED 0xC000002Du
#define STATUS_OBJECT_NAME_NOT_FOUND 0xC0000034u
#define STATUS_INVALID_PAGE_PROTECTION 0xC0000045u
#define STATUS_INVALID_IMAGE_FORMAT 0xC000007Bu
#define STATUS_DISK_FULL 0xC000007Fu
#define STATUS_FREE_VM_NOT_AT_BASE 0xC000009Fu
#define STATUS_MEMORY_NOT_ALLOCATED 0xC00000A0u
#define STATUS_FILE_IS_A_DIRECTORY 0xC00000BAu
#define STATUS_NOT_SUPPORTED 0xC00000BBu
#define STATUS_COMMITMENT_LIMIT 0xC000012Du
#define STATUS_DLL_NOT_FOUND 0xC0000135u
#define STATUS_ORDINAL_NOT_FOUND 0xC0000138u
#define STATUS_ENTRYPOINT_NOT_FOUND 0xC0000139u
#define STATUS_DLL_INIT_FAILED 0xC0000142u
#define STATUS_PIPE_BROKEN 0xC000014Bu
#define STATUS_IO_DEVICE_ERROR 0xC0000185u

#define PAGE_NOACCESS 0x01
#define PAGE_READONLY 0x02
#define PAGE_READWRITE 0x04
#define PAGE_WRITECOPY 0x08
#define PAGE_EXECUTE_READ 0x20
#define PAGE_EXECUTE_READWRITE 0x40

#define MEM_COMMIT 0x1000
#define MEM_RESERVE 0x2000
#define MEM_DECOMMIT 0x4000
#define MEM_RELEASE 0x8000
#define MEM_FREE 0x10000
#define MEM_PRIVATE 0x20000
#define MEM_RESET 0x80000
#define MEM_IMAGE 0x1000000

#define HEAP_NO_SERIALIZE 0x01
#define HEAP_ZERO_MEMORY 0x08
#define HEAP_REALLOC_IN_PLACE_ONLY 0x10
#define HEAP_CREATE_ENABLE_EXECUTE 0x40000

typedef struct {
    void *BaseAddress;
    void *AllocationBase;
    DWORD AllocationProtect;
    ULONG64 RegionSize;
    DWORD State;
    DWORD Protect;
    DWORD Type;
} MEMORY_BASIC_INFORMATION;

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
    void *SubSystemData;
    HANDLE ProcessHeap; // 0x30
} PEB;

// The process's block, from the thread's, which GS points at.
static inline PEB *peb(void) {
    PEB *found;
    __asm__("movq %%gs:0x60, %0" : "=r"(found));
    return found;
}

#define NTAPI_FUNCTION __declspec(dllimport)

NTAPI_FUNCTION NTSTATUS WINAPI NtWriteFile(HANDLE file, HANDLE event, void *apc, void *apc_context, IO_STATUS_BLOCK *status,
                                           const void *buffer, DWORD length, void *offset, void *key);
NTAPI_FUNCTION NTSTATUS WINAPI NtReadFile(HANDLE file, HANDLE event, void *apc, void *apc_context, IO_STATUS_BLOCK *status,
                                          void *buffer, DWORD length, void *offset, void *key);
NTAPI_FUNCTION NTSTATUS WINAPI NtTerminateProcess(HANDLE process, NTSTATUS status);
NTAPI_FUNCTION NTSTATUS WINAPI NtProtectVirtualMemory(HANDLE process, void **address, ULONG64 *size, DWORD protection, DWORD *old);
NTAPI_FUNCTION NTSTATUS WINAPI NtAllocateVirtualMemory(HANDLE process, void **address, ULONG64 zero_bits, ULONG64 *size, DWORD type,
                                                       DWORD protection);
NTAPI_FUNCTION NTSTATUS WINAPI NtFreeVirtualMemory(HANDLE process, void **address, ULONG64 *size, DWORD type);
NTAPI_FUNCTION NTSTATUS WINAPI NtQueryVirtualMemory(HANDLE process, const void *address, DWORD what, void *buffer, ULONG64 length,
                                                    ULONG64 *returned);
NTAPI_FUNCTION HANDLE WINAPI RtlCreateHeap(DWORD flags, void *address, ULONG64 most, ULONG64 at_first, void *lock, void *parameters);
NTAPI_FUNCTION HANDLE WINAPI RtlDestroyHeap(HANDLE heap);
NTAPI_FUNCTION void *WINAPI RtlAllocateHeap(HANDLE heap, DWORD flags, ULONG64 size);
NTAPI_FUNCTION void *WINAPI RtlReAllocateHeap(HANDLE heap, DWORD flags, void *block, ULONG64 size);
NTAPI_FUNCTION BOOL WINAPI RtlFreeHeap(HANDLE heap, DWORD flags, void *block);
NTAPI_FUNCTION ULONG64 WINAPI RtlSizeHeap(HANDLE heap, DWORD flags, const void *block);
NTAPI_FUNCTION BOOL WINAPI RtlValidateHeap(HANDLE heap, DWORD flags, const void *block);
NTAPI_FUNCTION NORETURN void WINAPI RtlExitUserProcess(NTSTATUS status);
NTAPI_FUNCTION DWORD WINAPI RtlNtStatusToDosError(NTSTATUS status);
NTAPI_FUNCTION DWORD WINAPI RtlGetLastWin32Error(void);
NTAPI_FUNCTION void WINAPI RtlSetLastWin32Error(DWORD error);
