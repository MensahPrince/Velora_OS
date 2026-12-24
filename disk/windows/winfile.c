// ============================================================
// winfile.c
// Files: Windows' own functions, and the C library's. Built with MinGW.
//
//   winfile.exe             checks everything, in a directory of its own
//   winfile.exe list PATH   what FindFirstFile finds
//   winfile.exe show PATH   a file, by fopen
// ============================================================

#define __USE_MINGW_ANSI_STDIO 0
#include <direct.h>
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <io.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <windows.h>

static int failed, passed;

static void check_at(int line, const char *what, int right) {
    if (right) {
        passed++;
    } else {
        failed++;
        printf("FAIL  line %d: %s (last error %lu, errno %d)\n", line, what, GetLastError(), errno);
    }
}
#define check(what, right) check_at(__LINE__, what, right)
/// It fails, and says why.
#define FAILS(call, error) check(#call, (SetLastError(0), !(call)) && GetLastError() == (error))
#define REFUSED(call, error) check(#call, (SetLastError(0), (call) == INVALID_HANDLE_VALUE) && GetLastError() == (error))

static HANDLE open_it(const char *path, DWORD access, DWORD creation) {
    return CreateFileA(path, access, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, NULL, creation, 0, NULL);
}

static void make(const char *path, const char *text) {
    DWORD written = 0;
    HANDLE file = open_it(path, GENERIC_WRITE, CREATE_ALWAYS);
    check("a file made", file != INVALID_HANDLE_VALUE && WriteFile(file, text, strlen(text), &written, NULL) && written == strlen(text));
    CloseHandle(file);
}

/// Whether a file has just this in it, by the byte.
static int has(const char *path, const char *text) {
    char got[256];
    DWORD count = 0;
    HANDLE file = open_it(path, GENERIC_READ, OPEN_EXISTING);
    int right = file != INVALID_HANDLE_VALUE && ReadFile(file, got, sizeof got, &count, NULL) && count == strlen(text) && !memcmp(got, text, count);
    CloseHandle(file);
    return right;
}

// ------------------------------------------------------------
// Windows' functions
// ------------------------------------------------------------

static void opening(void) {
    REFUSED(open_it("none", GENERIC_READ, OPEN_EXISTING), ERROR_FILE_NOT_FOUND);
    REFUSED(open_it("none\\none", GENERIC_READ, OPEN_EXISTING), ERROR_PATH_NOT_FOUND);
    REFUSED(open_it("none", GENERIC_WRITE, TRUNCATE_EXISTING), ERROR_FILE_NOT_FOUND);
    REFUSED(open_it("Q:\\a", GENERIC_READ, OPEN_EXISTING), ERROR_PATH_NOT_FOUND);
    REFUSED(open_it("a*b", GENERIC_READ, OPEN_EXISTING), ERROR_INVALID_NAME);
    REFUSED(open_it("", GENERIC_READ, OPEN_EXISTING), ERROR_PATH_NOT_FOUND);
    REFUSED(open_it("a", GENERIC_READ, 0), ERROR_INVALID_PARAMETER);
    REFUSED(open_it(".", GENERIC_READ, OPEN_EXISTING), ERROR_ACCESS_DENIED);
    make("One.txt", "first");
    REFUSED(open_it("One.txt", GENERIC_WRITE, CREATE_NEW), ERROR_FILE_EXISTS);
    REFUSED(open_it("One.txt\\x", GENERIC_READ, OPEN_EXISTING), ERROR_PATH_NOT_FOUND);
    check("whatever the capitals", has("ONE.TXT", "first") && has(".\\one.txt", "first") && has("./oNe.TxT", "first"));

    HANDLE file = open_it("one.TXT", GENERIC_READ, OPEN_ALWAYS);
    check("OPEN_ALWAYS says it was there", file != INVALID_HANDLE_VALUE && GetLastError() == ERROR_ALREADY_EXISTS);
    DWORD count;
    FAILS(WriteFile(file, "x", 1, &count, NULL), ERROR_ACCESS_DENIED);
    FAILS(SetEndOfFile(file), ERROR_ACCESS_DENIED);
    check("GetFileType", GetFileType(file) == FILE_TYPE_DISK);
    check("CloseHandle", CloseHandle(file));
    FAILS(CloseHandle(file), ERROR_INVALID_HANDLE);
    file = open_it("two.txt", GENERIC_READ | GENERIC_WRITE, OPEN_ALWAYS);
    check("or that it wasn't", file != INVALID_HANDLE_VALUE && GetLastError() == 0);
    CloseHandle(file);
    file = open_it("one.txt", GENERIC_WRITE, CREATE_ALWAYS);
    check("CREATE_ALWAYS empties it", file != INVALID_HANDLE_VALUE && GetLastError() == ERROR_ALREADY_EXISTS && GetFileSize(file, NULL) == 0);
    char byte;
    FAILS(ReadFile(file, &byte, 1, &count, NULL), ERROR_ACCESS_DENIED);
    CloseHandle(file);

    file = CreateFileW(L"\u00C9t\u00E9 \U0001F600.txt", GENERIC_WRITE, 0, NULL, CREATE_NEW, 0, NULL);
    check("a name in other letters", file != INVALID_HANDLE_VALUE && CloseHandle(file));
    check("and in other capitals", GetFileAttributesW(L"\u00E9T\u00C9 \U0001F600.TXT") != INVALID_FILE_ATTRIBUTES);
    check("as UTF-8", DeleteFileA("\xC3\xA9t\xC3\xA9 \xF0\x9F\x98\x80.txt") || GetACP() != CP_UTF8);

    file = CreateFileA("gone", GENERIC_READ | GENERIC_WRITE, 7, NULL, CREATE_NEW, FILE_FLAG_DELETE_ON_CLOSE, NULL);
    check("one that goes", file != INVALID_HANDLE_VALUE && WriteFile(file, "x", 1, &count, NULL) && CloseHandle(file));
    check("has gone", GetFileAttributesA("gone") == INVALID_FILE_ATTRIBUTES);
    file = open_it("nul", GENERIC_READ | GENERIC_WRITE, OPEN_EXISTING);
    check("NUL", file != INVALID_HANDLE_VALUE && WriteFile(file, "x", 1, &count, NULL) && ReadFile(file, &byte, 1, &count, NULL) && !count);
    CloseHandle(file);
}

