#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use common::{Response, Script, init_result};
use ouro_core::{ManualClock, SeqRng};
use ouro_mcp::{
    AuthorizationRequest, AuthorizationServerMetadata, BearerSource, Client, ClientOptions,
    ClientRegistration, DefaultHandler, HttpTransport, HttpTransportOptions, McpError,
    MemoryTokenStore, Pkce, ProtectedResourceMetadata, TokenEndpoint, TokenKey, TokenProvider,
    TokenSet, TokenStore, authorization_url, choose_scopes, discover_authorization_server,
    discover_protected_resource, exchange_code, parse_redirect, parse_resource_metadata_url,
    refresh_access_token, register_client,
};
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// A loopback authorization server: metadata, registration and a token endpoint.
fn auth_server() -> Script {
    let counter = Arc::new(AtomicUsize::new(0));
    let slot = Arc::new(std::sync::Mutex::new(String::new()));
    let holder = Arc::clone(&slot);
    let script = Script::start(move |req| {
        let base = holder.lock().unwrap().clone();
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/.well-known/oauth-protected-resource") => Response::json(
                200,
                &json!({"resource": format!("{base}/mcp"), "authorization_servers": [base],
                        "scopes_supported": ["read", "write"]}),
            ),
            ("GET", "/.well-known/oauth-authorization-server") => Response::json(
                200,
                &json!({"issuer": base,
                        "authorization_endpoint": format!("{base}/authorize"),
                        "token_endpoint": format!("{base}/token"),
                        "registration_endpoint": format!("{base}/register"),
                        "code_challenge_methods_supported": ["S256"],
                        "client_id_metadata_document_supported": true}),
            ),
            ("POST", "/register") => Response::json(
                201,
                &json!({"client_id": "client-123", "redirect_uris": req.json()["redirect_uris"]}),
            ),
            ("POST", "/token") => match req.field("grant_type").as_deref() {
                Some("authorization_code") if req.field("code").as_deref() == Some("good-code") => {
                    Response::json(
                        200,
                        &json!({"access_token": "at-1", "token_type": "Bearer",
                                "refresh_token": "rt-1", "expires_in": 3600, "scope": "read"}),
                    )
                }
                Some("refresh_token") if req.field("refresh_token").as_deref() == Some("rt-1") => {
                    let n = counter.fetch_add(1, Ordering::SeqCst) + 1;
                    Response::json(
                        200,
                        &json!({"access_token": format!("at-refreshed-{n}"), "token_type": "bearer",
                                "expires_in": 60}),
                    )
                }
                _ => Response::json(
                    400,
                    &json!({"error": "invalid_grant", "error_description": "nope"}),
                ),
            },
            _ => Response::empty(404),
        }
    });
    *slot.lock().unwrap() = format!("http://{}", script.addr);
    script
}

fn base(script: &Script) -> String {
    format!("http://{}", script.addr)
}

