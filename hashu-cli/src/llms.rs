//! `GET /llms.txt` (llmstxt.org): a Markdown summary of this mine for
//! language models and agents, served next to the landing page on every
//! host the mine answers (the mine's own host, the splash domains and the
//! onion host all fall through to the mine in the deploy's Caddyfile).
//!
//! Nothing in it names a deployment. The mine's name and description come
//! from its NUT-06 settings (`HASHU_MINT_NAME`, `HASHU_MINT_DESCRIPTION`),
//! the URL wallets should add is `--mint-url`, and the links use this
//! request's origin, like the landing page's preview tags. Sections for
//! features a mine may leave off (terms, epochs) appear only when they are
//! on, and payment methods are not listed at all: the file points at
//! `/checkout/api/info`, which reports the ones this mine turned on.

use axum::http::{header, HeaderMap};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::Router;
use std::sync::Arc;

const TEMPLATE: &str = include_str!("llms.txt");

/// What the file says about this mine.
#[derive(Clone, Debug, Default)]
pub struct Info {
    /// NUT-06 name.
    pub name: String,
    /// NUT-06 description.
    pub description: String,
    /// `--mint-url`; `None` or empty: this request's origin.
    pub mint_url: Option<String>,
    /// A terms page is served at `/terms/`.
    pub terms: bool,
    /// Epoch-dated issuance is on (`/v1/hashu/epochs`, `/v1/hashu/plan`).
    pub epochs: bool,
}

/// `GET /llms.txt`.
pub fn router(info: Info) -> Router {
    let info = Arc::new(info);
    Router::new().route(
        "/llms.txt",
        get(move |headers: HeaderMap| {
            let info = info.clone();
            async move {
                (
                    [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
                    render(&info, &headers),
                )
                    .into_response()
            }
        }),
    )
}

fn render(info: &Info, headers: &HeaderMap) -> String {
    let origin = crate::landing::origin(headers);
    let mint_url = info
        .mint_url
        .as_deref()
        .map(|u| u.trim().trim_end_matches('/'))
        .filter(|u| !u.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            if origin.is_empty() {
                "this host".to_string()
            } else {
                origin.clone()
            }
        });
    let text = section(TEMPLATE, "TERMS", info.terms);
    let text = section(&text, "EPOCHS", info.epochs);
    text.replace("{{NAME}}", one_line(&info.name, "Hashu mine"))
        .replace(
            "{{DESCRIPTION}}",
            one_line(&info.description, "Chaumian hash vouchers"),
        )
        .replace("{{MINT_URL}}", &mint_url)
        .replace("{{ORIGIN}}", &origin)
}

/// The value on one line (a line break would end the heading or quote),
/// or `fallback` when it is blank.
fn one_line<'a>(value: &'a str, fallback: &'a str) -> &'a str {
    let v = value.lines().next().unwrap_or("").trim();
    if v.is_empty() {
        fallback
    } else {
        v
    }
}

/// Keeps the text between `{{#TAG}}` and `{{/TAG}}` (dropping the markers)
/// or removes it with them.
fn section(text: &str, tag: &str, keep: bool) -> String {
    let (open, close) = (format!("{{{{#{tag}}}}}"), format!("{{{{/{tag}}}}}"));
    let (Some(start), Some(end)) = (text.find(&open), text.find(&close)) else {
        return text.to_string();
    };
    let inner = &text[start + open.len()..end];
    let kept = if keep { inner } else { "" };
    format!("{}{kept}{}", &text[..start], &text[end + close.len()..])
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{HeaderValue, Request, StatusCode};
    use tower::ServiceExt;

    fn host(h: &str) -> HeaderMap {
        let mut m = HeaderMap::new();
        m.insert(header::HOST, HeaderValue::from_str(h).unwrap());
        m
    }

    fn info() -> Info {
        Info {
            name: "Example mine".into(),
            description: "Hashes from example rigs.".into(),
            mint_url: Some("https://mint.example.com/".into()),
            terms: false,
            epochs: false,
        }
    }

    #[test]
    fn names_this_mine_and_links_to_the_request_host() {
        let t = render(&info(), &host("example.org"));
        assert!(t.starts_with("# Example mine\n\n> Hashes from example rigs.\n"));
        assert!(t.contains("Mine URL for Cashu wallets: https://mint.example.com (unit `tih`)"));
        assert!(t.contains("[Checkout](https://example.org/checkout/)"));
        assert!(t.contains("(https://example.org/v1/hashu/hashprice)"));
        assert!(t.contains("(https://example.org/v1/hashu/efficiency)"));
        assert!(!t.contains("{{"), "placeholder left: {t}");
        assert!(!t.contains("hashu.io"));
    }

    #[test]
    fn optional_sections_follow_the_config() {
        let off = render(&info(), &host("example.org"));
        assert!(!off.contains("Terms of service"));
        assert!(!off.contains("## Epochs"));
        assert!(!off.contains("/v1/hashu/epochs"));
        assert!(off.contains("/reliability/): the hardest shares sent to redeemers' pools each hour, signed, posted on Nostr and timestamped with OpenTimestamps\n\n## Cashu API"));

        let on = render(
            &Info {
                terms: true,
                epochs: true,
                ..info()
            },
            &host("example.org"),
        );
        assert!(on.contains("- [Terms of service](https://example.org/terms/)"));
        assert!(on.contains("\n\n## Epochs\n"));
        assert!(on.contains("[Epochs](https://example.org/v1/hashu/epochs)"));
        assert!(on.contains("[Hashrate plan](https://example.org/v1/hashu/plan)"));
        assert!(on.contains("[Ehash reserve](https://example.org/v1/hashu/reserve)"));
        assert!(!on.contains("{{"));
    }

    #[test]
    fn falls_back_to_the_origin_and_safe_names() {
        let i = Info {
            name: "  ".into(),
            description: "line one\n# injected".into(),
            mint_url: Some(" ".into()),
            ..info()
        };
        let t = render(&i, &host("127.0.0.1:8085"));
        assert!(t.starts_with("# Hashu mine\n\n> line one\n"));
        assert!(!t.contains("# injected"));
        assert!(t.contains("Mine URL for Cashu wallets: https://127.0.0.1:8085 "));
        let none = render(
            &Info {
                mint_url: None,
                ..i
            },
            &HeaderMap::new(),
        );
        assert!(none.contains("Mine URL for Cashu wallets: this host "));
        assert!(none.contains("[Checkout](/checkout/)"));
        let blank = render(
            &Info {
                description: String::new(),
                ..info()
            },
            &host("example.org"),
        );
        assert!(blank.contains("> Chaumian hash vouchers\n"));
    }

    #[test]
    fn section_without_markers_is_unchanged() {
        assert_eq!(section("plain", "X", false), "plain");
    }

    #[tokio::test]
    async fn served_as_utf8_text() {
        let res = router(info())
            .oneshot(
                Request::get("/llms.txt")
                    .header("host", "mint.example.com")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            res.headers()[header::CONTENT_TYPE],
            "text/plain; charset=utf-8"
        );
        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = String::from_utf8(body.to_vec()).unwrap();
        assert!(body.contains("[Landing page](https://mint.example.com/)"));
    }
}
