// SPDX-License-Identifier: Apache-2.0
// Maxa Device phone files v1. One command per shell-v2 raw pipe; no listener.
#define _GNU_SOURCE
#define _FILE_OFFSET_BITS 64
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <inttypes.h>
#include <limits.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/statvfs.h>
#include <sys/syscall.h>
#include <unistd.h>

#define ROOT "/storage/emulated/0"
#define LIMIT UINT64_C(100000000000)
#if defined(MAXA_TEST) && !defined(__ANDROID__)
#define MOUNT "."
#define SHA256SUM "/usr/bin/sha256sum"
#else
#define MOUNT ROOT
#define SHA256SUM "/system/bin/sha256sum"
#endif
_Static_assert(sizeof(off_t) >= 8, "64-bit file sizes required");

static void fail(const char *reason) __attribute__((noreturn));
static void fail(const char *reason) {
    fprintf(stderr, "%s: %s\n", reason, strerror(errno));
    exit(1);
}

static void require(bool ok, const char *reason) {
    if (!ok) {
        errno = EINVAL;
        fail(reason);
    }
}

// Keep a directory fd for the current operation, not a persistent inode identity.
// A probe stops only at ENOENT. Inaccessible or non-directory ancestors fail closed.
typedef struct {
    int dir;
    bool missing;
    char leaf[NAME_MAX + 1];
} Path;

enum Walk { EXISTING, PROBE, PARENTS };
static Path walk(const char *path, enum Walk how) {
    size_t n = strlen(ROOT);
    require(strlen(path) < PATH_MAX && !strncmp(path, ROOT, n) &&
            (!path[n] || path[n] == '/'), "INVALID_PHONE_PATH");
    const int flags = O_DIRECTORY | O_NOFOLLOW | O_RDONLY | O_CLOEXEC;
    Path p = {.dir = open(MOUNT, flags), .leaf = "."};
    if (p.dir < 0) fail("PHONE_ROOT");
    if (!path[n]) return p;
    char buf[PATH_MAX];
    strcpy(buf, path + n + 1);
    char *next = buf;
    for (;;) {
        char *segment = strsep(&next, "/");
        require(*segment && strlen(segment) <= NAME_MAX && strcmp(segment, ".") &&
                strcmp(segment, ".."), "INVALID_PHONE_PATH");
        for (const unsigned char *s = (unsigned char *)segment; *s; ++s)
            require(*s >= 32 && *s != 127, "INVALID_PHONE_PATH");
        if (!next) {
            strcpy(p.leaf, segment);
            return p;
        }
        if (p.missing) continue;
        int child = openat(p.dir, segment, flags);
        if (child < 0 && errno == ENOENT) {
            if (how == PROBE) {
                p.missing = true;
                continue;
            }
            if (how == PARENTS) {
                if (mkdirat(p.dir, segment, 0770)) fail("COPY_MKDIR");
                child = openat(p.dir, segment, flags);
            }
        }
        if (child < 0) fail("COPY_PARENT_DENIED");
        close(p.dir);
        p.dir = child;
    }
}

#define VER_LEN 128
static void version(const struct stat *s, char out[VER_LEN]) {
    require(S_ISREG(s->st_mode) || S_ISDIR(s->st_mode), "COPY_LINK_OR_SPECIAL_DENIED");
    // Emulated storage can synthesize ctime and subsecond fields on access.
    // Do not use those values as persistent cross-open object identity.
    int n = snprintf(out, VER_LEN, "%c:%" PRId64 ":%" PRId64,
                     S_ISDIR(s->st_mode) ? 'd' : 'f', (int64_t)s->st_size,
                     (int64_t)s->st_mtim.tv_sec);
    require(n > 0 && n < VER_LEN, "COPY_STAT_FAILED");
}

static void inspect(Path p, bool allow_missing, char out[VER_LEN]) {
    struct stat st;
    if (p.missing || fstatat(p.dir, p.leaf, &st, AT_SYMLINK_NOFOLLOW)) {
        if (!allow_missing || (!p.missing && errno != ENOENT)) fail("COPY_STAT_FAILED");
        strcpy(out, "absent");
    } else {
        version(&st, out);
    }
}

static void check(Path p, const char *expected, const char *error) {
    char v[VER_LEN];
    inspect(p, true, v);
    require(!strcmp(v, expected), error);
}

