The app-sessions sense no longer burns GitHub calls. Watched sessions are checked every 30 seconds, backing off to 2 minutes while everything is idle and unchanged, and messages are read only for sessions that are busy, renamed or changed (with a forced read every 5 minutes), instead of a Shepherd run every 10 seconds.

Shepherd is now required at 0.21.0 or newer. The sense checks `shepherd version --json` once and says clearly when Shepherd is missing or too old, and the install hint points at the current release.

Restarting the Copilot app through Housesitter now reports why a restart was refused (it reads `message` as well as `error`) and tolerates progress lines around the JSON.

The bundled Desk is updated to 3.2.953, which no longer ships a native SQLite build.

The skill-management skill now ships inside the package and installs from it, with no network fetch.
