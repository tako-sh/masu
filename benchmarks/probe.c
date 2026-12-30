// Host and container share CLOCK_MONOTONIC. Record entry to main before any I/O.
#include <arpa/inet.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

static void stop(int sig) { _exit(0); }

// Answer one local readiness request with the nonce for this particular run.
static int serve(const char *nonce) {
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    struct sockaddr_in addr = {.sin_family = AF_INET, .sin_port = htons(8080)};
    if (fd < 0 || bind(fd, (void *)&addr, sizeof(addr)) || listen(fd, 4)) return 1;
    alarm(20);
    int client = accept(fd, NULL, NULL);
    char request[4096];
    if (client < 0 || read(client, request, sizeof(request)) <= 0) return 1;
    if (dprintf(client, "HTTP/1.0 200 OK\r\nContent-Length: %zu\r\n\r\n%s",
                strlen(nonce), nonce) < 0) return 1;
    close(client);
    return 0;
}

int main(int argc, char **argv) {
    struct timespec t;
    if (clock_gettime(CLOCK_MONOTONIC, &t)) return 1;
    if (argc == 2) {
        if (strcmp(argv[1], "hold") != 0) return serve(argv[1]);
        signal(SIGTERM, stop);
        for (;;) pause();
    }
    printf("%ld%09ld\n", t.tv_sec, t.tv_nsec);
    return 0;
}
