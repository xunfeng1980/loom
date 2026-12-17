#include <arpa/inet.h>
#include <errno.h>
#include <netinet/in.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>

static void fail(const char *message) {
  perror(message);
  exit(1);
}

static void bind_at(int fd, const char *address, uint16_t port) {
  struct sockaddr_in at = {0};
  at.sin_family = AF_INET;
  at.sin_port = htons(port);
  if (inet_pton(AF_INET, address, &at.sin_addr) != 1) fail("inet_pton");
  if (bind(fd, (struct sockaddr *)&at, sizeof(at)) != 0) fail("bind");
}

int main(int argc, char **argv) {
  static const unsigned char payload[] = "Loom isolated UDP producer\n";
  unsigned char packet[65535];
  if (argc != 3) {
    fprintf(stderr, "usage: %s TEST-NET-ADDRESS OUTPUT\n", argv[0]);
    return 2;
  }

  int receiver = socket(AF_INET, SOCK_DGRAM, 0);
  int sender = socket(AF_INET, SOCK_DGRAM, 0);
  int raw = socket(AF_INET, SOCK_RAW, IPPROTO_UDP);
  if (receiver < 0 || sender < 0 || raw < 0) fail("socket");
  bind_at(receiver, argv[1], 42424);
  bind_at(sender, argv[1], 42423);

  struct sockaddr_in destination = {0};
  destination.sin_family = AF_INET;
  destination.sin_port = htons(42424);
  if (inet_pton(AF_INET, argv[1], &destination.sin_addr) != 1) fail("inet_pton");
  if (sendto(sender, payload, sizeof(payload) - 1, 0,
      (struct sockaddr *)&destination, sizeof(destination)) != sizeof(payload) - 1)
    fail("sendto");

  ssize_t size = recv(raw, packet, sizeof(packet), 0);
  if (size < 28) fail("recv");
  size_t ip_header = (packet[0] & 0x0f) * 4;
  if ((packet[0] >> 4) != 4 || ip_header < 20 || packet[9] != IPPROTO_UDP)
    fail("not an IPv4 UDP packet");
  size_t udp_size = size - ip_header;
  uint16_t encoded_size = ((uint16_t)packet[ip_header + 4] << 8) | packet[ip_header + 5];
  if (udp_size != encoded_size || udp_size != sizeof(payload) - 1 + 8)
    fail("inconsistent UDP length");

  FILE *output = fopen(argv[2], "wb");
  if (!output) fail("fopen");
  if (fwrite(packet + ip_header, 1, udp_size, output) != udp_size) fail("fwrite");
  if (fclose(output) != 0) fail("fclose");
  printf("Linux socket capture: 192.0.2.2:42423 -> 192.0.2.2:42424, %zu UDP bytes\n", udp_size);
  close(raw);
  close(sender);
  close(receiver);
  return 0;
}
