// Check the guest device, permissions, and delivery to file and directory watches.
#define _GNU_SOURCE
#include <assert.h>
#include <fcntl.h>
#include <poll.h>
#include <string.h>
#include <sys/inotify.h>
#include <unistd.h>

int main(void) {
    const char *path = "/mnt/roka/project/probe";
    int notify = inotify_init1(IN_NONBLOCK);
    int file = inotify_add_watch(notify, path, IN_MODIFY);
    int dir = inotify_add_watch(notify, "/mnt/roka/project", IN_MODIFY | IN_DELETE);
    int device = open("/dev/roka-notify", O_WRONLY);
    assert(file >= 0 && dir >= 0 && device >= 0);
    struct { int fd; char event[6]; } request = {open(path, O_PATH), "m"};
    assert(write(device, &request, 5) == 5);
    request.fd = open("/mnt/roka/project", O_PATH);
    memcpy(request.event, "dprobe", 6);
    assert(write(device, &request, 10) == 10);
    char buf[1024] __attribute__((aligned(__alignof__(struct inotify_event))));
    ssize_t n = read(notify, buf, sizeof(buf));
    unsigned seen = 0;
    for (ssize_t i = 0; i < n;) {
        struct inotify_event *e = (struct inotify_event *)(buf + i);
        if (e->wd == file && e->mask == IN_MODIFY) seen |= 1;
        if (e->wd == dir && e->len && !strcmp(e->name, "probe"))
            seen |= e->mask == IN_MODIFY ? 2 : e->mask == IN_DELETE ? 4 : 0;
        i += sizeof(*e) + e->len;
    }
    assert(seen == 7);
}
