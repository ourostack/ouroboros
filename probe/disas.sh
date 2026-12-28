#!/bin/bash
cat > /tmp/h.c <<'C'
#include <dlfcn.h>
#include <stdio.h>
int main(){void*h=dlopen("/System/Library/PrivateFrameworks/IMDaemonCore.framework/IMDaemonCore",2);printf("%p %s\n",h,h?"":dlerror());return 0;}
C
clang /tmp/h.c -o /tmp/h
cat > /tmp/cmds <<'L'
b puts
b exit
run
image lookup -r -n "IMDFileTransferCenter.*(potlight|etadata|ttribut|ropert|uarantine)"
disassemble -n _MDItemSetPrivateAttributes
disassemble -n _MDItemsWritePrivateXattrUpdatesWithKeysAndValuesAndFlags
L
lldb -b -s /tmp/cmds /tmp/h 2>&1 | head -500
