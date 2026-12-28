// Win10+ application supervisor. No shell, user-provided switches, or shared jobs.
#define _WIN32_WINNT 0x0A00
#include <windows.h>
#include <stdio.h>
#include <wchar.h>

static volatile LONG last_beat;

static DWORD WINAPI watch(LPVOID arg) {
    HANDLE input = arg;
    char byte;
    DWORD n;
    while (ReadFile(input, &byte, 1, &n, NULL) && n == 1 && byte == 'H')
        InterlockedExchange(&last_beat, (LONG)GetTickCount());
    return 0;
}

static BOOL empty(HANDLE job) {
    JOBOBJECT_BASIC_ACCOUNTING_INFORMATION counters;
    return QueryInformationJobObject(job, JobObjectBasicAccountingInformation,
        &counters, sizeof counters, NULL) && counters.ActiveProcesses == 0;
}

int wmain(int argc, wchar_t **argv) {
    if (argc == 2 && !wcscmp(argv[1],L"--probe")) {
        puts("aq-play-2");
        return 0;
    }
    if (argc != 5) return 64;
    BOOL importing = !wcscmp(argv[4], L"import");
    if (!importing && wcscmp(argv[4], L"game")) return 64;
    for (int i=1; i<=3; i++) {
        size_t n = wcslen(argv[i]);
        if (!n || n > 4096 || wcschr(argv[i], L'"') || argv[i][n-1] == L'\\') return 64;
    }
    wchar_t command[16384], log[4200];
    if (swprintf(command, 16384, importing ?
        L"\"%ls\" --path \"%ls\" --headless --import -- \"%ls\"" :
        L"\"%ls\" --path \"%ls\" --audio-driver Dummy --max-fps 60 -- \"%ls\"",
        argv[1], argv[2], argv[3]) < 0 ||
        swprintf(log, 4200, L"%ls\\engine.log",argv[3]) < 0) return 64;

    // No job, log or writer exists before the broker commits the launch.
    // A disconnected WSL relay cannot start a game later on its own.
    puts("await-go-2");
    fflush(stdout);
    DWORD length;
    char go;
    if (!ReadFile(GetStdHandle(STD_INPUT_HANDLE), &go, 1, &length, NULL)
        || length != 1 || go != 'G') return 77;
    SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX);
    HANDLE job = CreateJobObjectW(NULL, NULL);
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION limits = {0};
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    if (!job || !SetInformationJobObject(job, JobObjectExtendedLimitInformation,
                                          &limits,sizeof limits)) return 65;
    SECURITY_ATTRIBUTES sa = {sizeof sa,NULL,TRUE};
    HANDLE out = CreateFileW(log, GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE,
                             &sa, CREATE_ALWAYS, FILE_ATTRIBUTE_NORMAL,NULL);
    HANDLE in = CreateFileW(L"NUL",GENERIC_READ,FILE_SHARE_READ|FILE_SHARE_WRITE,
                            &sa,OPEN_EXISTING,FILE_ATTRIBUTE_NORMAL,NULL);
    if (in == INVALID_HANDLE_VALUE || out == INVALID_HANDLE_VALUE) return 66;
    HANDLE inherited[] = {in,out};
    STARTUPINFOEXW si = {0};
    // Never join or switch the owner's input desktop, including during import.
    // CREATE_NO_WINDOW only protects against console windows. A game can
    // otherwise activate its window or capture the pointer after startup.
    wchar_t desktop[96];
    if (swprintf(desktop, 96, L"AQPlay-%lu-%llu",
                 GetCurrentProcessId(), GetTickCount64()) < 0) return 67;
    HDESK isolated = CreateDesktopW(desktop, NULL, NULL, 0, GENERIC_ALL, NULL);
    if (!isolated) return 67;
    si.StartupInfo.lpDesktop = desktop;
    si.StartupInfo.cb = sizeof si;
    si.StartupInfo.dwFlags = STARTF_USESTDHANDLES | STARTF_USESHOWWINDOW;
    si.StartupInfo.wShowWindow = SW_SHOWNOACTIVATE;
    si.StartupInfo.hStdInput = in;
    si.StartupInfo.hStdError = si.StartupInfo.hStdOutput = out;
    SIZE_T size = 0;
    InitializeProcThreadAttributeList(NULL,2,0,&size);
    si.lpAttributeList = HeapAlloc(GetProcessHeap(),0,size);
    if (!si.lpAttributeList || !InitializeProcThreadAttributeList(si.lpAttributeList,2,0,&size)
        || !UpdateProcThreadAttribute(si.lpAttributeList,0,PROC_THREAD_ATTRIBUTE_JOB_LIST,
                                     &job,sizeof job,NULL,NULL)
        || !UpdateProcThreadAttribute(si.lpAttributeList,0,PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
                                     inherited,sizeof inherited,NULL,NULL)) return 67;

    PROCESS_INFORMATION pi = {0};
    DWORD flags = CREATE_NO_WINDOW | CREATE_SUSPENDED | EXTENDED_STARTUPINFO_PRESENT;
    last_beat = (LONG)GetTickCount();
    HANDLE parent = CreateThread(NULL,0,watch,GetStdHandle(STD_INPUT_HANDLE),0,NULL);
    if (!parent || !CreateProcessW(argv[1],command,NULL,NULL,TRUE,flags,NULL,argv[2],
                                   &si.StartupInfo,&pi)) return 68;
    BOOL member = FALSE;
    FILETIME born,exited,kernel,user;
    if (!IsProcessInJob(pi.hProcess,job,&member) || !member ||
        !GetProcessTimes(pi.hProcess,&born,&exited,&kernel,&user)) return 69;
    // Only this process inherits the WSL control pipe. Children receive the log and NUL.
    printf("%lu %lu %lu\n", pi.dwProcessId,born.dwHighDateTime,born.dwLowDateTime);
    fflush(stdout);
    if (ResumeThread(pi.hThread) == (DWORD)-1) return 70;

    DWORD status = 0;
    HANDLE waits[] = {pi.hProcess,parent};
    for (;;) {
        DWORD r = WaitForMultipleObjects(2,waits,FALSE,100);
        if (r == WAIT_OBJECT_0) {
            if (!GetExitCodeProcess(pi.hProcess,&status)) status = 71;
            break;
        }
        if (r == WAIT_OBJECT_0+1) { status = 72; break; }
        if (r != WAIT_TIMEOUT || GetTickCount()-(DWORD)InterlockedCompareExchange(&last_beat,0,0)>6000) {
            status = 73;
            break;
        }
    }
    if (!empty(job) && !TerminateJobObject(job,74)) return 75;
    for (int i=0; i<400 && !empty(job); ++i) Sleep(10);
    if (!empty(job)) return 76;
    CloseHandle(job);
    CloseDesktop(isolated);
    printf("empty %lu\n",status);
    fflush(stdout);
    return status ? 1 : 0;
}
