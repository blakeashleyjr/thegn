#include <errno.h>
#include <stdio.h>
#include <unistd.h>

int main(int argc, char **argv) {
    if (argc != 3) {
        fprintf(stderr, "usage: rename-excl SOURCE DESTINATION\n");
        return 2;
    }

    if (renamex_np(argv[1], argv[2], RENAME_EXCL) == -1) {
        int error = errno;
        perror("rename-excl");
        return error == EEXIST ? 1 : 2;
    }
    return 0;
}
