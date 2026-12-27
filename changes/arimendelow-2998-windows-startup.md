On Windows, `engine/tools/Register-OuroStartup.ps1` sets a v2 daemon to start at boot, with nobody signed in, under a standard local account. The [guide](../engine/README.md#start-a-windows-copy-before-anyone-signs-in) says how to make the account, check the copy and stop it. The shell still needs a working sandbox at the default trust.

A Windows daemon starts again after a power loss when another process has since been given its process ID, and after `ouro-v2 down` has cleared up a crash. Both used to leave a socket file that every later `up` refused.
