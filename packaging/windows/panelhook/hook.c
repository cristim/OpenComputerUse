/*
 * The panel hook: a DLL loaded into the apps opencomputeruse starts, which
 * hands us their open and save dialogs instead of showing them.
 *
 * The agent's pipe name arrives in OCU_PANEL_PIPE. Each dialog is sent on
 * it as one JSON line, and the hook waits for one back:
 *
 *     ->  {"pid":N,"kind":"open"|"save","multiple":bool,"folders":bool}
 *     <-  {"paths":["C:\\a.txt"]}     pick these
 *     <-  {"paths":[]}                cancelled
 *
 * Windows has two file dialogs, so there are two routes:
 *
 *   - the shell's modern one, IFileOpenDialog / IFileSaveDialog, reached
 *     through CoCreateInstance. The dialog is created as usual and its
 *     vtable patched in place: Show is answered from the agent, GetResult
 *     and GetResults hand back what it chose, and every other method is the
 *     shell's own, called on the shell's own object.
 *   - the older GetOpenFileNameW and GetSaveFileNameW, wrapped whole.
 *
 * Everything fails open. If the pipe is unreachable, the agent does not
 * answer, or anything at all goes wrong, the original function runs and the
 * app sees a normal dialog. An app must never break because the hook is
 * there, and must never wait on it forever: every read is time-limited.
 *
 * Only apps the agent itself starts, and only for its own sessions.
 *
 * The open, save and cancel paths, modern and legacy, are exercised on a
 * real Windows runner by tests/file_dialogs.rs. Set OCU_PANEL_LOG to a file
 * to trace each step while bringing it up on a new machine.
 */

#define COBJMACROS
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <objbase.h>
#include <shlobj.h>
/* The Windows SDK splits these two; mingw keeps them in one header each. */
#ifdef __MINGW32__
#include <shobjidl.h>
#else
#include <shobjidl_core.h>
#endif
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <wchar.h>
#include <commdlg.h>

/* How long any one exchange with the agent may take. A hook that hangs
   would hang the app, which is worse than not hooking at all. */
#define AGENT_TIMEOUT_MS 30000

/* Paths one dialog can answer with, and the longest one handled. A reply
   past either limit is not one the hook can follow, and shows the real
   dialog. */
#define MAX_PATHS 16
#define MAX_PATH_LEN 1024

/* The pipe, connected on the first dialog rather than at load: DllMain runs
   under the loader lock, where waiting on anything is unsafe. */
static wchar_t g_pipe_name[256];
static HANDLE g_pipe = INVALID_HANDLE_VALUE;

/* Held for each exchange with the agent. The buffers below belong to
   whoever holds it, and are static so no hook puts tens of kilobytes on an
   app thread's stack. */
static CRITICAL_SECTION g_lock;
static char g_reply[64 * 1024];
static wchar_t g_picks[MAX_PATHS][MAX_PATH_LEN];

/* --------------------------------------------------------------- debug */

/* Appends "<msg> <value>" to the file named by OCU_PANEL_LOG, when it is
   set. For bringing up the hook on a real machine: it tells which step a
   dialog reached without the hook needing to reach the agent first. Off (no
   variable) it does nothing, so it costs a shipped hook one env lookup. */
static void dbg(const char *msg, long value)
{
    static wchar_t path[260];
    static int enabled = -1;
    if (enabled < 0) {
        DWORD n = GetEnvironmentVariableW(L"OCU_PANEL_LOG", path, 260);
        enabled = (n > 0 && n < 260) ? 1 : 0;
    }
    if (enabled != 1) return;

    HANDLE f = CreateFileW(path, FILE_APPEND_DATA, FILE_SHARE_READ | FILE_SHARE_WRITE, NULL,
                           OPEN_ALWAYS, FILE_ATTRIBUTE_NORMAL, NULL);
    if (f == INVALID_HANDLE_VALUE) return;

    char line[256];
    size_t n = 0;
    for (const char *s = msg; *s && n < 200; s++) line[n++] = *s;
    line[n++] = ' ';
    char num[21];
    int ni = 0;
    unsigned long v = value < 0 ? (line[n++] = '-', (unsigned long)-value) : (unsigned long)value;
    do {
        num[ni++] = (char)('0' + v % 10);
        v /= 10;
    } while (v && ni < 20);
    while (ni) line[n++] = num[--ni];
    line[n++] = '\n';

    DWORD wrote = 0;
    WriteFile(f, line, (DWORD)n, &wrote, NULL);
    CloseHandle(f);
}

/* ---------------------------------------------------------------- JSON */

