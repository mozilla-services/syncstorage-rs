use std::{
    borrow::Cow,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use async_trait::async_trait;
use reqwest::{Url, header::RETRY_AFTER};
use serde::{Deserialize, Serialize};

use syncserver_common::Metrics;
use tokenserver_common::TokenserverError;
use tokenserver_settings::Settings;

use super::VerifyOutput;
use crate::VerifyToken;
pub use crate::crypto::JWTVerifier;
use crate::crypto::JWTVerifyError;

mod scope;

const SYNC_SCOPE: &str = "https://identity.mozilla.com/apps/oldsync";

#[derive(Serialize, Deserialize, Debug)]
struct TokenClaims {
    #[serde(rename = "sub")]
    user: String,
    client_id: String,
    #[serde(default)]
    scope: String,
    #[serde(rename = "fxa-generation")]
    generation: Option<i64>,
}

fn require_sync_scope<'a>(
    scopes: impl Iterator<Item = &'a str> + Clone,
) -> Result<(), TokenserverError> {
    if !scope::scope_matches(scopes, &[SYNC_SCOPE]) {
        return Err(TokenserverError::invalid_credentials(
            "Unauthorized".to_string(),
        ));
    }
    Ok(())
}

impl From<TokenClaims> for VerifyOutput {
    fn from(value: TokenClaims) -> Self {
        Self {
            fxa_uid: value.user,
            client_id: value.client_id,
            generation: value.generation,
        }
    }
}

