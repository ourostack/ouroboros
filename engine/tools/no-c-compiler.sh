#!/bin/sh
# Stands in for the C and C++ compilers and the archiver when Linux checks code for a Mac or Windows, which rust-v2.yml does. Checking never links,
# so the C libraries that crates build only have to exist: this writes each one empty.
while [ $# -gt 0 ]; do
  case "$1" in
    -o) : > "$2"; shift ;;
    -out:*) : > "${1#-out:}" ;;
    -Fo*) : > "${1#-Fo}" ;;
    *.a) : > "$1" ;;
  esac
  shift
done
