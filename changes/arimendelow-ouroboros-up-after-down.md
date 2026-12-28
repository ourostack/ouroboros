`ouro-v2 up` straight after `ouro-v2 down` starts the agent. It used to wait and then fail when the old daemon hadn't quite closed.

On Windows, an agent whose daemon crashed starts again after `ouro-v2 down`. It used to fail until someone deleted `state\sense.sock` by hand. If `down` can't remove that file, it says so and keeps the record `up` needs.
