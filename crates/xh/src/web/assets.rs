//! The gateway embeds a single copy of each asset. Browser requests can use
//! the compressed bytes directly. Only legacy clients need a decoded copy.
use axum::{
    http::{HeaderMap, HeaderValue, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use std::{io::Read, sync::OnceLock};

pub(super) async fn serve(uri: Uri, headers: HeaderMap) -> Response {
    macro_rules! file {
        ($name:literal) => {
            include_bytes!(concat!(env!("OUT_DIR"), "/", $name)).as_slice()
        };
    }
    let (mime, bytes) = match uri.path() {
        "/" => ("text/html; charset=utf-8", file!("index.html")),
        "/app.js" => return SCRIPT.response(&headers, "text/javascript"),
        "/app.css" => return STYLE.response(&headers, "text/css"),
        "/icon.svg" => ("image/svg+xml", file!("icon.svg")),
        "/manifest.webmanifest" => ("application/manifest+json", file!("manifest.webmanifest")),
        "/sw.js" => ("text/javascript", file!("sw.js")),
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    ([(header::CONTENT_TYPE, mime)], bytes).into_response()
}

static SCRIPT: Asset = Asset::new(include_bytes!(concat!(env!("OUT_DIR"), "/app.js.gz")));
static STYLE: Asset = Asset::new(include_bytes!(concat!(env!("OUT_DIR"), "/app.css.gz")));

struct Asset {
    gzip: &'static [u8],
    plain: OnceLock<Vec<u8>>,
}

impl Asset {
    const fn new(gzip: &'static [u8]) -> Self {
        Self {
            gzip,
            plain: OnceLock::new(),
        }
    }

    fn response(&'static self, headers: &HeaderMap, mime: &'static str) -> Response {
        let mut response = match encoding(headers) {
            Some(true) => ([(header::CONTENT_ENCODING, "gzip")], self.gzip).into_response(),
            Some(false) => self
                .plain
                .get_or_init(|| {
                    let mut bytes = Vec::new();
                    flate2::read::GzDecoder::new(self.gzip)
                        .read_to_end(&mut bytes)
                        .expect("valid embedded Web asset");
                    bytes
                })
                .as_slice()
                .into_response(),
            None => StatusCode::NOT_ACCEPTABLE.into_response(),
        };
        response
            .headers_mut()
            .insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
        response
            .headers_mut()
            .insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
        response
    }
}

// Explicit preferences take precedence over '*'. With no header keep the
// original unencoded response for clients that don't decode gzip.
fn encoding(headers: &HeaderMap) -> Option<bool> {
    let (mut gzip, mut identity, mut wildcard) = (None, None, None);
    for value in headers.get_all(header::ACCEPT_ENCODING) {
        for item in value.to_str().unwrap_or_default().split(',') {
            let (name, params) = item.split_once(';').unwrap_or((item, ""));
            let name = name.trim();
            let preference = if name.eq_ignore_ascii_case("gzip") {
                &mut gzip
            } else if name.eq_ignore_ascii_case("identity") {
                &mut identity
            } else if name == "*" {
                &mut wildcard
            } else {
                continue;
            };
            *preference = Some(if params.is_empty() {
                1.0
            } else {
                params
                    .split_once('=')
                    .filter(|(key, _)| key.trim().eq_ignore_ascii_case("q"))
                    .and_then(|(_, value)| value.trim().parse::<f32>().ok())
                    .filter(|q| (0.0..=1.0).contains(q))
                    .unwrap_or(0.0)
            });
        }
    }
    let gzip = gzip.or(wildcard).unwrap_or(0.0);
    if gzip > 0.0 && gzip >= identity.unwrap_or(0.0) {
        Some(true)
    } else if identity == Some(0.0) || (identity.is_none() && wildcard == Some(0.0)) {
        None
    } else {
        Some(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_negotiation_respects_exclusions_and_multiple_headers() {
        let mut headers = HeaderMap::new();
        assert_eq!(encoding(&headers), Some(false));
        for (value, expected) in [
            ("br, GZip; q=0.7", Some(true)),
            ("gzip;q=0.0, *", Some(false)),
            ("gzip;q=invalid", Some(false)),
            ("identity;q=1, gzip;q=0.5", Some(false)),
            ("*;q=0", None),
            ("gzip;q=0, identity;q=0", None),
            ("br, *", Some(true)),
        ] {
            headers.insert(header::ACCEPT_ENCODING, HeaderValue::from_static(value));
            assert_eq!(encoding(&headers), expected, "{value}");
        }
        headers.append(
            header::ACCEPT_ENCODING,
            HeaderValue::from_static("gzip;q=0"),
        );
        assert_eq!(encoding(&headers), Some(false));
    }
}
