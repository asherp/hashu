// Mine releases. A release is dev merged into main with a merge commit.
// Its version is YEAR.MMDD.N (cargo semver; 2026.1216.1, Jan 5 = 2026.105.1):
// the UTC day of the release commit and N, the Nth release on main that
// day. Every first-parent commit on main counts as a release (merges from
// dev, and squash merges from before dev existed) except this script's own
// "Release <version>" commits.
//
// After a release, .github/workflows/release.yml runs
//
//   node scripts/release.cjs <release sha>
//
// on main's checkout: it sets the workspace version in Cargo.toml and
// Cargo.lock and heads the release's CHANGELOG.md entries with
// `## <version>`. The workflow commits that as "Release <version>" to main
// and merges main back into dev.
const { execSync } = require("child_process");
const { readFileSync, writeFileSync } = require("fs");
const { join } = require("path");

/** Whether a commit subject is one of our own version commits. */
function isVersionCommit(subject) {
  return /^Release \d+\.\d+\.\d+\b/.test(String(subject));
}

/** "2026.1216" for an ISO commit time, by its UTC day. */
function calDay(iso) {
  const d = new Date(iso);
  if (isNaN(d.getTime())) return null;
  return `${d.getUTCFullYear()}.${(d.getUTCMonth() + 1) * 100 + d.getUTCDate()}`;
}

/**
 * Version of the newest of `commits` ({ time, subject }, newest first, the
 * first-parent line of main), or null when it has no date.
 */
function mineVersion(commits) {
  const releases = commits.filter((c) => !isVersionCommit(c.subject));
  const day = releases.length ? calDay(releases[0].time) : null;
  if (!day) return null;
  let n = 0;
  while (n < releases.length && calDay(releases[n].time) === day) n++;
  return `${day}.${n}`;
}

/** PR numbers from merge subjects: "Foo (#12)" -> 12. */
function prsFromSubjects(subjects) {
  return String(subjects)
    .split("\n")
    .map((s) => s.match(/\(#(\d+)\)\s*$/))
    .filter(Boolean)
    .map((m) => Number(m[1]));
}

/**
 * `text` with `## <version>` inserted above the first entry for one of
 * `prs` that sits above every existing release heading. Entries above it
 * stay unreleased. Unchanged when no released entry is unheaded, or the
 * version is already there.
 */
function addReleaseHeading(text, version, prs) {
  const lines = String(text).split("\n");
  if (lines.some((l) => l.trim() === `## ${version}`)) return text;
  const released = new Set(prs.map(Number));
  for (let i = 0; i < lines.length; i++) {
    if (/^##\s/.test(lines[i])) break;
    const m = lines[i].match(/^[-*]\s+#(\d+)\s/);
    if (m && released.has(Number(m[1]))) {
      lines.splice(i, 0, `## ${version}`, "");
      if (i > 0 && lines[i - 1].trim()) lines.splice(i, 0, "");
      return lines.join("\n");
    }
  }
  return text;
}

/**
 * Cargo.toml with the workspace version and the internal crates' version
 * pins (`hashu-* = { path = ..., version = ... }`) set to `version`.
 */
function setCargoToml(text, version) {
  return String(text)
    .replace(
      /(\[workspace\.package\][^[]*?\nversion = ")[^"]*(")/,
      `$1${version}$2`
    )
    .replace(
      /^(hashu[\w-]* = \{ path = "[^"]*", version = ")[^"]*(")/gm,
      `$1${version}$2`
    );
}

/** Cargo.lock with every workspace package (no `source`) at `version`. */
function setCargoLock(text, version) {
  return String(text)
    .split("[[package]]")
    .map((block) =>
      /\nsource = /.test(block) || !/\nname = "hashu/.test(block)
        ? block
        : block.replace(/\nversion = "[^"]*"/, `\nversion = "${version}"`)
    )
    .join("[[package]]");
}

/**
 * Version and PR numbers of release merge `sha` in the checkout at `cwd`,
 * or null when `sha` is not a merge (a direct squash merge to main).
 */
function releaseOf(sha, cwd) {
  const git = (cmd) =>
    execSync(`git ${cmd}`, { cwd, stdio: "pipe" }).toString().trim();
  if (git(`rev-list --parents -n 1 ${sha}`).split(" ").length < 3) return null;
  const commits = git(`log --first-parent -n 200 --format=%cI%x09%s ${sha}`)
    .split("\n")
    .map((l) => {
      const [time, ...rest] = l.split("\t");
      return { time, subject: rest.join("\t") };
    });
  const prs = prsFromSubjects(
    git(`log --first-parent --format=%s ${sha}^1..${sha}^2`)
  );
  return { version: mineVersion(commits), prs };
}

/** Applies release `sha` to the files at `cwd`; its version, or null. */
function applyRelease(sha, cwd) {
  const release = releaseOf(sha, cwd);
  if (!release || !release.version) return null;
  const edit = (file, fn) => {
    const path = join(cwd, file);
    writeFileSync(path, fn(readFileSync(path, "utf8")));
  };
  const { version, prs } = release;
  edit("Cargo.toml", (t) => setCargoToml(t, version));
  edit("Cargo.lock", (t) => setCargoLock(t, version));
  edit("CHANGELOG.md", (t) => addReleaseHeading(t, version, prs));
  return version;
}

/* c8 ignore start */
if (require.main === module) {
  const version = applyRelease(process.argv[2], process.cwd());
  console.log(version || "");
}
/* c8 ignore stop */

module.exports = {
  isVersionCommit,
  calDay,
  mineVersion,
  prsFromSubjects,
  addReleaseHeading,
  setCargoToml,
  setCargoLock,
  releaseOf,
  applyRelease,
};
