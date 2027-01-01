//! The seller's terms of sale, served at `/terms/` from a Markdown file
//! (`--terms-file`, `HASHU_TERMS_FILE`).
//!
//! The file is the operator's own text: the repository ships Hashu's at
//! `deploy/terms/service-terms.md`, and other operators point this at theirs.
//! It is read and rendered once at startup, so a missing or unreadable file
//! fails fast instead of serving a broken page. Raw HTML in the file is
//! shown as text, never passed through.
//!
//! The file may name the operator through placeholders such as
//! `{{SELLER_NAME}}`, filled from the settings in [`PLACEHOLDERS`]. A
//! placeholder whose setting is unset, or one the mint doesn't know, fails
//! startup: nothing defaults to anyone's name or courts.
//!
//! The environment's values are where the mine starts. The operator can
//! change any of them from the dashboard or the operator app
//! (`POST /api/terms`, see [`Terms::set`]); a saved value wins over the
//! environment's, and clearing it goes back to the environment's. The
//! page and the checkout's seller line follow at once.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use axum::response::{Html, Redirect};
use axum::routing::get;
use pulldown_cmark::{html, Event, Options, Parser};

/// Where the terms are served on the mint's host.
pub const PATH: &str = "/terms/";

/// The same terms as Markdown text, for wallets that show them in place
/// (readable from any origin).
pub const TEXT_PATH: &str = "/terms.md";

/// Placeholders a terms file may use, with the flag and env var that
/// fill each.
pub const PLACEHOLDERS: &[(&str, &str, &str)] = &[
    ("SELLER_NAME", "--seller-name", "HASHU_SELLER_NAME"),
    ("SELLER_ENTITY", "--seller-entity", "HASHU_SELLER_ENTITY"),
    (
        "GOVERNING_LAW",
        "--terms-governing-law",
        "HASHU_TERMS_GOVERNING_LAW",
    ),
    (
        "ARBITRATION_RULES",
        "--terms-arbitration-rules",
        "HASHU_TERMS_ARBITRATION_RULES",
    ),
    (
        "ARBITRATION_VENUE",
        "--terms-arbitration-venue",
        "HASHU_TERMS_ARBITRATION_VENUE",
    ),
    ("CONTACT", "--terms-contact", "HASHU_TERMS_CONTACT"),
];

/// Values for [`PLACEHOLDERS`], by placeholder name. Empty values count
/// as unset.
pub type Vars = BTreeMap<&'static str, String>;

/// What the operator screens call each placeholder.
pub fn label(key: &str) -> &'static str {
    match key {
        "SELLER_NAME" => "Seller name",
        "SELLER_ENTITY" => "Seller entity",
        "GOVERNING_LAW" => "Governing law",
        "ARBITRATION_RULES" => "Arbitration rules",
        "ARBITRATION_VENUE" => "Arbitration venue",
        "CONTACT" => "Terms contact",
        _ => "",
    }
}

/// The placeholder key `name` stands for, if it is one.
fn key_of(name: &str) -> Option<&'static str> {
    PLACEHOLDERS
        .iter()
        .find(|(k, ..)| *k == name)
        .map(|(k, ..)| *k)
}

/// `--terms-file` read: its Markdown, refused when missing or empty.
pub fn read(path: &Path) -> Result<String> {
    let md = std::fs::read_to_string(path)
        .with_context(|| format!("read --terms-file {}", path.display()))?;
    anyhow::ensure!(
        !md.trim().is_empty(),
        "--terms-file {} is empty",
        path.display()
    );
    Ok(md)
}

/// `--terms-file` read, filled in, and rendered as a full HTML page.
pub fn load(path: &Path, vars: &Vars) -> Result<String> {
    let md = read(path)?;
    let md = fill(&md, vars).with_context(|| format!("--terms-file {}", path.display()))?;
    Ok(render(&md))
}

