// node --test scripts/
const test = require("node:test");
const assert = require("node:assert");
const { execSync } = require("child_process");
const { mkdtempSync, rmSync, writeFileSync } = require("fs");
const { tmpdir } = require("os");
const { join } = require("path");
const {
  addReleaseHeading,
  prsFromSubjects,
  releaseOf,
} = require("./release-heading.cjs");
const { calDay, calVer, resolveCalVer } = require("./calver.cjs");

const FILE =
  "# Changelog\n\nIntro.\n\n- #9 Nine.\n- #8 Eight.\n  - Detail.\n- #7 Seven.\n\n## 2026.12.15.1\n\n- #5 Five.\n";

test("heads the released entries, leaving newer ones unreleased", () => {
  const out = addReleaseHeading(FILE, "2026.12.16.2", [8, 7]);
  assert.strictEqual(
    out,
    "# Changelog\n\nIntro.\n\n- #9 Nine.\n\n## 2026.12.16.2\n\n- #8 Eight.\n  - Detail.\n- #7 Seven.\n\n## 2026.12.15.1\n\n- #5 Five.\n"
  );
  assert.strictEqual(addReleaseHeading(out, "2026.12.16.2", [8]), out);
  assert.strictEqual(addReleaseHeading(FILE, "x", [5, 4]), FILE);
  assert.strictEqual(
    addReleaseHeading("Intro.\n- #3 Three.\n", "v", ["3"]),
    "Intro.\n\n## v\n\n- #3 Three.\n"
  );
});

test("reads PR numbers from merge subjects", () => {
  assert.deepStrictEqual(prsFromSubjects("A (#12)\nNotes\nB (#3) \n"), [12, 3]);
});

test("calendar versions", () => {
  assert.strictEqual(calDay("nope"), null);
  assert.strictEqual(calVer([], false), null);
  const t = ["2026-12-16T05:00:00Z", "2026-12-16T01:00:00Z"];
  assert.strictEqual(calVer(t, false), "2026.12.16.2");
  assert.strictEqual(calVer(t, true), "2026.12.16");
  assert.strictEqual(resolveCalVer(join(tmpdir(), "no-such-dir-xyz")), "");
});

test("finds a release merge's version and PRs in git", () => {
  const dir = mkdtempSync(join(tmpdir(), "release-"));
  try {
    const env = {
      ...process.env,
      GIT_AUTHOR_NAME: "t",
      GIT_AUTHOR_EMAIL: "t@t",
      GIT_COMMITTER_NAME: "t",
      GIT_COMMITTER_EMAIL: "t@t",
      GIT_COMMITTER_DATE: "2026-12-16T02:00:00Z",
    };
    const run = (cmd) => execSync(cmd, { cwd: dir, env, stdio: "pipe" });
    run("git init -q -b main .");
    const commit = (f, msg) => {
      writeFileSync(join(dir, f), msg);
      run(`git add -A && git commit -q -m '${msg}'`);
    };
    commit("a", "A (#1)");
    run("git checkout -q -b dev");
    commit("b", "B (#2)");
    commit("c", "C (#3)");
    run("git checkout -q main");
    assert.strictEqual(releaseOf("HEAD", dir), null);
    run("git merge -q --no-ff -m 'Merge pull request #4 from x/dev' dev");
    assert.deepStrictEqual(releaseOf("HEAD", dir), {
      version: "2026.12.16.2",
      prs: [3, 2],
    });
    assert.strictEqual(resolveCalVer(dir), "2026.12.16.2");
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
