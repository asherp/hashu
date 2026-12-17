//! Bakes the git commit this binary was built from into `HASHU_GIT_COMMIT`
//! (see `hashu_core::build`). Taken from the `HASHU_GIT_COMMIT` environment
//! variable when set (the Docker image build passes it: its context has no
//! `.git`), else from `git rev-parse HEAD` in this workspace. A crates.io
//! build has neither and reports no commit.

use std::path::Path;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=HASHU_GIT_COMMIT");
    let manifest = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default();
    let workspace = Path::new(&manifest).join("..");
    let git = workspace.join(".git");
    let commit = std::env::var("HASHU_GIT_COMMIT")
        .ok()
        .filter(|c| !c.trim().is_empty())
        .or_else(|| {
            // Only this workspace's own repository, never one it happens
            // to be unpacked inside.
            if !git.exists() {
                return None;
            }
            // Rebuild when HEAD moves: a checkout changes HEAD, a commit
            // changes the branch ref it points to (loose or packed).
            // (A path that doesn't exist would rerun this on every build.)
            let mut watch = vec![git.join("HEAD"), git.join("packed-refs")];
            if let Some(r) = std::fs::read_to_string(git.join("HEAD"))
                .ok()
                .and_then(|h| h.strip_prefix("ref: ").map(|r| r.trim().to_string()))
            {
                watch.push(git.join(r));
            }
            for p in watch.iter().filter(|p| p.is_file()) {
                println!("cargo:rerun-if-changed={}", p.display());
            }
            let out = Command::new("git")
                .arg("-C")
                .arg(&workspace)
                .args(["rev-parse", "HEAD"])
                .output()
                .ok()?;
            out.status
                .success()
                .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
        });
    if let Some(c) = commit.filter(|c| c.len() >= 7 && c.bytes().all(|b| b.is_ascii_hexdigit())) {
        println!(
            "cargo:rustc-env=HASHU_GIT_COMMIT={}",
            c.to_ascii_lowercase()
        );
    }
}