/* Just enough string and memory handling to read one reply, so the hook
   pulls in no runtime of its own inside a process it was put into. */
static void copy_bytes(void *dst, const void *src, size_t n)
{
    unsigned char *d = (unsigned char *)dst;
    const unsigned char *s = (const unsigned char *)src;
    for (size_t i = 0; i < n; i++) d[i] = s[i];
}

static int has_newline(const char *s, size_t n)
{
    for (size_t i = 0; i < n; i++)
        if (s[i] == '\n') return 1;
    return 0;
}

static int same_str(const char *a, const char *b)
{
    while (*a && *a == *b) {
        a++;
        b++;
    }
    return *a == *b;
}

/* Case-insensitive, for module names, which differ only in case between
   the manifest and the import table more often than one would like. */
static int same_str_nocase(const char *a, const char *b)
{
    while (*a && *b) {
        char ca = *a, cb = *b;
        if (ca >= 'A' && ca <= 'Z') ca = (char)(ca - 'A' + 'a');
        if (cb >= 'A' && cb <= 'Z') cb = (char)(cb - 'A' + 'a');
        if (ca != cb) return 0;
        a++;
        b++;
    }
    return *a == *b;
}

/* GUIDs are compared by hand because IsEqualGUID expands to a memcmp, and
   this hook wants no runtime of its own. */
static int same_guid(const GUID *a, const GUID *b)
{
    const unsigned char *x = (const unsigned char *)a, *y = (const unsigned char *)b;
    for (size_t i = 0; i < sizeof(GUID); i++)
        if (x[i] != y[i]) return 0;
    return 1;
}

static size_t wlen(const wchar_t *s)
{
    const wchar_t *p = s;
    while (*p) p++;
    return (size_t)(p - s);
}

/* Where the file's name starts in a path: just past the last separator, or
   0 if there is none. */
static size_t name_offset(const wchar_t *s)
{
    size_t at = 0;
    for (size_t i = 0; s[i]; i++)
        if (s[i] == L'\\') at = i + 1;
    return at;
}

static size_t slen(const char *s)
{
    const char *p = s;
    while (*p) p++;
    return (size_t)(p - s);
}

static const char *find_char(const char *s, char c)
{
    while (*s && *s != c) s++;
    return *s ? s : NULL;
}

static const char *find_str(const char *hay, const char *needle)
{
    size_t n = slen(needle);
    if (!n) return hay;
    for (; *hay; hay++) {
        size_t i = 0;
        while (i < n && hay[i] == needle[i]) i++;
        if (i == n) return hay;
    }
    return NULL;
}

static int hex_digit(char c)
{
    if (c >= '0' && c <= '9') return c - '0';
    if (c >= 'a' && c <= 'f') return c - 'a' + 10;
    if (c >= 'A' && c <= 'F') return c - 'A' + 10;
    return -1;
}

/* Decodes one UTF-8 sequence at *p into out, advancing *p past it, and
   returns how many UTF-16 units it made: two for a character outside the
   BMP, which Windows stores as a surrogate pair. A malformed sequence is
   consumed as one replacement character rather than looped on. */
static int utf8_next(const char **p, wchar_t out[2])
{
    const unsigned char *s = (const unsigned char *)*p;
    unsigned char c = s[0];
    int extra;
    unsigned long cp;

    if (c < 0x80) {
        out[0] = (wchar_t)c;
        *p += 1;
        return 1;
    } else if ((c & 0xe0) == 0xc0) {
        extra = 1;
        cp = c & 0x1fu;
    } else if ((c & 0xf0) == 0xe0) {
        extra = 2;
        cp = c & 0x0fu;
    } else if ((c & 0xf8) == 0xf0) {
        extra = 3;
        cp = c & 0x07u;
    } else {
        out[0] = 0xfffd;
        *p += 1;
        return 1;
    }
    for (int i = 1; i <= extra; i++) {
        if ((s[i] & 0xc0) != 0x80) { /* truncated: not a sequence at all */
            out[0] = 0xfffd;
            *p += 1;
            return 1;
        }
        cp = (cp << 6) | (s[i] & 0x3fu);
    }
    *p += extra + 1;
    if (cp > 0x10ffff || (cp >= 0xd800 && cp <= 0xdfff)) {
        out[0] = 0xfffd;
        return 1;
    }
    if (cp > 0xffff) {
        cp -= 0x10000;
        out[0] = (wchar_t)(0xd800 + (cp >> 10));
        out[1] = (wchar_t)(0xdc00 + (cp & 0x3ff));
        return 2;
