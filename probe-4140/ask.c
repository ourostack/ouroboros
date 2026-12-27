#include <ApplicationServices/ApplicationServices.h>
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <libproc.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>
int main(void) {
  pid_t (*resp)(pid_t) = dlsym(RTLD_DEFAULT, "responsibility_get_pid_responsible_for_pid");
  pid_t r = resp ? resp(getpid()) : -2;
  char p[4096] = "";
  int n = proc_pidpath(r, p, sizeof p);
  printf("responsible pid %d path %s\n", r, n > 0 ? p : strerror(errno));
  AEAddressDesc t; const char *id = "com.apple.finder";
  AECreateDesc(typeApplicationBundleID, id, strlen(id), &t);
  printf("automation %d\n", (int)AEDeterminePermissionToAutomateTarget(&t, typeWildCard, typeWildCard, false));
  printf("accessibility %d\n", AXIsProcessTrusted());
  printf("screen %d\n", CGPreflightScreenCaptureAccess());
  snprintf(p, sizeof p, "%s/Library/Application Support/com.apple.TCC/TCC.db", getenv("HOME"));
  int f = open(p, O_RDONLY);
  printf("full-disk %s\n", f >= 0 ? "1" : strerror(errno));
}