static void positions(void) {
    DWORD count;
    char got[16] = {0};
    LARGE_INTEGER to = {0}, at;
    HANDLE file = open_it("place", GENERIC_READ | GENERIC_WRITE, CREATE_ALWAYS);
    WriteFile(file, "0123456789", 10, &count, NULL);
    check("from the start", SetFilePointer(file, 3, NULL, FILE_BEGIN) == 3 && ReadFile(file, got, 2, &count, NULL) && !memcmp(got, "34", 2));
    check("from here", SetFilePointer(file, -1, NULL, FILE_CURRENT) == 4);
    check("from the end", SetFilePointer(file, -2, NULL, FILE_END) == 8 && ReadFile(file, got, 16, &count, NULL) && count == 2);
    check("at the end nothing", ReadFile(file, got, 16, &count, NULL) && count == 0);
    SetLastError(0);
    check("before the start", SetFilePointer(file, -1, NULL, FILE_BEGIN) == INVALID_SET_FILE_POINTER && GetLastError() == ERROR_NEGATIVE_SEEK);
    check("SetFilePointerEx", SetFilePointerEx(file, to, &at, FILE_CURRENT) && at.QuadPart == 10);
    to.QuadPart = 5000000000;
    check("far", SetFilePointerEx(file, to, &at, FILE_BEGIN) && at.QuadPart == 5000000000);
    LONG high = 0;
    check("in halves", SetFilePointer(file, 0, &high, FILE_CURRENT) == 5000000000 % 4294967296 && high == 1);
    SetFilePointer(file, 4, NULL, FILE_BEGIN);
    check("SetEndOfFile", SetEndOfFile(file) && GetFileSize(file, NULL) == 4);
    SetFilePointer(file, 6, NULL, FILE_BEGIN);
    WriteFile(file, "x", 1, &count, NULL);
    SetFilePointer(file, 0, NULL, FILE_BEGIN);
    check("a gap is zeros", ReadFile(file, got, 16, &count, NULL) && count == 7 && !memcmp(got, "0123\0\0x", 7));
    check("GetFileSizeEx", GetFileSizeEx(file, &at) && at.QuadPart == 7);
    check("FlushFileBuffers", FlushFileBuffers(file));
    HANDLE other;
    check("DuplicateHandle", DuplicateHandle(GetCurrentProcess(), file, GetCurrentProcess(), &other, 0, FALSE, DUPLICATE_SAME_ACCESS));
    SetFilePointer(file, 2, NULL, FILE_BEGIN);
    check("shares the position", SetFilePointer(other, 0, NULL, FILE_CURRENT) == 2 && CloseHandle(other));
    CloseHandle(file);
    file = open_it("place", FILE_APPEND_DATA, OPEN_EXISTING);
    SetFilePointer(file, 0, NULL, FILE_BEGIN);
    check("only at the end", WriteFile(file, "yz", 2, &count, NULL) && GetFileSize(file, NULL) == 9);
    CloseHandle(file);
}

