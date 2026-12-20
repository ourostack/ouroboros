`ouro-v2 doctor --probe` no longer turns a sense red just because its binary is older than `sense.probe`. A sense that answers "method not found" is treated like one with no round trip to try, and its line stays as it was.

A chat message whose turn ended in an error now counts as unanswered. Before, any completed turn counted as an answer, so a provider error that stopped a reply left the sense green. After 10 minutes the line turns red ("its turn failed").
