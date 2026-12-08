//! Discovery, registration, authorization URL and token-endpoint flows.

use crate::error::{McpError, Result};
use crate::oauth::{Pkce, TokenSet};
use crate::util::{Url, form_encode, percent_encode};
use ouro_core::Clock;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::Read;
use std::time::Duration;

const MAX_BODY: u64 = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
pub struct ProtectedResourceMetadata {
    #[serde(default)]
    pub resource: String,
    #[serde(default)]
    pub authorization_servers: Vec<String>,
    #[serde(default)]
    pub scopes_supported: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
pub struct AuthorizationServerMetadata {
    pub issuer: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    #[serde(default)]
    pub registration_endpoint: Option<String>,
    #[serde(default)]
    pub scopes_supported: Vec<String>,
    #[serde(default)]
    pub code_challenge_methods_supported: Vec<String>,
    #[serde(default)]
    pub client_id_metadata_document_supported: bool,
}

impl AuthorizationServerMetadata {
    pub fn supports_pkce_s256(&self) -> bool {
        self.code_challenge_methods_supported
            .iter()
            .any(|m| m == "S256")
    }

    /// The server accepts an HTTPS URL as `client_id` pointing at a client metadata document.
    pub fn supports_client_id_metadata_document(&self) -> bool {
        self.client_id_metadata_document_supported
    }

    pub fn supports_dynamic_registration(&self) -> bool {
        self.registration_endpoint.is_some()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ClientRegistration {
    pub client_name: String,
    pub redirect_uris: Vec<String>,
    pub grant_types: Vec<String>,
    pub response_types: Vec<String>,
    pub token_endpoint_auth_method: String,
}

impl ClientRegistration {
    /// A public client using the authorization-code flow with refresh tokens.
    pub fn public_client(name: &str, redirect_uri: &str) -> Self {
        Self {
            client_name: name.into(),
            redirect_uris: vec![redirect_uri.into()],
            grant_types: vec!["authorization_code".into(), "refresh_token".into()],
            response_types: vec!["code".into()],
            token_endpoint_auth_method: "none".into(),
        }
    }
}

#[derive(Clone, PartialEq, Deserialize)]
pub struct RegisteredClient {
    pub client_id: String,
    #[serde(default)]
    pub client_secret: Option<String>,
}

impl std::fmt::Debug for RegisteredClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RegisteredClient")
            .field("client_id", &self.client_id)
            .finish_non_exhaustive()
    }
}

/// Everything the token endpoint needs besides the grant itself.
#[derive(Clone, PartialEq)]
pub struct TokenEndpoint {
    pub url: String,
    pub client_id: String,
    pub client_secret: Option<String>,
    /// RFC 8707 resource indicator: the MCP server URL.
    pub resource: Option<String>,
}

#[derive(Debug, Clone)]
pub struct AuthorizationRequest<'a> {
    pub client_id: &'a str,
    pub redirect_uri: &'a str,
    pub scopes: &'a [String],
    pub state: &'a str,
    pub resource: &'a str,
    pub pkce: &'a Pkce,
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(15))
        .redirects(0)
        .build()
}

fn is_private_or_metadata_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || (o[0] == 100 && (o[1] & 0xc0) == 64)
                || o[0] == 0
                || o[0] >= 240
        }
        std::net::IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_private_or_metadata_ip(std::net::IpAddr::V4(v4));
            }
            let s = v6.segments();
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (s[0] & 0xfe00) == 0xfc00
                || (s[0] & 0xffc0) == 0xfe80
        }
    }
}

/// Endpoints must be HTTPS; plain HTTP loopback is accepted ONLY when `allow_loopback` is true
/// (when the MCP resource / issuer itself is on loopback). Remote HTTPS flows reject loopback,
/// internal hostnames, and private/link-local/metadata IP literals to prevent OAuth SSRF.
fn ensure_secure_for(url: &str, allow_loopback: bool) -> Result<Url> {
    let Some(u) = Url::parse(url) else {
        return Err(McpError::Oauth(format!(
            "refusing invalid endpoint `{url}`"
        )));
    };
    if allow_loopback && u.is_loopback() {
        return Ok(u);
    }
    if u.scheme != "https" {
        return Err(McpError::Oauth(format!(
            "refusing insecure endpoint `{url}`"
        )));
    }
    let lowered = u.host.to_ascii_lowercase();
    if u.is_loopback()
        || lowered.ends_with(".localhost")
        || lowered == "metadata.google.internal"
        || lowered.ends_with(".internal")
    {
        return Err(McpError::Oauth(format!(
            "refusing loopback or internal OAuth endpoint `{url}`"
        )));
    }
    if let Ok(ip) = u.host.trim_matches(['[', ']']).parse::<std::net::IpAddr>()
        && is_private_or_metadata_ip(ip)
    {
        return Err(McpError::Oauth(format!(
            "refusing private or metadata OAuth endpoint `{url}`"
        )));
    }
    Ok(u)
}

