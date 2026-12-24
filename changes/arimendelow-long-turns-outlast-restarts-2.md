A long turn now goes on after every daemon restart as long as it finished a step since the last one. Before, the third restart that cut it off dropped it, however far it had come. A turn that stops the daemon three times in a row without finishing a step is still given up, and the agent is told.

A chat message being retried after the model was unreachable follows the same rule: it is tried again while each try gets further, and given up after three in a row that don't.
