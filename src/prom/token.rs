// SPDX-License-Identifier: AGPL-3.0-or-later

//! Validation of the access token of a request. See the section "Token
//! validation" of `FORK_DESIGN.md`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use futures::future::BoxFuture;
use openid::biscuit::errors::{Error as JoseError, ValidationError};
use openid::biscuit::jwa::SignatureAlgorithm;
use openid::biscuit::jwk::JWKSet;
use openid::biscuit::{
    ClaimPresenceOptions, ClaimsSet, Presence, TemporalOptions, Validation, ValidationOptions,
};
use openid::{Empty, Jws};
use serde_json::{Map, Value};
use tokio::sync::Mutex;

use super::limits;
use crate::oidc::OpenidConfig;

/// The causes are for the log. The answer to the client says only 401 or
/// 503.
#[derive(Debug, thiserror::Error)]
pub enum TokenError {
    #[error("the token has no key that the issuer published")]
    UnknownKey,
    #[error("the token is not valid: {0}")]
    Rejected(String),
    #[error("the keys of the issuer are not available")]
    KeysUnavailable,
}

impl From<JoseError> for TokenError {
    fn from(e: JoseError) -> Self {
        match e {
            JoseError::ValidationError(ValidationError::KeyNotFound) => TokenError::UnknownKey,
            e => TokenError::Rejected(e.to_string()),
        }
    }
}

type Keys = JWKSet<Empty>;
type KeyFetch = Box<dyn Fn() -> BoxFuture<'static, Result<Keys, TokenError>> + Send + Sync>;

#[derive(Default)]
struct KeyCache {
    keys: Option<Arc<Keys>>,
    fetched_at: Option<Instant>,
}

/// Validates access tokens against the keys of one issuer.
pub struct Validator {
    issuer: String,
    audience: String,
    fetch: KeyFetch,
    refresh_interval: Duration,
    cache: Mutex<KeyCache>,
}

impl Validator {
    /// A validator that gets the keys through OIDC discovery at the issuer
    /// of the Parseable login. It connects at the first request.
    pub fn new(config: OpenidConfig, audience: String) -> Self {
        let issuer = config.issuer.to_string();
        let fetch: KeyFetch = Box::new(move || {
            let config = config.clone();
            Box::pin(async move {
                // The redirect address is not used: the client only reads
                // the discovery document and the keys.
                let client = config.connect("/prom").await.map_err(|e| {
                    tracing::warn!("prom: OIDC discovery failed: {e}");
                    TokenError::KeysUnavailable
                })?;
                client.jwks.ok_or(TokenError::KeysUnavailable)
            })
        });
        Self::with_fetch(issuer, audience, fetch, limits::JWKS_REFRESH_INTERVAL)
    }

    fn with_fetch(
        issuer: String,
        audience: String,
        fetch: KeyFetch,
        refresh_interval: Duration,
    ) -> Self {
        Self {
            issuer,
            audience,
            fetch,
            refresh_interval,
            cache: Mutex::new(KeyCache::default()),
        }
    }

    /// The claims of a valid token, as one JSON object.
    pub async fn validate(&self, token: &str) -> Result<Value, TokenError> {
        let keys = self.keys(false).await?;
        match self.verify(token, &keys, Utc::now()) {
            // The issuer can rotate its keys: get them again, then try one
            // more time.
            Err(TokenError::UnknownKey) => {
                let keys = self.keys(true).await?;
                self.verify(token, &keys, Utc::now())
            }
            result => result,
        }
    }

    /// The cached keys. The fetch runs when there are no keys, or on
    /// `refresh`, but at most one time in `refresh_interval`.
    async fn keys(&self, refresh: bool) -> Result<Arc<Keys>, TokenError> {
        let mut cache = self.cache.lock().await;
        let due = cache
            .fetched_at
            .is_none_or(|t| t.elapsed() >= self.refresh_interval);
        if (cache.keys.is_none() || refresh) && due {
            cache.fetched_at = Some(Instant::now());
            cache.keys = Some(Arc::new((self.fetch)().await?));
        }
        cache.keys.clone().ok_or(TokenError::KeysUnavailable)
    }

