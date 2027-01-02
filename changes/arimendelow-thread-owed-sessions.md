`send_message` now accepts a threaded session id copied from the board or `peek_session`. It sends to that thread and records the message there. If the sense can't send to threads, the receipt names the main-chat destination. A2A receipts preserve their submission status and originating-chat authorization; a queued relay is not reported as a delivered message or a silent answer.

Job updates stay with the original requester when a chat moves to another machine. An interrupted job can recover the chat's acknowledgment without repeating the update or claiming it was delivered.

After a failed approval, recovery returns to the person and topic that asked the question. An unanswered topic gets its own retry even when another topic keeps failing. A recovery decision can recognize the confirmed answer to a follow-up without sending it again, and a priority answer still reaches the waiting thread.