static void names(void) {
    make("a", "A");
    make("b", "B");
    FAILS(MoveFileA("a", "b"), ERROR_ALREADY_EXISTS);
    FAILS(MoveFileA("none", "c"), ERROR_FILE_NOT_FOUND);
    FAILS(MoveFileA("a", "none\\c"), ERROR_PATH_NOT_FOUND);
    check("MoveFileEx over it", MoveFileExA("a", "b", MOVEFILE_REPLACE_EXISTING) && has("b", "A") && GetFileAttributesA("a") == INVALID_FILE_ATTRIBUTES);
    WIN32_FIND_DATAA found;
    check("only the capitals", MoveFileA("b", "B"));
    HANDLE search = FindFirstFileA("b", &found);
    check("are new", search != INVALID_HANDLE_VALUE && !strcmp(found.cFileName, "B"));
    FindClose(search);
    check("CopyFile", CopyFileA("B", "copy", TRUE) && has("copy", "A"));
    FAILS(CopyFileA("B", "copy", TRUE), ERROR_FILE_EXISTS);
    make("B", "longer");
    check("CopyFile over it", CopyFileA("B", "copy", FALSE) && has("copy", "longer"));
    FAILS(CopyFileA("B", "b", FALSE), ERROR_SHARING_VIOLATION);
    check("and it's still there", has("B", "longer"));
    check("DeleteFile", DeleteFileA("copy") && DeleteFileA("b"));
    FAILS(DeleteFileA("copy"), ERROR_FILE_NOT_FOUND);

    check("CreateDirectory", CreateDirectoryA("dir", NULL));
    FAILS(CreateDirectoryA("DIR", NULL), ERROR_ALREADY_EXISTS);
    FAILS(CreateDirectoryA("none\\dir", NULL), ERROR_PATH_NOT_FOUND);
    make("dir\\in", "");
    FAILS(RemoveDirectoryA("dir"), ERROR_DIR_NOT_EMPTY);
    FAILS(RemoveDirectoryA("dir\\in"), ERROR_DIRECTORY);
    FAILS(DeleteFileA("dir"), ERROR_ACCESS_DENIED);
    HANDLE directory = CreateFileA("dir", GENERIC_READ, 7, NULL, OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS, NULL);
    check("a directory opened", directory != INVALID_HANDLE_VALUE && CloseHandle(directory));
    check("a directory renamed", MoveFileA("dir", "Dir2") && DeleteFileA("DIR2\\IN") && RemoveDirectoryA("dir2\\"));
}

