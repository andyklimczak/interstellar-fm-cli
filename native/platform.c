#define _DEFAULT_SOURCE
#define _DARWIN_C_SOURCE
#define _POSIX_C_SOURCE 200809L

#include <curl/curl.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <locale.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <spawn.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <strings.h>
#include <sys/file.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <termios.h>
#include <time.h>
#include <unistd.h>
#include <wctype.h>

#ifdef __APPLE__
#include <crt_externs.h>
#else
extern char **environ;
#endif

/* The Blood ABI borrows buffers by explicit length and owns no native pointers. */
typedef struct { uint64_t addr, len; } Blob;
typedef struct { int32_t pid, output; } Child;
typedef struct { uint64_t status, retry_after; Blob url, body, error; } HttpView;

static Blob blob(const void *data, size_t size) {
    return (Blob){(uintptr_t)data, size};
}

static Blob text_blob(const char *text) {
    return blob(text, text ? strlen(text) : 0);
}

void radio_platform_blob_copy(uint64_t addr, uint8_t *out, size_t size) {
    if (size) memcpy(out, (const void *)(uintptr_t)addr, size);
}

void radio_platform_blob_free(uint64_t addr) {
    free((void *)(uintptr_t)addr);
}

static char *cstr(const uint8_t *text, size_t size) {
    if (size == SIZE_MAX || (size && memchr(text, 0, size))) return NULL;
    char *out = malloc(size + 1);
    if (out) {
        if (size) memcpy(out, text, size);
        out[size] = 0;
    }
    return out;
}

static char *suffix_path(const char *path, const char *suffix) {
    size_t n = strlen(path), m = strlen(suffix);
    if (n > SIZE_MAX - m - 1) return NULL;
    char *out = malloc(n + m + 1);
    if (out) {
        memcpy(out, path, n);
        memcpy(out + n, suffix, m + 1);
    }
    return out;
}

static bool write_all(int fd, const void *data, size_t size) {
    const uint8_t *p = data;
    while (size) {
        ssize_t n = write(fd, p, size > SSIZE_MAX ? SSIZE_MAX : size);
        if (n < 0 && errno == EINTR) continue;
        if (n <= 0) return false;
        p += n;
        size -= (size_t)n;
    }
    return true;
}

/* A disconnected socket or pipe is an ordinary write failure, not process termination. */
static bool write_no_sigpipe(int fd, const void *data, size_t size) {
    sigset_t set, old, pending;
    sigemptyset(&set);
    sigaddset(&set, SIGPIPE);
    if (pthread_sigmask(SIG_BLOCK, &set, &old)) return false;
    bool had_pending = sigpending(&pending) == 0 && sigismember(&pending, SIGPIPE) == 1;
    bool ok = write_all(fd, data, size);
    if (!ok && errno == EPIPE && !had_pending && sigpending(&pending) == 0 &&
        sigismember(&pending, SIGPIPE) == 1) {
        int signal;
        sigwait(&set, &signal);
    }
    pthread_sigmask(SIG_SETMASK, &old, NULL);
    return ok;
}

static ssize_t read_retry(int fd, void *data, size_t size) {
    ssize_t n;
    do { n = read(fd, data, size); } while (n < 0 && errno == EINTR);
    return n;
}

uint64_t radio_platform_now_ms(void) {
    struct timespec ts;
    return clock_gettime(CLOCK_MONOTONIC, &ts) == 0
        ? (uint64_t)ts.tv_sec * 1000 + (uint64_t)ts.tv_nsec / 1000000 : 0;
}

uint64_t radio_platform_epoch_secs(void) {
    time_t now = time(NULL);
    return now < 0 ? 0 : (uint64_t)now;
}

static struct termios saved_terminal;
static struct sigaction saved_int, saved_term, saved_cont;
static volatile sig_atomic_t was_interrupted, was_resumed;
static bool raw_terminal;
static uint8_t terminal_tail[3];
static size_t terminal_tail_size;

bool radio_platform_terminal_interactive(void) {
    return isatty(STDIN_FILENO) && isatty(STDOUT_FILENO);
}

static void note_interrupt(int sig) {
    (void)sig;
    was_interrupted = 1;
}

