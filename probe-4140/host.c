#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
const char *build = BUILD;
// Stands in for ouro-v2: launchd starts it, and it starts jobs that outlive it.
int main(int c, char **v) {
  char path[1024];
  for (;;) {
    snprintf(path, sizeof path, "%s/start", v[1]);
    FILE *f = fopen(path, "r");
    if (f) {
      char name[64] = "";
      fscanf(f, "%63s", name); fclose(f); unlink(path);
      if (name[0] && fork() == 0) {
        setpgid(0, 0);
        execl("/bin/sh", "sh", v[2], v[1], name, (char *)0);
        _exit(1);
      }
    }
    usleep(200000);
  }
}
