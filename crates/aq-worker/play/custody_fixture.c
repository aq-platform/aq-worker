// Qualification only. Never take input, switch desktops or open a window.
// The independent canary expires even if the WSL test disappears.
#define _WIN32_WINNT 0x0A00
#include <windows.h>
#include <stdio.h>
#include <wchar.h>

static int sentinel(const wchar_t *name) {
    HANDLE f = CreateFileW(name,GENERIC_WRITE,FILE_SHARE_READ|FILE_SHARE_WRITE,
                           NULL,CREATE_NEW,FILE_ATTRIBUTE_NORMAL,NULL);
    if (f == INVALID_HANDLE_VALUE) return 4;
    DWORD n;
    for (int i=0;i<600;i++) {
        if (!WriteFile(f,".",1,&n,NULL) || !FlushFileBuffers(f)) return 5;
        Sleep(100);
    }
    return 0;
}

int wmain(int argc,wchar_t **argv) {
    if (argc==2 && !wcscmp(argv[1],L"owner")) return sentinel(L"owner.log");
    if (argc==2 && !wcscmp(argv[1],L"child")) return sentinel(L"child.log");
    if (argc<4 || wcscmp(argv[1],L"--path")) return 1;
    wchar_t name[128],cmd[1024];
    DWORD n;
    HDESK desktop = GetThreadDesktop(GetCurrentThreadId());
    if (!GetUserObjectInformationW(desktop,UOI_NAME,name,sizeof name,&n) ||
        wcsncmp(name,L"AQPlay-",7) ||
        swprintf(cmd,1024,L"\"%ls\" child",argv[0])<0) return 2;
    STARTUPINFOW si={0};
    PROCESS_INFORMATION pi={0};
    si.cb=sizeof si;
    if (!CreateProcessW(argv[0],cmd,NULL,NULL,FALSE,CREATE_NO_WINDOW,NULL,NULL,&si,&pi)) return 3;
    printf("private desktop, child %lu\n",pi.dwProcessId);
    fflush(stdout);
    CloseHandle(pi.hThread);
    CloseHandle(pi.hProcess);
    return sentinel(L"parent.log");
}
