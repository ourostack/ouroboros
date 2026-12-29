// Probe for #4802. macOS makes a pipe first and marks it close-on-exec afterwards. This holds
// each pipe in that gap for WIDEN_US microseconds, so what a busy Mac does rarely happens often.
#include <stdarg.h>
#include <stdlib.h>
#include <sys/filio.h>
#include <sys/ioctl.h>
#include <sys/stat.h>
#include <unistd.h>
static int slow_ioctl(int fd, unsigned long what, ...) {
  va_list more; va_start(more, what); void *arg = va_arg(more, void *); va_end(more);
  struct stat st;
  if (what == FIOCLEX && fstat(fd, &st) == 0 && S_ISFIFO(st.st_mode)) {
    const char *us = getenv("WIDEN_US");
    usleep(us ? (useconds_t)atoi(us) : 1000);
  }
  return ioctl(fd, what, arg);
}
__attribute__((used, section("__DATA,__interpose"))) static struct { void *now, *was; } swap =
    {(void *)slow_ioctl, (void *)ioctl};
// macOS kills its own commands (sleep, ps, sysctl) when they are given this library.
__attribute__((constructor)) static void only_here(void) { unsetenv("DYLD_INSERT_LIBRARIES"); }
