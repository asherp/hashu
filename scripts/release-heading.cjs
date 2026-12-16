// After a release (dev merged into main with a merge commit), heads the
// release's entries in CHANGELOG.md with its calendar version, so the file
// reads per release: `## 2026.12.16.6` above the `- #<PR>` entries it
// shipped. Run by .github/workflows/release-heading.yml on dev's checkout,
// given main's release commit:
//
//   node scripts/release-heading.cjs CHANGELOG.md <release sha>
const { readFileSync, writeFileSync } = require("fs");

/**
 * `text` with `## <version>` inserted above the first entry for one of
 * `prs` that sits above every existing release heading. Entries above it
 * (merged into dev after the release) stay unreleased. Unchanged when no
 * released entry is unheaded, or the version is already there.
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

/** PR numbers from merge subjects: "Foo (#12)" -> 12. */
function prsFromSubjects(subjects) {
  return String(subjects)
    .split("\n")
    .map((s) => s.match(/\(#(\d+)\)\s*$/))
    .filter(Boolean)
    .map((m) => Number(m[1]));
}

/**
 * Version and PR numbers of release merge `sha` in the checkout at `cwd`,
 * or null when `sha` is not a merge (a direct squash merge to main).
 */
function releaseOf(sha, cwd) {
  const { execSync } = require("child_process");
  const { calVer } = require("./calver.cjs");
  const git = (cmd) =>
    execSync(`git ${cmd}`, { cwd, stdio: "pipe" }).toString().trim();
  if (git(`rev-list --parents -n 1 ${sha}`).split(" ").length < 3) return null;
  const times = git(`log --first-parent -n 100 --format=%cI ${sha}`).split(
    "\n"
  );
  const version = calVer(times, false);
  const prs = prsFromSubjects(
    git(`log --first-parent --format=%s ${sha}^1..${sha}^2`)
  );
  return { version, prs };
}

/* c8 ignore start */
if (require.main === module) {
  // node scripts/release-heading.cjs <CHANGELOG.md> <release sha>
  const [file, sha] = process.argv.slice(2);
  const release = releaseOf(sha, process.cwd());
  if (!release) {
    console.log("not a release merge");
  } else {
    const text = readFileSync(file, "utf8");
    const out = addReleaseHeading(text, release.version, release.prs);
    if (out !== text) writeFileSync(file, out);
    console.log(out === text ? "unchanged" : `headed ${release.version}`);
  }
}
/* c8 ignore stop */

module.exports = { addReleaseHeading, prsFromSubjects, releaseOf };
