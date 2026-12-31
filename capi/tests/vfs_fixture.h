#include "krustdb-vfs.h"
#include <errno.h>
#include <fcntl.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static krustdb_vfs fixture;
struct fixture_file { krustdb_vfs methods; int fd; };
static const char *fixture_prefix(void) { return "fixture://"; }
static int fixture_stat(const char *p, struct stat *s) {
    memset(s,0,sizeof(*s));
    if (!strcmp(p,"fixture://root")) { s->st_mode=S_IFDIR; return 0; }
    if (!strcmp(p,"fixture://root/x")) { s->st_mode=S_IFREG; s->st_size=4; return 0; }
    errno=ENOENT; return -1;
}
static int fixture_open(const char *p,int flags,int mode) {
    struct stat s;
    if (fixture_stat(p,&s)<0) return -1;
    if (flags != O_RDONLY) {errno=EROFS; return -1;}
    struct fixture_file *file=calloc(1,sizeof(*file));
    if (!file) return -1;
    file->methods=fixture;
    file->fd=open("/dev/null",O_RDONLY);
    if (file->fd<0 || vfsAssociate(file->fd,&file->methods)<0) {
        if (file->fd>=0) close(file->fd);
        free(file); return -1;
    }
    return file->fd;
}
static int fixture_fstat_calls;
static int fixture_fstat(krustdb_vfs *o,struct stat *s) {
    ++fixture_fstat_calls;
    return fixture_stat("fixture://root/x",s);
}
static ssize_t fixture_pread(krustdb_vfs *o,unsigned char *dst,size_t len,int64_t off) {
    static const unsigned char data[]={0,42,128,255};
    if (off<0) {errno=EINVAL;return -1;}
    if (off>=4) return 0;
    if (len>4-off) len=4-off;
    if (len>2) len=2;
    memcpy(dst,data+off,len);return len;
}
static int fixture_close(krustdb_vfs *o) {
    struct fixture_file *file=(struct fixture_file *)o;
    int fd=file->fd;
    vfsDisassociate(fd);free(file);
    return close(fd);
}
static K fixture_list(const char *p) {
    if(strcmp(p,"fixture://root")){errno=ENOENT; return 0;}
    K names=ktn(KS,1);kS(names)[0]=ss("x");return names;
}
static krustdb_vfs fixture={
    .prefix=fixture_prefix, .open=fixture_open, .stat=fixture_stat,
    .fstat=fixture_fstat, .pread=fixture_pread, .close=fixture_close, .list=fixture_list
};