static void attributes(void) {
    make("ro", "x");
    check("a file's", GetFileAttributesA("ro") == FILE_ATTRIBUTE_ARCHIVE && GetFileAttributesA(".") & FILE_ATTRIBUTE_DIRECTORY);
    check("read-only", SetFileAttributesA("ro", FILE_ATTRIBUTE_READONLY) && GetFileAttributesA("ro") & FILE_ATTRIBUTE_READONLY);
    REFUSED(open_it("ro", GENERIC_WRITE, OPEN_EXISTING), ERROR_ACCESS_DENIED);
    FAILS(DeleteFileA("ro"), ERROR_ACCESS_DENIED);
    check("and not", SetFileAttributesA("ro", FILE_ATTRIBUTE_NORMAL) && DeleteFileA("ro"));
    DWORD count;
    HANDLE file = CreateFileA("ro", GENERIC_WRITE, 0, NULL, CREATE_NEW, FILE_ATTRIBUTE_READONLY, NULL);
    check("made read-only, it can be written once", WriteFile(file, "abc", 3, &count, NULL) && CloseHandle(file) && has("ro", "abc"));
    SetFileAttributesA("ro", FILE_ATTRIBUTE_NORMAL);

    FILETIME now, made, read, written, set = {0x12345680, 0x01D00000};
    GetSystemTimeAsFileTime(&now);
    file = open_it("ro", GENERIC_WRITE, OPEN_EXISTING);
    check("GetFileTime", GetFileTime(file, &made, &read, &written) && now.dwHighDateTime - written.dwHighDateTime <= 1);
    check("SetFileTime", SetFileTime(file, NULL, NULL, &set) && GetFileTime(file, NULL, NULL, &written));
    // The disk keeps seconds, at least.
    ULONGLONG a = (ULONGLONG)set.dwHighDateTime << 32 | set.dwLowDateTime, b = (ULONGLONG)written.dwHighDateTime << 32 | written.dwLowDateTime;
    check("is kept", a / 10000000 == b / 10000000);
    BY_HANDLE_FILE_INFORMATION about;
    check("GetFileInformationByHandle", GetFileInformationByHandle(file, &about) && about.nFileSizeLow == 3 && about.nNumberOfLinks == 1 && about.nFileIndexLow);
    CloseHandle(file);
    WIN32_FILE_ATTRIBUTE_DATA data;
    check("GetFileAttributesEx", GetFileAttributesExA("ro", GetFileExInfoStandard, &data) && data.nFileSizeLow == 3 && data.ftLastWriteTime.dwHighDateTime == written.dwHighDateTime);
    DeleteFileA("ro");
}

static const char *whole(const char *path) {
    static char out[300];
    return GetFullPathNameA(path, sizeof out, out, NULL) ? out : "";
}

static void paths(void) {
    char before[300], out[300], small[4], *name;
    DWORD length = GetCurrentDirectoryA(sizeof before, before);
    check("GetCurrentDirectory", length == strlen(before) && !memcmp(before + 1, ":\\", 2));
    check("how much room", GetCurrentDirectoryA(4, small) == length + 1);
    check("CreateDirectory", CreateDirectoryA("Sub", NULL) && SetCurrentDirectoryA("sub"));
    make("inside", "x");
    check("SetCurrentDirectory", SetCurrentDirectoryA("..") && has("SUB/inside", "x") && has("sub\\..\\sub\\.\\inside", "x"));
    GetCurrentDirectoryA(sizeof out, out);
    check("and back", !strcmp(before, out));
    FAILS(SetCurrentDirectoryA("none"), ERROR_FILE_NOT_FOUND);
    FAILS(SetCurrentDirectoryA("sub\\inside"), ERROR_DIRECTORY);
    DeleteFileA("sub\\inside");
    RemoveDirectoryA("sub");

    check("whole", !strcmp(whole("C:\\a\\b"), "C:\\a\\b") && !strcmp(whole("C:/a//b/"), "C:\\a\\b\\"));
    check("dots", !strcmp(whole("C:\\a\\.\\b\\..\\c"), "C:\\a\\c") && !strcmp(whole("C:\\..\\..\\a"), "C:\\a"));
    check("up to the top", !strcmp(whole("C:\\a\\.."), "C:\\") && !strcmp(whole("C:\\"), "C:\\"));
    check("ends that don't count", !strcmp(whole("C:\\a. ."), "C:\\a") && !strcmp(whole("C:\\a.\\b "), "C:\\a\\b"));
    check("a device", !strcmp(whole("nul"), "\\\\.\\nul") || !strcmp(whole("nul"), "\\\\.\\NUL"));
    snprintf(out, sizeof out, "%s\\x", before);
    check("from here", !strcmp(whole("x"), out) && !strcmp(whole(".\\y\\..\\x"), out));
    check("the name in it", GetFullPathNameA("C:\\a\\bc", sizeof out, out, &name) == 7 && !strcmp(name, "bc"));
    check("no name", GetFullPathNameA("C:\\a\\", sizeof out, out, &name) == 5 && !name);
    length = GetTempPathA(sizeof out, out);
    check("GetTempPath", length && out[length - 1] == '\\' && GetFileAttributesA(out) & FILE_ATTRIBUTE_DIRECTORY);
}