static void note_resume(int sig) {
    (void)sig;
    was_resumed = 1;
}

bool radio_platform_terminal_resumed(void) {
    if (!was_resumed) return false;
    was_resumed = 0;
    return true;
}

void radio_platform_terminal_leave(void) {
    if (!raw_terminal) return;
    while (tcsetattr(STDIN_FILENO, TCSANOW, &saved_terminal) == -1 && errno == EINTR) {}
    sigaction(SIGINT, &saved_int, NULL);
    sigaction(SIGTERM, &saved_term, NULL);
    sigaction(SIGCONT, &saved_cont, NULL);
    raw_terminal = false;
    terminal_tail_size = 0;
}

bool radio_platform_terminal_enter(void) {
    static bool registered;
    if (raw_terminal) return true;
    if (!radio_platform_terminal_interactive() || tcgetattr(STDIN_FILENO, &saved_terminal)) return false;
    if (!registered && atexit(radio_platform_terminal_leave)) return false;
    registered = true;
    struct sigaction act = {0};
    sigemptyset(&act.sa_mask);
    act.sa_handler = note_interrupt;
    was_interrupted = 0;
    was_resumed = 0;
    if (sigaction(SIGINT, &act, &saved_int)) return false;
    if (sigaction(SIGTERM, &act, &saved_term)) {
        sigaction(SIGINT, &saved_int, NULL);
        return false;
    }
    act.sa_handler = note_resume;
    if (sigaction(SIGCONT, &act, &saved_cont)) {
        sigaction(SIGINT, &saved_int, NULL);
        sigaction(SIGTERM, &saved_term, NULL);
        return false;
    }
    struct termios raw = saved_terminal;
    cfmakeraw(&raw);
    raw.c_lflag |= ISIG;
    if (tcsetattr(STDIN_FILENO, TCSANOW, &raw)) {
        sigaction(SIGINT, &saved_int, NULL);
        sigaction(SIGTERM, &saved_term, NULL);
        sigaction(SIGCONT, &saved_cont, NULL);
        return false;
    }
    raw_terminal = true;
    return true;
}

bool radio_platform_interrupted(void) {
    return was_interrupted != 0;
}

uint64_t radio_platform_terminal_width(void) {
    struct winsize size;
    return ioctl(STDOUT_FILENO, TIOCGWINSZ, &size) == 0 && size.ws_col ? size.ws_col : 80;
}

uint64_t radio_platform_terminal_height(void) {
    struct winsize size;
    return ioctl(STDOUT_FILENO, TIOCGWINSZ, &size) == 0 && size.ws_row ? size.ws_row : 24;
}

/* Withhold only a possibly incomplete UTF-8 suffix; Blood sanitizes malformed chunks. */
static size_t utf8_tail(const uint8_t *data, size_t size) {
    for (size_t n = 1; n <= size && n <= 3; n++) {
        uint8_t c = data[size - n];
        if (c >= 0x80 && c <= 0xbf) continue;
        size_t need = c >= 0xc2 && c <= 0xdf ? 2 : c >= 0xe0 && c <= 0xef ? 3 : c >= 0xf0 && c <= 0xf4 ? 4 : 0;
        return n < need ? n : 0;
    }
    return 0;
}

uint64_t radio_platform_terminal_read(int32_t timeout_ms, uint8_t *out, size_t cap) {
    if (was_interrupted || cap <= sizeof(terminal_tail)) return 0;
    struct pollfd input = {.fd = STDIN_FILENO, .events = POLLIN};
    if (poll(&input, 1, timeout_ms) <= 0 || !(input.revents & (POLLIN | POLLHUP))) return 0;
    size_t prefix = terminal_tail_size;
    memcpy(out, terminal_tail, prefix);
    ssize_t n = read(STDIN_FILENO, out + prefix, cap - prefix);
    if (n < 0) return 0;
    size_t size = prefix + (size_t)n;
    terminal_tail_size = n > 0 ? utf8_tail(out, size) : 0;
    if (terminal_tail_size) memcpy(terminal_tail, out + size - terminal_tail_size, terminal_tail_size);
    return size - terminal_tail_size;
}

bool radio_platform_terminal_write(const uint8_t *data, size_t size) {
    return write_no_sigpipe(STDOUT_FILENO, data, size);
}