/// The placeholders `md` uses, known ones only.
pub fn used(md: &str) -> Vec<&'static str> {
    let mut out = Vec::new();
    let mut rest = md;
    while let Some(i) = rest.find("{{") {
        let after = &rest[i + 2..];
        let Some(j) = after.find("}}") else { break };
        if let Some(k) = key_of(after[..j].trim()) {
            if !out.contains(&k) {
                out.push(k);
            }
        }
        rest = &after[j + 2..];
    }
    out
}

/// The seller and terms as the mine serves them now: the environment's
/// values with the operator's saved ones over them.
#[derive(Default, Debug)]
pub struct Terms {
    inner: std::sync::RwLock<Inner>,
}

#[derive(Default, Debug)]
struct Inner {
    /// The terms file's Markdown, when the mine serves one.
    template: Option<String>,
    /// Where the checkout links the terms: `/terms/` or an outside URL.
    link: Option<String>,
    /// The environment's values (flags and env vars).
    env: Vars,
    /// Values the operator saved; these win.
    saved: Vars,
    /// The rendered page, when a file is served.
    page: Option<Arc<String>>,
    /// The filled-in Markdown, when a file is served ([`TEXT_PATH`]).
    text: Option<Arc<String>>,
}

fn merged(env: &Vars, saved: &Vars) -> Vars {
    let mut v: Vars = env
        .iter()
        .filter(|(_, v)| !v.trim().is_empty())
        .map(|(k, v)| (*k, v.trim().to_string()))
        .collect();
    for (k, val) in saved {
        v.insert(k, val.clone());
    }
    v
}

impl Terms {
    /// Values saved in the operator settings, before [`Terms::configure`].
    /// Returns the names it didn't know (ignored).
    pub fn load_saved(&self, saved: &BTreeMap<String, String>) -> Vec<String> {
        let mut inner = self.inner.write().unwrap();
        let mut unknown = Vec::new();
        for (name, v) in saved {
            match key_of(name) {
                Some(k) if !v.trim().is_empty() => {
                    inner.saved.insert(k, v.trim().to_string());
                }
                Some(_) => {}
                None => unknown.push(name.clone()),
            }
        }
        unknown
    }

    /// The operator's saved values, for the settings file.
    pub fn saved(&self) -> BTreeMap<String, String> {
        let inner = self.inner.read().unwrap();
        inner
            .saved
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect()
    }

    /// The environment's values with the saved ones over them.
    pub fn effective(&self, env: &Vars) -> Vars {
        merged(env, &self.inner.read().unwrap().saved)
    }

    /// Start serving: the file's Markdown (if any), where the checkout
    /// links the terms, and the environment's values. Fails when the file
    /// uses a placeholder with no value.
    pub fn configure(
        &self,
        template: Option<String>,
        link: Option<String>,
        env: Vars,
    ) -> Result<()> {
        let mut inner = self.inner.write().unwrap();
        let vars = merged(&env, &inner.saved);
        let text = match &template {
            Some(md) => Some(Arc::new(fill(md, &vars).context("--terms-file")?)),
            None => None,
        };
        inner.template = template;
        inner.link = link;
        inner.env = env;
        inner.page = text.as_deref().map(|t| Arc::new(render(t)));
        inner.text = text;
        Ok(())
    }

