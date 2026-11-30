//! `hashu init` — first-run setup.
//!
//! Generates the operator's nostr keypair, prompts interactively for the
//! profile / instance / oracle / relays, and writes both files atomically
//! into the data dir. Refuses to clobber an existing setup.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use clap::Args;
use dialoguer::{Confirm, Input, Select};
use hashu_mint::manifest::{ManifestState, Profile};
use hashu_mint::oracle::{esplora, luxor, mrr};
use nostr::{Keys, ToBech32};

#[derive(Debug, Args)]
pub struct InitCmd {
    /// Override the data directory. Defaults to $HASHU_DATA_DIR or ~/.hashu.
    #[arg(long)]
    pub data_dir: Option<PathBuf>,
    /// Skip prompts and accept defaults / blanks. Useful for scripted setup
    /// where profile fields will be edited manually afterwards.
    #[arg(long)]
    pub no_interactive: bool,
}

const DEFAULT_RELAYS: &[&str] = &[
    "wss://relay.damus.io",
    "wss://nos.lol",
    "wss://relay.primal.net",
];

pub fn resolve_data_dir(override_path: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(p) = override_path {
        return Ok(p);
    }
    if let Ok(p) = std::env::var("HASHU_DATA_DIR") {
        return Ok(PathBuf::from(p));
    }
    let home = std::env::var("HOME").map_err(|_| anyhow!("HOME is not set"))?;
    Ok(PathBuf::from(home).join(".hashu"))
}

pub fn nsec_path(data_dir: &Path) -> PathBuf {
    data_dir.join("nostr.nsec")
}

pub fn state_path(data_dir: &Path) -> PathBuf {
    data_dir.join("manifest_state.json")
}

pub async fn run(cmd: InitCmd) -> Result<()> {
    let data_dir = resolve_data_dir(cmd.data_dir)?;
    let nsec = nsec_path(&data_dir);
    let state = state_path(&data_dir);

    if nsec.exists() || state.exists() {
        bail!(
            "data dir already initialized: {}\n  refusing to clobber existing nostr.nsec or manifest_state.json",
            data_dir.display()
        );
    }

    fs::create_dir_all(&data_dir).with_context(|| format!("create {}", data_dir.display()))?;
    let mut perms = fs::metadata(&data_dir)?.permissions();
    perms.set_mode(0o700);
    fs::set_permissions(&data_dir, perms)
        .with_context(|| format!("chmod 0700 {}", data_dir.display()))?;

    let interactive = !cmd.no_interactive;
    let (instance_url, profile, oracle, oracle_url, relays) = if interactive {
        prompt_setup(&mut Terminal)?
    } else {
        default_setup()
    };

    let mut state_obj = ManifestState::new(instance_url, oracle, relays);
    state_obj.profile = profile;
    state_obj.hashprice_oracle_url = Some(oracle_url);

    let keys = Keys::generate();
    write_nsec(&nsec, &keys)?;
    state_obj
        .save_atomic_to_path(&state)
        .context("save manifest_state.json")?;

    let npub = keys.public_key().to_bech32().context("encode npub")?;
    println!("Initialized hashu data dir at {}", data_dir.display());
    println!("  nsec:          {}", nsec.display());
    println!("  manifest:      {}", state.display());
    println!("  npub:          {npub}");
    println!();
    println!(
        "Edit {} to refine profile fields any time.",
        state.display()
    );
    Ok(())
}

fn default_oracle_url(source: &str) -> &'static str {
    match source {
        "esplora" => esplora::DEFAULT_BASE_URL,
        "luxor" => luxor::DEFAULT_BASE_URL,
        "mrr" => mrr::DEFAULT_BASE_URL,
        _ => "",
    }
}

/// Where the setup questions are asked: the terminal, or a script in tests.
trait Prompter {
    /// A line of text; `default` is taken on ENTER, and with `allow_empty`
    /// a blank answer is allowed.
    fn text(&mut self, prompt: &str, default: Option<&str>, allow_empty: bool) -> Result<String>;
    /// The index of the chosen item.
    fn select(&mut self, prompt: &str, items: &[&str], default: usize) -> Result<usize>;
    fn confirm(&mut self, prompt: &str, default: bool) -> Result<bool>;
}

/// The operator's terminal, through dialoguer.
struct Terminal;

impl Prompter for Terminal {
    fn text(&mut self, prompt: &str, default: Option<&str>, allow_empty: bool) -> Result<String> {
        let mut i = Input::<String>::new()
            .with_prompt(prompt)
            .allow_empty(allow_empty);
        if let Some(d) = default {
            i = i.default(d.to_string());
        }
        Ok(i.interact_text()?)
    }

    fn select(&mut self, prompt: &str, items: &[&str], default: usize) -> Result<usize> {
        Ok(Select::new()
            .with_prompt(prompt)
            .items(items)
            .default(default)
            .interact()?)
    }

    fn confirm(&mut self, prompt: &str, default: bool) -> Result<bool> {
        Ok(Confirm::new()
            .with_prompt(prompt)
            .default(default)
            .interact()?)
    }
}