static pthread_once_t locale_once = PTHREAD_ONCE_INIT;
static locale_t utf8_locale;

static void init_utf8_locale(void) {
    utf8_locale = newlocale(LC_CTYPE_MASK, "C.UTF-8", (locale_t)0);
    if (!utf8_locale) utf8_locale = newlocale(LC_CTYPE_MASK, "UTF-8", (locale_t)0);
    if (!utf8_locale) utf8_locale = newlocale(LC_CTYPE_MASK, "", (locale_t)0);
}

uint32_t radio_platform_terminal_lower(uint32_t cp) {
    if (cp < 0x80) return cp >= 'A' && cp <= 'Z' ? cp + ('a' - 'A') : cp;
    if (cp > 0x10ffff) return cp;
    pthread_once(&locale_once, init_utf8_locale);
    return utf8_locale ? (uint32_t)towlower_l((wint_t)cp, utf8_locale) : cp;
}

bool radio_platform_uuid(uint8_t *out, size_t size) {
    if (size < 36) return false;
    int fd = open("/dev/urandom", O_RDONLY | O_CLOEXEC);
    if (fd < 0) return false;
    uint8_t bytes[16];
    size_t count = 0;
    while (count < sizeof(bytes)) {
        ssize_t n = read_retry(fd, bytes + count, sizeof(bytes) - count);
        if (n <= 0) break;
        count += (size_t)n;
    }
    close(fd);
    if (count != sizeof(bytes)) return false;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    static const char hex[] = "0123456789abcdef";
    for (size_t i = 0, j = 0; i < sizeof(bytes); i++) {
        if (i == 4 || i == 6 || i == 8 || i == 10) out[j++] = '-';
        out[j++] = (uint8_t)hex[bytes[i] >> 4];
        out[j++] = (uint8_t)hex[bytes[i] & 15];
    }
    return true;
}

static pthread_once_t curl_once = PTHREAD_ONCE_INIT;
static CURLcode curl_init_result = CURLE_FAILED_INIT;

static void init_curl(void) {
    curl_init_result = curl_global_init(CURL_GLOBAL_DEFAULT);
}

static bool curl_initialized(void) {
    pthread_once(&curl_once, init_curl);
    return curl_init_result == CURLE_OK;
}

static bool ascii_alpha(char c) {
    return (c >= 'A' && c <= 'Z') || (c >= 'a' && c <= 'z');
}

static bool url_has_scheme(const char *value) {
    if (!ascii_alpha(*value)) return false;
    for (const char *p = value + 1; *p; p++) {
        if (*p == ':') return true;
        if (!ascii_alpha(*p) && !(*p >= '0' && *p <= '9') && *p != '+' && *p != '-' && *p != '.') break;
    }
    return false;
}

static bool http_absolute(const char *value) {
    return strncasecmp(value, "http://", 7) == 0 || strncasecmp(value, "https://", 8) == 0;
}

static CURLU *http_url(const char *base, const char *value) {
    if (!value || !*value || !curl_initialized()) return NULL;
    bool absolute = http_absolute(value);
    if (!absolute && (!base || !http_absolute(base) || url_has_scheme(value))) return NULL;
    CURLU *url = curl_url();
    if (!url) return NULL;
    char *scheme = NULL, *host = NULL;
    bool ok = (absolute || curl_url_set(url, CURLUPART_URL, base, 0) == CURLUE_OK) &&
        curl_url_set(url, CURLUPART_URL, value, 0) == CURLUE_OK &&
        curl_url_get(url, CURLUPART_SCHEME, &scheme, 0) == CURLUE_OK &&
        (strcmp(scheme, "http") == 0 || strcmp(scheme, "https") == 0) &&
        curl_url_get(url, CURLUPART_HOST, &host, 0) == CURLUE_OK && *host;
    if (ok) {
        for (char *p = host; *p; p++) if (*p >= 'A' && *p <= 'Z') *p += 'a' - 'A';
        ok = curl_url_set(url, CURLUPART_HOST, host, 0) == CURLUE_OK &&
             curl_url_set(url, CURLUPART_FRAGMENT, NULL, 0) == CURLUE_OK;
    }
    curl_free(host);
    curl_free(scheme);
    if (!ok) { curl_url_cleanup(url); return NULL; }
    return url;
}

