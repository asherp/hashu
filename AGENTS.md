# Agents

## Branches and releases

Open PRs against `dev` and squash-merge them there. A release is one PR
from `dev` to `main`, merged with a merge commit (not squash). Merging to
`main` builds the images and deploys the mine; `dev` never deploys. After a
release, a workflow (`release-heading.yml`) heads the release's
`CHANGELOG.md` entries on `dev` with `## <version>` (calendar version,
`scripts/calver.cjs`).

## Changelog

A PR adds an entry at the top of `CHANGELOG.md`, above any `## <version>`
heading: `- #<PR> <headline>`, then up to three indented `  - <detail>`
bullets (fewest words). The release PR itself needs no entry.
