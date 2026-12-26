/* A TCP readv must return received bytes rather than wait again per buffer. */
#include <netinet/in.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <sys/uio.h>
#include <unistd.h>

static void check(int ok, const char *operation)
{
    if (!ok) {
        perror(operation);
        exit(1);
    }
}

int main(void)
{
    const int listener = socket(AF_INET, SOCK_STREAM, 0);
    const int client = socket(AF_INET, SOCK_STREAM, 0);
    check(listener >= 0 && client >= 0, "socket");
    struct sockaddr_in address = {
        .sin_family = AF_INET,
        .sin_addr.s_addr = htonl(INADDR_LOOPBACK),
    };
    socklen_t len = sizeof(address);
    check(bind(listener, (void *)&address, len) == 0, "bind");
    check(getsockname(listener, (void *)&address, &len) == 0, "getsockname");
    check(listen(listener, 4) == 0, "listen");
    check(connect(client, (void *)&address, len) == 0, "connect");
    const int peer = accept(listener, NULL, NULL);
    check(peer >= 0, "accept");

    const struct timeval timeout = { .tv_usec = 100000 };
    check(setsockopt(peer, SOL_SOCKET, SO_RCVTIMEO, &timeout, sizeof(timeout)) == 0,
          "setsockopt");
    check(write(client, "abcd", 4) == 4, "write");
    char first[4] = { 0 };
    char second = 'z';
    const struct iovec in[] = {{ first, sizeof(first) }, { &second, 1 }};
    const ssize_t received = readv(peer, in, 2);
    if (received != 4 || first[0] != 'a' || first[1] != 'b' ||
        first[2] != 'c' || first[3] != 'd' || second != 'z') {
        fprintf(stderr, "SOCKET_VECTOR_FAIL readv returned %zd\n", received);
        return 2;
    }
    const struct iovec out[] = {{ "ef", 2 }, { "gh", 2 }};
    check(writev(client, out, 2) == 4, "writev");
    for (size_t offset = 0; offset < sizeof(first);) {
        const ssize_t count = read(peer, first + offset, sizeof(first) - offset);
        check(count > 0, "read vectored write");
        offset += (size_t)count;
    }
    if (first[0] != 'e' || first[1] != 'f' || first[2] != 'g' || first[3] != 'h')
        return 3;
    puts("SOCKET_VECTOR_PASS");
    return 0;
}
