// The first Windows program Velora ran: it says hello and ends.
#include "nt.h"

__declspec(dllimport) HANDLE WINAPI GetStdHandle(DWORD which);
__declspec(dllimport) BOOL WINAPI WriteFile(HANDLE file, const void *buffer, DWORD length, DWORD *written, void *overlapped);
__declspec(dllimport) NORETURN void WINAPI ExitProcess(DWORD code);

void start(void) {
    static const char hello[] = "Hello from a Windows program!\r\n";
    DWORD written;
    WriteFile(GetStdHandle(-11), hello, sizeof hello - 1, &written, NULL);
    ExitProcess(0);
}
