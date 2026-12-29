`ouro-v2` keeps updating itself when other programs on your internet address have used up the 60 requests an hour GitHub allows without a sign-in. It then finds the newest release in GitHub's public tag list, so there is nothing to set up.

When `ouro-v2` can't look for a release, the error and `auto-update.log` now say why `gh` failed (its exit status and first line, or that it took too long) as well as what GitHub answered, and that an automatic update tries again within the hour. They suggest signing in only when `gh` is missing or signed out.