#[test]
fn discovery_registration_authorization_url_and_exchange() {
    let script = auth_server();
    let resource_url = script.url("/mcp");
    let challenge = format!(
        "Bearer resource_metadata=\"{}\", scope=\"read write\"",
        script.url("/.well-known/oauth-protected-resource")
    );
    assert_eq!(
        parse_resource_metadata_url(&challenge).unwrap(),
        script.url("/.well-known/oauth-protected-resource")
    );
    let resource = discover_protected_resource(&resource_url, Some(&challenge)).unwrap();
    assert_eq!(resource.authorization_servers, [base(&script)]);
    assert_eq!(
        choose_scopes(Some(&challenge), &resource),
        ["read", "write"]
    );
    let fallback = discover_protected_resource(&resource_url, None).unwrap();
    assert_eq!(fallback, resource);

    let meta = discover_authorization_server(&resource.authorization_servers[0]).unwrap();
    assert!(meta.supports_pkce_s256());
    assert!(meta.supports_client_id_metadata_document());
    assert!(meta.supports_dynamic_registration());

    let redirect = "http://127.0.0.1:8123/callback";
    let client =
        register_client(&meta, &ClientRegistration::public_client("Ouro", redirect)).unwrap();
    assert_eq!(client.client_id, "client-123");
    script.with_requests(|r| {
        let reg = r.iter().find(|q| q.path == "/register").unwrap().json();
        assert_eq!(reg["token_endpoint_auth_method"], "none");
        assert_eq!(reg["redirect_uris"][0], redirect);
    });

    let pkce = Pkce::generate(&SeqRng::default());
    let scopes = vec!["read".to_string(), "write".to_string()];
    let url = authorization_url(
        &meta,
        &AuthorizationRequest {
            client_id: &client.client_id,
            redirect_uri: redirect,
            scopes: &scopes,
            state: "st4te",
            resource: &resource_url,
            pkce: &pkce,
        },
    )
    .unwrap();
    let (path, query) = url.split_once('?').unwrap();
    assert_eq!(path, format!("{}/authorize", base(&script)));
    let q = |k: &str| {
        query
            .split('&')
            .find_map(|p| p.strip_prefix(&format!("{k}=")))
            .unwrap()
            .to_string()
    };
    assert_eq!(q("response_type"), "code");
    assert_eq!(q("client_id"), "client-123");
    assert_eq!(q("state"), "st4te");
    assert_eq!(q("code_challenge"), pkce.challenge);
    assert_eq!(q("code_challenge_method"), "S256");
    assert_eq!(q("scope"), "read%20write");
    assert!(q("resource").contains("%2Fmcp"));
    assert!(q("redirect_uri").contains("%3A8123%2Fcallback"));

    assert_eq!(
        parse_redirect("code=good-code&state=st4te", "st4te").unwrap(),
        "good-code"
    );
    assert!(parse_redirect("code=x&state=other", "st4te").is_err());
    assert!(parse_redirect("error=access_denied&state=st4te", "st4te").is_err());
    assert!(parse_redirect("state=st4te", "st4te").is_err());

    let clock = ManualClock::new(1_000);
    let endpoint = TokenEndpoint {
        url: meta.token_endpoint.clone(),
        client_id: client.client_id,
        client_secret: None,
        resource: Some(resource_url.clone()),
    };
    let tokens = exchange_code(&endpoint, "good-code", redirect, &pkce.verifier, &clock).unwrap();
    assert_eq!(tokens.access_token, "at-1");
    assert_eq!(tokens.refresh_token.as_deref(), Some("rt-1"));
    assert_eq!(tokens.expires_at_ms, Some(1_000 + 3_600_000));
    script.with_requests(|r| {
        let t = r.iter().find(|q| q.path == "/token").unwrap();
        assert_eq!(
            t.field("code_verifier").as_deref(),
            Some(pkce.verifier.as_str())
        );
        assert_eq!(t.field("resource").as_deref(), Some(resource_url.as_str()));
        assert_eq!(t.field("redirect_uri").as_deref(), Some(redirect));
        assert_eq!(t.field("client_id").as_deref(), Some("client-123"));
        assert!(t.field("client_secret").is_none());
    });
    let err = exchange_code(&endpoint, "bad", redirect, &pkce.verifier, &clock).unwrap_err();
    assert!(
        matches!(&err, McpError::Oauth(m) if m.contains("invalid_grant")),
        "{err:?}"
    );

    let refreshed = refresh_access_token(&endpoint, "rt-1", &clock).unwrap();
    assert_eq!(refreshed.refresh_token.as_deref(), Some("rt-1"));
}

#[test]
fn metadata_validation_refuses_unsafe_servers() {
    let meta = AuthorizationServerMetadata {
        issuer: "https://a.example".into(),
        authorization_endpoint: "http://a.example/authorize".into(),
        token_endpoint: "https://a.example/token".into(),
        code_challenge_methods_supported: vec!["S256".into()],
        ..AuthorizationServerMetadata::default()
    };
    let pkce = Pkce::generate(&SeqRng::default());
    let req = |pkce: &Pkce| {
        authorization_url(
            &meta,
            &AuthorizationRequest {
                client_id: "c",
                redirect_uri: "http://127.0.0.1/cb",
                scopes: &[],
                state: "s",
                resource: "https://r.example/mcp",
                pkce,
            },
        )
    };
    assert!(req(&pkce).is_err(), "plain-http authorization endpoint");
    let no_pkce = AuthorizationServerMetadata {
        authorization_endpoint: "https://a.example/authorize".into(),
        code_challenge_methods_supported: vec!["plain".into()],
        ..meta.clone()
    };
    let r = authorization_url(
        &no_pkce,
        &AuthorizationRequest {
            client_id: "c",
            redirect_uri: "http://127.0.0.1/cb",
            scopes: &[],
            state: "s",
            resource: "https://r.example/mcp",
            pkce: &pkce,
        },
    );
    assert!(r.is_err(), "server without S256");
    let resource = ProtectedResourceMetadata {
        scopes_supported: vec!["a".into()],
        ..ProtectedResourceMetadata::default()
    };
    assert_eq!(choose_scopes(None, &resource), ["a"]);
}

#[test]
fn issuer_mismatch_is_rejected() {
    let script = Script::start(|_| {
        Response::json(
            200,
            &json!({"issuer": "https://other.example", "authorization_endpoint": "https://other.example/a",
                    "token_endpoint": "https://other.example/t"}),
        )
    });
    assert!(discover_authorization_server(&base(&script)).is_err());
}

