Internal: tests that set up a chat app now rarely pick each other's ports when they run side by side as separate processes. Before, that failed a merge queue build now and then.
