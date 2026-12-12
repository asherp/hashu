//! Public landing page, served by `hashu mint run` at `/` on the mint's
//! HTTP port (next to the Cashu API under `/v1` and the buyer checkout at
//! `/checkout/`). Static HTML; it reads live price and rails from
//! `/checkout/api/info`.
//!
//! The link preview tags (og:image, twitter:image, og:url) need absolute
//! URLs, so `{{ORIGIN}}` in the page becomes this request's origin, taken
//! from its Host and X-Forwarded-Proto (Caddy sets both). No domain is
//! built in.

use axum::http::{header, HeaderMap};
use axum::response::Html;
use axum::routing::get;
use axum::Router;

const PAGE: &str = include_str!("landing.html");

/// `GET /`: the landing page.
pub fn router() -> Router {
    Router::new().route(
        "/",
        get(|headers: HeaderMap| async move { Html(render(&headers)) }),
    )
}

fn render(headers: &HeaderMap) -> String {
    PAGE.replace("{{ORIGIN}}", &origin(headers))
}

/// `https://host[:port]` for this request, or empty (relative URLs) when
/// the Host is missing or holds anything but a plain host name and port.
pub(crate) fn origin(headers: &HeaderMap) -> String {
    let get = |h| headers.get(h).and_then(|v| v.to_str().ok());
    let Some(host) = get(header::HOST.as_str()).filter(|h| valid_host(h)) else {
        return String::new();
    };
    let scheme = match get("x-forwarded-proto") {
        Some("http") => "http",
        _ => "https",
    };
    format!("{scheme}://{host}")
}

fn valid_host(h: &str) -> bool {
    !h.is_empty()
        && h.len() <= 253
        && h.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(*k, HeaderValue::from_str(v).unwrap());
        }
        h
    }

    #[test]
    fn preview_tags_use_the_request_host() {
        let page = render(&headers(&[
            ("host", "mint.example.com"),
            ("x-forwarded-proto", "https"),
        ]));
        assert!(page
            .contains(r#"<meta property="og:image" content="https://mint.example.com/og.png">"#));
        assert!(page
            .contains(r#"<meta name="twitter:image" content="https://mint.example.com/og.png">"#));
        assert!(page.contains(r#"<meta name="twitter:card" content="summary_large_image">"#));
        assert!(!page.contains("{{ORIGIN}}"));
    }

    #[test]
    fn power_card_shows_only_operator_stated_efficiency() {
        let page = render(&HeaderMap::new());
        // Hidden until the mine reports a stated efficiency; never a guess.
        assert!(page.contains(r#"<div class="stat" id="s-power-card" hidden>"#));
        assert!(page.contains("e.basis === 'operator_stated' && e.j_per_th > 0 && e.watts > 0"));
        assert!(page.contains("stated by the operator"));
        assert!(page.contains(r#"href="/v1/hashu/efficiency""#));
    }

    #[test]
    fn plain_http_and_ports_carry_over() {
        let h = headers(&[("host", "127.0.0.1:8085"), ("x-forwarded-proto", "http")]);
        assert_eq!(origin(&h), "http://127.0.0.1:8085");
        assert_eq!(
            origin(&headers(&[("host", "mint.example.com")])),
            "https://mint.example.com"
        );
    }

    #[test]
    fn odd_hosts_fall_back_to_relative_urls() {
        assert_eq!(origin(&HeaderMap::new()), "");
        assert_eq!(origin(&headers(&[("host", "x\"><script>")])), "");
        assert_eq!(origin(&headers(&[("host", "evil.com/path")])), "");
    }
}