fn ensure_secure(url: &str) -> Result<Url> {
    let is_loopback = Url::parse(url).is_some_and(|u| u.is_loopback());
    ensure_secure_for(url, is_loopback)
}

fn read_json(result: std::result::Result<ureq::Response, ureq::Error>) -> Result<Value> {
    match result {
        Ok(resp) if resp.status() >= 300 => Err(McpError::Oauth(format!(
            "unexpected status {}",
            resp.status()
        ))),
        Ok(resp) => {
            let mut body = String::new();
            resp.into_reader()
                .take(MAX_BODY)
                .read_to_string(&mut body)
                .map_err(|e| McpError::Oauth(format!("cannot read response: {e}")))?;
            serde_json::from_str(&body)
                .map_err(|e| McpError::Oauth(format!("response is not JSON: {e}")))
        }
        Err(ureq::Error::Status(code, resp)) => {
            let detail = resp
                .into_string()
                .ok()
                .and_then(|b| serde_json::from_str::<Value>(&b).ok())
                .and_then(|v| {
                    let err = v.get("error")?.as_str()?.to_string();
                    let desc = v.get("error_description").and_then(Value::as_str);
                    Some(match desc {
                        Some(d) => format!("{err}: {d}"),
                        None => err,
                    })
                })
                .unwrap_or_default();
            Err(McpError::Oauth(
                format!("http {code} {detail}").trim_end().to_string(),
            ))
        }
        Err(e) => Err(McpError::Oauth(format!("request failed: {e}"))),
    }
}

fn get_json(url: &str, allow_loopback: bool) -> Result<Value> {
    ensure_secure_for(url, allow_loopback)?;
    read_json(agent().get(url).set("Accept", "application/json").call())
}

fn extract_param(header: &str, name: &str) -> Option<String> {
    let lower = header.to_ascii_lowercase();
    let mut from = 0;
    while let Some(pos) = lower[from..].find(name) {
        let start = from + pos;
        let after = start + name.len();
        let boundary = start == 0 || !lower.as_bytes()[start - 1].is_ascii_alphanumeric();
        if boundary && header[after..].starts_with('=') {
            let rest = &header[after + 1..];
            return Some(match rest.strip_prefix('"') {
                Some(q) => q.split('"').next().unwrap_or("").to_string(),
                None => rest.split([',', ' ']).next().unwrap_or("").to_string(),
            });
        }
        from = after;
    }
    None
}

/// The `resource_metadata` URL a 401's `WWW-Authenticate: Bearer ...` challenge points at.
pub fn parse_resource_metadata_url(www_authenticate: &str) -> Option<String> {
    extract_param(www_authenticate, "resource_metadata").filter(|s| !s.is_empty())
}

/// The `scope` the challenge asks for, if any.
pub fn parse_challenge_scopes(www_authenticate: &str) -> Vec<String> {
    extract_param(www_authenticate, "scope")
        .map(|s| s.split_whitespace().map(String::from).collect())
        .unwrap_or_default()
}

/// Scopes to request: the challenge's, else everything the resource advertises, else none.
pub fn choose_scopes(
    www_authenticate: Option<&str>,
    resource: &ProtectedResourceMetadata,
) -> Vec<String> {
    let from_challenge = www_authenticate
        .map(parse_challenge_scopes)
        .unwrap_or_default();
    if from_challenge.is_empty() {
        resource.scopes_supported.clone()
    } else {
        from_challenge
    }
}

