You can add, change or remove a tool server in `agent.json` and use the new settings on the next turn or independent delegation without restarting Ouro. Running calls finish on their original server. A replacement never receives a call that was waiting for approval on the old server. If a server cannot start, `sense_status` and `ouro-v2 doctor` say why and the other servers keep working.

Queued calls keep their original destination even when removing a server reveals another tool with the same exposed name, or when Ouro's own call is waiting for server discovery.

Trust refusals describe the original server's requirements, not those of a replacement that arrived while the turn was thinking.

A child request that waited with an approval cannot inherit a replacement server. Once the agent requests a fresh child, it can use the new server without another turn or restart.

Manually replacing a Friends version, including a rollback, requires pending calls to be approved again. Automatic updates keep approvals while Ouro runs; restarting after an update requires approvals from before it to be asked again.