fn prompt_setup(p: &mut impl Prompter) -> Result<(String, Profile, String, String, Vec<String>)> {
    let instance_url = p.text("Instance URL (e.g. https://mint.example.com)", None, false)?;

    let name = p.text("Display name (blank to skip)", None, true)?;
    let about = p.text("About (blank to skip)", None, true)?;
    let nip05 = p.text("NIP-05 (e.g. op@example.com, blank to skip)", None, true)?;
    let lud16 = p.text("Lightning address (LUD-16, blank to skip)", None, true)?;
    let website = p.text("Website URL (blank to skip)", None, true)?;

    let profile = Profile {
        name: nonblank(name),
        about: nonblank(about),
        nip05: nonblank(nip05),
        lud16: nonblank(lud16),
        website: nonblank(website),
    };

    let oracles = ["esplora", "luxor", "mrr"];
    let oracle = oracles[p.select("Hashprice oracle", &oracles, 0)?].to_string();
    let default_url = default_oracle_url(&oracle);
    let oracle_url = p.text(
        &format!("Oracle base URL ({oracle})"),
        Some(default_url),
        false,
    )?;

    let default_relay_str = DEFAULT_RELAYS.join(", ");
    let relays_input = p.text(
        &format!("Relays (comma-separated, ENTER for default: {default_relay_str})"),
        None,
        true,
    )?;
    let relays: Vec<String> = if relays_input.trim().is_empty() {
        DEFAULT_RELAYS.iter().map(|s| s.to_string()).collect()
    } else {
        relays_input
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    };

    let confirm = p.confirm(
        &format!(
            "Generate new nostr keypair and write to disk? (instance={instance_url}, oracle={oracle} @ {oracle_url}, {} relay(s))",
            relays.len()
        ),
        true,
    )?;
    if !confirm {
        bail!("aborted by user");
    }

    Ok((instance_url, profile, oracle, oracle_url, relays))
}

fn default_setup() -> (String, Profile, String, String, Vec<String>) {
    (
        "https://CHANGE-ME.example.com".to_string(),
        Profile::default(),
        "esplora".to_string(),
        esplora::DEFAULT_BASE_URL.to_string(),
        DEFAULT_RELAYS.iter().map(|s| s.to_string()).collect(),
    )
}

fn nonblank(s: String) -> Option<String> {
    let t = s.trim();
    if t.is_empty() {
        None
    } else {
        Some(t.to_string())
    }
}

fn write_nsec(path: &Path, keys: &Keys) -> Result<()> {
    let nsec = keys.secret_key().to_bech32().context("encode nsec")?;
    let mut f: File = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("create {}", path.display()))?;
    writeln!(f, "{nsec}")?;
    f.sync_all()?;
    Ok(())
}

pub fn load_keys(data_dir: &Path) -> Result<Keys> {
    let path = nsec_path(data_dir);
    let body = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    let nsec = body.trim();
    Keys::parse(nsec).with_context(|| format!("parse nsec at {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Answers in order; an empty text answer takes the default.
    struct Script(Vec<&'static str>, bool);

    impl Prompter for Script {
        fn text(&mut self, _: &str, default: Option<&str>, allow_empty: bool) -> Result<String> {
            let a = self.0.remove(0);
            match (a, default) {
                ("", Some(d)) => Ok(d.to_string()),
                ("", None) if !allow_empty => bail!("an answer is required"),
                _ => Ok(a.to_string()),
            }
        }

        fn select(&mut self, _: &str, items: &[&str], default: usize) -> Result<usize> {
            let a = self.0.remove(0);
            Ok(items.iter().position(|i| *i == a).unwrap_or(default))
        }

        fn confirm(&mut self, _: &str, _: bool) -> Result<bool> {
            Ok(self.1)
        }
    }

    #[test]
    fn prompts_fill_profile_oracle_and_relays() {
        let mut p = Script(
            vec![
                "https://mine.example",
                " Hashu ",
                "",
                "_@mine.example",
                "",
                "https://mine.example",
                "luxor",
                "",
                " wss://a.example, ,wss://b.example ",
            ],
            true,
        );
        let (url, profile, oracle, oracle_url, relays) = prompt_setup(&mut p).unwrap();
        assert_eq!(url, "https://mine.example");
        assert_eq!(profile.name.as_deref(), Some("Hashu"));
        assert_eq!(profile.about, None);
        assert_eq!(profile.nip05.as_deref(), Some("_@mine.example"));
        assert_eq!(profile.lud16, None);
        assert_eq!(oracle, "luxor");
        assert_eq!(oracle_url, luxor::DEFAULT_BASE_URL);
        assert_eq!(relays, ["wss://a.example", "wss://b.example"]);
    }

    #[test]
    fn blank_relays_take_the_defaults_and_no_means_abort() {
        let answers = || {
            vec![
                "https://mine.example",
                "",
                "",
                "",
                "",
                "",
                "mrr",
                "http://127.0.0.1:9/mrr",
                "",
            ]
        };
        let (.., oracle, url, relays) = prompt_setup(&mut Script(answers(), true)).unwrap();
        assert_eq!(
            (oracle.as_str(), url.as_str()),
            ("mrr", "http://127.0.0.1:9/mrr")
        );
        assert_eq!(relays, DEFAULT_RELAYS);

        let err = prompt_setup(&mut Script(answers(), false)).unwrap_err();
        assert!(err.to_string().contains("aborted"), "{err}");
        // A blank instance URL is refused.
        let mut blank = Script(vec![""], true);
        assert!(prompt_setup(&mut blank).is_err());
    }

    #[test]
    fn every_source_has_a_default_url() {
        assert_eq!(default_oracle_url("esplora"), esplora::DEFAULT_BASE_URL);
        assert_eq!(default_oracle_url("mrr"), mrr::DEFAULT_BASE_URL);
        assert_eq!(default_oracle_url("homemade"), "");
    }
}