static const unsigned url_flags = CURLU_NO_DEFAULT_PORT
#ifdef CURLU_GET_EMPTY
    | CURLU_GET_EMPTY
#endif
    ;

static void url_part(const uint8_t *base, size_t base_len, const uint8_t *value, size_t len, CURLUPart part, Blob *out) {
    *out = (Blob){0};
    char *base_text = cstr(base, base_len), *value_text = cstr(value, len);
    CURLU *url = base_text ? http_url(base_text, value_text) : NULL;
    char *result = NULL;
    if (url && curl_url_get(url, part, &result, url_flags) == CURLUE_OK) *out = text_blob(strdup(result));
    curl_free(result);
    if (url) curl_url_cleanup(url);
    free(base_text);
    free(value_text);
}

void radio_platform_url_join(const uint8_t *base, size_t base_len, const uint8_t *value, size_t len, Blob *out) {
    url_part(base, base_len, value, len, CURLUPART_URL, out);
}

void radio_platform_url_host(const uint8_t *url, size_t len, Blob *out) {
    url_part(NULL, 0, url, len, CURLUPART_HOST, out);
}

static bool fd_regular(int fd, struct stat *info) {
    return fstat(fd, info) == 0 && S_ISREG(info->st_mode);
}

int32_t radio_platform_lock(const uint8_t *path, size_t len) {
    char *name = cstr(path, len);
    int fd = name ? open(name, O_RDWR | O_CREAT | O_CLOEXEC | O_NONBLOCK | O_NOFOLLOW, 0600) : -1;
    free(name);
    if (fd < 0) return -1;
    struct stat info;
    if (fd_regular(fd, &info) && flock(fd, LOCK_EX | LOCK_NB) == 0) return fd;
    close(fd);
    return -1;
}

static bool sync_fd(int fd) {
    int rc;
    do { rc = fsync(fd); } while (rc < 0 && errno == EINTR);
    return rc == 0;
}

static int temp_file(char *name) {
    int fd = mkstemp(name);
    if (fd < 0) return -1;
    if (fcntl(fd, F_SETFD, FD_CLOEXEC) == 0) return fd;
    close(fd);
    unlink(name);
    return -1;
}

static bool copy_file(int from, int to) {
    uint8_t buf[16384];
    ssize_t n;
    while ((n = read_retry(from, buf, sizeof(buf))) > 0) {
        if (!write_all(to, buf, (size_t)n)) return false;
    }
    return n == 0;
}

static bool backup_file(const char *path) {
    int source = open(path, O_RDONLY | O_CLOEXEC | O_NONBLOCK | O_NOFOLLOW);
    if (source < 0) return errno == ENOENT;
    struct stat info;
    char *dest = NULL, *temp = NULL;
    int fd = -1;
    bool ok = false;
    if (fd_regular(source, &info)) {
        dest = suffix_path(path, ".bak");
        temp = suffix_path(path, ".bak.XXXXXX");
        if (dest && temp && (fd = temp_file(temp)) >= 0) {
            ok = copy_file(source, fd) && sync_fd(fd);
            if (close(fd) != 0) ok = false;
            if (ok) ok = rename(temp, dest) == 0;
            if (!ok) unlink(temp);
        }
    }
    close(source);
    free(dest);
    free(temp);
    return ok;
}