static void metadata(Path p, bool write) {
    char v[VER_LEN];
    inspect(p, write, v);
    if (v[0] != 'a' && faccessat(p.dir, p.leaf, (write ? W_OK : R_OK) |
                                 (v[0] == 'd' ? X_OK : 0), 0)) fail("COPY_ACCESS_DENIED");
    if (write && v[0] != 'd' && faccessat(p.dir, ".", W_OK | X_OK, 0)) fail("COPY_PARENT_DENIED");
    uint64_t free_bytes = 0;
    if (write) {
        struct statvfs fs;
        if (fstatvfs(p.dir, &fs)) fail("COPY_STATVFS");
        free_bytes = (uint64_t)fs.f_bavail * fs.f_frsize;
    }
    printf("%s %" PRIu64 "\n", v, free_bytes);
}

static void list(const char *path) {
    Path p = walk(path, EXISTING);
    int fd = openat(p.dir, p.leaf, O_RDONLY | O_NOFOLLOW | O_DIRECTORY | O_CLOEXEC);
    if (fd < 0) fail("COPY_DIRECTORY_DENIED");
    DIR *dir = fdopendir(fd);
    if (!dir) fail("COPY_DIRECTORY_DENIED");
    for (;;) {
        errno = 0;
        struct dirent *entry = readdir(dir);
        if (!entry) {
            if (errno) fail("COPY_READDIR");
            break;
        }
        const char *name = entry->d_name;
        if (!strcmp(name, ".") || !strcmp(name, "..")) continue;
        require(strlen(name) <= NAME_MAX, "INVALID_PHONE_PATH");
        Path child = {.dir = fd};
        strcpy(child.leaf, name);
        printf("%s%c", name, 0);
        metadata(child, false);
    }
    closedir(dir);
}

static void send_all(int fd, const char *buf, size_t len) {
    while (len) {
        ssize_t n = write(fd, buf, len);
        if (n <= 0) fail("COPY_SHORT_WRITE");
        buf += n;
        len -= n;
    }
}

static void copy_bytes(int from, int to, uint64_t size) {
    require(size <= LIMIT, "FILE_TOO_LARGE");
    char buf[65536];
    for (;;) {
        ssize_t n = read(from, buf, sizeof(buf));
        if (n < 0) fail("COPY_READ");
        if (!n) break;
        require(size >= (uint64_t)n, "COPY_SIZE_MISMATCH");
        send_all(to, buf, n);
        size -= n;
    }
    require(!size, "COPY_SIZE_MISMATCH");
}

static void download(Path p, const char *expected) {
    check(p, expected, "COPY_SOURCE_CHANGED");
    int fd = openat(p.dir, p.leaf, O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC);
    struct stat st;
    if (fd < 0 || fstat(fd, &st)) fail("COPY_SOURCE_DENIED");
    char v[VER_LEN];
    version(&st, v);
    require(v[0] == 'f' && !strcmp(v, expected), "COPY_SOURCE_CHANGED");
    copy_bytes(fd, STDOUT_FILENO, st.st_size);
    if (fstat(fd, &st)) fail("COPY_SOURCE_DENIED");
    version(&st, v);
    require(!strcmp(v, expected), "COPY_SOURCE_CHANGED");
    check(p, expected, "COPY_SOURCE_CHANGED");
}

static void temp_name(const char *name) {
    require(strlen(name) == 51 && !strncmp(name, ".maxa-copy-", 11) &&
            strspn(name + 11, "0123456789abcdef-") == 36 && !strcmp(name + 47, ".tmp"),
            "INVALID_COPY_TEMP");
}

static void stage(Path p, uint64_t size) {
    temp_name(p.leaf);
    int fd = openat(p.dir, p.leaf, O_RDWR | O_NOFOLLOW | O_CREAT | O_EXCL, 0600);
    if (fd < 0) fail("COPY_TEMP_CREATE");
    // The host journals the exact path before allowing the first payload byte.
    send_all(STDOUT_FILENO, "R", 1);
    char ack;
    if (read(STDIN_FILENO, &ack, 1) != 1 || ack != '+') {
        unlinkat(p.dir, p.leaf, 0);
        fail("COPY_INTERRUPTED");
    }
    copy_bytes(STDIN_FILENO, fd, size);
    if (fsync(fd) || close(fd)) fail("COPY_FLUSH");
    fd = openat(p.dir, p.leaf, O_RDONLY | O_NOFOLLOW | O_NONBLOCK);
    struct stat st;
    if (fd < 0 || fstat(fd, &st)) fail("COPY_VERIFY_OPEN");
    char v[VER_LEN];
    version(&st, v);
    require(v[0] == 'f' && (uint64_t)st.st_size == size, "COPY_SIZE_MISMATCH");
    if (dup2(fd, STDIN_FILENO) < 0) fail("COPY_VERIFY_OPEN");
    close(fd);
    printf("%s\n", v);
    if (fflush(stdout)) fail("COPY_SHORT_WRITE");
    // Rehash the stored bytes, not the incoming pipe. No user path in the command.
    execl(SHA256SUM, "sha256sum", (char *)NULL);
    fail("COPY_SHA256_UNAVAILABLE");
}

