An authorized session's text now goes straight to a chat when its turn has already stood still or the person has waited 30 seconds without a word, including replies to a specific message. The existing delivery receipt and chat history path keep the running turn informed. A moving chat with nobody waiting still receives the text through its turn, and lower-trust sessions still cannot steer it. This does not change messages handed over before a turn stalls, or file delivery.

A turn that ends during that send no longer sends an identical answer as well, including a turn replaying an owed question. The existing send journal decides which send owns the words; an unconfirmed send is not described as delivered.

An answer that has already begun streaming is completed in place before its priority delivery is confirmed, and later completion does not send it again. Slow stream cleanup no longer holds up delivery to other chats. Replies sent into a separate thread are remembered in that thread's conversation history.

Waiting for an answer counts in separate threads too, even while the turn keeps moving. A stream acknowledgment that does not confirm delivery no longer clears that wait.
