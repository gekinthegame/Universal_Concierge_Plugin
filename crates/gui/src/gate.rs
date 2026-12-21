//! Phase D: privacy mutations behind the loopback security gate.

use super::*;

/// The minimal request facts the gate and mutation router need.
pub(super) struct ParsedRequest {
    pub(super) method: String,
    pub(super) target: String,
    pub(super) headers: HashMap<String, String>,
    pub(super) body: String,
}

impl ParsedRequest {
    pub(super) fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }
}

fn loopback_authority(authority: &str) -> Option<(String, u16)> {
    let parsed = url::Url::parse(&format!("http://{authority}")).ok()?;
    if parsed.username() != ""
        || parsed.password().is_some()
        || parsed.path() != "/"
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return None;
    }
    let host = parsed
        .host_str()?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    if !matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1") {
        return None;
    }
    Some((host, parsed.port_or_known_default()?))
}

fn loopback_origin_authority(origin: &str) -> Option<(String, u16)> {
    let parsed = url::Url::parse(origin).ok()?;
    if parsed.scheme() != "http"
        || parsed.username() != ""
        || parsed.password().is_some()
        || parsed.path() != "/"
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return None;
    }
    let host = parsed
        .host_str()?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    if !matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1") {
        return None;
    }
    Some((host, parsed.port_or_known_default()?))
}

/// The loopback security gate. Returns `Some(rejection)` to refuse, `None` to
/// allow. Reads (`GET`/`HEAD`) need only a loopback `Host` (DNS-rebinding
/// defense). Mutations (`POST`) additionally require a loopback `Origin` and a
/// matching CSRF token in a custom header — neither of which a cross-origin page
/// can supply without a CORS preflight this server never answers.
pub(super) fn loopback_gate(request: &ParsedRequest, csrf_token: &str) -> Option<Response> {
    // HTTP/1.1 requires Host. Fail closed if it is absent or non-loopback.
    let Some(host) = request.header("host").and_then(loopback_authority) else {
        return Some(Response::forbidden());
    };
    if request.method == "GET" || request.method == "HEAD" {
        return None;
    }
    if request.method != "POST" {
        return Some(Response::method_not_allowed());
    }
    // Mutations require a configured token (empty => mutations disabled).
    if csrf_token.is_empty() {
        return Some(Response::forbidden());
    }
    if request
        .header("origin")
        .and_then(loopback_origin_authority)
        .as_ref()
        != Some(&host)
    {
        return Some(Response::forbidden());
    }
    // Constant-ish comparison is unnecessary here (the token is per-process and
    // not a long-lived secret), but require an exact match.
    if request.header("x-csrf-token") != Some(csrf_token) {
        return Some(Response::forbidden());
    }
    if request
        .header("content-type")
        .and_then(|value| value.split(';').next())
        .map(str::trim)
        .is_none_or(|content_type| !content_type.eq_ignore_ascii_case("application/json"))
    {
        return Some(Response::unsupported_media_type());
    }
    None
}
