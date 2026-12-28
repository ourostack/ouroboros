// Times the three Spotlight calls imagent makes on a transferred file.
#include <CoreServices/CoreServices.h>
#include <stdio.h>
#include <mach/mach_time.h>
#include <time.h>
extern Boolean MDItemSetAttribute(MDItemRef, CFStringRef, CFTypeRef);
extern Boolean _MDItemSetPrivateAttributes(MDItemRef, CFArrayRef, CFArrayRef) __attribute__((weak_import));
static double now(void){ return clock_gettime_nsec_np(CLOCK_UPTIME_RAW)/1e9; }
int main(int c, char **v){
  CFStringRef p = CFStringCreateWithCString(0, v[1], kCFStringEncodingUTF8);
  double t=now(); MDItemRef it = MDItemCreate(0,p); printf("create=%s %.3fs", it?"ok":"NULL", now()-t); fflush(stdout);
  if(!it){puts("");return 0;}
  const void *w[]={CFSTR("someone@example.com")}; CFArrayRef wa=CFArrayCreate(0,w,1,&kCFTypeArrayCallBacks);
  t=now(); Boolean a=MDItemSetAttribute(it,kMDItemWhereFroms,wa); printf(" | wherefroms=%d %.3fs",a,now()-t); fflush(stdout);
  CFDateRef d=CFDateCreate(0,CFAbsoluteTimeGetCurrent());
  t=now(); a=MDItemSetAttribute(it,kMDItemDownloadedDate,d); printf(" | downloaded=%d %.3fs",a,now()-t); fflush(stdout);
  const void *k[]={CFSTR("kMDItemOriginApplicationIdentifier"),CFSTR("kMDItemOriginSenderHandle"),CFSTR("kMDItemTransportService")};
  const void *x[]={CFSTR("com.apple.MobileSMS"),CFSTR("someone@example.com"),CFSTR("iMessage")};
  t=now(); a=_MDItemSetPrivateAttributes(it,CFArrayCreate(0,k,3,&kCFTypeArrayCallBacks),CFArrayCreate(0,x,3,&kCFTypeArrayCallBacks));
  printf(" | private=%d %.3fs\n",a,now()-t); return 0; }
