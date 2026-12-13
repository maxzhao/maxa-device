// SPDX-License-Identifier: Apache-2.0
// Link-time guards for the pinned Android rg. Rust std 1.92 uses open,
// opendir, readdir and closedir on this target. Re-audit on upgrades.
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

#define BASE "/storage/emulated/0"
static int scoped, single = -1;
static const char *filename;
enum location { SHARED, ANDROID, OTHER };
static enum location scope;
// The host pins rg to one traversal thread. Identify the live Android directory
// stream, not every directory with a child called data or obb.
static DIR *android_dir;

static void deny(const char *why) {
    fprintf(stderr, "PHONE_SEARCH_DENIED: %s\n", why);
    _exit(2);
}

static int restricted(const char *name) {
    return !strcasecmp(name, "data") || !strcasecmp(name, "obb");
}

static enum location descend(enum location from, const char *name) {
    if (!*name || !strcmp(name, "..")) deny("invalid path segment");
    if (!strcmp(name, ".")) return from;
    if (from == ANDROID && restricted(name))
        deny("Android/data and Android/obb are restricted");
    return from == SHARED && !strcasecmp(name, "Android") ? ANDROID : OTHER;
}

// Keep a directory descriptor for each step until its child is open. Never
// follow links, including in ignore files or after a directory rename race.
static int walk(int dir, const char *path, enum location *where, int want_dir) {
    char buf[PATH_MAX];
    if (strlcpy(buf, path, sizeof(buf)) >= sizeof(buf)) deny("path too long");
    char *rest = buf, *part;
    while ((part = strsep(&rest, "/"))) {
        *where = descend(*where, part);
        int flags = rest ? O_PATH | O_DIRECTORY : O_RDONLY | O_NONBLOCK;
        if (want_dir) flags |= O_DIRECTORY;
        // For a single file rg also looks up its basename in the parent.
        if (!scoped && !rest && fchdir(dir)) deny("cannot pin parent directory");
        int next = openat(dir, part, flags | O_CLOEXEC | O_NOFOLLOW);
        int error = errno;
        if (dir != AT_FDCWD) close(dir);
        if (next < 0) {
            if (error == ELOOP) deny("symbolic link");
            errno = error;
            return -1;
        }
        dir = next;
    }
    return dir;
}

static mode_t kind(int fd) {
    struct stat st;
    if (fstat(fd, &st)) deny("cannot identify opened object");
    return st.st_mode;
}

int __real_main(int, char **);
int __wrap_main(int argc, char **argv) {
    if (argc == 2 && !strcmp(argv[1], "--version")) return __real_main(argc, argv);
    const char *root = argv[argc - 1];
    size_t n = strlen(BASE);
    if (argc < 4 || strcmp(argv[argc - 2], "--") || strncmp(root, BASE, n) ||
        (root[n] && root[n] != '/')) deny("expected a shared-storage root");
    int storage = openat(AT_FDCWD, "/storage", O_PATH | O_NOFOLLOW | O_DIRECTORY);
    enum location system = OTHER;
    int base = storage < 0 ? -1 : walk(storage, "emulated/0", &system, 1);
    if (base < 0) deny("inaccessible shared storage");
    scope = SHARED;
    int fd = root[n] ? walk(base, root + n + 1, &scope, 0) : base;
    if (fd < 0) deny("inaccessible or linked root");
    mode_t mode = kind(fd);
    if (S_ISDIR(mode)) {
        if (fchdir(fd)) deny("cannot enter search root");
        close(fd);
        argv[argc - 1] = ".";
    } else if (S_ISREG(mode)) {
        // rg performs metadata lookups relative to cwd, but must only read
        // the pinned descriptor. In particular, a file named '-' isn't stdin.
        filename = strrchr(root, '/') + 1;
        single = fd;
        argv[argc - 1] = !strcmp(filename, "-") ? "./-" : (char *)filename;
    } else deny("non-regular root");
    scoped = 1;
    return __real_main(argc, argv);
}

int __wrap_open(const char *path, int flags, ...) {
    if (!scoped) return openat(AT_FDCWD, path, flags, 0600);
    if ((flags & (O_CREAT | O_TRUNC | O_ACCMODE)) || *path == '/') {
        errno = EACCES;
        return -1;
    }
    if (single >= 0) {
        if (!strncmp(path, "./", 2)) path += 2;
        if (!strcmp(path, filename)) return dup(single);
        errno = ENOENT;
        return -1;
    }
    enum location here = scope;
    int fd = walk(AT_FDCWD, path, &here, 0);
    if (fd >= 0 && !S_ISREG(kind(fd))) deny("non-regular file");
    return fd;
}

DIR *__wrap_opendir(const char *path) {
    if (!scoped || single >= 0 || *path == '/') deny("directory outside root");
    enum location here = scope;
    int fd = walk(AT_FDCWD, path, &here, 1);
    if (fd < 0) return NULL;
    DIR *dir = fdopendir(fd);
    if (!dir) close(fd);
    else if (here == ANDROID) android_dir = dir;
    return dir;
}

int __real_closedir(DIR *);
int __wrap_closedir(DIR *dir) {
    if (dir == android_dir) android_dir = NULL;
    return __real_closedir(dir);
}

struct dirent *__real_readdir(DIR *);
struct dirent *__wrap_readdir(DIR *dir) {
    for (;;) {
        struct dirent *e = __real_readdir(dir);
        if (!e) return NULL;
        // WalkDir may open children before rg applies its glob filters. Hide
        // forbidden entries here; explicit opens still go through walk().
        if (dir == android_dir && restricted(e->d_name)) continue;
        if (e->d_type == DT_UNKNOWN) {
            struct stat st;
            if (fstatat(dirfd(dir), e->d_name, &st, AT_SYMLINK_NOFOLLOW)) deny("unreadable entry");
            if (!S_ISREG(st.st_mode) && !S_ISDIR(st.st_mode)) continue;
        } else if (e->d_type != DT_REG && e->d_type != DT_DIR) continue;
        for (const unsigned char *p = (const unsigned char *)e->d_name; *p; ++p)
            if (*p < 32 || *p == 127) deny("control character in filename");
        return e;
    }
}
