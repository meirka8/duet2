// SPDX-License-Identifier: MIT
// A folder shown again by a libfuse driver that takes no rename flags and
// numbers its files as told: see scripts/data-safety-fuse.sh.
//
//   odd_numbers <mode> <folder> -f <mountpoint>
//
// file      one number per file, as it should be
// name      libfuse's own: one per name, so two for a file with two links
// zero      0 for every file
// some      0 for every file but Duet's scratch files
// one       7 for every file
// changing  another at every look
// later     as "file", until Duet has looked at its scratch files; then as
//           "changing"
//
// What is written to a file with "lost-<errno>" in its name fails, and the
// driver says so only later, to whoever has that same file open (as sshfs does):
//
// late        when it is closed or flushed
// late-close  only when it is closed: a flush says that all is well
// late-range  as "late-close", also for what the driver was asked to copy itself
// late-fsync  only when it is flushed: closing it says that all is well
// late-once   as "late", but only to the first who asks
#define FUSE_USE_VERSION 31
#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <fuse.h>
#include <stdatomic.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

#define SCRATCH "-duet-link-numbers"

static const char *mode;
static int root;
// By open file: the error to tell its owner about.
static atomic_int lost[1024];
static atomic_ullong looks = 1ull << 40;
static atomic_bool scratch_seen;

static const char *rel(const char *p) { return p[1] ? p + 1 : "."; }
static int ret(int r) { return r < 0 ? -errno : 0; }
static int is(const char *m) { return !strcmp(mode, m); }

static int is_scratch(const char *p) {
    size_t n = strlen(p), s = strlen(SCRATCH);
    return n > s && !strcmp(p + n - s, SCRATCH);
}

static void number(const char *p, struct stat *st) {
    if (S_ISDIR(st->st_mode) && !is("zero")) return;
    if (is("zero") || (is("some") && !is_scratch(p))) st->st_ino = 0;
    if (is("one")) st->st_ino = 7;
    if (is("changing") || (is("later") && atomic_load(&scratch_seen)))
        st->st_ino = atomic_fetch_add(&looks, 1);
}