static void move_new(Path src, Path dst) {
    // Do not emulate this with mv -n, link, or an existence check and rename.
    if (syscall(SYS_renameat2, src.dir, src.leaf, dst.dir, dst.leaf, 1 /* RENAME_NOREPLACE */)) {
        if (errno == EEXIST || errno == ENOTEMPTY) fail("COPY_EXISTS");
        fail("PHONE_ATOMIC_NOREPLACE_FAILED");
    }
}

static void publish(Path src, Path dst, const char *staged, const char *before) {
    temp_name(src.leaf);
    require(staged[0] == 'f' && (!strcmp(before, "absent") || before[0] == 'f'), "COPY_TYPE_CONFLICT");
    check(src, staged, "COPY_INTEGRITY_FAILURE");
    check(dst, before, "COPY_DESTINATION_CHANGED");
    if (!strcmp(before, "absent")) move_new(src, dst);
    else if (renameat(src.dir, src.leaf, dst.dir, dst.leaf)) fail("COPY_REPLACE_FAILED");
    send_all(STDOUT_FILENO, "C", 1);
    char after[VER_LEN];
    inspect(dst, false, after);
    require(!strcmp(staged, after), "COPY_POST_COMMIT_CHANGED");
}

int main(int argc, char **argv) {
    require(argc >= 2, "INVALID_COPY_COMMAND");
    const char *op = argv[1];
    if (!strcmp(op, "probe") || !strcmp(op, "stat") || !strcmp(op, "mkdir")) {
        char line[PATH_MAX + 1];
        while (fgets(line, sizeof(line), stdin)) {
            size_t n = strlen(line);
            require(n && line[n - 1] == '\n', "INVALID_PHONE_PATH");
            line[n - 1] = 0;
            bool create = !strcmp(op, "mkdir"), write = !strcmp(op, "probe");
            Path p = walk(line, create ? PARENTS : write ? PROBE : EXISTING);
            if (create) {
                if (mkdirat(p.dir, p.leaf, 0770) && errno != EEXIST) fail("COPY_MKDIR");
                char v[VER_LEN];
                inspect(p, false, v);
                require(v[0] == 'd', "COPY_TYPE_CONFLICT");
            } else metadata(p, write);
            close(p.dir);
        }
        if (ferror(stdin)) fail("COPY_INTERRUPTED");
    } else if (argc == 3 && !strcmp(op, "list")) list(argv[2]);
    else if (argc == 4 && !strcmp(op, "read")) download(walk(argv[2], EXISTING), argv[3]);
    else if (argc == 4 && !strcmp(op, "stage")) stage(walk(argv[2], EXISTING), strtoull(argv[3], NULL, 10));
    else if (argc == 6 && !strcmp(op, "publish"))
        publish(walk(argv[2], EXISTING), walk(argv[3], EXISTING), argv[4], argv[5]);
    else if (argc == 4 && !strcmp(op, "move")) {
        Path src = walk(argv[2], EXISTING), dst = walk(argv[3], EXISTING);
        char v[VER_LEN];
        inspect(src, false, v);
        require(strcmp(src.leaf, ".") && strcmp(dst.leaf, "."), "INVALID_PHONE_PATH");
        move_new(src, dst);
    } else if (argc == 4 && !strcmp(op, "clean")) {
        Path p = walk(argv[2], PROBE);
        temp_name(p.leaf);
        char v[VER_LEN];
        inspect(p, true, v);
        if (v[0] != 'a') {
            require(v[0] == 'f' && (!strcmp(argv[3], "partial") || !strcmp(argv[3], v)), "COPY_TEMP_CHANGED");
            if (unlinkat(p.dir, p.leaf, 0)) fail("COPY_TEMP_CLEANUP");
        }
    } else fail("INVALID_COPY_COMMAND");
    if (fflush(stdout) || ferror(stdout)) fail("COPY_SHORT_WRITE");
    return 0;
}
