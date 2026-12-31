#include "krustdb.h"

/* Arguments belong to the caller. Returning a borrowed value retains it. */
K choose_second(K left, K right) {
    if (left->t != -KJ || right->t != -KJ) return krr("type");
    return r1(right);
}

#include <fcntl.h>
#include <unistd.h>
#include <sys/socket.h>

static int seen;
static K receive_byte(I fd) {
    unsigned char b;
    if (read(fd,&b,1)==1) seen=b;
    sd0x(fd,0);
    if (fcntl(fd,F_GETFL)<0) seen=-1;
    close(fd);
    return kj(77);
}

K descriptor_fixture(K command) {
    if (command->t != -KI) return krr("type");
    if (command->i == 0) return ki(seen);
    int pair[2];
    if (socketpair(AF_UNIX, SOCK_STREAM,0,pair) < 0) return krr("socketpair");
    K registered=sd1(-pair[0],receive_byte);
    if (!registered) { close(pair[1]); return krr("sd1"); }
    int ok=(fcntl(pair[0],F_GETFL)&O_NONBLOCK) && write(pair[1],"*",1)==1;
    close(pair[1]);
    if (!ok) {sd0(pair[0]); r0(registered); return krr("descriptor");}
    return registered;
}

#include "vfs_fixture.h"
K register_fixture_vfs(K arg) { return ki(vfsRegister(&fixture)); }
