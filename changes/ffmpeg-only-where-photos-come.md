An agent that no app brings photos to no longer downloads ffmpeg, no longer retries every minute and no longer shows red in `ouro-v2 doctor` for it. An agent reached only by mail, phone calls or the terminal is one of these. On Linux, its next start also removes an archive that an earlier try left on the disk.

On a Linux computer whose `tar` can't read `.tar.xz` files by itself, as with many BusyBox builds, ffmpeg for iPhone photos now gets set up as long as XZ Utils is installed (BusyBox's own `xz` can't open FFmpeg's builds). If nothing there can open such a file, the agent says so before downloading anything.

A downloaded program that turns out to be unusable no longer stays on the disk or is tried every minute for good: the agent tries it for an hour, deletes it and waits a day, and the error names the file to delete to try sooner.