    fn verify(&self, token: &str, keys: &Keys, now: DateTime<Utc>) -> Result<Value, TokenError> {
        // RS256 only. The key comes from the `kid` of the header, so a
        // token without `kid`, with `none`, or with HS256 fails here.
        let decoded = Jws::<ClaimsSet<Map<String, Value>>, Empty>::new_encoded(token)
            .decode_with_jwks(keys, Some(SignatureAlgorithm::RS256))?;
        let claims = decoded.payload()?;
        let skew = chrono::Duration::from_std(limits::CLOCK_SKEW)
            .map_err(|e| TokenError::Rejected(e.to_string()))?;
        claims
            .registered
            .validate(ValidationOptions {
                claim_presence_options: ClaimPresenceOptions {
                    expiry: Presence::Required,
                    issuer: Presence::Required,
                    audience: Presence::Required,
                    ..Default::default()
                },
                temporal_options: TemporalOptions {
                    epsilon: skew,
                    now: Some(now),
                },
                issuer: Validation::Validate(self.issuer.clone()),
                audience: Validation::Validate(self.audience.clone()),
                ..Default::default()
            })
            .map_err(|e| TokenError::Rejected(e.to_string()))?;
        // An ID token has `typ` "ID". Only an access token is accepted.
        if claims.private.get("typ").and_then(Value::as_str) != Some("Bearer") {
            return Err(TokenError::Rejected("`typ` is not \"Bearer\"".into()));
        }
        serde_json::to_value(claims).map_err(|e| TokenError::Rejected(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use openid::biscuit::jws::{RegisteredHeader, Secret};
    use serde_json::json;

    use super::*;

    const ISSUER: &str = "https://idp.example/realms/test";
    const AUDIENCE: &str = "parseable-prom";
    const KEY: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/src/prom/testdata/test-only-rsa.der"
    );
    const JWK: &str = include_str!("testdata/test-only-rsa.jwk.json");

    /// A key set with the test key under each of the key IDs.
    fn keys(kids: &[&str]) -> Keys {
        let keys: Vec<Value> = kids
            .iter()
            .map(|kid| {
                let mut jwk: Value = serde_json::from_str(JWK).unwrap();
                jwk["kid"] = json!(kid);
                jwk
            })
            .collect();
        serde_json::from_value(json!({ "keys": keys })).unwrap()
    }

    fn claims(overrides: Value) -> Value {
        let now = Utc::now().timestamp();
        let mut claims = json!({
            "iss": ISSUER,
            "aud": AUDIENCE,
            "sub": "user-a",
            "exp": now + 300,
            "iat": now,
            "typ": "Bearer",
            "active_guild": "9001",
        });
        for (k, v) in overrides.as_object().unwrap() {
            if v.is_null() {
                claims.as_object_mut().unwrap().remove(k);
            } else {
                claims[k] = v.clone();
            }
        }
        claims
    }

    fn signed(kid: Option<&str>, claims: Value) -> String {
        let header = RegisteredHeader {
            algorithm: SignatureAlgorithm::RS256,
            key_id: kid.map(str::to_owned),
            ..Default::default()
        };
        let claims: ClaimsSet<Map<String, Value>> = serde_json::from_value(claims).unwrap();
        let token = Jws::new_decoded(header.into(), claims);
        let secret = Secret::rsa_keypair_from_file(KEY).unwrap();
        token.encode(&secret).unwrap().unwrap_encoded().to_string()
    }

    /// A token with a header and a signature of free choice.
    fn raw(header: Value, claims: Value, signature: &[u8]) -> String {
        let part = |v: &Value| URL_SAFE_NO_PAD.encode(serde_json::to_vec(v).unwrap());
        format!(
            "{}.{}.{}",
            part(&header),
            part(&claims),
            URL_SAFE_NO_PAD.encode(signature)
        )
    }

    fn validator(fetched: Vec<Keys>, interval: Duration) -> (Validator, Arc<AtomicUsize>) {
        let count = Arc::new(AtomicUsize::new(0));
        let counter = count.clone();
        let fetch: KeyFetch = Box::new(move || {
            let n = counter.fetch_add(1, Ordering::SeqCst);
            let keys = fetched[n.min(fetched.len() - 1)].clone();
            Box::pin(async move { Ok(keys) })
        });
        let validator = Validator::with_fetch(ISSUER.into(), AUDIENCE.into(), fetch, interval);
        (validator, count)
    }

    async fn check(token: &str) -> Result<Value, TokenError> {
        validator(vec![keys(&["k1"])], Duration::ZERO)
            .0
            .validate(token)
            .await
    }

    #[tokio::test]
    async fn a_valid_token_gives_its_claims() {
        let claims = check(&signed(Some("k1"), claims(json!({})))).await.unwrap();
        assert_eq!(claims["active_guild"], "9001");
        assert_eq!(claims["sub"], "user-a");
        assert_eq!(claims["iss"], ISSUER);
    }

    #[tokio::test]
    async fn bad_tokens_are_rejected() {
        let now = Utc::now().timestamp();
        let cases = [
            (
                "expired",
                signed(Some("k1"), claims(json!({ "exp": now - 120 }))),
            ),
            ("no exp", signed(Some("k1"), claims(json!({ "exp": null })))),
            (
                "wrong iss",
                signed(Some("k1"), claims(json!({ "iss": "https://other" }))),
            ),
            (
                "wrong aud",
                signed(Some("k1"), claims(json!({ "aud": "parseable" }))),
            ),
            ("no aud", signed(Some("k1"), claims(json!({ "aud": null })))),
            (
                "not yet valid",
                signed(Some("k1"), claims(json!({ "nbf": now + 120 }))),
            ),
            (
                "ID token",
                signed(Some("k1"), claims(json!({ "typ": "ID" }))),
            ),
            ("no kid", signed(None, claims(json!({})))),
            (
                "none",
                raw(json!({"alg": "none", "kid": "k1"}), claims(json!({})), b""),
            ),
            (
                "HS256",
                raw(
                    json!({"alg": "HS256", "kid": "k1"}),
                    claims(json!({})),
                    b"x",
                ),
            ),
            ("not a JWT", "abc".to_owned()),
        ];
        for (case, token) in cases {
            assert!(
                matches!(check(&token).await, Err(TokenError::Rejected(_))),
                "{case}"
            );
        }
    }

    #[tokio::test]
    async fn a_changed_payload_is_rejected() {
        let token = signed(Some("k1"), claims(json!({})));
        let parts: Vec<&str> = token.split('.').collect();
        let payload = URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&claims(json!({ "active_guild": "9002" }))).unwrap());
        let changed = format!("{}.{}.{}", parts[0], payload, parts[2]);
        assert!(matches!(
            check(&changed).await,
            Err(TokenError::Rejected(_))
        ));
    }

    #[tokio::test]
    async fn an_unknown_kid_causes_one_refresh() {
        let token = signed(Some("k2"), claims(json!({})));
        let (validator, count) =
            validator(vec![keys(&["k1"]), keys(&["k1", "k2"])], Duration::ZERO);
        assert!(validator.validate(&token).await.is_ok());
        assert_eq!(count.load(Ordering::SeqCst), 2);
        // The new keys stay in the cache.
        assert!(validator.validate(&token).await.is_ok());
        assert_eq!(count.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn the_refresh_runs_at_most_once_per_interval() {
        let token = signed(Some("k2"), claims(json!({})));
        let (validator, count) = validator(
            vec![keys(&["k1"]), keys(&["k1", "k2"])],
            Duration::from_secs(60),
        );
        assert!(matches!(
            validator.validate(&token).await,
            Err(TokenError::UnknownKey)
        ));
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }
}
