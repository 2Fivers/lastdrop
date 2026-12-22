//! What the providers that ask a web API share: the stored key, the request, what each HTTP status
//! means, and reading numbers out of the JSON answer.
//!
//! A provider keeps only what is its own: its URL and headers, its answer's fields, and a status
//! its service uses for something else (Copilot's 404, OpenCode Go's 403 `EntitlementError`),
//! which it handles before it calls [`body`].

use std::time::Duration;

use jiff::Timestamp;
use lastdrop_core::model::SourceKind;
use lastdrop_core::secret::SecretString;
use serde_json::{Map, Value};

use crate::FetchContext;
use crate::error::FetchError;
use crate::io::{CredentialName, HeaderValue, HttpRequest, HttpResponse, Method};

/// The API key stored under `credential`. None stored is [`FetchError::Auth`] (the flyout's
/// API-key message); a credential store that fails is a passing failure.
pub(crate) fn stored_key(
    ctx: &FetchContext<'_>,
    credential: &CredentialName,
    from: SourceKind,
) -> Result<SecretString, FetchError> {
    match ctx.secrets.get(credential) {
        Ok(Some(key)) if !key.is_empty() => Ok(key),
        Ok(_) => {
            log::info!("{from:?}: no API key stored");
            Err(FetchError::Auth { from })
        }
        Err(e) => {
            log::warn!("{from:?}: cannot read the stored key: {e}");
            Err(FetchError::Transient {
                from,
                detail: "credential store failed".to_owned(),
                retry_after: None,
            })
        }
    }
}

/// `GET url` for JSON, with `secret` in the header `name` (never logged).
pub(crate) fn get(url: &str, name: &str, secret: SecretString, timeout: Duration) -> HttpRequest {
    HttpRequest {
        method: Method::Get,
        url: url.to_owned(),
        headers: vec![
            (name.to_owned(), HeaderValue::Secret(secret)),
            (
                "Accept".to_owned(),
                HeaderValue::Plain("application/json".to_owned()),
            ),
        ],
        body: None,
        timeout,
    }
}

/// Sends the request `build` makes for a timeout: `longest`, or what is left of the fetch's
/// deadline when that is less. Nothing is sent when nothing is left.
///
/// `build` owns the secret it puts in the request, so no copy outlives the request.
pub(crate) fn send(
    ctx: &FetchContext<'_>,
    from: SourceKind,
    longest: Duration,
    build: impl FnOnce(Duration) -> HttpRequest,
) -> Result<HttpResponse, FetchError> {
    let timeout = longest.min(ctx.remaining());
    if timeout.is_zero() {
        return Err(FetchError::timed_out(from));
    }
    let response = ctx
        .http
        .request(&build(timeout))
        .map_err(|e| FetchError::from_http(from, &e))?;
    log::debug!("{from:?}: HTTP {}", response.status);
    Ok(response)
}

/// The body of a 2xx answer, else what the status means:
/// - 401 → Auth: the sign-in or key is no longer valid;
/// - 403 and 429 → RateLimited (ARCHITECTURE "back off on 429/403");
/// - 5xx → Transient;
/// - anything else (a redirect, which is never followed, or another 4xx) → Parse: the endpoint no
///   longer answers as it did, so the scheduler keeps its normal interval instead of retrying
///   hard.
///
/// `Retry-After` is read relative to `now`.
pub(crate) fn body(
    response: &HttpResponse,
    from: SourceKind,
    now: Timestamp,
) -> Result<&[u8], FetchError> {
    match response.status {
        200..=299 => Ok(&response.body),
        401 => Err(FetchError::Auth { from }),
        403 | 429 => Err(FetchError::RateLimited {
            from,
            retry_after: response.retry_after(now),
        }),
        status @ 500..=599 => Err(FetchError::Transient {
            from,
            detail: format!("HTTP {status}"),
            retry_after: response.retry_after(now),
        }),
        status => Err(FetchError::parse(from, format!("HTTP {status}"))),
    }
}

/// A body as JSON.
pub(crate) fn json(body: &[u8], from: SourceKind) -> Result<Value, FetchError> {
    serde_json::from_slice(body).map_err(|_| FetchError::parse(from, "body is not JSON"))
}

/// A body as a JSON object.
pub(crate) fn object(body: &[u8], from: SourceKind) -> Result<Map<String, Value>, FetchError> {
    match json(body, from)? {
        Value::Object(object) => Ok(object),
        _ => Err(FetchError::parse(from, "body is not a JSON object")),
    }
}

/// A finite number: a JSON number, or a number in a string (protobuf-JSON writes 64-bit integers
/// as strings, and some services write amounts that way).
pub(crate) fn number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
    .filter(|n| n.is_finite())
}

/// The [`number`] at `key`.
pub(crate) fn number_in(object: &Map<String, Value>, key: &str) -> Option<f64> {
    number(object.get(key)?)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const FROM: SourceKind = SourceKind::MeshyApi;

    fn status(status: u16) -> Result<Vec<u8>, FetchError> {
        let mut response = HttpResponse::new(status, "{}");
        response
            .headers
            .push(("Retry-After".to_owned(), "30".to_owned()));
        body(&response, FROM, Timestamp::UNIX_EPOCH).map(<[u8]>::to_vec)
    }

    #[test]
    fn every_status_has_one_meaning() {
        let wait = Some(Duration::from_secs(30));
        assert_eq!(status(200), Ok(b"{}".to_vec()));
        assert_eq!(status(204), Ok(b"{}".to_vec()));
        assert_eq!(status(401), Err(FetchError::Auth { from: FROM }));
        for throttled in [403, 429] {
            assert_eq!(
                status(throttled),
                Err(FetchError::RateLimited {
                    from: FROM,
                    retry_after: wait
                })
            );
        }
        for failed in [500, 503, 599] {
            assert_eq!(
                status(failed),
                Err(FetchError::Transient {
                    from: FROM,
                    detail: format!("HTTP {failed}"),
                    retry_after: wait
                })
            );
        }
        for changed in [302, 400, 404, 418] {
            assert_eq!(
                status(changed),
                Err(FetchError::parse(FROM, format!("HTTP {changed}")))
            );
        }
    }

    #[test]
    fn numbers_are_read_from_numbers_and_strings_only() {
        assert_eq!(number(&json!(12.5)), Some(12.5));
        assert_eq!(number(&json!(" 12.5 ")), Some(12.5));
        for other in [
            json!("NaN"),
            json!("inf"),
            json!(""),
            json!(true),
            json!(null),
            json!([1]),
        ] {
            assert_eq!(number(&other), None, "{other}");
        }
    }

    #[test]
    fn a_body_that_is_no_object_is_a_parse_failure() {
        assert_eq!(
            object(b"<html>", FROM),
            Err(FetchError::parse(FROM, "body is not JSON"))
        );
        assert_eq!(
            object(b"[]", FROM),
            Err(FetchError::parse(FROM, "body is not a JSON object"))
        );
    }
}
