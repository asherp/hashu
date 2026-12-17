//! Which build of Hashu this is: the workspace version (calendar version
//! `YEAR.MMDD.N`, set at release) and the git commit it was built from.
//! Shown in `/status`, NUT-06 `/v1/info` and the operator API so a user's
//! error can be matched to the mine that served it.

use serde_json::{json, Value};

/// The workspace version, e.g. `2026.1216.1`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Full git commit hash this binary was built from, if known.
pub const GIT_COMMIT: Option<&str> = option_env!("HASHU_GIT_COMMIT");

/// The first 7 characters of `commit`.
pub fn short(commit: &str) -> &str {
    commit.get(..7).unwrap_or(commit)
}

/// NUT-06 `version` value (after `hashu/`): the version, plus the short
/// commit as build metadata when known, e.g. `2026.1216.1+abc1234`.
pub fn nut06_version() -> String {
    nut06_version_of(VERSION, GIT_COMMIT)
}

fn nut06_version_of(version: &str, commit: Option<&str>) -> String {
    match commit {
        Some(c) => format!("{version}+{}", short(c)),
        None => version.to_string(),
    }
}

/// `{"version": ..., "commit": ...}` (commit `null` when unknown).
pub fn json() -> Value {
    json!({ "version": VERSION, "commit": GIT_COMMIT })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_is_the_package_version() {
        assert_eq!(VERSION, env!("CARGO_PKG_VERSION"));
        assert_eq!(json()["version"], VERSION);
        assert_eq!(json()["commit"], json!(GIT_COMMIT));
    }

    #[test]
    fn nut06_version_adds_short_commit() {
        assert_eq!(
            nut06_version_of("2026.1216.1", Some("abcdef0123456789")),
            "2026.1216.1+abcdef0"
        );
        assert_eq!(nut06_version_of("2026.1216.1", None), "2026.1216.1");
        assert!(nut06_version().starts_with(VERSION));
        assert!(!nut06_version().contains('/'));
    }

    #[test]
    fn short_commit() {
        assert_eq!(short("abcdef0123"), "abcdef0");
        assert_eq!(short("abc"), "abc");
    }

    #[test]
    fn commit_is_hex_when_known() {
        if let Some(c) = GIT_COMMIT {
            assert!(c.len() >= 7 && c.bytes().all(|b| b.is_ascii_hexdigit()));
        }
    }
}
