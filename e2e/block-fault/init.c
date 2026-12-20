#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/mount.h>
#include <time.h>
#include <unistd.h>

static char buf[4096] __attribute__((aligned(4096)));
static long ms(void) {
  struct timespec t;
  clock_gettime(CLOCK_MONOTONIC, &t);
  return t.tv_sec * 1000 + t.tv_nsec / 1000000;
}

int main(void) {
  mount("devtmpfs", "/dev", "devtmpfs", 0, NULL);
  int disks[2];
  for (int i = 0; i < 2; i++) {
    do {
      disks[i] = open(i ? "/dev/vdb" : "/dev/vda", O_DIRECT | O_RDWR);
      if (disks[i] < 0)
        usleep(10000);
    } while (disks[i] < 0);
  }
  setbuf(stdout, NULL);
  puts("PROBE READY");
  char line[64], op;
  int disk, sector, value;
  while (fgets(line, sizeof(line), stdin)) {
    if (sscanf(line, "%c %d %d %d", &op, &disk, &sector, &value) != 4 ||
        disk < 0 || disk > 1)
      continue;
    memset(buf, value, sizeof(buf));
    int fd = disks[disk];
    long start = ms();
    int ret = op == 'r'   ? pread(fd, buf, sizeof(buf), sector * 4096)
              : op == 'w' ? pwrite(fd, buf, sizeof(buf), sector * 4096)
                          : fsync(fd);
    int err = ret < 0 ? errno : 0;
    if (op == 'r' && ret == sizeof(buf) &&
        memcmp(buf, buf + 1, sizeof(buf) - 1) != 0)
      err = EILSEQ;
    printf("RESULT %d %d %ld %d\n", ret, err, ms() - start,
           (unsigned char)buf[0]);
  }
  for (;;)
    pause();
}