    /// Change values: `Some` saves one, `None` or blank clears it back to
    /// the environment's. All or nothing; refused when the terms would
    /// be left using a blank value, or linked with no seller named.
    pub fn set(&self, changes: &BTreeMap<String, Option<String>>) -> Result<(), String> {
        let mut inner = self.inner.write().unwrap();
        let mut saved = inner.saved.clone();
        for (name, v) in changes {
            let Some(k) = key_of(name) else {
                return Err(format!("unknown terms setting {name}"));
            };
            match v.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
                Some(v) => {
                    if v.len() > 300 {
                        return Err(format!("{} is too long", label(k)));
                    }
                    saved.insert(k, v.to_string());
                }
                None => {
                    saved.remove(k);
                }
            }
        }
        let vars = merged(&inner.env, &saved);
        if inner.link.is_some() && !vars.contains_key("SELLER_NAME") {
            return Err("the terms need a seller name".into());
        }
        let text = match &inner.template {
            Some(md) => {
                if let Some(k) = used(md).into_iter().find(|k| !vars.contains_key(k)) {
                    return Err(format!("the terms use {}: it can't be blank", label(k)));
                }
                Some(Arc::new(fill(md, &vars).map_err(|e| e.to_string())?))
            }
            None => None,
        };
        inner.saved = saved;
        inner.page = text.as_deref().map(|t| Arc::new(render(t)));
        inner.text = text;
        Ok(())
    }

    /// The seller the checkout names, with the terms link; none when no
    /// seller name is set.
    pub fn seller(&self) -> Option<crate::checkout::Seller> {
        let inner = self.inner.read().unwrap();
        let vars = merged(&inner.env, &inner.saved);
        vars.get("SELLER_NAME").map(|n| crate::checkout::Seller {
            name: n.clone(),
            terms_url: inner.link.clone(),
        })
    }

    /// The rendered terms page, when the mine serves a file.
    pub fn page(&self) -> Option<Arc<String>> {
        self.inner.read().unwrap().page.clone()
    }

    /// The filled-in Markdown, when the mine serves a file.
    pub fn text(&self) -> Option<Arc<String>> {
        self.inner.read().unwrap().text.clone()
    }

    /// The mine serves a terms file at [`PATH`].
    pub fn served(&self) -> bool {
        self.inner.read().unwrap().template.is_some()
    }

    /// `GET /api/terms`: each value, where it comes from, and whether the
    /// served terms use it.
    pub fn json(&self) -> serde_json::Value {
        let inner = self.inner.read().unwrap();
        let used = inner.template.as_deref().map(used).unwrap_or_default();
        let fields: Vec<_> = PLACEHOLDERS
            .iter()
            .map(|(k, _, env)| {
                let env_value = inner.env.get(k).map(|v| v.trim()).filter(|v| !v.is_empty());
                let saved = inner.saved.get(k);
                serde_json::json!({
                    "key": k,
                    "label": label(k),
                    "env": env,
                    "env_value": env_value,
                    "saved": saved,
                    "value": saved.map(String::as_str).or(env_value),
                    "source": if saved.is_some() { "saved" } else if env_value.is_some() { "env" } else { "unset" },
                    "used": used.contains(k) || (*k == "SELLER_NAME" && inner.link.is_some()),
                })
            })
            .collect();
        serde_json::json!({
            "served": inner.template.is_some(),
            "terms_url": inner.link,
            "fields": fields,
        })
    }
}

/// Replace each `{{NAME}}` in `md` with its value, Markdown-escaped so a
/// name shows as written. Fails on an unknown placeholder or an unset one.
pub fn fill(md: &str, vars: &Vars) -> Result<String> {
    let mut out = String::with_capacity(md.len());
    let mut rest = md;
    while let Some(i) = rest.find("{{") {
        out.push_str(&rest[..i]);
        let after = &rest[i + 2..];
        let Some(j) = after.find("}}") else {
            anyhow::bail!("unclosed {{{{ in the terms");
        };
        let name = after[..j].trim();
        let Some((key, flag, env)) = PLACEHOLDERS.iter().find(|(k, ..)| *k == name) else {
            let known: Vec<_> = PLACEHOLDERS.iter().map(|(k, ..)| *k).collect();
            anyhow::bail!(
                "unknown placeholder {{{{{name}}}}} in the terms (known: {})",
                known.join(", ")
            );
        };
        let value = vars.get(key).map(|v| v.trim()).filter(|v| !v.is_empty());
        let Some(value) = value else {
            anyhow::bail!("the terms use {{{{{name}}}}}: set {flag} ({env})");
        };
        out.push_str(&escape_md(value));
        rest = &after[j + 2..];
    }
    out.push_str(rest);
    Ok(out)
}

