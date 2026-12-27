A Mac agent that is never idle now gets new `ouro-v2` releases. After a release has waited 24 hours for a quiet moment, it installs even with turns running, and the new daemon goes on with them. This applies to updates after this one: an agent already stuck needs `ouro-v2 update` run once.

While a release waits, `ouro-v2 doctor`'s `update` line says which one, since when, and what held it at the last check.
