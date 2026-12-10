The publish-idempotency test's fake npm now lets its output drain and exits through its exit code instead of cutting its piped stderr short, so the test checks the real error line.
