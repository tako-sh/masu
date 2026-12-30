#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>

static int matches(const char *path, const char *expected) {
    FILE *file = fopen(path, "r");
    if (!file) {
        perror(path);
        return 0;
    }
    char line[64];
    int ok = fgets(line, sizeof(line), file) && strcmp(line, expected) == 0;
    fclose(file);
    if (!ok)
        fprintf(stderr, "Unexpected limit in %s\n", path);
    return ok;
}

int main(int argc, char **argv) {
    // Only exercise the task's own cgroup after confirming its hard limits.
    if (getpid() != 1 ||
        !matches("/sys/fs/cgroup/memory.max", "16777216\n") ||
        !matches("/sys/fs/cgroup/memory.swap.max", "0\n") ||
        !matches("/sys/fs/cgroup/pids.max", "8\n") ||
        !matches("/sys/fs/cgroup/cpu.max", "50000 100000\n"))
        return 2;
    if (argc == 1) {
        puts("limits-ok");
        return 0;
    }
    if (argc != 2 || strcmp(argv[1], "oom") != 0)
        return 3;

    // A single bounded allocation even if enforcement were to fail.
    const size_t size = 32 * 1024 * 1024;
    volatile unsigned char *pages = mmap(NULL, size, PROT_READ | PROT_WRITE,
                                         MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (pages == MAP_FAILED)
        return 4;
    for (size_t offset = 0; offset < size; offset += 4096)
        pages[offset] = 1;
    return 5; // Only a kernel OOM kill is a successful test.
}