static int o_getattr(const char *p, struct stat *st, struct fuse_file_info *fi) {
    int r = fi ? fstat(fi->fh, st) : fstatat(root, rel(p), st, AT_SYMLINK_NOFOLLOW);
    if (r < 0) return -errno;
    number(p, st);
    return 0;
}
static int o_readdir(const char *p, void *buf, fuse_fill_dir_t fill, off_t off,
                     struct fuse_file_info *fi, enum fuse_readdir_flags flags) {
    (void)off, (void)fi, (void)flags;
    int fd = openat(root, rel(p), O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    DIR *dir = fd < 0 ? NULL : fdopendir(fd);
    if (!dir) return -errno;
    for (struct dirent *e; (e = readdir(dir));) fill(buf, e->d_name, NULL, 0, 0);
    closedir(dir);
    return 0;
}
static int is_late(void) { return !strncmp(mode, "late-", 5) || is("late"); }

// Whether a write to `p` fails, which its owner is told later.
static int loses(const char *p, struct fuse_file_info *fi) {
    const char *why = strstr(p, "lost-");
    if (!is_late() || !why) return 0;
    if (fi->fh >= sizeof lost / sizeof *lost) return 0;
    atomic_store(&lost[fi->fh], !strncmp(why + 5, "ENOSPC", 6)   ? ENOSPC
                                : !strncmp(why + 5, "EDQUOT", 6) ? EDQUOT
                                : !strncmp(why + 5, "EINTR", 5)  ? EINTR
                                                                 : EIO);
    return 1;
}
static int told(struct fuse_file_info *fi) {
    if (fi->fh >= sizeof lost / sizeof *lost) return 0;
    return is("late-once") ? -atomic_exchange(&lost[fi->fh], 0) : -atomic_load(&lost[fi->fh]);
}
static int o_flush(const char *p, struct fuse_file_info *fi) { // At each close.
    (void)p;
    return is("late-fsync") ? 0 : told(fi);
}
static ssize_t o_copy_range(const char *from, struct fuse_file_info *in, off_t in_at,
                            const char *to, struct fuse_file_info *out, off_t out_at, size_t n,
                            int flags) {
    (void)from, (void)flags;
    if (loses(to, out)) {
        struct stat st;
        if (fstat(in->fh, &st) < 0) return -errno;
        off_t left = st.st_size > in_at ? st.st_size - in_at : 0;
        return left < (off_t)n ? left : (ssize_t)n;
    }
    ssize_t r = copy_file_range(in->fh, &in_at, out->fh, &out_at, n, 0);
    return r < 0 ? -errno : r;
}
static int opened(int fd, struct fuse_file_info *fi) {
    if (fd < 0) return -errno;
    if (fd < (int)(sizeof lost / sizeof *lost)) atomic_store(&lost[fd], 0);
    fi->fh = fd;
    return 0;
}
static int o_open(const char *p, struct fuse_file_info *fi) {
    return opened(openat(root, rel(p), (fi->flags & ~O_APPEND) | O_NOFOLLOW), fi);
}
static int o_create(const char *p, mode_t m, struct fuse_file_info *fi) {
    return opened(openat(root, rel(p), fi->flags | O_CREAT | O_NOFOLLOW, m), fi);
}
static int o_release(const char *p, struct fuse_file_info *fi) {
    (void)p;
    close(fi->fh);
    return 0;
}
static int o_read(const char *p, char *b, size_t n, off_t at, struct fuse_file_info *fi) {
    (void)p;
    ssize_t r = pread(fi->fh, b, n, at);
    return r < 0 ? -errno : (int)r;
}
static int o_write(const char *p, const char *b, size_t n, off_t at, struct fuse_file_info *fi) {
    if (loses(p, fi)) return (int)n;
    ssize_t r = pwrite(fi->fh, b, n, at);
    return r < 0 ? -errno : (int)r;
}
static int o_fsync(const char *p, int data, struct fuse_file_info *fi) {
    (void)p, (void)data;
    int r = is("late") || is("late-fsync") || is("late-once") ? told(fi) : 0;
    if (r) return r;
    return ret(fsync(fi->fh));
}
static int o_truncate(const char *p, off_t n, struct fuse_file_info *fi) {
    if (fi) return ret(ftruncate(fi->fh, n));
    int fd = openat(root, rel(p), O_WRONLY | O_NOFOLLOW | O_CLOEXEC);
    if (fd < 0) return -errno;
    int r = ret(ftruncate(fd, n));
    close(fd);
    return r;
}
static int o_mkdir(const char *p, mode_t m) { return ret(mkdirat(root, rel(p), m)); }
static int o_rmdir(const char *p) { return ret(unlinkat(root, rel(p), AT_REMOVEDIR)); }
static int o_unlink(const char *p) {
    int r = ret(unlinkat(root, rel(p), 0));
    if (is_scratch(p)) atomic_store(&scratch_seen, 1);
    return r;
}
static int o_rename(const char *from, const char *to, unsigned flags) {
    return flags ? -EINVAL : ret(renameat(root, rel(from), root, rel(to)));
}
static int o_link(const char *from, const char *to) {
    return ret(linkat(root, rel(from), root, rel(to), 0));
}
static int o_symlink(const char *text, const char *p) { return ret(symlinkat(text, root, rel(p))); }
static int o_readlink(const char *p, char *b, size_t n) {
    ssize_t r = readlinkat(root, rel(p), b, n - 1);
    if (r < 0) return -errno;
    b[r] = 0;
    return 0;
}
static int o_chmod(const char *p, mode_t m, struct fuse_file_info *fi) {
    return ret(fi ? fchmod(fi->fh, m) : fchmodat(root, rel(p), m, 0));
}
static int o_chown(const char *p, uid_t u, gid_t g, struct fuse_file_info *fi) {
    (void)fi;
    return ret(fchownat(root, rel(p), u, g, AT_SYMLINK_NOFOLLOW));
}
static int o_utimens(const char *p, const struct timespec t[2], struct fuse_file_info *fi) {
    (void)fi;
    return ret(utimensat(root, rel(p), t, AT_SYMLINK_NOFOLLOW));
}
static int o_statfs(const char *p, struct statvfs *st) {
    (void)p;
    return ret(fstatvfs(root, st));
}
static void *o_init(struct fuse_conn_info *conn, struct fuse_config *cfg) {
    (void)conn;
    cfg->use_ino = !is("name");
    return NULL;
}

static struct fuse_operations ops = {
    .init = o_init,         .getattr = o_getattr,   .readdir = o_readdir, .open = o_open,
    .create = o_create,     .release = o_release,   .read = o_read,       .write = o_write,
    .fsync = o_fsync,       .truncate = o_truncate, .mkdir = o_mkdir,     .rmdir = o_rmdir,
    .unlink = o_unlink,     .rename = o_rename,     .link = o_link,       .symlink = o_symlink,
    .readlink = o_readlink, .chmod = o_chmod,       .chown = o_chown,     .utimens = o_utimens,
    .statfs = o_statfs,     .flush = o_flush,
};

int main(int argc, char **argv) {
    if (argc < 5 || (root = open(argv[2], O_PATH | O_DIRECTORY | O_CLOEXEC)) < 0) {
        fprintf(stderr, "usage: odd_numbers <mode> <folder> -f <mountpoint>\n");
        return 2;
    }
    mode = argv[1];
    if (is("late-range")) ops.copy_file_range = o_copy_range;
    umask(0);
    argv[2] = argv[0];
    return fuse_main(argc - 2, argv + 2, &ops, NULL);
}
