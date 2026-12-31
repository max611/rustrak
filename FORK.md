# About this fork

This is [rustrak/rustrak](https://github.com/rustrak/rustrak) with our own
deployment. It follows the original's `main`; everything else is theirs, so
take their side whenever an update conflicts, except for the files below.

## What is ours

- **Deployment:** `.github/workflows/deploy-image.yml`, `.kamal/secrets`,
  `bin/deploy`, `config/deploy.yml`, and `.env.deploy` in `.gitignore`. A push
  to `main` builds the image that goes live.
- **Guards:** jobs that need the original's credentials (`cla.yml`,
  `coverage` in `ci.yml`, `deploy-docs.yml`, `docker-publish.yml`,
  `dockerhub-description.yml`, `release.yml`) only run in `rustrak/rustrak`.
  Give a new job of that kind the same `if:`.
- **One-time upgrade:** `apps/server/src/db/fork_upgrade.rs`, its call in
  `db/mod.rs`, its test and `apps/server/tests/fixtures/fork_migrations`. It
  moves a database from the uptime and cron monitors this fork had until
  0.16.4 to the original's. Delete all of it once every database has moved.

Never add a migration to `apps/server/migrations`: its version can collide
with one of the original's, which is what the one-time upgrade had to undo.

## Taking an update

```bash
git remote add upstream https://github.com/rustrak/rustrak.git
git fetch upstream main
git switch -c "sync/upstream-$(date +%F)" origin/main
git merge upstream/main
```

Open a pull request on this repository, and merge it with a merge commit. A
squash loses the shared history, and every later update conflicts again.