static int count_of(const char *mask) {
    WIN32_FIND_DATAA found;
    HANDLE search = FindFirstFileA(mask, &found);
    if (search == INVALID_HANDLE_VALUE) {
        return -(int)GetLastError();
    }
    int count = 0;
    do {
        count++;
    } while (FindNextFileA(search, &found));
    check("ends with NO_MORE_FILES", GetLastError() == ERROR_NO_MORE_FILES);
    check("FindClose", FindClose(search));
    return count;
}

static void listing(void) {
    char name[64];
    CreateDirectoryA("many", NULL);
    for (int i = 0; i < 100; i++) {
        snprintf(name, sizeof name, "many\\A rather long name for a file, number %d.txt", i);
        make(name, "");
    }
    make("many\\short", "");
    make("many\\b.c", "12345");
    check("all of them", count_of("many\\*") == 104 && count_of("MANY\\*.*") == 104); // with . and ..
    check("some", count_of("many\\*.TXT") == 100 && count_of("many\\*number 1?.txt") == 11 && count_of("many\\*1*.t*") == 19);
    check("one", count_of("many\\SHORT") == 1 && count_of("many\\?.c") == 1 && count_of("many\\sh?rt???") == 1);
    check("none", count_of("many\\*.zip") == -ERROR_FILE_NOT_FOUND && count_of("none\\*") == -ERROR_PATH_NOT_FOUND);
    check("not with a backslash", count_of("many\\") == -ERROR_FILE_NOT_FOUND);
    WIN32_FIND_DATAW found;
    HANDLE search = FindFirstFileW(L"many\\b.*", &found);
    check("what's known", search != INVALID_HANDLE_VALUE && !wcscmp(found.cFileName, L"b.c") && found.nFileSizeLow == 5 && found.dwFileAttributes == FILE_ATTRIBUTE_ARCHIVE);
    FindClose(search);

    int count = 0;
    DIR *directory = opendir("many");
    for (struct dirent *entry; directory && (entry = readdir(directory));) {
        count += entry->d_name[0] == 'A';
    }
    check("readdir", directory && count == 100 && !closedir(directory));
    struct _finddata64i32_t data;
    intptr_t first = _findfirst64i32("many\\b*", &data);
    check("_findfirst", first != -1 && !strcmp(data.name, "b.c") && data.size == 5 && _findnext64i32(first, &data) == -1 && errno == ENOENT && !_findclose(first));
    // Deleted while they're being listed.
    WIN32_FIND_DATAA next;
    search = FindFirstFileA("many\\*", &next);
    count = 0;
    do {
        snprintf(name, sizeof name, "many\\%s", next.cFileName);
        count += !(next.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) && DeleteFileA(name);
    } while (FindNextFileA(search, &next));
    FindClose(search);
    check("all deleted", count == 102 && RemoveDirectoryA("many"));
}

// ------------------------------------------------------------
// C's functions
// ------------------------------------------------------------

