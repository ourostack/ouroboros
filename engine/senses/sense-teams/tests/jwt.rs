use crate::common::*;
use sense_teams::jwt::{AuthError, HttpKeySource, JwtValidator, StaticKeySet};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

const SVC: &str = "https://smba.example.test/emea/";

fn validator() -> JwtValidator {
    JwtValidator::new(Arc::new(StaticKeySet::new(vec![key().jwk.clone()])), APP_ID)
}

fn check(claims: &Value) -> Result<(), AuthError> {
    let token = sign_with(key(), "k1", claims);
    validator().verify(&token, SVC, now_secs()).map(|_| ())
}

#[test]
fn valid_token_is_accepted() {
    let header = bearer(SVC);
    let claims = validator()
        .verify_header(Some(&header), "https://SMBA.example.test/emea", now_secs())
        .unwrap();
    assert_eq!(claims.service_url, SVC);
}

#[test]
fn audience_may_be_a_list() {
    let mut c = claims(SVC);
    c["aud"] = json!(["someone-else", APP_ID]);
    assert_eq!(check(&c), Ok(()));
}

#[test]
fn rejects_wrong_audience_issuer_and_service_url() {
    let mut c = claims(SVC);
    c["aud"] = json!("another-bot");
    assert_eq!(check(&c), Err(AuthError::Audience));
    let mut c = claims(SVC);
    c["iss"] = json!("https://evil.example.test");
    assert_eq!(check(&c), Err(AuthError::Issuer));
    assert_eq!(
        check(&claims("https://other.example.test/")),
        Err(AuthError::ServiceUrl)
    );
    let mut c = claims(SVC);
    c.as_object_mut().unwrap().remove("serviceurl");
    assert_eq!(check(&c), Err(AuthError::ServiceUrl));
}

#[test]
fn rejects_expired_and_not_yet_valid_beyond_leeway() {
    let mut c = claims(SVC);
    c["exp"] = json!(now_secs() - 3600);
    assert_eq!(check(&c), Err(AuthError::Expired));
    let mut c = claims(SVC);
    c["nbf"] = json!(now_secs() + 3600);
    assert_eq!(check(&c), Err(AuthError::NotYetValid));
}

#[test]
fn leeway_tolerates_small_clock_skew() {
    let mut c = claims(SVC);
    c["exp"] = json!(now_secs() - 30);
    c["nbf"] = json!(now_secs() + 30);
    assert_eq!(check(&c), Ok(()));
}

#[test]
fn rejects_bad_signature_unknown_kid_and_other_algorithms() {
    let forged = sign_with(rogue_key(), "k1", &claims(SVC));
    assert_eq!(
        validator().verify(&forged, SVC, now_secs()),
        Err(AuthError::Signature)
    );
    let unknown = sign_with(key(), "nope", &claims(SVC));
    assert_eq!(
        validator().verify(&unknown, SVC, now_secs()),
        Err(AuthError::UnknownKey)
    );
    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
    let none = format!(
        "{}.{}.",
        B64.encode(json!({"alg": "none", "kid": "k1"}).to_string()),
        B64.encode(claims(SVC).to_string())
    );
    assert_eq!(
        validator().verify(&none, SVC, now_secs()),
        Err(AuthError::Algorithm)
    );
}

#[test]
fn a_key_is_read_without_its_leading_zero_bytes_and_an_empty_one_is_no_key() {
    let with_modulus = |n: String| {
        let mut jwk = key().jwk.clone();
        jwk.n = n;
        JwtValidator::new(Arc::new(StaticKeySet::new(vec![jwk])), APP_ID).verify(
            &sign_with(key(), "k1", &claims(SVC)),
            SVC,
            now_secs(),
        )
    };
    // "AAAA" is three zero bytes.
    let padded = format!("{}{}", "AAAA".repeat(20_000), key().jwk.n);
    assert!(with_modulus(padded).is_ok());
    assert_eq!(with_modulus(String::new()), Err(AuthError::UnknownKey));
    assert_eq!(with_modulus("AAAA".into()), Err(AuthError::UnknownKey));
}

#[test]
fn rejects_missing_or_malformed_header() {
    let v = validator();
    assert_eq!(
        v.verify_header(None, SVC, now_secs()),
        Err(AuthError::Malformed)
    );
    assert_eq!(
        v.verify_header(Some("Basic abc"), SVC, now_secs()),
        Err(AuthError::Malformed)
    );
    assert_eq!(v.verify("a.b", SVC, now_secs()), Err(AuthError::Malformed));
}

#[test]
fn http_key_source_follows_metadata_and_caches() {
    let fake = Fake::start();
    fake.serve_file(
        "/meta",
        json!({"jwks_uri": format!("{}/keys", fake.url)})
            .to_string()
            .as_bytes(),
    );
    fake.serve_file(
        "/keys",
        json!({"keys": [key().jwk_json()]}).to_string().as_bytes(),
    );
    let source = HttpKeySource::new(&format!("{}/meta", fake.url))
        .with_min_refetch(Duration::from_secs(3600));
    let v = JwtValidator::new(Arc::new(source), APP_ID);
    let token = sign_with(key(), "k1", &claims(SVC));
    assert!(v.verify(&token, SVC, now_secs()).is_ok());
    assert!(v.verify(&token, SVC, now_secs()).is_ok());
    let unknown = sign_with(key(), "rotated", &claims(SVC));
    assert_eq!(
        v.verify(&unknown, SVC, now_secs()),
        Err(AuthError::UnknownKey)
    );
    let gets = fake.requests.lock().unwrap().len();
    assert_eq!(
        gets, 2,
        "one metadata and one key fetch, refetch rate-limited"
    );
}

#[test]
fn unreachable_key_source_is_not_an_auth_failure() {
    let v = JwtValidator::new(
        Arc::new(HttpKeySource::new("http://127.0.0.1:1/meta")),
        APP_ID,
    );
    let token = sign_with(key(), "k1", &claims(SVC));
    assert!(matches!(
        v.verify(&token, SVC, now_secs()),
        Err(AuthError::KeysUnavailable(_))
    ));
}
