// node --test scripts/release.test.cjs
const test = require("node:test");
const assert = require("node:assert");
const { execSync } = require("child_process");
const { mkdtempSync, readFileSync, rmSync, writeFileSync } = require("fs");
const { tmpdir } = require("os");
const { join } = require("path");
const r = require("./release.cjs");

const FILE =
  "# Changelog\n\nIntro.\n\n- #9 Nine.\n- #8 Eight.\n  - Detail.\n- #7 Seven.\n\n## 2026.1215.1\n\n- #5 Five.\n";

test("versions: YEAR.MMDD.N, own Release commits not counted", () => {
  assert.strictEqual(r.calDay("2026-01-05T23:00:00Z"), "2026.105");
  assert.strictEqual(r.calDay("nope"), null);
  assert.strictEqual(r.mineVersion([]), null);
  const c = (time, subject) => ({ time, subject });
  assert.strictEqual(
    r.mineVersion([
      c("2026-12-16T05:00:00Z", "Merge pull request #9 from x/dev"),
      c("2026-12-16T04:00:00Z", "Release 2026.1216.1"),
      c("2026-12-16T03:00:00Z", "Merge pull request #7 from x/dev"),
      c("2026-12-15T03:00:00Z", "Old (#6)"),
    ]),
    "2026.1216.2"
  );
  assert.ok(r.isVersionCommit("Release 2026.1216.1"));
  assert.ok(!r.isVersionCommit("Release notes"));
});

test("heads the released entries, leaving newer ones unreleased", () => {
  const out = r.addReleaseHeading(FILE, "2026.1216.2", [8, 7]);
  assert.strictEqual(
    out,
    "# Changelog\n\nIntro.\n\n- #9 Nine.\n\n## 2026.1216.2\n\n- #8 Eight.\n  - Detail.\n- #7 Seven.\n\n## 2026.1215.1\n\n- #5 Five.\n"
  );
  assert.strictEqual(r.addReleaseHeading(out, "2026.1216.2", [8]), out);
  assert.strictEqual(r.addReleaseHeading(FILE, "x", [5, 4]), FILE);
  assert.strictEqual(
    r.addReleaseHeading("Intro.\n- #3 Three.\n", "v", ["3"]),
    "Intro.\n\n## v\n\n- #3 Three.\n"
  );
  assert.deepStrictEqual(r.prsFromSubjects("A (#12)\nNotes\nB (#3) \n"), [
    12, 3,
  ]);
});

test("sets the workspace version in Cargo.toml and Cargo.lock", () => {
  const toml =
    '[workspace.package]\nedition = "2021"\nversion = "0.1.0"\n\n[workspace.dependencies]\nhashu-core = { path = "hashu-core", version = "0.1.0" }\nserde = { version = "1" }\n';
  assert.strictEqual(
    r.setCargoToml(toml, "2026.1216.1"),
    '[workspace.package]\nedition = "2021"\nversion = "2026.1216.1"\n\n[workspace.dependencies]\nhashu-core = { path = "hashu-core", version = "2026.1216.1" }\nserde = { version = "1" }\n'
  );
  const lock =
    '[[package]]\nname = "hashu-core"\nversion = "0.1.0"\n\n[[package]]\nname = "hashu-x"\nversion = "1.0.0"\nsource = "registry"\n\n[[package]]\nname = "serde"\nversion = "1.0.0"\n';
  assert.strictEqual(
    r.setCargoLock(lock, "2026.1216.1"),
    lock.replace('"0.1.0"', '"2026.1216.1"')
  );
});

test("applies a release merge in git", () => {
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
    writeFileSync(
      join(dir, "Cargo.toml"),
      '[workspace.package]\nversion = "0.1.0"\n'
    );
    writeFileSync(
      join(dir, "Cargo.lock"),
      '[[package]]\nname = "hashu"\nversion = "0.1.0"\n'
    );
    writeFileSync(join(dir, "CHANGELOG.md"), "# Changelog\n");
    run("git add -A && git commit -q -m 'A (#1)'");
    run("git checkout -q -b dev");
    for (const [n, msg] of [
      [2, "B"],
      [3, "C"],
    ]) {
      const cl = readFileSync(join(dir, "CHANGELOG.md"), "utf8");
      writeFileSync(
        join(dir, "CHANGELOG.md"),
        cl.replace("# Changelog\n", `# Changelog\n\n- #${n} ${msg}.\n`)
      );
      run(`git commit -qam '${msg} (#${n})'`);
    }
    run("git checkout -q main");
    assert.strictEqual(r.applyRelease("HEAD", dir), null);
    run("git merge -q --no-ff -m 'Merge pull request #4 from x/dev' dev");
    assert.strictEqual(r.applyRelease("HEAD", dir), "2026.1216.2");
    assert.match(
      readFileSync(join(dir, "CHANGELOG.md"), "utf8"),
      /## 2026\.1216\.2\n\n- #3 C\.\n\n?- #2 B\./
    );
    assert.match(readFileSync(join(dir, "Cargo.toml"), "utf8"), /2026\.1216\.2/);
    assert.match(readFileSync(join(dir, "Cargo.lock"), "utf8"), /2026\.1216\.2/);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
