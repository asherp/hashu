// Calendar version of a build: YYYY.MM.DD.N, where the date is the UTC day
// of the commit being built and N counts the commits that landed on main
// that day up to and including it (each a release merge from dev or a
// squash merge, so N is "the Nth release of the day"). The same commit
// always gets the same version. Same scheme as the hashu.me wallet; here it
// only names releases in CHANGELOG.md (the crates keep their semver).
const { execSync } = require("child_process");

/** "2026.12.14" for an ISO commit time, by its UTC day. */
function calDay(iso) {
  const d = new Date(iso);
  if (isNaN(d.getTime())) return null;
  const p = (n) => String(n).padStart(2, "0");
  return `${d.getUTCFullYear()}.${p(d.getUTCMonth() + 1)}.${p(d.getUTCDate())}`;
}

/**
 * Version from the first-parent commit times, newest (the built commit)
 * first. `shallow` says history may be cut short: when every commit we can
 * see is from the same day, earlier ones that day may be missing, so the
 * counter is left off rather than guessed.
 */
function calVer(times, shallow) {
  const day = times.length ? calDay(times[0]) : null;
  if (!day) return null;
  let n = 0;
  while (n < times.length && calDay(times[n]) === day) n++;
  if (shallow && n === times.length) return day;
  return `${day}.${n}`;
}

function git(cmd, cwd) {
  return execSync(`git ${cmd}`, { cwd, stdio: "pipe" }).toString().trim();
}

/** Version of the checkout at `cwd`, or "" outside git. */
function resolveCalVer(cwd) {
  try {
    // 100 back is plenty: no day has had that many merges.
    const times = git("log --first-parent -n 100 --format=%cI HEAD", cwd)
      .split("\n")
      .filter(Boolean);
    const shallow = git("rev-parse --is-shallow-repository", cwd) === "true";
    return calVer(times, shallow) || "";
  } catch (err) {
    console.warn("Unable to resolve a calendar version from git");
    return "";
  }
}

module.exports = { calDay, calVer, resolveCalVer };
