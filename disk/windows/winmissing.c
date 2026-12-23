// Uses a function kernel32.dll doesn't have, on Velora or on Windows.
#include "nt.h"
__declspec(dllimport) void WINAPI NoSuchFunction(void);
void start(void) { NoSuchFunction(); }
