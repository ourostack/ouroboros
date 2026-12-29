On a busy machine, connections to healthy servers no longer fail because each of a server's addresses had only a quarter of a second to answer: each now gets 2.5 seconds, for reads of an agent's vault and every other web request. On a network that silently drops IPv6, the first connection to a server can take about that much longer.

A vault request that can't connect now says why for each address, instead of ending at "failed:", and a read that ran out of time is tried again. Connecting to the vault now has the request's full 30 seconds, where it was cut off after 5.
