// Linux wait4 records one build's peak RSS and filesystem output. Keep the
// spawning process small so Python's own resident set cannot set the peak.
#include <errno.h>
#include <spawn.h>
#include <stdio.h>
#include <sys/resource.h>
#include <sys/wait.h>
#include <time.h>

extern char **environ;

static double millis(void) {
    struct timespec now;
    clock_gettime(CLOCK_MONOTONIC, &now);
    return now.tv_sec * 1000.0 + now.tv_nsec / 1e6;
}

int main(int argc, char **argv) {
    if (argc < 2) return 2;
    int status;
    struct rusage usage;
    pid_t pid;
    double start = millis();
    int error = posix_spawn(&pid, argv[1], NULL, NULL, argv + 1, environ);
    if (error) {
        errno = error;
        perror(argv[1]);
        return 2;
    }
    while (wait4(pid, &status, 0, &usage) < 0) {
        if (errno == EINTR) continue;
        perror("wait4");
        return 2;
    }
    if (!WIFEXITED(status) || WEXITSTATUS(status)) return 1;
    printf("%.6f %ld %ld\n", millis() - start, usage.ru_maxrss, usage.ru_oublock);
    return 0;
}
