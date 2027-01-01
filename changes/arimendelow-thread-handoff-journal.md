`send_message` now accepts a threaded session id copied from the board or `peek_session`. It sends to that thread and records the message there. If the sense can't send to threads, the receipt says the message went to the main chat.

Job updates stay with the original requester when a chat moves to another machine. An interrupted job can recover the chat's acknowledgment without repeating the update or claiming it was delivered.
