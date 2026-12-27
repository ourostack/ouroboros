On a phone call, `rest` with a blank `hang_up` now stays on the line and listens. Before, it dropped the call at once, even while the other person was talking, and some models fill in every field of a tool. To end a call without a word, for example when the last words can't be spoken, an agent passes `hang_up_silently: true`; if it gives last words too, those are tried once first.

A blank optional field now counts as left out in the last built-in tools that still read it as something else: `schedule_task` with `on_event`, `mail_sender`, `report_friction` and `tune_habit`. `schedule_task` also reads 0 in `in_minutes` or `every_minutes` as not given. To drop a habit's cadence, its quiet time or its machine, `tune_habit` now takes `none`.

On Windows, `shell` without a `cwd` now runs in the agent's own folder. Before, it ran in `C:\Windows`.
