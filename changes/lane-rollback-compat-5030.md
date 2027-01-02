Rollbacks and update recovery check the selected engine against the databases this installation has opened, including agents outside the usual bundle folder. An incompatible or unverified replacement leaves the installed build, previous build and saved work in place and explains which schema a fixed release must support. Compatible rollback, undo and automatic-update holds are retained. The same guard applies when leaving a release marked bad; publication/upgrade verification remains tracked in #5030 before any release raises the database schema.

Concurrent agent starts queue for compatibility checks within the existing database-opening wait budget rather than failing on brief contention. Completed checks explicitly release their lock even when a child inherited a duplicate handle.

Every release from before this check can still be gone back to.

An update or a step back that meets an agent just opening its database waits up to 15 seconds for it, and if it still can't go on, it says to run the same command again. On Windows, an update still goes through while an agent runs the build from before the last one.
