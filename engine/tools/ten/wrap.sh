#!/bin/bash
# One test's own coverage: which functions it, and every program it started, ran.
case " $* " in *" --list "*) exec "$@";; esac
id=$(printf '%s ' "$(basename "$1")" "${@:2}" | sha1sum | cut -c1-20)
d="$COV/raw/$id"; mkdir -p "$d"
LLVM_PROFILE_FILE="$d/%p-%m.profraw" "$@"; code=$?
{
  printf '#%s %s\n' "$(basename "$1")" "${*:2}"
  ls "$d"/*.profraw >/dev/null 2>&1 && "$PROFDATA" merge -sparse --failure-mode=all "$d"/*.profraw -o "$d/m.profdata" 2>/dev/null &&
    "$PROFDATA" show --covered "$d/m.profdata" 2>/dev/null
} | gzip -1 > "$COV/out/$id.gz"
rm -rf "$d"
exit $code