static void streams(void) {
    char line[64];
    errno = 0;
    check("no such file", !fopen("none", "r") && errno == ENOENT);
    errno = 0;
    check("no such mode", !fopen("none", "q") && errno == EINVAL);
    FILE *file = fopen("text", "w");
    check("fopen", file && fprintf(file, "one\ntwo %d\n", 2) == 10 && ftell(file) == 12);
    check("fclose", !fclose(file) && has("text", "one\r\ntwo 2\r\n"));
    file = fopen("text", "r");
    check("lines", fgets(line, 64, file) && !strcmp(line, "one\n") && ftell(file) == 5);
    long place = ftell(file);
    check("the next", fgets(line, 64, file) && !strcmp(line, "two 2\n") && ftell(file) == 12);
    check("the end", !fgets(line, 64, file) && feof(file));
    check("back", !fseek(file, place, SEEK_SET) && !feof(file) && fgetc(file) == 't' && ftell(file) == 6);
    check("a bit on", !fseek(file, 1, SEEK_CUR) && fgetc(file) == 'o');
    check("from the end", !fseek(file, -3, SEEK_END) && fgetc(file) == '2');
    check("not writable", fputc('x', file) == EOF && ferror(file));
    rewind(file);
    check("rewind", !ferror(file) && fgetc(file) == 'o');
    fclose(file);
    file = fopen("text", "rb");
    check("binary", fread(line, 1, 64, file) == 12 && !memcmp(line, "one\r\n", 5) && feof(file));
    fclose(file);
    // More than a buffer holds, with one that's for both.
    file = fopen("text", "wb+");
    int written = 0, same = 0;
    while (written < 20000 && fputc(written % 251, file) != EOF) {
        written++;
    }
    check("much, one by one", written == 20000 && ftell(file) == 20000);
    static char much[10000];
    memset(much, 'm', sizeof much);
    check("and at once", fwrite(much, 1, sizeof much, file) == sizeof much && ftell(file) == 30000);
    rewind(file);
    while (same < 20000 && fgetc(file) == same % 251) {
        same++;
    }
    check("it's all there", same == 20000 && fread(much, 1, sizeof much, file) == sizeof much && much[0] == 'm' && much[9999] == 'm' && fgetc(file) == EOF);
    fclose(file);
    // Lines that end both ways.
    make("text", "a\nb\r\nc\rd\r\r\ne");
    file = fopen("text", "r");
    int at[12], count = 0;
    for (int c; (c = fgetc(file)) != EOF && count < 12;) {
        line[count] = c;
        at[count++] = ftell(file);
    }
    check("mixed lines", count == 10 && !memcmp(line, "a\nb\nc\rd\r\ne", 10));
    check("where each is", at[1] == 2 && at[2] == 3 && at[3] == 5 && at[5] == 7 && at[7] == 9 && at[8] == 11 && at[9] == 12);
    fclose(file);

    file = fopen("text", "a");
    fputs("more", file);
    fclose(file);
    check("append", has("text", "a\nb\r\nc\rd\r\r\nemore"));
    file = fopen("text", "w+");
    check("write, then read", fputs("hello", file) >= 0 && (rewind(file), fgets(line, 64, file)) && !strcmp(line, "hello"));
    check("and write at the end", fputs("!", file) >= 0 && !fseek(file, 0, SEEK_SET) && fgets(line, 64, file) && !strcmp(line, "hello!"));
    fseek(file, 1, SEEK_SET);
    fputc('E', file);
    fflush(file);
    fseek(file, 0, SEEK_CUR);
    check("then read on", fgetc(file) == 'l');
    fclose(file);
    file = fopen("text", "r+b");
    check("in the middle", fgetc(file) == 'h' && !fseek(file, 0, SEEK_CUR) && fputs("AL", file) >= 0 && !fclose(file) && has("text", "hALlo!"));
    file = fopen("text", "a+");
    check("a+ reads", !fseek(file, 0, SEEK_SET) && fgetc(file) == 'h');
    fseek(file, 0, SEEK_SET);
    fputs("end", file);
    check("and writes at the end", !fclose(file) && has("text", "hALlo!end"));
    fpos_t position;
    file = fopen("text", "r");
    fgetc(file);
    check("fgetpos", !fgetpos(file, &position) && fgetc(file) == 'A' && !fsetpos(file, &position) && fgetc(file) == 'A');
    check("freopen", freopen("text", "w", file) == file && fputs("new", file) >= 0 && !fclose(file) && has("text", "new"));
    file = fopen("text", "rt");
    check("a buffer of its own", !setvbuf(file, line, _IOFBF, 8) && fgetc(file) == 'n' && line[0] == 'n' && !fclose(file));

    static char block[20000], again[20000];
    for (int i = 0; i < 20000; i++) {
        block[i] = i * 7 >> 3;
    }
    file = fopen("big", "wb");
    check("fwrite", fwrite(block, 100, 200, file) == 200 && !fclose(file));
    file = fopen("big", "rb");
    check("fread", fread(again, 1, 20000, file) == 20000 && !memcmp(block, again, 20000) && fgetc(file) == EOF && !fclose(file));

    FILE *many[60];
    int opened = 0;
    while (opened < 60 && (many[opened] = fopen("text", "r"))) {
        opened++;
    }
    check("60 at once", opened == 60);
    while (opened) {
        fclose(many[--opened]);
    }
    file = tmpfile();
    check("tmpfile", file && fputs("x", file) >= 0 && (rewind(file), fgetc(file)) == 'x' && !fclose(file));
    file = fopen("text", "w");
    fputs("left open", file); // written as the program ends
}

