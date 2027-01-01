The first start after old asks move onto desk cards no longer waits for all of them. Asks with something left to do go on cards before the engine opens, so the first turn shows them. Finished ones and the commit follow once it's open, and a stop at any point goes on from there.

A finished ask that belongs to a card you already have goes in the `log.md` beside it, so the card stays the size it was. Searching the desk for its old id still finds it.

When two copies of an agent share a desk, a step that one of them finished no longer stays pending because the other still had it open. An open ask that's only on a finished card brings that card back with a step to tell the person. A part that another card already has says so, so no worker is opened on it twice.
