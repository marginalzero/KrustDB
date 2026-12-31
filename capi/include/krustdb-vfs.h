#ifndef KRUSTDB_VFS_H
#define KRUSTDB_VFS_H
#include "krustdb.h"
#ifndef _WIN32
#include <sys/stat.h>
#include <sys/types.h>
#ifdef __cplusplus
extern "C" {
#endif
/* Tables and callbacks must remain live while registered or associated.
   open() returns an operating-system fd, or a token associated with a
   backend object via vfsAssociate. The object starts with this layout.
   Its close callback must disassociate the token before releasing it.
   list returns one owned symbol vector. Failures use POSIX errno. */
typedef struct krustdb_vfs krustdb_vfs;
struct krustdb_vfs {
    const char *(*prefix)(void);
    int (*open)(const char *, int, int);
    int (*stat)(const char *, struct stat *);
    int (*fstat)(krustdb_vfs *, struct stat *);
    int (*lstat)(const char *, struct stat *);
    ssize_t (*read)(krustdb_vfs *, unsigned char *, size_t);
    ssize_t (*write)(krustdb_vfs *, const unsigned char *, size_t);
    int64_t (*seek)(krustdb_vfs *, int64_t, int);
    ssize_t (*pread)(krustdb_vfs *, unsigned char *, size_t, int64_t);
    int (*close)(krustdb_vfs *);
    K (*list)(const char *);
    int64_t (*block_size)(int);
};
/*
 * Registration copies the prefix. Invalid or duplicate prefixes return -1.
 * A new prefix returns 0 even if all 256 slots are taken and it was skipped.
 * Lookup uses the first matching prefix. Check vfsS(path) against the table
 * before relying on a route.
 */
int vfsRegister(krustdb_vfs *);
krustdb_vfs *vfsS(const char *);
krustdb_vfs *vfsd(int);
int vfsAssociate(int, krustdb_vfs *);
int vfsDisassociate(int);
#ifdef __cplusplus
}
#endif
#endif
#endif