/// RFC 9728 well-known locations for a resource URL, most specific first.
pub fn protected_resource_metadata_urls(resource_url: &str) -> Vec<String> {
    let Some(u) = Url::parse(resource_url) else {
        return Vec::new();
    };
    let base = u.with_path("/.well-known/oauth-protected-resource");
    let path = u.path.trim_end_matches('/');
    let mut urls = Vec::new();
    if !path.is_empty() {
        urls.push(format!("{base}{path}"));
    }
    urls.push(base);
    urls
}

pub fn discover_protected_resource(
    resource_url: &str,
    www_authenticate: Option<&str>,
) -> Result<ProtectedResourceMetadata> {
    let allow_loopback = Url::parse(resource_url).is_some_and(|u| u.is_loopback());
    let mut candidates: Vec<String> = www_authenticate
        .and_then(parse_resource_metadata_url)
        .into_iter()
        .collect();
    candidates.extend(protected_resource_metadata_urls(resource_url));
    let mut last = McpError::Oauth("no protected resource metadata location".into());
    for url in candidates {
        match get_json(&url, allow_loopback).and_then(|v| {
            serde_json::from_value::<ProtectedResourceMetadata>(v)
                .map_err(|e| McpError::Oauth(format!("bad protected resource metadata: {e}")))
        }) {
            Ok(meta) if !meta.authorization_servers.is_empty() => return Ok(meta),
            Ok(_) => last = McpError::Oauth("resource lists no authorization servers".into()),
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// RFC 8414 then OpenID Connect discovery locations for an issuer.
pub fn authorization_server_metadata_urls(issuer: &str) -> Vec<String> {
    let Some(u) = Url::parse(issuer) else {
        return Vec::new();
    };
    let path = u.path.trim_end_matches('/');
    vec![
        format!(
            "{}/.well-known/oauth-authorization-server{path}",
            u.origin()
        ),
        format!("{}/.well-known/openid-configuration{path}", u.origin()),
        format!("{}{path}/.well-known/openid-configuration", u.origin()),
    ]
}

pub fn discover_authorization_server(issuer: &str) -> Result<AuthorizationServerMetadata> {
    let allow_loopback = Url::parse(issuer).is_some_and(|u| u.is_loopback());
    let mut last = McpError::Oauth(format!("cannot discover authorization server `{issuer}`"));
    for url in authorization_server_metadata_urls(issuer) {
        let meta = match get_json(&url, allow_loopback).and_then(|v| {
            serde_json::from_value::<AuthorizationServerMetadata>(v)
                .map_err(|e| McpError::Oauth(format!("bad authorization server metadata: {e}")))
        }) {
            Ok(m) => m,
            Err(e) => {
                last = e;
                continue;
            }
        };
        if meta.issuer.trim_end_matches('/') != issuer.trim_end_matches('/') {
            last = McpError::Oauth("issuer in metadata does not match the requested issuer".into());
            continue;
        }
        for endpoint in [&meta.authorization_endpoint, &meta.token_endpoint] {
            ensure_secure_for(endpoint, allow_loopback)?;
        }
        if let Some(reg) = &meta.registration_endpoint {
            ensure_secure_for(reg, allow_loopback)?;
        }
        return Ok(meta);
    }
    Err(last)
}

/// RFC 7591 dynamic client registration.
pub fn register_client(
    meta: &AuthorizationServerMetadata,
    registration: &ClientRegistration,
) -> Result<RegisteredClient> {
    let allow_loopback = Url::parse(&meta.issuer).is_some_and(|u| u.is_loopback());
    let endpoint = meta
        .registration_endpoint
        .as_deref()
        .ok_or_else(|| McpError::Oauth("server offers no registration endpoint".into()))?;
    ensure_secure_for(endpoint, allow_loopback)?;
    let body = serde_json::to_string(registration)
        .map_err(|e| McpError::Oauth(format!("cannot encode registration: {e}")))?;
    let value = read_json(
        agent()
            .post(endpoint)
            .set("Content-Type", "application/json")
            .set("Accept", "application/json")
            .send_string(&body),
    )?;
    serde_json::from_value(value)
        .map_err(|e| McpError::Oauth(format!("bad registration response: {e}")))
}

pub fn authorization_url(
    meta: &AuthorizationServerMetadata,
    req: &AuthorizationRequest<'_>,
) -> Result<String> {
    if !meta.supports_pkce_s256() {
        return Err(McpError::Oauth(
            "authorization server does not advertise PKCE S256".into(),
        ));
    }
    ensure_secure(&meta.authorization_endpoint)?;
    let scope = req.scopes.join(" ");
    let mut params = vec![
        ("response_type", "code"),
        ("client_id", req.client_id),
        ("redirect_uri", req.redirect_uri),
        ("state", req.state),
        ("code_challenge", req.pkce.challenge.as_str()),
        ("code_challenge_method", "S256"),
        ("resource", req.resource),
    ];
    if !scope.is_empty() {
        params.push(("scope", scope.as_str()));
    }
    let sep = if meta.authorization_endpoint.contains('?') {
        '&'
    } else {
        '?'
    };
    Ok(format!(
        "{}{sep}{}",
        meta.authorization_endpoint,
        form_encode(&params)
    ))
}

fn post_token(
    endpoint: &TokenEndpoint,
    grant: &[(&str, &str)],
    clock: &dyn Clock,
) -> Result<TokenSet> {
    ensure_secure(&endpoint.url)?;
    let mut params: Vec<(&str, &str)> = grant.to_vec();
    params.push(("client_id", &endpoint.client_id));
    if let Some(secret) = &endpoint.client_secret {
        params.push(("client_secret", secret));
    }
    if let Some(resource) = &endpoint.resource {
        params.push(("resource", resource));
    }
    let value = read_json(
        agent()
            .post(&endpoint.url)
            .set("Content-Type", "application/x-www-form-urlencoded")
            .set("Accept", "application/json")
            .send_string(&form_encode(&params)),
    )?;
    parse_token_response(&value, clock)
}

fn parse_token_response(value: &Value, clock: &dyn Clock) -> Result<TokenSet> {
    let access_token = value
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
        .ok_or_else(|| McpError::Oauth("token response has no access_token".into()))?;
    let token_type = value
        .get("token_type")
        .and_then(Value::as_str)
        .unwrap_or("Bearer");
    if !token_type.eq_ignore_ascii_case("bearer") {
        return Err(McpError::Oauth(format!(
            "unsupported token type `{token_type}`"
        )));
    }
    let text = |k: &str| value.get(k).and_then(Value::as_str).map(String::from);
    Ok(TokenSet {
        access_token: access_token.to_string(),
        token_type: "Bearer".into(),
        refresh_token: text("refresh_token"),
        expires_at_ms: value
            .get("expires_in")
            .and_then(Value::as_u64)
            .map(|s| clock.now_ms() + s.saturating_mul(1000)),
        scope: text("scope"),
    })
}

pub fn exchange_code(
    endpoint: &TokenEndpoint,
    code: &str,
    redirect_uri: &str,
    pkce_verifier: &str,
    clock: &dyn Clock,
) -> Result<TokenSet> {
    post_token(
        endpoint,
        &[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", redirect_uri),
            ("code_verifier", pkce_verifier),
        ],
        clock,
    )
}

/// Refreshes an access token; a server that does not rotate refresh tokens keeps the old one.
pub fn refresh_access_token(
    endpoint: &TokenEndpoint,
    refresh_token: &str,
    clock: &dyn Clock,
) -> Result<TokenSet> {
    let mut tokens = post_token(
        endpoint,
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
        ],
        clock,
    )?;
    if tokens.refresh_token.is_none() {
        tokens.refresh_token = Some(refresh_token.to_string());
    }
    Ok(tokens)
}

/// Parses the `code`/`state` from a redirect query, rejecting a mismatched `state` or an
/// authorization error.
pub fn parse_redirect(query: &str, expected_state: &str) -> Result<String> {
    let pairs = crate::util::form_decode(query);
    let get = |k: &str| pairs.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
    if let Some(err) = get("error") {
        return Err(McpError::Oauth(format!(
            "authorization failed: {}",
            percent_encode(err)
        )));
    }
    if get("state") != Some(expected_state) {
        return Err(McpError::Oauth(
            "state mismatch in authorization redirect".into(),
        ));
    }
    get("code")
        .map(String::from)
        .ok_or_else(|| McpError::Oauth("authorization redirect has no code".into()))
}

pub fn client_metadata_document(client_id_url: &str, name: &str, redirect_uri: &str) -> Value {
    json!({
        "client_id": client_id_url,
        "client_name": name,
        "redirect_uris": [redirect_uri],
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": "none",
    })
}