fn expired(clock_ms: u64) -> TokenSet {
    TokenSet {
        access_token: "stale".into(),
        token_type: "Bearer".into(),
        refresh_token: Some("rt-1".into()),
        expires_at_ms: Some(clock_ms),
        scope: None,
    }
}

fn provider(
    script: &Script,
    store: Arc<MemoryTokenStore>,
    clock: Arc<ManualClock>,
) -> TokenProvider {
    TokenProvider::new(
        TokenKey::new("srv", &base(script)),
        store,
        TokenEndpoint {
            url: script.url("/token"),
            client_id: "client-123".into(),
            client_secret: None,
            resource: None,
        },
        clock,
    )
}

#[test]
fn provider_refreshes_when_expiring_and_forgets_on_failure() {
    let script = auth_server();
    let store = Arc::new(MemoryTokenStore::new());
    let clock = Arc::new(ManualClock::new(10_000));
    let key = TokenKey::new("srv", &base(&script));
    let p = provider(&script, Arc::clone(&store), Arc::clone(&clock));
    assert_eq!(p.token().unwrap(), None);

    store.put(
        &key,
        TokenSet {
            expires_at_ms: Some(10_000 + 3_600_000),
            access_token: "fresh".into(),
            ..expired(0)
        },
    );
    assert_eq!(p.token().unwrap().as_deref(), Some("fresh"));
    assert_eq!(script.count("POST"), 0);

    clock.advance(3_600_000 - 29_000);
    assert_eq!(p.token().unwrap().as_deref(), Some("at-refreshed-1"));
    assert_eq!(store.get(&key).unwrap().access_token, "at-refreshed-1");
    assert_eq!(p.token().unwrap().as_deref(), Some("at-refreshed-1"));
    assert_eq!(script.count("POST"), 1);

    assert_eq!(p.refresh().unwrap().as_deref(), Some("at-refreshed-2"));

    store.put(
        &key,
        TokenSet {
            refresh_token: Some("revoked".into()),
            ..expired(0)
        },
    );
    assert!(p.token().is_err());
    assert!(
        store.get(&key).is_none(),
        "a failed refresh drops the tokens"
    );

    store.put(
        &key,
        TokenSet {
            refresh_token: None,
            ..expired(0)
        },
    );
    assert_eq!(p.token().unwrap(), None);
}

#[test]
fn token_debug_never_prints_secrets() {
    let t = format!("{:?}", expired(0));
    assert!(!t.contains("stale") && !t.contains("rt-1"));
}

#[test]
fn http_transport_uses_provider_and_refreshes_on_401() {
    let auth = auth_server();
    let resource = Script::start(|req| {
        if req.header("authorization") != Some("Bearer at-refreshed-1") {
            return Response::empty(401).header("WWW-Authenticate", "Bearer");
        }
        let body = req.json();
        match body["method"].as_str() {
            Some("initialize") => Response::json(200, &init_result(&body["id"])),
            _ => Response::empty(202),
        }
    });
    let store = Arc::new(MemoryTokenStore::new());
    let clock = Arc::new(ManualClock::new(0));
    store.put(
        &TokenKey::new("srv", &base(&auth)),
        TokenSet {
            access_token: "revoked-at-server".into(),
            expires_at_ms: Some(10_000_000),
            ..expired(0)
        },
    );
    let provider = Arc::new(provider(&auth, store, clock));
    let transport = HttpTransport::new(
        &resource.url("/mcp"),
        HttpTransportOptions {
            auth: Some(provider as Arc<dyn BearerSource>),
            listen: false,
            ..HttpTransportOptions::default()
        },
    );
    Client::connect(
        Box::new(transport),
        Arc::new(DefaultHandler),
        ClientOptions::default(),
    )
    .unwrap();
    resource.with_requests(|r| {
        assert_eq!(
            r[0].header("authorization"),
            Some("Bearer revoked-at-server")
        );
        assert_eq!(r[1].header("authorization"), Some("Bearer at-refreshed-1"));
    });
}

#[test]
fn remote_resource_cannot_redirect_oauth_discovery_to_loopback() {
    let local_trap = auth_server();
    let trap_url = local_trap.url("/.well-known/oauth-protected-resource");
    let challenge = format!("Bearer resource_metadata=\"{trap_url}\"");
    let err =
        discover_protected_resource("https://remote.example/mcp", Some(&challenge)).unwrap_err();
    assert!(matches!(err, McpError::Oauth(_)));
    assert_eq!(
        local_trap.count("GET"),
        0,
        "remote resource must never SSRF loopback metadata server"
    );
}