static int open_parent(const char *path) {
    const char *slash = strrchr(path, '/');
    if (!slash) return open(".", O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    if (slash == path) return open("/", O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    char *parent = cstr((const uint8_t *)path, (size_t)(slash - path));
    int fd = parent ? open(parent, O_RDONLY | O_DIRECTORY | O_CLOEXEC) : -1;
    free(parent);
    return fd;
}

bool radio_platform_save_atomic(const uint8_t *path, size_t len, const uint8_t *text, size_t size) {
    char *name = cstr(path, len);
    if (!name || !len || name[len - 1] == '/') { free(name); return false; }
    int parent = open_parent(name);
    char *temp = parent >= 0 ? suffix_path(name, ".XXXXXX") : NULL;
    int fd = temp ? temp_file(temp) : -1;
    bool ok = false;
    if (fd >= 0) {
        ok = write_all(fd, text, size) && sync_fd(fd);
        if (close(fd) != 0) ok = false;
        if (ok) ok = backup_file(name) && sync_fd(parent) && rename(temp, name) == 0;
        if (ok) ok = sync_fd(parent);
        else unlink(temp);
    }
    if (parent >= 0) close(parent);
    free(temp);
    free(name);
    return ok;
}

static bool usable_pipe(int pair[2]) {
    if (pipe(pair)) return false;
    for (size_t i = 0; i < 2; i++) {
        if (pair[i] <= STDERR_FILENO) {
            int fd = fcntl(pair[i], F_DUPFD_CLOEXEC, STDERR_FILENO + 1);
            if (fd < 0) goto fail;
            close(pair[i]);
            pair[i] = fd;
        } else if (fcntl(pair[i], F_SETFD, FD_CLOEXEC) < 0) {
            goto fail;
        }
    }
    return true;
fail:
    close(pair[0]);
    close(pair[1]);
    return false;
}

static bool nonblocking(int fd) {
    int flags = fcntl(fd, F_GETFL);
    return flags >= 0 && fcntl(fd, F_SETFL, flags | O_NONBLOCK) == 0;
}

void radio_platform_spawn(const uint8_t *path, size_t len, const uint8_t *args, size_t args_len,
                          bool capture, Child *out) {
    *out = (Child){-1, -1};
    if (!len || (args_len && args[args_len - 1])) return;
    size_t argc = 1;
    for (size_t i = 0; i < args_len; i++) if (!args[i]) argc++;
    if (argc >= SIZE_MAX / sizeof(char *)) return;
    char **argv = calloc(argc + 1, sizeof(*argv));
    char *name = cstr(path, len);
    if (!argv || !name) goto done;
    argv[0] = name;
    for (size_t i = 0, j = 1; i < args_len && j < argc; i += strlen(argv[j++]) + 1)
        argv[j] = (char *)args + i;
    int pair[2] = {-1, -1};
    if (capture && !usable_pipe(pair)) goto done;
    if (capture && !nonblocking(pair[0])) goto close_pipe;
    posix_spawn_file_actions_t actions;
    if (posix_spawn_file_actions_init(&actions)) goto close_pipe;
    int rc = posix_spawn_file_actions_addopen(&actions, STDIN_FILENO, "/dev/null", O_RDONLY, 0);
    if (!rc) rc = posix_spawn_file_actions_addopen(&actions, STDERR_FILENO, "/dev/null", O_WRONLY, 0);
    if (!rc && capture) rc = posix_spawn_file_actions_adddup2(&actions, pair[1], STDOUT_FILENO);
    if (!rc && !capture) rc = posix_spawn_file_actions_addopen(&actions, STDOUT_FILENO, "/dev/null", O_WRONLY, 0);
    pid_t pid;
#ifdef __APPLE__
    char **env = *_NSGetEnviron();
#else
    char **env = environ;
#endif
    if (!rc) rc = posix_spawnp(&pid, name, &actions, NULL, argv, env);
    posix_spawn_file_actions_destroy(&actions);
    if (!rc) {
        out->pid = pid;
        out->output = pair[0];
        pair[0] = -1;
    }
close_pipe:
    if (pair[0] >= 0) close(pair[0]);
    if (pair[1] >= 0) close(pair[1]);
done:
    free(name);
    free(argv);
}

static pid_t wait_child(pid_t pid, int *status, int flags) {
    pid_t result;
    do { result = waitpid(pid, status, flags); } while (result < 0 && errno == EINTR);
    return result;
}

int32_t radio_platform_child_status(int32_t pid) {
    if (pid <= 0) return 255;
    int status;
    pid_t result = wait_child(pid, &status, WNOHANG);
    if (!result) return -1;
    if (result < 0) return 255;
    if (WIFEXITED(status)) return WEXITSTATUS(status);
    if (WIFSIGNALED(status)) return 128 + WTERMSIG(status);
    return 255;
}

void radio_platform_child_stop(int32_t pid) {
    int status;
    if (pid > 0 && wait_child(pid, &status, WNOHANG) == 0) {
        kill(pid, SIGKILL);
        wait_child(pid, &status, 0);
    }
}

void radio_platform_temp_dir(Blob *out) {
    /* A short pathname also fits sun_path on platforms with long per-user TMPDIRs. */
    char *path = strdup("/tmp/interstellarfm.XXXXXX");
    if (path && !mkdtemp(path)) { free(path); path = NULL; }
    *out = text_blob(path);
}

void radio_platform_remove_temp(const uint8_t *dir, size_t dir_len, const uint8_t *leaf, size_t leaf_len) {
    if (!dir_len) return;
    char *name = cstr(dir, dir_len), *base = cstr(leaf, leaf_len);
    if (name && base && *base && !strchr(base, '/') && strcmp(base, ".") && strcmp(base, "..")) {
        int fd = open(name, O_RDONLY | O_DIRECTORY | O_CLOEXEC | O_NOFOLLOW);
        if (fd >= 0) { unlinkat(fd, base, 0); close(fd); }
    }
    if (name) rmdir(name);
    free(name);
    free(base);
}

int32_t radio_platform_connect_unix(const uint8_t *path, size_t len) {
    struct sockaddr_un addr = {0};
    if (!len || len >= sizeof(addr.sun_path) || memchr(path, 0, len)) return -1;
    addr.sun_family = AF_UNIX;
    memcpy(addr.sun_path, path, len);
    int fd = socket(AF_UNIX, SOCK_STREAM, 0);
    if (fd < 0) return -1;
    if (fcntl(fd, F_SETFD, FD_CLOEXEC) == 0 && nonblocking(fd) &&
        connect(fd, (const struct sockaddr *)&addr, sizeof(addr)) == 0) return fd;
    close(fd);
    return -1;
}

int32_t radio_platform_read_fd(int32_t fd, uint8_t *out, size_t cap) {
    ssize_t n = read_retry(fd, out, cap > INT32_MAX ? INT32_MAX : cap);
    if (n > 0) return (int32_t)n;
    if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) return 0;
    return -1;
}

bool radio_platform_write_fd(int32_t fd, const uint8_t *data, size_t size) {
    return fd >= 0 && write_no_sigpipe(fd, data, size);
}

void radio_platform_close_fd(int32_t fd) {
    if (fd >= 0) close(fd);
}

bool radio_platform_path_exists(const uint8_t *path, size_t len) {
    char *name = cstr(path, len);
    struct stat info;
    bool ok = name && stat(name, &info) == 0;
    free(name);
    return ok;
}

static bool ensure_dir(const char *name) {
    if (mkdir(name, 0700) == 0) return true;
    struct stat info;
    return errno == EEXIST && stat(name, &info) == 0 && S_ISDIR(info.st_mode);
}

bool radio_platform_make_dir_all(const uint8_t *path, size_t len) {
    char *name = cstr(path, len);
    if (!name || !len) { free(name); return false; }
    bool ok = true;
    for (char *p = name + 1; ok && *p; p++) {
        if (*p == '/' && p[-1] != '/') {
            *p = 0;
            ok = ensure_dir(name);
            *p = '/';
        }
    }
    if (ok) ok = ensure_dir(name);
    free(name);
    return ok;
}

bool radio_platform_env(const uint8_t *name, size_t len, Blob *out) {
    *out = (Blob){0};
    char *key = cstr(name, len);
    const char *value = key && len ? getenv(key) : NULL;
    char *copy = value ? strdup(value) : NULL;
    free(key);
    if (!copy) return false;
    *out = text_blob(copy);
    return true;
}

bool radio_platform_regular_file(const uint8_t *path, size_t len) {
    char *name = cstr(path, len);
    struct stat info;
    bool ok = name && stat(name, &info) == 0 && S_ISREG(info.st_mode);
    free(name);
    return ok;
}

typedef struct { uint8_t *data; size_t len, cap, max; } Buffer;

static bool append_bytes(Buffer *b, const void *data, size_t len) {
    if (!len) return true;
    if (len > b->max - b->len) return false;
    size_t need = b->len + len;
    if (need > b->cap) {
        size_t cap = b->cap ? b->cap : (b->max < 4096 ? b->max : 4096);
        while (cap < need) cap = cap > b->max / 2 ? b->max : 2 * cap;
        void *p = realloc(b->data, cap);
        if (!p) return false;
        b->data = p;
        b->cap = cap;
    }
    memcpy(b->data + b->len, data, len);
    b->len = need;
    return true;
}

bool radio_platform_read_file(const uint8_t *path, size_t len, uint64_t max, Blob *out) {
    *out = (Blob){0};
    char *name = cstr(path, len);
    int fd = name ? open(name, O_RDONLY | O_CLOEXEC | O_NONBLOCK) : -1;
    free(name);
    if (fd < 0) return false;
    struct stat info;
    Buffer b = {.max = max > SIZE_MAX ? SIZE_MAX : (size_t)max};
    bool ok = fd_regular(fd, &info) && info.st_size >= 0 && (uint64_t)info.st_size <= b.max;
    uint8_t chunk[8192];
    while (ok) {
        size_t left = b.max - b.len;
        ssize_t n = read_retry(fd, chunk, left < sizeof(chunk) ? left + 1 : sizeof(chunk));
        if (n == 0) break;
        ok = n > 0 && append_bytes(&b, chunk, (size_t)n);
    }
    close(fd);
    if (ok) *out = blob(b.data, b.len);
    else free(b.data);
    return ok;
}

enum { DEFAULT_RETRY_AFTER = 30 };

typedef struct {
    CURL *easy;
    CURLM *multi;
    CURLU *url;
    Buffer body;
    uint64_t retry_after;
    bool in_headers, seen_retry_after;
    bool attached, done, too_large;
    const char *error;
    char detail[CURL_ERROR_SIZE];
} Http;

static uint64_t retry_after_seconds(const char *value, size_t len) {
    while (len && (*value == ' ' || *value == '\t')) { value++; len--; }
    while (len && (value[len - 1] == ' ' || value[len - 1] == '\t')) len--;
    if (len && *value == '+') { value++; len--; } /* Also accept an explicit plus sign. */
    if (!len) return DEFAULT_RETRY_AFTER;
    uint64_t seconds = 0;
    for (size_t i = 0; i < len; i++) {
        unsigned digit = (unsigned)(value[i] - '0');
        if (digit > 9 || seconds > (UINT64_MAX - digit) / 10) return DEFAULT_RETRY_AFTER;
        seconds = seconds * 10 + digit;
    }
    return seconds;
}

static size_t http_header(char *data, size_t size, size_t count, void *user) {
    Http *h = user;
    static const char name[] = "Retry-After:";
    if (size && count > SIZE_MAX / size) return 0;
    size_t n = size * count, len = n;
    while (len && (data[len - 1] == '\r' || data[len - 1] == '\n')) len--;
    if (len >= 5 && memcmp(data, "HTTP/", 5) == 0) {
        /* Redirects, proxy CONNECT, and interim responses each start a new header block. */
        h->retry_after = DEFAULT_RETRY_AFTER;
        h->in_headers = true;
        h->seen_retry_after = false;
    } else if (len == 0) {
        h->in_headers = false;
    } else if (h->in_headers && !h->seen_retry_after && len >= sizeof(name) - 1 &&
               strncasecmp(data, name, sizeof(name) - 1) == 0) {
        h->seen_retry_after = true;
        h->retry_after = retry_after_seconds(data + sizeof(name) - 1, len - (sizeof(name) - 1));
    }
    return n;
}

static size_t http_write(char *data, size_t size, size_t count, void *user) {
    Http *h = user;
    if (size && (count > SIZE_MAX / size || size * count > h->body.max - h->body.len)) {
        h->too_large = true;
        return 0;
    }
    return append_bytes(&h->body, data, size * count) ? size * count : 0;
}

void radio_platform_http_close(uint64_t handle) {
    Http *h = (Http *)(uintptr_t)handle;
    if (!h) return;
    if (h->attached) curl_multi_remove_handle(h->multi, h->easy);
    if (h->easy) curl_easy_cleanup(h->easy);
    if (h->multi) curl_multi_cleanup(h->multi);
    if (h->url) curl_url_cleanup(h->url);
    free(h->body.data);
    free(h);
}

uint64_t radio_platform_http_start(const uint8_t *url, size_t len, uint64_t max, uint64_t timeout_ms) {
    char *text = cstr(url, len);
    CURLU *parsed = http_url(NULL, text);
    free(text);
    if (!parsed) return 0;
    Http *h = calloc(1, sizeof(*h));
    if (!h) { curl_url_cleanup(parsed); return 0; }
    h->url = parsed;
    h->body.max = max > SIZE_MAX ? SIZE_MAX : (size_t)max;
    h->retry_after = DEFAULT_RETRY_AFTER;
    h->easy = curl_easy_init();
    h->multi = curl_multi_init();
    if (!h->easy || !h->multi) goto fail;
    long timeout = timeout_ms > LONG_MAX ? LONG_MAX : timeout_ms ? (long)timeout_ms : 1;
#define SET(opt, val) if (curl_easy_setopt(h->easy, CURLOPT_##opt, (val)) != CURLE_OK) goto fail
    SET(CURLU, h->url);
#if LIBCURL_VERSION_NUM >= 0x075500
    SET(PROTOCOLS_STR, "http,https");
    SET(REDIR_PROTOCOLS_STR, "http,https");
#else
    SET(PROTOCOLS, (long)(CURLPROTO_HTTP | CURLPROTO_HTTPS));
    SET(REDIR_PROTOCOLS, (long)(CURLPROTO_HTTP | CURLPROTO_HTTPS));
#endif
    SET(FOLLOWLOCATION, 1L);
    SET(MAXREDIRS, 5L);
    SET(TIMEOUT_MS, timeout);
    SET(CONNECTTIMEOUT_MS, timeout < 3000L ? timeout : 3000L);
    SET(NOSIGNAL, 1L);
    SET(SSL_VERIFYPEER, 1L);
    SET(SSL_VERIFYHOST, 2L);
    SET(USERAGENT, "interstellarfm-cli/0.1.0");
    SET(ACCEPT_ENCODING, "");
    SET(ERRORBUFFER, h->detail);
    SET(WRITEDATA, h);
    SET(WRITEFUNCTION, http_write);
    SET(HEADERDATA, h);
    SET(HEADERFUNCTION, http_header);
#undef SET
    if (curl_multi_add_handle(h->multi, h->easy) != CURLM_OK) goto fail;
    h->attached = true;
    return (uintptr_t)h;
fail:
    radio_platform_http_close((uintptr_t)h);
    return 0;
}

bool radio_platform_http_ready(uint64_t handle) {
    Http *h = (Http *)(uintptr_t)handle;
    if (!h) return false;
    if (h->done) return true;
    int running;
    CURLMcode rc = curl_multi_perform(h->multi, &running);
    if (rc == CURLM_CALL_MULTI_PERFORM) return false;
    if (rc != CURLM_OK) {
        h->error = curl_multi_strerror(rc);
        return h->done = true;
    }
    int remaining;
    CURLMsg *msg;
    while ((msg = curl_multi_info_read(h->multi, &remaining))) {
        if (msg->msg == CURLMSG_DONE) {
            CURLcode result = msg->data.result;
            if (result != CURLE_OK) {
                h->error = h->too_large ? "HTTP response exceeds byte limit" :
                    h->detail[0] ? h->detail : curl_easy_strerror(result);
            }
            return h->done = true;
        }
    }
    return false;
}

void radio_platform_http_result(uint64_t handle, HttpView *out) {
    *out = (HttpView){.retry_after = DEFAULT_RETRY_AFTER};
    Http *h = (Http *)(uintptr_t)handle;
    if (!h || !h->done) {
        out->error = text_blob(h ? "HTTP request is pending" : "Invalid HTTP request");
        return;
    }
    long status = 0;
    char *url = NULL;
    curl_easy_getinfo(h->easy, CURLINFO_RESPONSE_CODE, &status);
    curl_easy_getinfo(h->easy, CURLINFO_EFFECTIVE_URL, &url);
    out->status = status > 0 ? (uint64_t)status : 0;
    out->retry_after = h->retry_after;
    out->url = text_blob(url);
    out->error = text_blob(h->error);
    if (!h->error) out->body = blob(h->body.data, h->body.len);
}
