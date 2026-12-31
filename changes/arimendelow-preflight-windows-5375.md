The release preflight runs on Windows. It passed Git its arguments through a shell, and Windows' shell left the quotes in, so every run stopped at `git merge-base 'origin/main' HEAD`.
