// Darwin's ancillary message macros are not imported by Swift.
#pragma once
#include <errno.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/uio.h>

static inline int roka_pass_socket(int control, int guest) {
    union {
        struct cmsghdr align;
        unsigned char bytes[CMSG_SPACE(sizeof(int))];
    } buffer = {0};
    unsigned char ready = 1;
    struct iovec io = { .iov_base = &ready, .iov_len = 1 };
    struct msghdr msg = {
        .msg_iov = &io, .msg_iovlen = 1,
        .msg_control = buffer.bytes, .msg_controllen = sizeof(buffer.bytes),
    };
    struct cmsghdr *header = CMSG_FIRSTHDR(&msg);
    header->cmsg_len = CMSG_LEN(sizeof(int));
    header->cmsg_level = SOL_SOCKET;
    header->cmsg_type = SCM_RIGHTS;
    memcpy(CMSG_DATA(header), &guest, sizeof(guest));
    ssize_t sent;
    do {
        sent = sendmsg(control, &msg, 0);
    } while (sent < 0 && errno == EINTR);
    return sent == 1;
}