static void numbers(void) {
    char got[32];
    int fd = _open("fd", _O_CREAT | _O_RDWR | _O_TRUNC | _O_BINARY, _S_IREAD | _S_IWRITE);
    check("_open", fd > 2 && _write(fd, "ab\ncd", 5) == 5);
    check("_lseek", _lseek(fd, 1, SEEK_SET) == 1 && _read(fd, got, 32) == 4 && _tell(fd) == 5 && _filelength(fd) == 5);
    check("_chsize", !_chsize(fd, 3) && _tell(fd) == 5 && _filelength(fd) == 3);
    int other = _dup(fd);
    check("_dup", other > fd && _lseek(fd, 2, SEEK_SET) == 2 && _tell(other) == 2 && !_close(other));
    struct _stat64 about;
    check("_fstat", !_fstat64(fd, &about) && about.st_size == 3 && about.st_mode == 0100666);
    check("_close", !_close(fd));
    errno = 0;
    check("only once", _close(fd) == -1 && errno == EBADF);
    errno = 0;
    check("_O_EXCL", _open("fd", _O_CREAT | _O_EXCL | _O_RDWR, 0600) == -1 && errno == EEXIST);
    fd = _open("fd", _O_WRONLY | _O_APPEND);
    check("text, at the end", _write(fd, "\n", 1) == 1 && !_close(fd) && has("fd", "ab\n\r\n"));
    // The standard output into a file and back.
    fflush(stdout);
    int kept = _dup(1);
    fd = _open("out", _O_CREAT | _O_WRONLY, 0600);
    int moved = _dup2(fd, 1);
    printf("into the file\n");
    fflush(stdout);
    DWORD written;
    WriteFile(GetStdHandle(STD_OUTPUT_HANDLE), "too", 3, &written, NULL);
    _dup2(kept, 1);
    _close(kept);
    _close(fd);
    check("_dup2", !moved && has("out", "into the file\r\ntoo"));

    check("stat", !_stat64("OUT", &about) && about.st_size == 18 && (about.st_mode & _S_IFMT) == _S_IFREG && about.st_mtime > 1700000000);
    check("of a directory", !_stat64(".", &about) && (about.st_mode & _S_IFMT) == _S_IFDIR);
    struct _stat64i32 shorter;
    check("the shorter one", !_stat64i32("out", &shorter) && shorter.st_size == 18 && shorter.st_mtime > 1700000000);
    errno = 0;
    check("stat of nothing", _stat64("none", &about) == -1 && errno == ENOENT);
    check("_access", !_access("out", 0) && _access("none", 0) == -1);
    check("_chmod", !_chmod("out", _S_IREAD) && _access("out", 2) == -1 && errno == EACCES && !_chmod("out", _S_IREAD | _S_IWRITE));
    check("_mkdir", !_mkdir("d") && _mkdir("d") == -1 && errno == EEXIST);
    check("_chdir", !_chdir("d") && _getcwd(got, 4) == NULL && errno == ERANGE && !_chdir(".."));
    check("rename", !rename("out", "d/out") && rename("fd", "d/out") == -1 && errno == EEXIST);
    check("_rmdir", _rmdir("d") == -1 && errno == ENOTEMPTY && !remove("d/out") && !_rmdir("d"));
    char *whole = _fullpath(NULL, "fd", 0), *here = _getcwd(NULL, 0);
    check("_fullpath", whole && here && !strncmp(whole, here, strlen(here)) && !strcmp(whole + strlen(here), "\\fd"));
    free(whole);
    free(here);
}

int main(int argc, char **argv) {
    if (argc > 2 && !strcmp(argv[1], "list")) {
        WIN32_FIND_DATAA found;
        HANDLE search = FindFirstFileA(argv[2], &found);
        if (search == INVALID_HANDLE_VALUE) {
            printf("error %lu\n", GetLastError());
            return 1;
        }
        do {
            printf("%04lx %8lu %s\n", found.dwFileAttributes, found.nFileSizeLow, found.cFileName);
        } while (FindNextFileA(search, &found));
        return !FindClose(search);
    }
    if (argc > 2 && !strcmp(argv[1], "show")) {
        FILE *file = fopen(argv[2], "r");
        if (!file) {
            perror(argv[2]);
            return 1;
        }
        for (int c; (c = fgetc(file)) != EOF;) {
            putchar(c);
        }
        return fclose(file);
    }
    if (_mkdir("winfile.tmp") || _chdir("winfile.tmp")) {
        perror("winfile.tmp");
        return 2;
    }
    opening();
    positions();
    names();
    attributes();
    paths();
    listing();
    streams();
    numbers();
    printf("%d passed, %d failed\n", passed, failed);
    return failed != 0;
}
