When npm stops trusting the publish workflow, the publish job now waits up to 50 minutes for the automatic repair and then publishes, instead of failing on every push until the repair lands.
