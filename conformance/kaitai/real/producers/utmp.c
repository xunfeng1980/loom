#include <arpa/inet.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <utmp.h>

static void text(char *destination, size_t size, const char *value) {
  strncpy(destination, value, size);
}

int main(int argc, char **argv) {
  struct utmp entries[3];
  if (argc != 2) {
    fprintf(stderr, "usage: %s OUTPUT\n", argv[0]);
    return 2;
  }
  memset(entries, 0, sizeof(entries));

  entries[0].ut_type = USER_PROCESS;
  entries[0].ut_pid = 4201;
  text(entries[0].ut_line, sizeof(entries[0].ut_line), "pts/0");
  text(entries[0].ut_id, sizeof(entries[0].ut_id), "s0");
  text(entries[0].ut_user, sizeof(entries[0].ut_user), "alice_example");
  text(entries[0].ut_host, sizeof(entries[0].ut_host), "192.0.2.10");
  entries[0].ut_session = 1001;
  entries[0].ut_tv.tv_sec = 1700000000;
  entries[0].ut_tv.tv_usec = 123456;
  entries[0].ut_addr_v6[0] = htonl(0xc000020a);

  entries[1].ut_type = LOGIN_PROCESS;
  entries[1].ut_pid = 4202;
  text(entries[1].ut_line, sizeof(entries[1].ut_line), "pts/1");
  text(entries[1].ut_id, sizeof(entries[1].ut_id), "s1");
  text(entries[1].ut_user, sizeof(entries[1].ut_user), "LOGIN");
  entries[1].ut_session = 1002;
  entries[1].ut_tv.tv_sec = 1700000001;
  entries[1].ut_tv.tv_usec = 234567;

  entries[2].ut_type = DEAD_PROCESS;
  entries[2].ut_pid = 4203;
  text(entries[2].ut_line, sizeof(entries[2].ut_line), "pts/0");
  text(entries[2].ut_id, sizeof(entries[2].ut_id), "s0");
  entries[2].ut_exit.e_termination = 0;
  entries[2].ut_exit.e_exit = 0;
  entries[2].ut_session = 1001;
  entries[2].ut_tv.tv_sec = 1700000002;
  entries[2].ut_tv.tv_usec = 345678;

  if (sizeof(struct utmp) != 384) {
    fprintf(stderr, "unexpected utmp ABI size: %zu\n", sizeof(struct utmp));
    return 1;
  }
  FILE *output = fopen(argv[1], "wb");
  if (!output) {
    perror("fopen");
    return 1;
  }
  if (fclose(output) != 0) {
    perror("fclose");
    return 1;
  }
  if (utmpname(argv[1]) != 0) {
    perror("utmpname");
    return 1;
  }
  setutent();
  for (size_t i = 0; i < 3; i++) {
    if (!pututline(&entries[i])) {
      perror("pututline");
      return 1;
    }
  }
  endutent();
  printf("glibc pututline wrote three fictional records, struct utmp=%zu bytes\n",
      sizeof(struct utmp));
  return 0;
}
