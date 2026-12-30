// Holds up only the creation of <digits>.json (the note of a running command), as a slow disk would.
#define _GNU_SOURCE
#include <ctype.h>
#include <dlfcn.h>
#include <fcntl.h>
#include <stdarg.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
static void hold(const char *p, int flags) {
  if (!p || !(flags & O_CREAT)) return;
  const char *b = strrchr(p, '/'); b = b ? b + 1 : p;
  const char *e = b; while (isdigit((unsigned char)*e)) e++;
  if (e == b || strcmp(e, ".json")) return;
  const char *m = getenv("SLOW_MARK"); if (!m) return;
  int (*real)(const char *, int, ...) = dlsym(RTLD_NEXT, "open64");
  int fd = real(m, O_CREAT | O_WRONLY, 0600); if (fd >= 0) close(fd);
  sleep(5);
}
#define WRAP(name) int name(const char *p, int flags, ...) { \
  va_list a; va_start(a, flags); int mode = va_arg(a, int); va_end(a); hold(p, flags); \
  int (*real)(const char *, int, ...) = dlsym(RTLD_NEXT, #name); return real(p, flags, mode); }
WRAP(open)
WRAP(open64)
