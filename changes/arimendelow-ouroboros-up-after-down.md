`ouro-v2 up` straight after `ouro-v2 down` starts the agent. It used to wait 25 seconds and fail when the old daemon hadn't quite closed.

On Windows, an agent whose daemon crashed starts again after `ouro-v2 down`. It used to fail until someone deleted `state\sense.sock` by hand.