#[derive(Debug, thiserror::Error)]
enum FxaError {
    #[error("FxA requested backoff")]
    Backoff,
    #[error(transparent)]
    Http(#[from] reqwest::Error),
    #[error(transparent)]
    Key(#[from] JWTVerifyError),
}

impl From<FxaError> for TokenserverError {
    fn from(err: FxaError) -> Self {
        match err {
            FxaError::Backoff => Self::oauth_fxa_unavailable(err.to_string()),
            FxaError::Http(e) => verify_request_error(e),
            FxaError::Key(e) => internal_err_with_ctx(e),
        }
    }
}

/// The verifier used to verify OAuth tokens.
#[derive(Clone)]
pub struct Verifier<J> {
    verify_url: Url,
    jwks_url: Url,
    jwk_verifiers: Vec<J>,
    http_client: reqwest::Client,
    started_at: Instant,
    // All clones measure the deadline from the same monotonic origin. Zero means no backoff.
    backoff_until_ns: Arc<AtomicU64>,
}

impl<J> Verifier<J>
where
    J: JWTVerifier,
{
    pub fn new(settings: &Settings, jwk_verifiers: Vec<J>) -> Result<Self, TokenserverError> {
        let base_url = Url::parse(&settings.fxa_oauth_server_url)
            .map_err(|_| TokenserverError::internal_error())?;
        let verify_url = base_url
            .join("v1/verify")
            .map_err(|_| TokenserverError::internal_error())?;
        let jwks_url = base_url
            .join("v1/jwks")
            .map_err(|_| TokenserverError::internal_error())?;
        let http_client = reqwest::Client::builder()
            .timeout(Duration::from_secs(settings.fxa_oauth_request_timeout))
            .use_rustls_tls()
            .build()
            .map_err(|_| TokenserverError::internal_error())?;

        Ok(Self {
            verify_url,
            jwks_url,
            jwk_verifiers,
            http_client,
            started_at: Instant::now(),
            backoff_until_ns: Arc::default(),
        })
    }

    async fn send_fxa_request(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, FxaError> {
        let until = self.backoff_until_ns.load(Ordering::Relaxed);
        if until != 0 && self.started_at.elapsed() < Duration::from_nanos(until) {
            return Err(FxaError::Backoff);
        }

        let response = request.send().await?;
        if !matches!(response.status().as_u16(), 429 | 500 | 503) {
            return Ok(response);
        }
        let Some(seconds) = response
            .headers()
            .get(RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .filter(|value| value.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|&seconds| seconds > 0)
        else {
            return Ok(response);
        };
        let until = self.started_at.elapsed().as_nanos() + Duration::from_secs(seconds).as_nanos();
        if let Ok(until) = u64::try_from(until) {
            self.backoff_until_ns.fetch_max(until, Ordering::Relaxed);
            return Err(FxaError::Backoff);
        }
        Ok(response)
    }

    async fn remote_verify_token(&self, token: &str) -> Result<VerifyOutput, TokenserverError> {
        #[derive(Serialize)]
        struct VerifyRequest<'a> {
            token: &'a str,
        }

        #[derive(Deserialize)]
        struct VerifyResponse {
            #[serde(flatten)]
            output: VerifyOutput,
            scope: Vec<String>,
        }

        let request = self
            .http_client
            .post(self.verify_url.clone())
            .json(&VerifyRequest { token });
        let response = self.send_fxa_request(request).await?;
        let status = response.status();
        if !status.is_success() && !status.is_client_error() {
            return Err(TokenserverError::oauth_fxa_unavailable(format!(
                "Unexpected FxA verify status: {status}"
            )));
        }

        // PyFxA requires JSON even for a 4xx to count as a credential rejection.
        if !response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .is_some_and(|value| value.as_bytes().starts_with(b"application/json"))
        {
            return Err(TokenserverError::oauth_fxa_unavailable(format!(
                "Non-JSON FxA verify response: {status}"
            )));
        }
        if status.is_client_error() {
            response
                .json::<serde_json::Value>()
                .await
                .map_err(verify_request_error)?;
            return Err(unauthorized_err_with_ctx(format!(
                "Got verify status code: {status}"
            )));
        }

        let response = response
            .json::<VerifyResponse>()
            .await
            .map_err(verify_request_error)?;
        require_sync_scope(response.scope.iter().map(String::as_str))?;
        Ok(response.output)
    }

    async fn get_remote_jwks(&self) -> Result<Vec<J>, FxaError> {
        #[derive(Deserialize)]
        struct KeysResponse<K> {
            keys: Vec<K>,
        }
        self.send_fxa_request(self.http_client.get(self.jwks_url.clone()))
            .await?
            .json::<KeysResponse<J::Key>>()
            .await?
            .keys
            .into_iter()
            .map(|key| key.try_into().map_err(FxaError::Key))
            .collect()
    }

    fn verify_jwt_locally(
        &self,
        verifiers: &[Cow<'_, J>],
        token: &str,
    ) -> Result<TokenClaims, JWTVerifyError> {
        if verifiers.is_empty() {
            return Err(JWTVerifyError::InvalidKey);
        }

        verifiers
            .iter()
            .find_map(|verifier| {
                match verifier.verify::<TokenClaims>(token) {
                    // If it's an invalid signature, it means our key was well formatted,
                    // but the signature was incorrect. Lets try another key if we have any
                    Err(JWTVerifyError::InvalidSignature) => None,
                    res => Some(res),
                }
            })
            // If there is nothing, it means all of our keys were well formatted, but none of them
            // were able to verify the signature, lets erturn a TrustError
            .ok_or(JWTVerifyError::TrustError)?
    }
}

#[async_trait]
impl<J> VerifyToken for Verifier<J>
where
    J: JWTVerifier,
{
    type Output = VerifyOutput;

    /// Verifies an OAuth token. Returns `VerifyOutput` for valid tokens and a `TokenserverError`
    /// for invalid tokens.
    ///
    /// The verifier will first attempt to verify the token using FxA's public keys, which were
    /// provided as environment variables.
    ///
    /// If FxA's public keys were not supplied, then the verifier will query FxA's /v1/jwks
    /// endpoint to get the latest public keys.
    ///
    /// Missing or invalid keys and decoding errors trigger a fallback to FxA's /v1/verify.
    /// During FxA backoff, verification requiring either endpoint fails locally with 503.
    /// Signature, algorithm and claim validation failures return 401 locally.
    /// FxA credential rejections return 401, outages and timeouts return 503,
    /// and connection failures return 500.
    async fn verify(
        &self,
        token: String,
        metrics: &Metrics,
    ) -> Result<VerifyOutput, TokenserverError> {
        let mut verifiers = self
            .jwk_verifiers
            .iter()
            .map(Cow::Borrowed)
            .collect::<Vec<_>>();
        if self.jwk_verifiers.is_empty() {
            verifiers = match self.get_remote_jwks().await {
                Ok(keys) => keys.into_iter().map(Cow::Owned).collect(),
                Err(e @ FxaError::Backoff) => return Err(e.into()),
                Err(e) => {
                    tracing::warn!("Error requesting remote jwks: {}", e);
                    vec![]
                }
            };
        }

        let claims = match self.verify_jwt_locally(&verifiers, &token) {
            Ok(res) => res,
            Err(e) => {
                if e.is_reportable_err() {
                    metrics.incr(e.metric_label())
                }
                match e {
                    JWTVerifyError::DecodingError | JWTVerifyError::InvalidKey => {
                        return self.remote_verify_token(&token).await;
                    }
                    e => return Err(unauthorized_err_with_ctx(e)),
                }
            }
        };

        let scopes = claims.scope.split_whitespace();
        require_sync_scope(scopes)?;
        Ok(claims.into())
    }
}

fn verify_request_error(err: reqwest::Error) -> TokenserverError {
    if err.is_timeout() {
        TokenserverError::oauth_timeout()
    } else if err.is_connect() {
        internal_err_with_ctx(err)
    } else {
        TokenserverError::oauth_fxa_unavailable(format!("FxA verify failed: {err}"))
    }
}

fn unauthorized_err_with_ctx<E: std::fmt::Display>(err: E) -> TokenserverError {
    TokenserverError {
        context: err.to_string(),
        ..TokenserverError::invalid_credentials("Unauthorized".to_string())
    }
}

fn internal_err_with_ctx<E: std::fmt::Display>(err: E) -> TokenserverError {
    TokenserverError {
        context: err.to_string(),
        ..TokenserverError::internal_error()
    }
}

#[cfg(test)]
mod tests {
    use crate::crypto::{JWTVerifierImpl, JWTVerifyError};
    use crate::test_utils::{TEST_PRIVATE_KEY_PEM, test_jwk};
    use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
    use serde_json::json;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;
    #[derive(Deserialize)]
    struct MockJWK {}

    macro_rules! mock_jwk_verifier {
        ($im:expr) => {
            mock_jwk_verifier!(_token, $im);
        };
        ($token:ident, $im:expr) => {
            #[derive(Clone, Debug)]
            struct MockJWTVerifier {}
            impl TryFrom<MockJWK> for MockJWTVerifier {
                type Error = JWTVerifyError;
                fn try_from(_value: MockJWK) -> Result<Self, Self::Error> {
                    Ok(Self {})
                }
            }

            impl JWTVerifier for MockJWTVerifier {
                type Key = MockJWK;
                fn verify<T: ::serde::de::DeserializeOwned>(
                    &self,
                    $token: &str,
                ) -> Result<T, JWTVerifyError> {
                    $im
                }
            }
        };
    }

    #[tokio::test]
    async fn test_no_keys_in_verifier_fallsback_to_fxa() -> Result<(), TokenserverError> {
        let mut server = mockito::Server::new_async().await;
        let mock_jwks = server
            .mock("GET", "/v1/jwks")
            .with_status(500)
            .expect(1)
            .create_async()
            .await;

        let body = json!({
            "user": "fxa_id",
            "client_id": "client_id",
            "scope": [SYNC_SCOPE],
            "generation": 123
        });
        let mock_verify = server
            .mock("POST", "/v1/verify")
            .with_header("content-type", "application/json")
            .with_status(200)
            .with_body(body.to_string())
            .expect(1)
            .create_async()
            .await;

        let settings = Settings {
            fxa_oauth_server_url: server.url(),
            ..Default::default()
        };
        let verifer: Verifier<JWTVerifierImpl> = Verifier::new(&settings, vec![])?;
        let res = verifer
            .verify("a token fxa will validate".to_string(), &Default::default())
            .await?;
        mock_jwks.assert_async().await;
        mock_verify.assert_async().await;
        assert_eq!(res.generation.unwrap(), 123);
        assert_eq!(res.fxa_uid, "fxa_id");
        assert_eq!(res.client_id, "client_id");
        Ok(())
    }

    fn access_token(alg: Algorithm, claims: serde_json::Value) -> String {
        let mut header = Header::new(alg);
        header.typ = Some("at+JWT".to_owned());
        let mut payload = json!({"sub": "fxa_id", "client_id": "client_id", "scope": SYNC_SCOPE});
        payload
            .as_object_mut()
            .unwrap()
            .extend(claims.as_object().unwrap().clone());
        let key = EncodingKey::from_rsa_pem(TEST_PRIVATE_KEY_PEM).unwrap();
        encode(&header, &payload, &key).unwrap()
    }

    #[tokio::test]
    async fn test_local_jwt_validation() -> Result<(), TokenserverError> {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("POST", "/v1/verify")
            .expect(0)
            .create_async()
            .await;
        let settings = Settings {
            fxa_oauth_server_url: server.url(),
            ..Settings::default()
        };
        let verifier = Verifier::new(
            &settings,
            vec![JWTVerifierImpl::try_from(test_jwk()).unwrap()],
        )?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        for claims in [
            json!({"exp": now + 30}),
            json!({"iat": now, "nbf": now, "exp": now + 30, "aud": "ignored"}),
        ] {
            let token = access_token(Algorithm::RS256, claims);
            let output = verifier.verify(token, &Default::default()).await?;
            assert_eq!(output.fxa_uid, "fxa_id");
        }

        for (alg, claims) in [
            (Algorithm::RS256, json!({})),
            (Algorithm::RS256, json!({"nbf": "bad"})),
            (Algorithm::RS256, json!({"exp": now - 1})),
            (Algorithm::RS256, json!({"exp": now})),
            (Algorithm::RS256, json!({"exp": now + 60, "nbf": now + 30})),
            (Algorithm::RS256, json!({"exp": now + 60, "iat": now + 30})),
            (Algorithm::RS256, json!({"exp": now + 60, "iat": "bad"})),
            (Algorithm::RS256, json!({"exp": now + 60, "iat": "123"})),
            (Algorithm::RS256, json!({"exp": now + 60, "iat": 123.45})),
            (Algorithm::RS256, json!({"exp": now + 60, "iat": true})),
            (Algorithm::RS256, json!({"exp": now + 60, "iat": null})),
            (Algorithm::RS256, json!({"nbf": now + 30, "exp": "bad"})),
            (Algorithm::RS256, json!({"exp": now + 60, "sub": 42})),
            (Algorithm::RS256, json!({"exp": now + 60, "sub": []})),
            (Algorithm::RS256, json!({"exp": now + 60, "sub": {}})),
            (Algorithm::RS256, json!({"exp": now + 60, "jti": 42})),
            (Algorithm::RS384, json!({"exp": now + 60})),
        ] {
            let token = access_token(alg, claims);
            let err = verifier
                .verify(token, &Default::default())
                .await
                .unwrap_err();
            assert_eq!(err.status, "invalid-credentials");
            assert_eq!(err.http_status, 401);
            assert_eq!(err.description, "Unauthorized");
        }
        // A JSON object with no alg is an algorithm error.
        let err = verifier
            .verify("e30.e30.".into(), &Default::default())
            .await
            .unwrap_err();
        assert_eq!(err.http_status, 401);
        mock.assert_async().await;

        Ok(())
    }

    #[tokio::test]
    async fn test_verifier_attempts_all_keys_if_invalid_signature() -> Result<(), TokenserverError>
    {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("POST", "/v1/verify")
            .expect(0)
            .create_async()
            .await;
        #[derive(Debug, Clone)]
        struct MockJWTVerifier {
            id: u8,
        }

        impl TryFrom<MockJWK> for MockJWTVerifier {
            type Error = JWTVerifyError;
            fn try_from(_value: MockJWK) -> Result<Self, Self::Error> {
                Ok(Self { id: 0 })
            }
        }

        impl JWTVerifier for MockJWTVerifier {
            type Key = MockJWK;
            fn verify<T: serde::de::DeserializeOwned>(
                &self,
                token: &str,
            ) -> Result<T, JWTVerifyError> {
                if self.id == 0 {
                    Err(JWTVerifyError::InvalidSignature)
                } else {
                    Ok(serde_json::from_str(token).unwrap())
                }
            }
        }

        let jwk_verifiers = vec![MockJWTVerifier { id: 0 }, MockJWTVerifier { id: 1 }];
        let settings = Settings {
            fxa_oauth_server_url: server.url(),
            ..Settings::default()
        };
        let verifier: Verifier<MockJWTVerifier> = Verifier::new(&settings, jwk_verifiers).unwrap();

        let token_claims = TokenClaims {
            user: "fxa_id".to_string(),
            client_id: "client_id".to_string(),
            scope: SYNC_SCOPE.to_string(),
            generation: Some(124),
        };

        let res = verifier
            .verify(
                serde_json::to_string(&token_claims).unwrap(),
                &Default::default(),
            )
            .await?;
        assert_eq!(res.fxa_uid, "fxa_id");
        assert_eq!(res.client_id, "client_id");
        assert_eq!(res.generation.unwrap(), 124);
        mock.assert_async().await; // We shouldn't have hit the server
        Ok(())
    }

    #[tokio::test]
    async fn test_verifier_all_signature_failures_fails() -> Result<(), TokenserverError> {
        let mut server = mockito::Server::new_async().await;
        let mock_verify = server
            .mock("POST", "/v1/verify")
            .expect(0)
            .create_async()
            .await;
        mock_jwk_verifier!(Err(JWTVerifyError::InvalidSignature));

        let jwk_verifiers = vec![MockJWTVerifier {}, MockJWTVerifier {}];
        let settings = Settings {
            fxa_oauth_server_url: server.url(),
            ..Settings::default()
        };
        let verifier: Verifier<MockJWTVerifier> = Verifier::new(&settings, jwk_verifiers).unwrap();
        let err = verifier
            .verify(
                "a token with an invalid signature".to_string(),
                &Default::default(),
            )
            .await
            .unwrap_err();
        assert_eq!(err.status, "invalid-credentials");
        assert_eq!(err.http_status, 401);
        assert_eq!(err.description, "Unauthorized");

        mock_verify.assert_async().await;
        Ok(())
    }

    #[tokio::test]
    async fn test_verifier_fallsback_if_decode_error() -> Result<(), TokenserverError> {
        let mut server = mockito::Server::new_async().await;
        let tokens = [
            "opaque token".to_owned(),
            "W10.e30.".to_owned(),
            access_token(Algorithm::RS256, json!({"exp": i64::MAX, "nbf": "bad"})),
            access_token(Algorithm::RS256, json!({"exp": i64::MAX, "nbf": "123"})),
            access_token(Algorithm::RS256, json!({"exp": 123.45})),
            access_token(Algorithm::RS256, json!({"exp": null})),
            access_token(Algorithm::RS256, json!({"exp": i64::MAX, "nbf": [2]})),
            access_token(Algorithm::RS256, json!({"exp": {"invalid": 1}})),
        ];
        let body = json!({
            "user": "fxa_id",
            "client_id": "client_id",
            "scope": [SYNC_SCOPE],
            "generation": 123
        });
        let mock_verify = server
            .mock("POST", "/v1/verify")
            .with_header("content-type", "application/json")
            .with_status(200)
            .with_body(body.to_string())
            .expect(tokens.len())
            .create_async()
            .await;

        let settings = Settings {
            fxa_oauth_server_url: server.url(),
            ..Settings::default()
        };
        let verifier = Verifier::new(
            &settings,
            vec![JWTVerifierImpl::try_from(test_jwk()).unwrap()],
        )?;
        for token in tokens {
            let res = verifier.verify(token, &Default::default()).await?;
            assert_eq!(res.fxa_uid, "fxa_id");
            assert_eq!(res.client_id, "client_id");
            assert_eq!(res.generation, Some(123));
        }
        mock_verify.assert_async().await;
        Ok(())
    }

    #[tokio::test]
    async fn test_no_sync_scope_fails() -> Result<(), TokenserverError> {
        let mut server = mockito::Server::new_async().await;
        let mock_verify = server
            .mock("POST", "/v1/verify")
            .expect(0)
            .create_async()
            .await;
        mock_jwk_verifier!(
            token,
            serde_json::from_str(token).map_err(|_| JWTVerifyError::DecodingError)
        );
        let jwk_verifiers = vec![MockJWTVerifier {}];
        let settings = Settings {
            fxa_oauth_server_url: server.url(),
            ..Settings::default()
        };
        let verifier: Verifier<MockJWTVerifier> = Verifier::new(&settings, jwk_verifiers).unwrap();
        for scope in [
            None,
            Some(""),
            Some("some other scope"),
            Some(&format!("profile,{SYNC_SCOPE}")),
            Some("https:/"),
        ] {
            let mut claims = json!({"sub": "fxa_id", "client_id": "client_id"});
            if let Some(scope) = scope {
                claims["scope"] = json!(scope);
            }
            let err = verifier
                .verify(claims.to_string(), &Default::default())
                .await
                .unwrap_err();
            assert_eq!(err.status, "invalid-credentials");
            assert_eq!(err.http_status, 401);
            assert_eq!(err.description, "Unauthorized");
        }
        mock_verify.assert_async().await;
        Ok(())
    }

    #[tokio::test]
    async fn test_jwt_and_remote_scope_formats() -> Result<(), TokenserverError> {
        let mut server = mockito::Server::new_async().await;
        mock_jwk_verifier!(
            token,
            serde_json::from_str(token).map_err(|_| JWTVerifyError::DecodingError)
        );
        let settings = Settings {
            fxa_oauth_server_url: server.url(),
            ..Settings::default()
        };
        let verifier = Verifier::new(&settings, vec![MockJWTVerifier {}])?;
        let parent = "https://identity.mozilla.com/apps";
        let token = json!({
            "sub": "uid",
            "client_id": "client",
            "scope": format!(" profile\t  {parent} "),
        });
        let local = verifier
            .verify(token.to_string(), &Default::default())
            .await?;
        for (scope, authorized) in [
            (json!(["profile", parent]), true),
            (json!([]), false),
            (json!([format!("profile {SYNC_SCOPE}")]), false),
            (json!([format!("profile,{SYNC_SCOPE}")]), false),
            (json!(["https:"]), false),
        ] {
            let body = json!({"user": "uid", "client_id": "client", "scope": scope});
            let mock_verify = server
                .mock("POST", "/v1/verify")
                .with_header("content-type", "application/json; charset=utf-8")
                .with_body(body.to_string())
                .expect(1)
                .create_async()
                .await;
            let remote = verifier
                .verify("opaque".to_owned(), &Default::default())
                .await;
            if authorized {
                assert_eq!(remote?, local);
            } else {
                assert_eq!(remote.unwrap_err().http_status, 401);
            }
            mock_verify.assert_async().await;
        }

        Ok(())
    }

    #[tokio::test]
    async fn test_fxa_verify_responses() -> Result<(), TokenserverError> {
        let mut server = mockito::Server::new_async().await;
        mock_jwk_verifier!(Err(JWTVerifyError::DecodingError));
        let settings = Settings {
            fxa_oauth_server_url: server.url(),
            ..Settings::default()
        };
        let verifier = Verifier::new(&settings, vec![MockJWTVerifier {}])?;
        let valid =
            json!({"user": "uid", "client_id": "client", "scope": [SYNC_SCOPE]}).to_string();
        let json = Some("application/json");
        for (status, content_type, body, expected) in [
            (401, json, valid.as_str(), 401),
            (400, json, r#"{"error":"invalid token"}"#, 401),
            (429, json, "{}", 401),
            (500, json, &valid, 503),
            (503, Some("text/html"), "unavailable", 503),
            (302, json, &valid, 503),
            (401, Some("text/html"), "unauthorized", 503),
            (400, json, "{", 503),
            (200, None, &valid, 503),
            (200, Some("text/plain"), &valid, 503),
            (200, json, "{", 503),
            (200, json, r#"{"client_id":"c","scope":[]}"#, 503),
            (200, json, r#"{"user":"u","scope":[]}"#, 503),
            (200, json, r#"{"user":"u","client_id":"c"}"#, 503),
            (
                200,
                json,
                r#"{"user":null,"client_id":"c","scope":[]}"#,
                503,
            ),
            (
                200,
                json,
                r#"{"user":"u","client_id":null,"scope":[]}"#,
                503,
            ),
            (
                200,
                json,
                r#"{"user":"u","client_id":"c","scope":null}"#,
                503,
            ),
        ] {
            let mut mock = server.mock("POST", "/v1/verify").with_status(status);
            if let Some(value) = content_type {
                mock = mock.with_header("content-type", value);
            }
            let mock = mock.with_body(body).expect(1).create_async().await;
            let err = verifier
                .verify("opaque".to_owned(), &Default::default())
                .await
                .unwrap_err();
            mock.assert_async().await;
            assert_eq!(
                err.http_status, expected,
                "{status} {content_type:?} {body}"
            );
            if expected == 401 {
                assert_eq!(err.status, "invalid-credentials");
                assert_eq!(err.description, "Unauthorized");
            } else {
                assert_eq!(
                    err.tags,
                    Some(vec![("reason", "oauth_fxa_unavailable".to_owned())])
                );
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_jwks_backoff_stops_fallback() -> Result<(), TokenserverError> {
        let mut server = mockito::Server::new_async().await;
        let jwks = server
            .mock("GET", "/v1/jwks")
            .with_status(503)
            .with_header("Retry-After", "30")
            .expect(1)
            .create_async()
            .await;
        let verify = server
            .mock("POST", "/v1/verify")
            .expect(0)
            .create_async()
            .await;
        let settings = Settings {
            fxa_oauth_server_url: server.url(),
            ..Settings::default()
        };
        let verifier = Verifier::<JWTVerifierImpl>::new(&settings, vec![])?;
        let worker = verifier.clone();
        for v in [&verifier, &worker] {
            let err = v
                .verify("opaque".into(), &Default::default())
                .await
                .unwrap_err();
            assert_eq!(err.http_status, 503);
        }
        let err = worker.remote_verify_token("opaque").await.unwrap_err();
        assert_eq!(err.http_status, 503);
        jwks.assert_async().await;
        verify.assert_async().await;
        Ok(())
    }

    #[tokio::test]
    async fn test_backoff_expiry_and_overlapping_responses() -> Result<(), TokenserverError> {
        let mut server = mockito::Server::new_async().await;
        let settings = Settings {
            fxa_oauth_server_url: server.url(),
            ..Settings::default()
        };
        let verifier = Verifier::<JWTVerifierImpl>::new(&settings, vec![])?;
        let worker = verifier.clone();
        let later = 60_000_000_000;
        let mock = server
            .mock("POST", "/v1/verify")
            .with_status(500)
            .with_header("Retry-After", "10")
            .with_body_from_request(move |_| {
                // another worker receiving a longer backoff while this POST is in flight.
                worker.backoff_until_ns.store(later, Ordering::Relaxed);
                vec![]
            })
            .expect(1)
            .create_async()
            .await;
        let err = verifier.remote_verify_token("opaque").await.unwrap_err();
        assert_eq!(err.http_status, 503);
        assert_eq!(verifier.backoff_until_ns.load(Ordering::Relaxed), later);
        mock.assert_async().await;

        let now = u64::try_from(verifier.started_at.elapsed().as_nanos()).unwrap();
        verifier.backoff_until_ns.store(now, Ordering::Relaxed);
        let resumed = server
            .mock("POST", "/v1/verify")
            .with_status(500)
            .with_header("Retry-After", "10")
            .expect(1)
            .create_async()
            .await;
        let start = verifier.started_at.elapsed();
        let err = verifier.remote_verify_token("opaque").await.unwrap_err();
        assert_eq!(err.http_status, 503);
        resumed.assert_async().await;
        let until = Duration::from_nanos(verifier.backoff_until_ns.load(Ordering::Relaxed));
        assert!(until >= start + Duration::from_secs(10));
        assert!(until <= verifier.started_at.elapsed() + Duration::from_secs(10));
        Ok(())
    }

    #[tokio::test]
    async fn test_ignored_retry_after() -> Result<(), TokenserverError> {
        let mut server = mockito::Server::new_async().await;
        let settings = Settings {
            fxa_oauth_server_url: server.url(),
            ..Settings::default()
        };
        let verifier = Verifier::<JWTVerifierImpl>::new(&settings, vec![])?;
        for (status, delay, expected) in [
            (429, "0", 401),
            (429, "-1", 401),
            (429, "+5", 401),
            (429, "Wed, 21 Oct 2037 07:28:00 GMT", 401),
            (429, "18446744074", 401),
            (429, "18446744073709551615", 401),
            (502, "30", 503),
            (401, "30", 401),
        ] {
            let mock = server
                .mock("POST", "/v1/verify")
                .with_status(status)
                .with_header("content-type", "application/json")
                .with_header("Retry-After", delay)
                .with_body("{}")
                .expect(1)
                .create_async()
                .await;
            let err = verifier.remote_verify_token("opaque").await.unwrap_err();
            assert_eq!(err.http_status, expected, "{status} {delay}");
            assert_eq!(verifier.backoff_until_ns.load(Ordering::Relaxed), 0);
            mock.assert_async().await;
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_fxa_connection_error() -> Result<(), TokenserverError> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let settings = Settings {
            fxa_oauth_server_url: format!("http://{}", listener.local_addr().unwrap()),
            ..Settings::default()
        };
        let verifier = Verifier::<JWTVerifierImpl>::new(&settings, vec![])?;
        drop(listener);
        let err = verifier.remote_verify_token("opaque").await.unwrap_err();
        assert_eq!(err.http_status, 500, "{err:?}");
        assert_eq!(err.status, "internal-error");
        Ok(())
    }

    #[tokio::test]
    async fn test_fxa_timeouts() -> Result<(), TokenserverError> {
        let mut server = mockito::Server::new_async().await;
        let settings = Settings {
            fxa_oauth_server_url: server.url(),
            ..Settings::default()
        };
        let mut verifier = Verifier::<JWTVerifierImpl>::new(&settings, vec![])?;
        verifier.http_client = reqwest::Client::builder()
            .timeout(Duration::from_millis(200))
            .build()
            .unwrap();

        for delay_body in [false, true] {
            let mock = server
                .mock("POST", "/v1/verify")
                .with_header("content-type", "application/json");
            let mock = if delay_body {
                mock.with_chunked_body(|writer| {
                    writer.write_all(b"{")?;
                    std::thread::sleep(Duration::from_millis(500));
                    Ok(())
                })
            } else {
                mock.with_body_from_request(|_| {
                    std::thread::sleep(Duration::from_millis(500));
                    vec![]
                })
            };
            let mock = mock.expect(1).create_async().await;
            let err = verifier.remote_verify_token("opaque").await.unwrap_err();
            mock.assert_async().await;
            assert_eq!(err.http_status, 503);
            assert_eq!(
                err.tags,
                Some(vec![("reason", "oauth_verify_timeout".to_owned())])
            );
        }
        Ok(())
    }
}
