#!/usr/bin/env bash
# Installs ffmpeg on a GitHub Ubuntu machine without letting a slow package mirror use up the job.
# apt drops a mirror that goes silent, but waits as long as it takes for one that only trickles:
# 6 and 13 minutes were seen on 2026-12-28, where 11 to 24 seconds is usual (ouroboros#4359).
set -euo pipefail

# 90 s: an agent 2026-12-28, #4359, about four times the slowest usual install; measured on 13 runs.
download_seconds=90

for attempt in 1 2 3; do
  # Only the download is cut short: stopping dpkg partway would leave packages half installed.
  if sudo timeout --kill-after=5 "$download_seconds" sh -c \
    'apt-get update -qq && apt-get install -y -qq --download-only --no-install-recommends ffmpeg'; then
    exec sudo apt-get install -y -qq --no-download --no-install-recommends ffmpeg
  fi
  echo "::warning::Download $attempt of ffmpeg failed or took over $download_seconds seconds."
  # The runner lists Azure's mirror first, and Ubuntu's own after it.
  if [ -f /etc/apt/apt-mirrors.txt ]; then
    sudo sed -i '/azure/d' /etc/apt/apt-mirrors.txt
  fi
done

echo "::error::Couldn't download ffmpeg in 3 tries. Ubuntu's package mirrors may be down; run this job again."
exit 1
