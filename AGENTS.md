# Agents

## Branches and releases

Open PRs against `dev` and squash-merge them there. A release is one PR
from `dev` to `main`, merged with a merge commit (not squash). Merging to
`main` builds the images and deploys the mine; `dev` never deploys.

After a release, `.github/workflows/release.yml` versions it YEAR.MMDD.N
(`2026.1216.1`: UTC day, Nth release that day; `scripts/release.cjs`): it
sets the workspace version in Cargo.toml/Cargo.lock, heads the release's
`CHANGELOG.md` entries with `## <version>`, commits "Release <version>" to
`main`, merges `main` back into `dev`, and publishes the crates to
crates.io. Don't edit the workspace version by hand.

## Changelog

A PR adds an entry at the top of `CHANGELOG.md`, above any `## <version>`
heading: `- #<PR> <headline>`, then up to three indented `  - <detail>`
bullets (fewest words). The release PR itself needs no entry.