fn escape_md(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if "\\`*_[]<>#|~".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Markdown terms as a page in the checkout's style.
pub fn render(md: &str) -> String {
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_TABLES);
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    let events = Parser::new_ext(md, opts).map(|e| match e {
        Event::Html(t) | Event::InlineHtml(t) => Event::Text(t),
        e => e,
    });
    let mut body = String::new();
    html::push_html(&mut body, events);
    let title = md
        .lines()
        .find_map(|l| l.strip_prefix("# "))
        .unwrap_or("Terms of sale")
        .trim();
    PAGE.replacen("{{TITLE}}", &escape(title), 1)
        .replacen("{{BODY}}", &body, 1)
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// `/terms`, `/terms/` and [`TEXT_PATH`]; nothing when no terms file is
/// set.
pub fn router(terms: Arc<Terms>) -> axum::Router {
    if !terms.served() {
        return axum::Router::new();
    }
    let text = terms.clone();
    axum::Router::new()
        .route(
            TEXT_PATH,
            get(move || {
                let text = text.clone();
                async move {
                    use axum::http::header;
                    (
                        [
                            (header::CONTENT_TYPE, "text/markdown; charset=utf-8"),
                            (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
                        ],
                        text.text()
                            .map(|t| t.as_str().to_owned())
                            .unwrap_or_default(),
                    )
                }
            }),
        )
        .route("/terms", get(|| async { Redirect::permanent(PATH) }))
        .route(
            PATH,
            get(move || {
                let terms = terms.clone();
                async move {
                    Html(
                        terms
                            .page()
                            .map(|p| p.as_str().to_owned())
                            .unwrap_or_default(),
                    )
                }
            }),
        )
}

const PAGE: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{{TITLE}}</title>
<style>
:root { --bg:#f6f6f4; --surface:#fff; --ink:#1b1b1a; --ink-2:#55534f; --line:rgba(27,27,26,.12); --brand:#e8850c; }
@media (prefers-color-scheme: dark) { :root { --bg:#111110; --surface:#1a1a19; --ink:#f1efea; --ink-2:#b5b2ab; --line:rgba(241,239,234,.14); --brand:#f7931a; } }
* { box-sizing:border-box; }
body { margin:0; background:var(--bg); color:var(--ink); font:16px/1.6 system-ui,-apple-system,"Segoe UI",sans-serif; }
main { max-width:760px; margin:0 auto; padding:32px 16px 64px; }
article { background:var(--surface); border:1px solid var(--line); border-radius:12px; padding:8px 24px 24px; overflow-wrap:anywhere; }
h1 { font-size:28px; line-height:1.25; letter-spacing:-.01em; margin:20px 0 8px; }
h2 { font-size:19px; margin:32px 0 8px; }
p, li { color:var(--ink); }
li { margin:6px 0; }
a { color:var(--brand); }
code { font-size:14px; }
.scroll { overflow-x:auto; }
table { width:100%; border-collapse:collapse; font-size:14px; }
th { text-align:left; color:var(--ink-2); font-size:13px; }
th, td { padding:8px 6px; border-bottom:1px solid var(--line); vertical-align:top; }
@media (max-width:560px) { article { padding:4px 16px 16px; } h1 { font-size:24px; } }
</style>
</head>
<body>
<main><article>
{{BODY}}
</article></main>
</body>
</html>
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_markdown_and_escapes_html() {
        let page = render("# Terms of <sale>\n\nHello **you**. <script>x</script>\n\n| a | b |\n| --- | --- |\n| 1 | 2 |\n");
        assert!(page.contains("<title>Terms of &lt;sale&gt;</title>"));
        assert!(page.contains("<strong>you</strong>"));
        assert!(page.contains("<table>"));
        assert!(!page.contains("<script>"));
        assert!(page.contains("&lt;script&gt;"));
    }

    fn example_vars() -> Vars {
        Vars::from([
            ("SELLER_NAME", "Example Mining, LLC".to_string()),
            (
                "SELLER_ENTITY",
                "a Delaware limited liability company".to_string(),
            ),
            ("GOVERNING_LAW", "the State of Delaware".to_string()),
            (
                "ARBITRATION_RULES",
                "the JAMS Streamlined Arbitration Rules".to_string(),
            ),
            (
                "ARBITRATION_VENUE",
                "New Castle County, Delaware".to_string(),
            ),
            ("CONTACT", "terms@example.com".to_string()),
        ])
    }

    #[test]
    fn shipped_terms_render() {
        let md = include_str!("../../deploy/terms/service-terms.md");
        let page = render(&fill(md, &example_vars()).unwrap());
        assert!(page.contains("<title>Hashu Hashrate Service and Supplier Terms</title>"));
        assert!(page.contains("Example Mining, LLC, a Delaware limited liability company"));
        assert!(page.contains("the laws of the State of Delaware"));
        assert!(page.contains("New Castle County, Delaware"));
        assert!(page.contains("under the JAMS Streamlined Arbitration Rules,"));
        assert!(!page.contains("American Arbitration"));
        assert!(!page.contains("{{"));
        assert!(!page.contains("Pembroke"));
        assert!(!page.contains("Texas"));
    }

    #[tokio::test]
    async fn serves_the_text_to_any_origin() {
        use tower::ServiceExt;
        let t = Arc::new(Terms::default());
        t.configure(
            Some("# T\n\n<b>{{SELLER_NAME}}</b>".into()),
            Some(PATH.into()),
            Vars::from([("SELLER_NAME", "A_B".to_string())]),
        )
        .unwrap();
        let res = router(t)
            .oneshot(
                axum::http::Request::get(TEXT_PATH)
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        let h = res.headers();
        assert_eq!(h["content-type"], "text/markdown; charset=utf-8");
        assert_eq!(h["access-control-allow-origin"], "*");
        let body = axum::body::to_bytes(res.into_body(), 1 << 16)
            .await
            .unwrap();
        assert_eq!(&body[..], b"# T\n\n<b>A\\_B</b>");
    }

    #[tokio::test]
    async fn no_routes_without_a_file() {
        use tower::ServiceExt;
        let res = router(Arc::new(Terms::default()))
            .oneshot(
                axum::http::Request::get(TEXT_PATH)
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), 404);
    }

    #[test]
    fn placeholders_fail_fast() {
        let vars = example_vars();
        assert_eq!(
            fill("By {{ SELLER_NAME }}.", &vars).unwrap(),
            "By Example Mining, LLC."
        );
        // Unset or empty: names the setting.
        let err = fill("{{CONTACT}}", &Vars::new()).unwrap_err().to_string();
        assert!(err.contains("HASHU_TERMS_CONTACT"), "{err}");
        let blank = Vars::from([("CONTACT", "  ".to_string())]);
        assert!(fill("{{CONTACT}}", &blank).is_err());
        // Unknown or unclosed.
        assert!(fill("{{NOPE}}", &vars).is_err());
        assert!(fill("{{SELLER_NAME", &vars).is_err());
        // Values are shown as written, not as Markdown or HTML.
        let odd = Vars::from([("SELLER_NAME", "*Bold* <b>x</b>".to_string())]);
        let page = render(&fill("Hi {{SELLER_NAME}}", &odd).unwrap());
        assert!(page.contains("*Bold* &lt;b&gt;x&lt;/b&gt;"), "{page}");
    }

    #[test]
    fn operator_values_win_and_clear_back_to_the_environment() {
        let t = Terms::default();
        // Saved before start: unknown names reported, blanks skipped.
        let unknown = t.load_saved(&BTreeMap::from([
            ("CONTACT".to_string(), "saved@example.com".to_string()),
            ("SELLER_ENTITY".to_string(), " ".to_string()),
            ("NOPE".to_string(), "x".to_string()),
        ]));
        assert_eq!(unknown, vec!["NOPE".to_string()]);
        let md = "# T\n\nBy {{SELLER_NAME}}, write {{CONTACT}}.".to_string();
        let env = Vars::from([
            ("SELLER_NAME", "Env Co".to_string()),
            ("CONTACT", "env@example.com".to_string()),
        ]);
        assert_eq!(t.effective(&env)["CONTACT"], "saved@example.com");
        t.configure(Some(md), Some(PATH.into()), env).unwrap();
        assert!(t.served());
        assert!(t.page().unwrap().contains("saved@example.com"));
        assert_eq!(
            t.text().unwrap().as_str(),
            "# T\n\nBy Env Co, write saved@example.com."
        );
        assert_eq!(t.seller().unwrap().name, "Env Co");
        assert_eq!(t.seller().unwrap().terms_url.as_deref(), Some(PATH));
        let j = t.json();
        assert_eq!(j["fields"][5]["source"], "saved");
        assert_eq!(j["fields"][5]["env_value"], "env@example.com");
        assert_eq!(j["fields"][0]["used"], true);
        assert_eq!(j["fields"][1]["used"], false);
        assert_eq!(j["fields"][1]["source"], "unset");

        // Changes apply at once; clearing goes back to the environment.
        let set = |pairs: &[(&str, Option<&str>)]| {
            t.set(
                &pairs
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.map(String::from)))
                    .collect(),
            )
        };
        set(&[("SELLER_NAME", Some(" New Co ")), ("CONTACT", None)]).unwrap();
        assert!(t
            .page()
            .unwrap()
            .contains("By New Co, write env@example.com."));
        assert_eq!(t.seller().unwrap().name, "New Co");
        assert_eq!(
            t.saved(),
            BTreeMap::from([("SELLER_NAME".to_string(), "New Co".to_string())])
        );
        // Refused, nothing changed: unknown, too long.
        assert!(set(&[("NOPE", Some("x"))]).is_err());
        assert!(set(&[("CONTACT", Some(&"x".repeat(301)))]).is_err());
        assert_eq!(t.seller().unwrap().name, "New Co");

        // With no environment value, clearing a value the terms use is refused.
        let t = Terms::default();
        t.configure(
            Some("{{CONTACT}}".into()),
            None,
            Vars::from([("CONTACT", "a@example.com".to_string())]),
        )
        .unwrap();
        assert!(t.seller().is_none());
        set_ok(&t, "CONTACT", Some("b@example.com"));
        let t2 = Terms::default();
        t2.configure(Some("{{CONTACT}}".into()), None, Vars::new())
            .unwrap_err();
        // A linked URL needs a seller; a name alone needs no terms.
        let t = Terms::default();
        t.load_saved(&BTreeMap::from([(
            "SELLER_NAME".to_string(),
            "S".to_string(),
        )]));
        t.configure(None, Some("https://example.com/t".into()), Vars::new())
            .unwrap();
        assert!(!t.served());
        let err = t
            .set(&BTreeMap::from([("SELLER_NAME".to_string(), None)]))
            .unwrap_err();
        assert!(err.contains("seller name"), "{err}");
        let t = Terms::default();
        t.configure(Some("{{CONTACT}}".into()), None, Vars::new())
            .unwrap_err();
        t.load_saved(&BTreeMap::from([(
            "CONTACT".to_string(),
            "c@example.com".to_string(),
        )]));
        t.configure(Some("{{CONTACT}}".into()), None, Vars::new())
            .unwrap();
        let err = t
            .set(&BTreeMap::from([(
                "CONTACT".to_string(),
                Some(" ".to_string()),
            )]))
            .unwrap_err();
        assert!(err.contains("Terms contact"), "{err}");
        assert!(t.page().unwrap().contains("c@example.com"));
    }

    fn set_ok(t: &Terms, k: &str, v: Option<&str>) {
        t.set(&BTreeMap::from([(k.to_string(), v.map(String::from))]))
            .unwrap();
        assert!(t.page().unwrap().contains(v.unwrap_or("")));
    }

    #[test]
    fn used_lists_known_placeholders_once() {
        assert_eq!(
            used("{{CONTACT}} {{ SELLER_NAME }} {{CONTACT}} {{NOPE}} {{open"),
            vec!["CONTACT", "SELLER_NAME"]
        );
        assert_eq!(label("NOPE"), "");
    }

    #[test]
    fn empty_or_missing_file_fails() {
        assert!(load(Path::new("/nonexistent/terms.md"), &Vars::new()).is_err());
        let f = tempfile::NamedTempFile::new().unwrap();
        assert!(load(f.path(), &Vars::new()).is_err());
    }
}
