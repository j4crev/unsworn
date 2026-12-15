//! Credential verification: JWT and API keys.
//!
//! Pure: keys, remote verdicts and the current time are passed in. The host
//! fetches JWKS documents and caches the resulting [`KeySet`]s, and asks
//! remote API-key verifiers about keys, turning their answers into
//! [`Verdict`]s with [`Verdict::from_response`].

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use jsonwebtoken::jwk::JwkSet;
use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::policy::{AuthAlt, AuthReq};

#[derive(Debug, Clone, Serialize)]
pub struct ProtectedResource {
    pub resource: String,
    pub authorization_servers: Vec<String>,
    pub scopes_supported: Vec<String>,
    pub resource_name: Option<String>,
}

impl ProtectedResource {
    /// The RFC 9728 metadata document.
    pub fn metadata(&self) -> Value {
        let mut doc = json!({
            "resource": self.resource,
            "authorization_servers": self.authorization_servers,
            "bearer_methods_supported": ["header"],
        });
        if !self.scopes_supported.is_empty() {
            doc["scopes_supported"] = json!(self.scopes_supported);
        }
        if let Some(name) = &self.resource_name {
            doc["resource_name"] = json!(name);
        }
        doc
    }

    /// Paths where the metadata is served: the root form and the form with
    /// the resource's path appended.
    pub fn well_known_paths(&self) -> Vec<String> {
        let mut paths = vec![WELL_KNOWN.to_string()];
        let (_, path) = self.origin_and_path();
        if !path.is_empty() {
            paths.push(format!("{WELL_KNOWN}{path}"));
        }
        paths
    }

    /// The metadata URL to put in `WWW-Authenticate`.
    pub fn metadata_url(&self) -> String {
        let (origin, path) = self.origin_and_path();
        format!("{origin}{WELL_KNOWN}{path}")
    }

    /// The resource URL as (`https://host:port`, `/path`), the path without
    /// a trailing slash.
    fn origin_and_path(&self) -> (String, String) {
        let uri = self.resource.parse::<http::Uri>().ok();
        let parts = uri
            .as_ref()
            .and_then(|uri| Some((uri.scheme_str()?, uri.authority()?, uri.path())));
        match parts {
            Some((scheme, authority, path)) => (
                format!("{scheme}://{authority}"),
                path.trim_end_matches('/').to_string(),
            ),
            None => (
                self.resource.trim_end_matches('/').to_string(),
                String::new(),
            ),
        }
    }
}

/// Where RFC 9728 puts protected-resource metadata.
const WELL_KNOWN: &str = "/.well-known/oauth-protected-resource";

#[derive(Debug, Clone)]
pub enum JwtKeys {
    Jwks(String),
    Secret(String),
    /// PEM contents of a public key file.
    PublicKey(String),
}

#[derive(Debug, Clone)]
pub struct JwtScheme {
    pub name: String,
    /// Lowercase header name. `authorization` expects `Bearer <token>`.
    pub header: String,
    pub issuer: Option<String>,
    pub audience: Vec<String>,
    pub algorithms: Vec<Algorithm>,
    pub leeway: u64,
    pub keys: JwtKeys,
    pub protected_resource: Option<ProtectedResource>,
    /// Worked out from the fields above on first use, so they're set
    /// before a scheme is used and left alone after. A clone starts empty.
    pub(crate) cached: JwtCached,
}

/// What every request to a JWT scheme needs and no request changes. Each
/// used to be rebuilt per request: the key is a SHA-256 and the settings
/// are two allocations.
#[derive(Debug, Default)]
pub(crate) struct JwtCached {
    cache_key: std::sync::OnceLock<String>,
    validation: std::sync::OnceLock<Validation>,
}

impl Clone for JwtCached {
    /// A clone is usually made to change a field, so it works these out
    /// again.
    fn clone(&self) -> JwtCached {
        JwtCached::default()
    }
}

#[derive(Debug, Clone)]
pub struct ApiKeyScheme {
    pub name: String,
    pub header: Option<String>,
    pub query: Option<String>,
    pub keys: ApiKeys,
}

/// Where an API key scheme's valid keys come from.
#[derive(Debug, Clone)]
pub enum ApiKeys {
    /// Listed in the config.
    Static(Vec<String>),
    /// Checked per request by an external service.
    Remote(KeyVerifier),
}

/// An external API-key verification endpoint, speaking OAuth 2.0 token
/// introspection (RFC 7662).
///
/// Unsworn sends `POST <url>` with the form field `token=<key>` and expects
/// `200` with a JSON object: `{"active": true, ...}`, whose other members
/// are the key's claims, or `{"active": false}`.
#[derive(Debug, Clone)]
pub struct KeyVerifier {
    pub url: String,
    /// Extra headers on the verification request, such as the service's own
    /// credentials. Names are lowercase.
    pub headers: Vec<(String, String)>,
    pub timeout: Duration,
    /// How long answers are remembered; `None` asks on every request.
    pub cache: Option<Duration>,
}

impl KeyVerifier {
    /// Where the verdict for `key` is cached. The key is hashed, so the
    /// store never holds it, and the verifier URL is included, so changing
    /// it starts afresh.
    pub fn cache_key(&self, key: &str) -> String {
        use sha2::{Digest, Sha256};
        let mut hash = Sha256::new();
        hash.update(self.url.as_bytes());
        hash.update([0]);
        hash.update(key.as_bytes());
        let hex: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
        format!("auth|{hex}")
    }
}

/// The key id (`kid`) in the header of the token a JWT scheme would read,
/// used to notice a rotated JWKS. `None` when the request has no token for
/// the scheme or the token's header can't be read.
pub fn token_kid(scheme: &JwtScheme, source: &dyn CredentialSource) -> Option<String> {
    let token = scheme.token(source.header(&scheme.header)?)?;
    jsonwebtoken::decode_header(token).ok()?.kid
}

impl JwtScheme {
    /// Where the scheme's verification keys are cached: its name and a hash
    /// of where they come from. A reload that changes the secret, the key
    /// file or the JWKS URL starts afresh, so a rotated key takes effect at
    /// once, and the old one stops being accepted.
    pub fn cache_key(&self) -> &str {
        self.cached.cache_key.get_or_init(|| {
            use sha2::{Digest, Sha256};
            let (kind, material) = match &self.keys {
                JwtKeys::Jwks(url) => ("jwks", url),
                JwtKeys::Secret(secret) => ("secret", secret),
                JwtKeys::PublicKey(pem) => ("pem", pem),
            };
            let mut hash = Sha256::new();
            hash.update(kind.as_bytes());
            hash.update([0]);
            hash.update(material.as_bytes());
            let hex: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
            format!("{}|{hex}", self.name)
        })
    }

    /// How the token library is asked to check a token: the signature and
    /// the algorithm only. `check_jwt` checks the claims itself.
    fn validation(&self) -> &Validation {
        self.cached.validation.get_or_init(|| {
            let mut validation = Validation::new(Algorithm::HS256);
            validation.algorithms = self.algorithms.clone();
            validation.validate_exp = false;
            validation.validate_nbf = false;
            validation.validate_aud = false;
            validation.required_spec_claims.clear();
            validation
        })
    }

    /// The token in the value of the scheme's header: after `Bearer` in
    /// `Authorization`, the whole value of any other header.
    fn token<'a>(&self, raw: &'a str) -> Option<&'a str> {
        if self.header != "authorization" {
            return Some(raw.trim());
        }
        match raw.split_once(' ') {
            Some((kind, token)) if kind.eq_ignore_ascii_case("bearer") => Some(token.trim()),
            _ => None,
        }
    }
}

impl ApiKeyScheme {
    /// The key the request carries, from the header or the query string.
    pub fn credential<'a>(&self, source: &'a dyn CredentialSource) -> Option<&'a str> {
        self.header
            .as_deref()
            .and_then(|h| source.header(h))
            .or_else(|| self.query.as_deref().and_then(|q| source.query(q)))
            .map(str::trim)
    }

    pub fn verifier(&self) -> Option<&KeyVerifier> {
        match &self.keys {
            ApiKeys::Remote(v) => Some(v),
            ApiKeys::Static(_) => None,
        }
    }
}

/// A remote verifier's answer about one key.
#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    /// The key is valid; these claims become `ctx.auth`.
    Active(Map<String, Value>),
    /// The key isn't valid: `401`.
    Inactive,
    /// The verifier couldn't answer (down, timed out, or broke the
    /// contract): `503`.
    Unavailable(String),
}

impl Verdict {
    /// The media type of [`Verdict::request_body`].
    pub const REQUEST_TYPE: &'static str = "application/x-www-form-urlencoded";

    /// The body of an introspection request (RFC 7662 section 2.1).
    pub fn request_body(key: &str) -> Vec<u8> {
        form_urlencoded::Serializer::new(String::new())
            .append_pair("token", key)
            .finish()
            .into_bytes()
    }

    /// The verdict as an introspection response, for caching. `None` for
    /// [`Verdict::Unavailable`], which is never cached.
    pub fn to_json(&self) -> Option<Vec<u8>> {
        let doc = match self {
            Verdict::Active(claims) => {
                let mut doc = claims.clone();
                doc.insert("active".into(), json!(true));
                Value::Object(doc)
            }
            Verdict::Inactive => json!({ "active": false }),
            Verdict::Unavailable(_) => return None,
        };
        serde_json::to_vec(&doc).ok()
    }

    /// How long to cache this verdict, given the scheme's `cache` and the
    /// current time: no longer than an `exp` claim allows, and not at all
    /// once it has passed.
    pub fn cache_ttl(&self, max: Duration, now: u64) -> Option<Duration> {
        match self {
            Verdict::Active(claims) => match claims
                .get("exp")
                .and_then(Value::as_f64)
                .map(|exp| exp.max(0.0) as u64)
            {
                Some(exp) if exp <= now => None,
                Some(exp) => Some(max.min(Duration::from_secs(exp - now))),
                None => Some(max),
            },
            Verdict::Inactive => Some(max),
            Verdict::Unavailable(_) => None,
        }
    }

    /// Reads an introspection response (RFC 7662 section 2.2): a JSON
    /// object with a boolean `active`, whose other members are the claims.
    /// Anything else is a broken verifier, not a bad key, so misconfigured
    /// URLs (and credentials the verifier rejects with `401`) show up as
    /// `503`s rather than as `401`s.
    pub fn from_response(status: u16, body: &[u8]) -> Verdict {
        if status != 200 {
            return Verdict::Unavailable(format!("verifier returned {status}"));
        }
        let Ok(Value::Object(mut doc)) = serde_json::from_slice::<Value>(body) else {
            return Verdict::Unavailable("verifier didn't return a JSON object".into());
        };
        match doc.remove("active") {
            Some(Value::Bool(true)) => Verdict::Active(doc),
            Some(Value::Bool(false)) => Verdict::Inactive,
            _ => Verdict::Unavailable("verifier's response has no boolean `active`".into()),
        }
    }
}

/// A scheme for requests a service signs with a shared secret, as
/// webhooks are: the request carries an HMAC-SHA256 of its body, which
/// only someone holding the secret could have made.
#[derive(Clone)]
pub struct WebhookScheme {
    pub name: String,
    /// The key signatures are made with. Kept out of `Debug`.
    key: Vec<u8>,
    pub signed: Signed,
    /// How far a signed time may be from now, in seconds, for the styles
    /// that sign one. A request older than that may be a replay.
    pub tolerance: u64,
}

impl std::fmt::Debug for WebhookScheme {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebhookScheme")
            .field("name", &self.name)
            .field("signed", &self.signed)
            .field("tolerance", &self.tolerance)
            .finish_non_exhaustive()
    }
}

/// How a service signs its requests: what the signature is over, and
/// where and how it's written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Signed {
    /// The body alone, in one header, after `prefix`, as hex or base64.
    /// GitHub (`X-Hub-Signature-256: sha256=<hex>`) and Shopify sign this
    /// way, and so do many others.
    Body {
        provider: Option<&'static str>,
        /// The header's lowercase name.
        header: String,
        prefix: String,
        base64: bool,
    },
    /// `Stripe-Signature: t=<time>,v1=<hex>`, over `<time>.<body>`.
    Stripe,
    /// `X-Slack-Signature: v0=<hex>` and `X-Slack-Request-Timestamp`,
    /// over `v0:<time>:<body>`.
    Slack,
    /// Standard Webhooks: `<prefix>-id`, `<prefix>-timestamp` and
    /// `<prefix>-signature: v1,<base64>`, over `<id>.<time>.<body>`. The
    /// prefix is `webhook`, or `svix` as Svix's customers get them.
    Standard { prefix: &'static str },
}

impl Signed {
    /// The style for a provider's name in the config.
    pub fn provider(name: &str) -> Option<Signed> {
        Some(match name {
            "github" => Signed::Body {
                provider: Some("github"),
                header: "x-hub-signature-256".into(),
                prefix: "sha256=".into(),
                base64: false,
            },
            "stripe" => Signed::Stripe,
            "slack" => Signed::Slack,
            "standard" => Signed::Standard { prefix: "webhook" },
            "svix" => Signed::Standard { prefix: "svix" },
            _ => return None,
        })
    }

    pub const PROVIDERS: &[&str] = &["github", "slack", "standard", "stripe", "svix"];

    /// The provider's name, or `None` for a signature described in the
    /// config.
    pub fn name(&self) -> Option<&'static str> {
        match self {
            Signed::Body { provider, .. } => *provider,
            Signed::Stripe => Some("stripe"),
            Signed::Slack => Some("slack"),
            Signed::Standard { prefix: "svix" } => Some("svix"),
            Signed::Standard { .. } => Some("standard"),
        }
    }

    /// The header the signature is in, by its lowercase name.
    pub fn header(&self) -> String {
        match self {
            Signed::Body { header, .. } => header.clone(),
            Signed::Stripe => "stripe-signature".into(),
            Signed::Slack => "x-slack-signature".into(),
            Signed::Standard { prefix } => format!("{prefix}-signature"),
        }
    }

    /// Whether the signature covers a time, which `tolerance` bounds.
    pub fn timed(&self) -> bool {
        !matches!(self, Signed::Body { .. })
    }
}

impl WebhookScheme {
    pub fn new(name: &str, key: Vec<u8>, signed: Signed, tolerance: u64) -> WebhookScheme {
        WebhookScheme {
            name: name.to_string(),
            key,
            signed,
            tolerance,
        }
    }
}

#[derive(Debug, Clone)]
pub enum Scheme {
    Jwt(JwtScheme),
    ApiKey(ApiKeyScheme),
    Webhook(WebhookScheme),
}

impl Scheme {
    pub fn name(&self) -> &str {
        match self {
            Scheme::Jwt(s) => &s.name,
            Scheme::ApiKey(s) => &s.name,
            Scheme::Webhook(s) => &s.name,
        }
    }
}

/// Verification keys for one JWT scheme.
pub struct KeySet {
    keys: Vec<(Option<String>, DecodingKey, Option<Algorithm>)>,
}

impl std::fmt::Debug for KeySet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "KeySet({} keys)", self.keys.len())
    }
}

impl KeySet {
    pub fn from_jwks(json: &str) -> Result<KeySet, String> {
        let set: JwkSet = serde_json::from_str(json).map_err(|e| format!("invalid JWKS: {e}"))?;
        let mut keys = Vec::new();
        for jwk in &set.keys {
            let alg = jwk
                .common
                .key_algorithm
                .and_then(|a| a.to_string().parse::<Algorithm>().ok());
            match DecodingKey::from_jwk(jwk) {
                Ok(key) => keys.push((jwk.common.key_id.clone(), key, alg)),
                Err(_) => continue, // unsupported key types are skipped
            }
        }
        if keys.is_empty() {
            return Err("the JWKS has no usable keys".into());
        }
        Ok(KeySet { keys })
    }

    pub fn from_secret(secret: &str) -> Result<KeySet, String> {
        let key = DecodingKey::from_secret(secret.as_bytes())
            .map_err(|e| format!("invalid secret: {e}"))?;
        Ok(KeySet {
            keys: vec![(None, key, None)],
        })
    }

    pub fn from_pem(pem: &str) -> Result<KeySet, String> {
        let bytes = pem.as_bytes();
        let key = DecodingKey::from_rsa_pem(bytes)
            .or_else(|_| DecodingKey::from_ec_pem(bytes))
            .or_else(|_| DecodingKey::from_ed_pem(bytes))
            .map_err(|e| format!("unsupported public key: {e}"))?;
        Ok(KeySet {
            keys: vec![(None, key, None)],
        })
    }

    pub fn has_kid(&self, kid: &str) -> bool {
        self.keys.iter().any(|(k, _, _)| k.as_deref() == Some(kid))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthFailure {
    /// No credentials, or invalid ones: `401`.
    Unauthorized {
        scheme: Option<String>,
        reason: String,
    },
    /// Valid credentials without the required scopes: `403`.
    InsufficientScope { scheme: String, scopes: Vec<String> },
    /// The credential couldn't be checked, because its verifier is down or
    /// misbehaving: `503`.
    Unavailable { scheme: String, reason: String },
}

#[derive(Debug, Clone, PartialEq)]
pub struct AuthSuccess {
    pub scheme: String,
    pub claims: Map<String, Value>,
}

/// What a credential check needs from the request.
pub trait CredentialSource {
    fn header(&self, name: &str) -> Option<&str>;
    fn query(&self, name: &str) -> Option<&str>;
    /// The request's body, when it has been read: a signature is checked
    /// against it.
    fn body(&self) -> Option<&[u8]> {
        None
    }
}

/// Checks a request against an [`AuthReq`].
///
/// `keys` gives a JWT scheme's verification keys; `verdicts` gives a remote
/// API key scheme's verdict on the key this request carries.
pub fn authenticate(
    req: &AuthReq,
    schemes: &BTreeMap<String, Arc<Scheme>>,
    keys: &dyn Fn(&str) -> Option<Arc<KeySet>>,
    verdicts: &dyn Fn(&str) -> Option<Verdict>,
    source: &dyn CredentialSource,
    now: u64,
) -> Result<Option<AuthSuccess>, AuthFailure> {
    let alts = match req {
        AuthReq::Public => return Ok(None),
        AuthReq::AnyOf(alts) => alts,
    };
    let mut first_failure: Option<AuthFailure> = None;
    let mut scope_failure: Option<AuthFailure> = None;
    let mut unavailable: Option<AuthFailure> = None;
    for AuthAlt { scheme, scopes } in alts {
        let Some(s) = schemes.get(scheme) else {
            continue;
        };
        let result = match s.as_ref() {
            Scheme::Jwt(jwt) => check_jwt(jwt, keys, source, now),
            Scheme::ApiKey(k) => match check_api_key(k, verdicts, source) {
                Err(KeyError::Unavailable(reason)) => {
                    unavailable.get_or_insert(AuthFailure::Unavailable {
                        scheme: scheme.clone(),
                        reason,
                    });
                    continue;
                }
                Err(KeyError::Invalid(reason)) => Err(reason),
                Ok(claims) => Ok(claims),
            },
            Scheme::Webhook(w) => check_webhook(w, source, now),
        };
        match result {
            Ok(Some(claims)) => {
                let missing: Vec<String> = scopes
                    .iter()
                    .filter(|s| !has_scope(&claims, s))
                    .cloned()
                    .collect();
                if missing.is_empty() {
                    return Ok(Some(AuthSuccess {
                        scheme: scheme.clone(),
                        claims,
                    }));
                }
                scope_failure.get_or_insert(AuthFailure::InsufficientScope {
                    scheme: scheme.clone(),
                    scopes: scopes.clone(),
                });
            }
            Ok(None) => {}
            Err(reason) => {
                first_failure.get_or_insert(AuthFailure::Unauthorized {
                    scheme: Some(scheme.clone()),
                    reason,
                });
            }
        }
    }
    // A verifier outage outranks an invalid credential: the key it couldn't
    // check may well have been valid.
    Err(scope_failure
        .or(unavailable)
        .or(first_failure)
        .unwrap_or_else(|| AuthFailure::Unauthorized {
            scheme: alts.first().map(|a| a.scheme.clone()),
            reason: "missing credentials".into(),
        }))
}

fn check_jwt(
    scheme: &JwtScheme,
    keys: &dyn Fn(&str) -> Option<Arc<KeySet>>,
    source: &dyn CredentialSource,
    now: u64,
) -> Result<Option<Map<String, Value>>, String> {
    let Some(raw) = source.header(&scheme.header) else {
        return Ok(None);
    };
    let Some(token) = scheme.token(raw) else {
        return Ok(None);
    };
    let header = jsonwebtoken::decode_header(token).map_err(|e| format!("malformed token: {e}"))?;
    if !scheme.algorithms.contains(&header.alg) {
        return Err(format!("algorithm {:?} isn't allowed", header.alg));
    }
    let set = keys(&scheme.name).ok_or("signing keys aren't available yet")?;

    // `jsonwebtoken` 12 rejects a `Validation` whose `.algorithms` spans more
    // than one algorithm family (e.g. default JWKS `[RS256, PS256, ES256, EdDSA]`).
    // `header.alg` was already verified against `scheme.algorithms` above.
    let single_alg_validation;
    let validation = if scheme.algorithms.len() == 1 {
        scheme.validation()
    } else {
        single_alg_validation = {
            let mut v = Validation::new(header.alg);
            v.validate_exp = false;
            v.validate_nbf = false;
            v.validate_aud = false;
            v.required_spec_claims.clear();
            v
        };
        &single_alg_validation
    };

    let candidates = set.keys.iter().filter(|(kid, _, alg)| {
        let kid_ok = match (&header.kid, kid) {
            (Some(want), Some(have)) => want == have,
            _ => true,
        };
        kid_ok && alg.is_none_or(|a| a == header.alg)
    });
    let mut last_error = String::from("no key matches the token");
    let mut claims = None;
    for (_, key, _) in candidates {
        match jsonwebtoken::decode::<Map<String, Value>>(token, key, validation) {
            Ok(data) => {
                claims = Some(data.claims);
                break;
            }
            Err(e) => last_error = format!("invalid token: {e}"),
        }
    }
    let claims = claims.ok_or(last_error)?;

    let (now, leeway) = (now as f64, scheme.leeway as f64);
    // A token must say when it expires: one that doesn't is valid forever
    // once it leaks.
    let Some(exp) = numeric_date(&claims, "exp")? else {
        return Err("token has no `exp` claim".into());
    };
    if now >= exp + leeway {
        return Err("token has expired".into());
    }
    if let Some(nbf) = numeric_date(&claims, "nbf")?
        && now + leeway < nbf
    {
        return Err("token isn't valid yet".into());
    }
    if let Some(iss) = &scheme.issuer
        && claims.get("iss").and_then(Value::as_str) != Some(iss)
    {
        return Err("token has the wrong issuer".into());
    }
    if !scheme.audience.is_empty() {
        let ok = match claims.get("aud") {
            Some(Value::String(a)) => scheme.audience.contains(a),
            Some(Value::Array(list)) => list
                .iter()
                .filter_map(Value::as_str)
                .any(|a| scheme.audience.iter().any(|want| want == a)),
            _ => false,
        };
        if !ok {
            return Err("token wasn't issued for this audience".into());
        }
    }
    Ok(Some(claims))
}

/// A NumericDate claim (RFC 7519 section 2): seconds since the Unix epoch,
/// which may have a fraction. A claim that's present but isn't a number is
/// an error, so a token can't dodge a check by sending `"exp": "never"`.
fn numeric_date(claims: &Map<String, Value>, name: &str) -> Result<Option<f64>, String> {
    match claims.get(name) {
        None => Ok(None),
        Some(v) => match v.as_f64().filter(|n| n.is_finite()) {
            Some(n) => Ok(Some(n)),
            None => Err(format!("token's `{name}` isn't a number")),
        },
    }
}

enum KeyError {
    Invalid(String),
    Unavailable(String),
}

fn check_api_key(
    scheme: &ApiKeyScheme,
    verdicts: &dyn Fn(&str) -> Option<Verdict>,
    source: &dyn CredentialSource,
) -> Result<Option<Map<String, Value>>, KeyError> {
    let Some(provided) = scheme.credential(source) else {
        return Ok(None);
    };
    let keys = match &scheme.keys {
        ApiKeys::Static(keys) => keys,
        ApiKeys::Remote(_) => {
            return match verdicts(&scheme.name) {
                Some(Verdict::Active(claims)) => Ok(Some(claims)),
                Some(Verdict::Inactive) => Err(KeyError::Invalid("invalid API key".into())),
                Some(Verdict::Unavailable(reason)) => Err(KeyError::Unavailable(reason)),
                None => Err(KeyError::Unavailable("the key wasn't verified".into())),
            };
        }
    };
    let matched = keys
        .iter()
        .position(|k| constant_time_eq(k.as_bytes(), provided.as_bytes()));
    match matched {
        Some(index) => {
            let mut claims = Map::new();
            claims.insert("type".into(), json!("api_key"));
            claims.insert("key".into(), json!(index));
            Ok(Some(claims))
        }
        None => Err(KeyError::Invalid("invalid API key".into())),
    }
}

/// Checks a signed request: `Ok(None)` when it carries no signature for
/// this scheme, and an error when the one it carries doesn't hold.
fn check_webhook(
    scheme: &WebhookScheme,
    source: &dyn CredentialSource,
    now: u64,
) -> Result<Option<Map<String, Value>>, String> {
    use base64::Engine;
    use hmac::{Hmac, KeyInit, Mac};
    type HmacSha256 = Hmac<sha2::Sha256>;

    let Some(written) = source.header(&scheme.signed.header()) else {
        return Ok(None);
    };
    let Some(body) = source.body() else {
        return Err(
            "a signed request's body has to be read first, which this route doesn't do".into(),
        );
    };
    let hex = |text: &str| -> Option<Vec<u8>> {
        let text = text.as_bytes();
        text.len().is_multiple_of(2).then_some(())?;
        text.chunks(2)
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok())
            .collect()
    };
    let base64 = |text: &str| base64::engine::general_purpose::STANDARD.decode(text).ok();
    let bad_form = || "the signature isn't written the way this scheme expects".to_string();

    // What was signed, in the pieces it's made of; the signatures to try,
    // of which one has to hold; and the time that was signed, if any.
    let (parts, candidates, time, id): (Vec<&[u8]>, Vec<Vec<u8>>, Option<&str>, Option<&str>) =
        match &scheme.signed {
            Signed::Body {
                prefix,
                base64: b64,
                ..
            } => {
                let text = written
                    .trim()
                    .strip_prefix(prefix.as_str())
                    .ok_or_else(bad_form)?;
                let signature = if *b64 { base64(text) } else { hex(text) };
                (
                    vec![body],
                    vec![signature.ok_or_else(bad_form)?],
                    None,
                    None,
                )
            }
            Signed::Stripe => {
                let mut time = None;
                let mut candidates = Vec::new();
                for field in written.split(',') {
                    match field.trim().split_once('=') {
                        Some(("t", t)) => time = Some(t),
                        Some(("v1", sig)) => candidates.extend(hex(sig)),
                        _ => {}
                    }
                }
                let time = time.ok_or_else(bad_form)?;
                (
                    vec![time.as_bytes(), b".", body],
                    candidates,
                    Some(time),
                    None,
                )
            }
            Signed::Slack => {
                let time = source
                    .header("x-slack-request-timestamp")
                    .ok_or_else(bad_form)?;
                let signature = written.trim().strip_prefix("v0=").and_then(hex);
                (
                    vec![b"v0:", time.as_bytes(), b":", body],
                    vec![signature.ok_or_else(bad_form)?],
                    Some(time),
                    None,
                )
            }
            Signed::Standard { prefix } => {
                let (id, time) = (
                    source
                        .header(&format!("{prefix}-id"))
                        .ok_or_else(bad_form)?,
                    source
                        .header(&format!("{prefix}-timestamp"))
                        .ok_or_else(bad_form)?,
                );
                // Several, while a secret is being replaced: `v1,<a> v1,<b>`.
                let candidates = written
                    .split_whitespace()
                    .filter_map(|s| s.strip_prefix("v1,"))
                    .filter_map(base64)
                    .collect();
                (
                    vec![id.as_bytes(), b".", time.as_bytes(), b".", body],
                    candidates,
                    Some(time),
                    Some(id),
                )
            }
        };

    let mut mac = HmacSha256::new_from_slice(&scheme.key).map_err(|e| e.to_string())?;
    for part in parts {
        mac.update(part);
    }
    // `verify_slice` compares in constant time.
    if !candidates
        .iter()
        .any(|signature| mac.clone().verify_slice(signature).is_ok())
    {
        return Err("the signature doesn't match the request".into());
    }
    // Only once the signature holds is the time it covers the sender's.
    if let Some(time) = time {
        let signed_at: u64 = time.trim().parse().map_err(|_| bad_form())?;
        if signed_at.abs_diff(now) > scheme.tolerance {
            return Err(format!(
                "the request was signed more than {}s from now, so it may be a replay",
                scheme.tolerance
            ));
        }
    }
    let mut claims = Map::new();
    claims.insert("type".into(), json!("webhook"));
    if let Some(provider) = scheme.signed.name() {
        claims.insert("provider".into(), json!(provider));
    }
    if let Some(id) = id {
        claims.insert("id".into(), json!(id));
    }
    Ok(Some(claims))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn has_scope(claims: &Map<String, Value>, scope: &str) -> bool {
    let check = |v: &Value| match v {
        Value::String(s) => s.split_whitespace().any(|s| s == scope),
        Value::Array(list) => list.iter().any(|s| s.as_str() == Some(scope)),
        _ => false,
    };
    claims.get("scope").is_some_and(check) || claims.get("scp").is_some_and(check)
}

/// The challenge an API key scheme answers with. No registered HTTP
/// authentication scheme covers API keys, but a `401` must carry a
/// challenge (RFC 9110 section 15.5.2), and clients skip ones they don't
/// know.
const API_KEY_CHALLENGE: &str = "ApiKey";

/// The same for a signed request.
const SIGNATURE_CHALLENGE: &str = "Signature";

/// The `WWW-Authenticate` header for a failure.
pub fn www_authenticate(
    failure: &AuthFailure,
    schemes: &BTreeMap<String, Arc<Scheme>>,
) -> Option<String> {
    let scheme_name = match failure {
        AuthFailure::Unauthorized { scheme, .. } => scheme.as_deref()?,
        AuthFailure::InsufficientScope { scheme, .. } => scheme,
        AuthFailure::Unavailable { .. } => return None,
    };
    let jwt = match schemes.get(scheme_name)?.as_ref() {
        Scheme::Jwt(jwt) => jwt,
        Scheme::ApiKey(_) => return Some(API_KEY_CHALLENGE.into()),
        Scheme::Webhook(_) => return Some(SIGNATURE_CHALLENGE.into()),
    };
    let mut parts = Vec::new();
    match failure {
        AuthFailure::Unauthorized { reason, .. } => {
            if reason != "missing credentials" {
                parts.push("error=\"invalid_token\"".to_string());
            }
        }
        AuthFailure::InsufficientScope { scopes, .. } => {
            parts.push("error=\"insufficient_scope\"".to_string());
            parts.push(format!("scope=\"{}\"", scopes.join(" ")));
        }
        AuthFailure::Unavailable { .. } => {}
    }
    if let Some(pr) = &jwt.protected_resource {
        parts.push(format!("resource_metadata=\"{}\"", pr.metadata_url()));
    }
    if parts.is_empty() {
        Some("Bearer".into())
    } else {
        Some(format!("Bearer {}", parts.join(", ")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jsonwebtoken::{EncodingKey, Header, encode};

    struct Req(Vec<(&'static str, String)>);
    impl CredentialSource for Req {
        fn header(&self, name: &str) -> Option<&str> {
            self.0
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, v)| v.as_str())
        }
        fn query(&self, _: &str) -> Option<&str> {
            None
        }
    }

    fn jwt_scheme() -> Arc<Scheme> {
        Arc::new(Scheme::Jwt(JwtScheme {
            name: "jwt".into(),
            header: "authorization".into(),
            issuer: Some("https://auth.example.com/".into()),
            audience: vec!["api".into()],
            algorithms: vec![Algorithm::HS256],
            leeway: 0,
            keys: JwtKeys::Secret("secret".into()),
            protected_resource: Some(ProtectedResource {
                resource: "https://api.example.com/mcp".into(),
                authorization_servers: vec!["https://auth.example.com/".into()],
                scopes_supported: vec![],
                resource_name: None,
            }),
            cached: Default::default(),
        }))
    }

    fn token(claims: Value) -> String {
        encode(
            &Header::new(Algorithm::HS256),
            &claims,
            &EncodingKey::from_secret(b"secret").unwrap(),
        )
        .unwrap()
    }

    fn run(
        req: &AuthReq,
        headers: Vec<(&'static str, String)>,
    ) -> Result<Option<AuthSuccess>, AuthFailure> {
        let mut schemes = BTreeMap::new();
        schemes.insert("jwt".to_string(), jwt_scheme());
        schemes.insert(
            "key".to_string(),
            Arc::new(Scheme::ApiKey(ApiKeyScheme {
                name: "key".into(),
                header: Some("x-api-key".into()),
                query: None,
                keys: ApiKeys::Static(vec!["k1".into()]),
            })),
        );
        schemes.insert(
            "remote".to_string(),
            Arc::new(Scheme::ApiKey(ApiKeyScheme {
                name: "remote".into(),
                header: Some("x-customer-key".into()),
                query: None,
                keys: ApiKeys::Remote(KeyVerifier {
                    url: "https://auth.example.com/verify-key".into(),
                    headers: vec![],
                    timeout: Duration::from_secs(1),
                    cache: None,
                }),
            })),
        );
        let set = Arc::new(KeySet::from_secret("secret").unwrap());
        let verdict = |name: &str| -> Option<Verdict> {
            if name != "remote" {
                return None;
            }
            let key = headers.iter().find(|(n, _)| *n == "x-customer-key")?;
            Some(match key.1.as_str() {
                "good" => Verdict::Active(
                    json!({"sub": "customer_1", "scope": "reports:read"})
                        .as_object()
                        .cloned()
                        .unwrap(),
                ),
                "down" => Verdict::Unavailable("verifier returned 502".into()),
                _ => Verdict::Inactive,
            })
        };
        authenticate(
            req,
            &schemes,
            &|_| Some(set.clone()),
            &verdict,
            &Req(headers.clone()),
            1_000,
        )
    }

    fn jwt_req(scopes: &[&str]) -> AuthReq {
        AuthReq::AnyOf(vec![AuthAlt {
            scheme: "jwt".into(),
            scopes: scopes.iter().map(|s| s.to_string()).collect(),
        }])
    }

    #[test]
    fn jwt_success_and_scopes() {
        let t = token(
            json!({"sub": "u1", "iss": "https://auth.example.com/", "aud": "api", "exp": 2000, "scope": "a b"}),
        );
        let headers = vec![("authorization", format!("Bearer {t}"))];
        let ok = run(&jwt_req(&["a"]), headers.clone()).unwrap().unwrap();
        assert_eq!(ok.claims["sub"], "u1");
        let err = run(&jwt_req(&["c"]), headers).unwrap_err();
        assert!(matches!(err, AuthFailure::InsufficientScope { .. }));
    }

    #[test]
    fn jwt_accepts_token_under_multi_family_algorithms() {
        // jsonwebtoken 12 rejects Validation whose .algorithms spans multiple families
        // (e.g. HMAC/RSA/ECDSA/EdDSA). authenticate() must check header.alg against the
        // allowed list first and construct a single-algorithm Validation.
        let scheme = Arc::new(Scheme::Jwt(JwtScheme {
            name: "jwt".into(),
            header: "authorization".into(),
            issuer: Some("https://auth.example.com/".into()),
            audience: vec!["api".into()],
            algorithms: vec![
                Algorithm::HS256,
                Algorithm::RS256,
                Algorithm::PS256,
                Algorithm::ES256,
                Algorithm::EdDSA,
            ],
            leeway: 0,
            keys: JwtKeys::Secret("secret".into()),
            protected_resource: None,
            cached: Default::default(),
        }));
        let mut schemes = BTreeMap::new();
        schemes.insert("jwt".to_string(), scheme);
        let set = Arc::new(KeySet::from_secret("secret").unwrap());
        let no_verdict = |_: &str| None;

        let ok_tok = token(
            json!({"sub": "u-multi", "iss": "https://auth.example.com/", "aud": "api", "exp": 2000}),
        );
        let ok = authenticate(
            &jwt_req(&[]),
            &schemes,
            &|_| Some(set.clone()),
            &no_verdict,
            &Req(vec![("authorization", format!("Bearer {ok_tok}"))]),
            1_000,
        )
        .expect("multi-family allowed algorithm list must validate matching token")
        .unwrap();
        assert_eq!(ok.claims["sub"], "u-multi");

        let disallowed_tok = encode(
            &Header::new(Algorithm::HS384),
            &json!({"sub": "u-bad", "iss": "https://auth.example.com/", "aud": "api", "exp": 2000}),
            &EncodingKey::from_secret(b"secret").unwrap(),
        )
        .unwrap();
        let err = authenticate(
            &jwt_req(&[]),
            &schemes,
            &|_| Some(set.clone()),
            &no_verdict,
            &Req(vec![("authorization", format!("Bearer {disallowed_tok}"))]),
            1_000,
        )
        .unwrap_err();
        assert!(matches!(err, AuthFailure::Unauthorized { .. }), "{err:?}");
    }

    #[test]
    fn jwt_rejections() {
        let expired = token(json!({"iss": "https://auth.example.com/", "aud": "api", "exp": 10}));
        let wrong_aud =
            token(json!({"iss": "https://auth.example.com/", "aud": "other", "exp": 2000}));
        for t in [expired, wrong_aud, "garbage".to_string()] {
            let err = run(
                &jwt_req(&[]),
                vec![("authorization", format!("Bearer {t}"))],
            )
            .unwrap_err();
            assert!(matches!(err, AuthFailure::Unauthorized { .. }), "{err:?}");
        }
        // `exp` and `nbf` are NumericDates: a fraction counts, the moment of
        // expiry is already too late, and anything else is rejected.
        let claims = |extra: Value| {
            let mut c = json!({"iss": "https://auth.example.com/", "aud": "api"});
            c.as_object_mut()
                .unwrap()
                .extend(extra.as_object().cloned().unwrap());
            vec![("authorization", format!("Bearer {}", token(c)))]
        };
        assert!(run(&jwt_req(&[]), claims(json!({"exp": 1000.5}))).is_ok());
        for bad in [
            json!({}),
            json!({"nbf": 0}),
            json!({"exp": 999.5}),
            json!({"exp": 1000}),
            json!({"exp": "2000"}),
            json!({"exp": null}),
            json!({"exp": 2000, "nbf": 1000.5}),
            json!({"exp": 2000, "nbf": "0"}),
        ] {
            let err = run(&jwt_req(&[]), claims(bad.clone())).unwrap_err();
            assert!(matches!(err, AuthFailure::Unauthorized { .. }), "{bad}");
        }
        let missing = run(&jwt_req(&[]), vec![]).unwrap_err();
        assert_eq!(
            missing,
            AuthFailure::Unauthorized {
                scheme: Some("jwt".into()),
                reason: "missing credentials".into()
            }
        );
    }

    #[test]
    fn any_of_and_api_keys() {
        let req = AuthReq::AnyOf(vec![
            AuthAlt {
                scheme: "jwt".into(),
                scopes: vec![],
            },
            AuthAlt {
                scheme: "key".into(),
                scopes: vec![],
            },
        ]);
        let ok = run(&req, vec![("x-api-key", "k1".into())])
            .unwrap()
            .unwrap();
        assert_eq!(ok.scheme, "key");
        assert!(run(&req, vec![("x-api-key", "nope".into())]).is_err());
        assert_eq!(run(&AuthReq::Public, vec![]).unwrap(), None);
    }

    #[test]
    fn remote_api_keys() {
        let req = |scopes: &[&str]| {
            AuthReq::AnyOf(vec![AuthAlt {
                scheme: "remote".into(),
                scopes: scopes.iter().map(|s| s.to_string()).collect(),
            }])
        };
        let ok = run(
            &req(&["reports:read"]),
            vec![("x-customer-key", "good".into())],
        )
        .unwrap()
        .unwrap();
        assert_eq!(ok.claims["sub"], "customer_1");
        assert!(matches!(
            run(
                &req(&["reports:write"]),
                vec![("x-customer-key", "good".into())]
            ),
            Err(AuthFailure::InsufficientScope { .. })
        ));
        assert!(matches!(
            run(&req(&[]), vec![("x-customer-key", "bad".into())]),
            Err(AuthFailure::Unauthorized { .. })
        ));
        assert!(matches!(
            run(&req(&[]), vec![("x-customer-key", "down".into())]),
            Err(AuthFailure::Unavailable { .. })
        ));
        assert_eq!(
            run(&req(&[]), vec![]).unwrap_err(),
            AuthFailure::Unauthorized {
                scheme: Some("remote".into()),
                reason: "missing credentials".into()
            }
        );

        // An outage outranks another scheme's rejection, and doesn't stop
        // another scheme from succeeding.
        let either = AuthReq::AnyOf(vec![
            AuthAlt {
                scheme: "key".into(),
                scopes: vec![],
            },
            AuthAlt {
                scheme: "remote".into(),
                scopes: vec![],
            },
        ]);
        let down_and_bad = vec![
            ("x-api-key", "nope".to_string()),
            ("x-customer-key", "down".to_string()),
        ];
        assert!(matches!(
            run(&either, down_and_bad),
            Err(AuthFailure::Unavailable { .. })
        ));
        let down_and_good = vec![
            ("x-api-key", "k1".to_string()),
            ("x-customer-key", "down".to_string()),
        ];
        assert_eq!(run(&either, down_and_good).unwrap().unwrap().scheme, "key");
    }

    #[test]
    fn verdict_contract() {
        assert_eq!(
            Verdict::from_response(
                200,
                br#"{"active": true, "sub": "c1", "scope": "a b", "exp": 2000}"#
            ),
            Verdict::Active(
                json!({"sub": "c1", "scope": "a b", "exp": 2000})
                    .as_object()
                    .cloned()
                    .unwrap()
            )
        );
        assert_eq!(
            Verdict::from_response(200, br#"{"active": true}"#),
            Verdict::Active(Map::new())
        );
        assert_eq!(
            Verdict::from_response(200, br#"{"active": false}"#),
            Verdict::Inactive
        );
        for (status, body) in [
            (401, &br#"{"active": false}"#[..]),
            (500, b""),
            (200, b"not json"),
            (200, br#"{"active": "yes"}"#),
            (200, br#"{"sub": "c1"}"#),
            (200, br#"{"active": 1}"#),
            (200, br#"[true]"#),
        ] {
            assert!(
                matches!(
                    Verdict::from_response(status, body),
                    Verdict::Unavailable(_)
                ),
                "{status} {}",
                String::from_utf8_lossy(body)
            );
        }
        assert_eq!(Verdict::request_body("k"), b"token=k");
        assert_eq!(
            Verdict::request_body("a+b &=/\u{e9}"),
            b"token=a%2Bb+%26%3D%2F%C3%A9"
        );
    }

    #[test]
    fn verdict_caching() {
        let active = |claims: Value| Verdict::Active(claims.as_object().cloned().unwrap());
        let max = Duration::from_secs(30);
        for v in [active(json!({"sub": "c1"})), Verdict::Inactive] {
            let json = v.to_json().unwrap();
            assert_eq!(Verdict::from_response(200, &json), v, "round trip");
            assert_eq!(v.cache_ttl(max, 1_000), Some(max));
        }
        assert_eq!(Verdict::Unavailable("down".into()).to_json(), None);
        assert_eq!(
            Verdict::Unavailable("down".into()).cache_ttl(max, 1_000),
            None
        );
        // An `exp` claim caps the TTL, and an expired one isn't cached.
        assert_eq!(
            active(json!({"exp": 1_010})).cache_ttl(max, 1_000),
            Some(Duration::from_secs(10))
        );
        assert_eq!(active(json!({"exp": 1_000})).cache_ttl(max, 1_000), None);
        assert_eq!(
            active(json!({"exp": 9_999})).cache_ttl(max, 1_000),
            Some(max)
        );
    }

    #[test]
    fn www_authenticate_header() {
        let mut schemes = BTreeMap::new();
        schemes.insert("jwt".to_string(), jwt_scheme());
        let h = www_authenticate(
            &AuthFailure::InsufficientScope {
                scheme: "jwt".into(),
                scopes: vec!["billing:write".into()],
            },
            &schemes,
        )
        .unwrap();
        assert_eq!(
            h,
            "Bearer error=\"insufficient_scope\", scope=\"billing:write\", resource_metadata=\"https://api.example.com/.well-known/oauth-protected-resource/mcp\""
        );
        // An API key scheme has a challenge too: every `401` needs one.
        schemes.insert(
            "key".to_string(),
            Arc::new(Scheme::ApiKey(ApiKeyScheme {
                name: "key".into(),
                header: Some("x-api-key".into()),
                query: None,
                keys: ApiKeys::Static(vec!["k1".into()]),
            })),
        );
        let unauthorized = |scheme: &str| AuthFailure::Unauthorized {
            scheme: Some(scheme.into()),
            reason: "missing credentials".into(),
        };
        assert_eq!(
            www_authenticate(&unauthorized("key"), &schemes).as_deref(),
            Some("ApiKey")
        );
        assert!(
            www_authenticate(&unauthorized("jwt"), &schemes)
                .unwrap()
                .starts_with("Bearer resource_metadata=")
        );
        let resource = |url: &str| ProtectedResource {
            resource: url.into(),
            authorization_servers: vec![],
            scopes_supported: vec![],
            resource_name: None,
        };
        for (url, metadata, paths) in [
            (
                "https://api.example.com",
                "https://api.example.com/.well-known/oauth-protected-resource",
                1,
            ),
            (
                "https://api.example.com/",
                "https://api.example.com/.well-known/oauth-protected-resource",
                1,
            ),
            (
                "https://api.example.com:8443/a/b/?x=1",
                "https://api.example.com:8443/.well-known/oauth-protected-resource/a/b",
                2,
            ),
        ] {
            assert_eq!(resource(url).metadata_url(), metadata, "{url}");
            assert_eq!(resource(url).well_known_paths().len(), paths, "{url}");
        }
        let Scheme::Jwt(jwt) = jwt_scheme().as_ref().clone() else {
            unreachable!()
        };
        assert_eq!(
            jwt.protected_resource.unwrap().well_known_paths(),
            vec![
                "/.well-known/oauth-protected-resource",
                "/.well-known/oauth-protected-resource/mcp"
            ]
        );
    }

    #[test]
    fn kid_and_verdict_keys() {
        let mut header = Header::new(Algorithm::HS256);
        header.kid = Some("k1".into());
        let token = encode(
            &header,
            &json!({ "sub": "a" }),
            &EncodingKey::from_secret(b"secret").unwrap(),
        )
        .unwrap();
        let Scheme::Jwt(mut scheme) = jwt_scheme().as_ref().clone() else {
            unreachable!()
        };
        let kid = |scheme: &JwtScheme, header: &'static str, value: String| {
            token_kid(scheme, &Req(vec![(header, value)]))
        };
        assert_eq!(
            kid(&scheme, "authorization", format!("Bearer {token}")).as_deref(),
            Some("k1")
        );
        assert_eq!(kid(&scheme, "authorization", "Bearer nope".into()), None);
        assert_eq!(
            kid(&scheme, "authorization", format!("Basic {token}")),
            None
        );
        assert_eq!(token_kid(&scheme, &Req(vec![])), None);
        // A scheme on another header carries the bare token there.
        scheme.header = "x-token".into();
        assert_eq!(
            kid(&scheme, "x-token", token.clone()).as_deref(),
            Some("k1")
        );
        assert_eq!(
            kid(&scheme, "authorization", format!("Bearer {token}")),
            None
        );

        // Keys are cached per source, and the cache key doesn't hold it.
        let cached = scheme.cache_key();
        assert!(cached.starts_with("jwt|") && !cached.contains("secret"));
        let mut rotated = scheme.clone();
        rotated.keys = JwtKeys::Secret("rotated".into());
        assert_ne!(cached, rotated.cache_key());
        let mut moved = scheme.clone();
        moved.keys = JwtKeys::Jwks("secret".into());
        assert_ne!(cached, moved.cache_key());
        assert_ne!(rotated.cache_key(), moved.cache_key());

        let verifier = KeyVerifier {
            url: "https://keys.example/verify".into(),
            headers: vec![],
            timeout: Duration::from_secs(1),
            cache: None,
        };
        let key = verifier.cache_key("sk_live_1");
        assert!(key.starts_with("auth|") && !key.contains("sk_live_1"));
        assert_ne!(key, verifier.cache_key("sk_live_2"));
    }
    /// A signed request: headers and the body the signature is over.
    struct Signature<'a>(Vec<(&'static str, &'a str)>, &'a [u8]);
    impl CredentialSource for Signature<'_> {
        fn header(&self, name: &str) -> Option<&str> {
            self.0.iter().find(|(n, _)| *n == name).map(|(_, v)| *v)
        }
        fn query(&self, _: &str) -> Option<&str> {
            None
        }
        fn body(&self) -> Option<&[u8]> {
            Some(self.1)
        }
    }

    fn webhook(provider: &str, key: &[u8]) -> BTreeMap<String, Arc<Scheme>> {
        let signed = Signed::provider(provider).unwrap();
        let scheme = WebhookScheme::new("hooks", key.to_vec(), signed, 300);
        BTreeMap::from([("hooks".to_string(), Arc::new(Scheme::Webhook(scheme)))])
    }

    fn signed(
        schemes: &BTreeMap<String, Arc<Scheme>>,
        source: &dyn CredentialSource,
        now: u64,
    ) -> Result<Option<AuthSuccess>, AuthFailure> {
        let req = AuthReq::AnyOf(vec![AuthAlt {
            scheme: "hooks".into(),
            scopes: Vec::new(),
        }]);
        authenticate(&req, schemes, &|_| None, &|_| None, source, now)
    }

    fn reason(result: Result<Option<AuthSuccess>, AuthFailure>) -> String {
        match result {
            Err(AuthFailure::Unauthorized { reason, .. }) => reason,
            other => panic!("expected a 401, got {other:?}"),
        }
    }

    /// Each provider's own published example: the secret, the request and
    /// the signature its documentation gives for them.
    #[test]
    fn webhook_signatures_match_each_providers_published_example() {
        // GitHub, "Validating webhook deliveries".
        let github = webhook("github", b"It's a Secret to Everybody");
        let sig = "sha256=757107ea0eb2509fc211221cce984b8a37570b6d7586c22c46f4379c8b043e17";
        let ok = signed(
            &github,
            &Signature(vec![("x-hub-signature-256", sig)], b"Hello, World!"),
            0,
        );
        assert_eq!(
            ok.unwrap().unwrap().claims,
            json!({ "type": "webhook", "provider": "github" })
                .as_object()
                .unwrap()
                .clone()
        );
        // One byte of the body changed.
        let tampered = signed(
            &github,
            &Signature(vec![("x-hub-signature-256", sig)], b"Hello, World?"),
            0,
        );
        assert_eq!(reason(tampered), "the signature doesn't match the request");

        // Slack, "Verifying requests from Slack".
        let slack = webhook("slack", b"8f742231b10e8888abcd99yyyzzz85a5");
        let body = b"token=xyzz0WbapA4vBCDEFasx0q6G&team_id=T1DC2JH3J&team_domain=testteamnow&channel_id=G8PSS9T3V&channel_name=foobar&user_id=U2CERLKJA&user_name=roadrunner&command=%2Fwebhook-collect&text=&response_url=https%3A%2F%2Fhooks.slack.com%2Fcommands%2FT1DC2JH3J%2F397700885554%2F96rGlfmibIGlgcZRskXaIFfN&trigger_id=398738663015.47445629121.803a0bc887a14d10d2c447fce8b6703c";
        let headers = vec![
            (
                "x-slack-signature",
                "v0=a2114d57b48eac39b9ad189dd8316235a7b4a8d21a10bd27519666489c69b503",
            ),
            ("x-slack-request-timestamp", "1531420618"),
        ];
        let at = 1_531_420_618;
        assert!(signed(&slack, &Signature(headers.clone(), body), at + 60).is_ok());
        // The same request an hour later is a replay.
        let late = signed(&slack, &Signature(headers.clone(), body), at + 3600);
        assert!(reason(late).contains("may be a replay"));
        // So is one whose time was changed to look recent: the signature
        // covers the time.
        let mut moved = headers;
        moved[1].1 = "1531424218";
        let forged = signed(&slack, &Signature(moved, body), at + 3600);
        assert_eq!(reason(forged), "the signature doesn't match the request");

        // Standard Webhooks, as Svix documents it. The secret is base64
        // after `whsec_`, which the compiler decodes.
        use base64::Engine;
        let key = base64::engine::general_purpose::STANDARD
            .decode("MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw")
            .unwrap();
        let body = br#"{"test": 2432232314}"#;
        for prefix in ["svix", "webhook"] {
            let names: [&'static str; 3] = match prefix {
                "svix" => ["svix-id", "svix-timestamp", "svix-signature"],
                _ => ["webhook-id", "webhook-timestamp", "webhook-signature"],
            };
            let provider = if prefix == "svix" { "svix" } else { "standard" };
            let schemes = webhook(provider, &key);
            // A second signature, as sent while a secret is replaced.
            let sent = "v1,AAAA v1,g0hM9SsE+OTPJTGt/tmIKtSyZlE3uFJELVlNIOLJ1OE=";
            let headers = vec![
                (names[0], "msg_p5jXN8AQM9LWM0D4loKWxJek"),
                (names[1], "1614265330"),
                (names[2], sent),
            ];
            let ok = signed(&schemes, &Signature(headers, body), 1_614_265_330)
                .unwrap()
                .unwrap();
            assert_eq!(ok.claims["id"], "msg_p5jXN8AQM9LWM0D4loKWxJek");
            assert_eq!(ok.claims["provider"], provider);
        }
    }

    #[test]
    fn webhook_signatures_for_stripe_and_for_a_header_of_ones_own() {
        use hmac::{Hmac, KeyInit, Mac};
        let sign = |key: &[u8], message: &[u8]| -> Vec<u8> {
            let mut mac = Hmac::<sha2::Sha256>::new_from_slice(key).unwrap();
            mac.update(message);
            mac.finalize().into_bytes().to_vec()
        };
        let hex = |bytes: &[u8]| -> String { bytes.iter().map(|b| format!("{b:02x}")).collect() };

        // Stripe signs `<time>.<body>` with the secret as it's written.
        let stripe = webhook("stripe", b"whsec_test");
        let body = br#"{"id":"evt_1"}"#;
        let v1 = hex(&sign(
            b"whsec_test",
            &[b"1700000000.".as_slice(), body].concat(),
        ));
        // An older scheme's signature rides along, and is ignored.
        let header = format!("t=1700000000,v1={v1},v0=00ff");
        let source = Signature(vec![("stripe-signature", &header)], body);
        let ok = signed(&stripe, &source, 1_700_000_100).unwrap().unwrap();
        assert_eq!(ok.claims["provider"], "stripe");
        assert!(reason(signed(&stripe, &source, 1_700_000_301)).contains("may be a replay"));
        // Signed by someone with another secret.
        let other = hex(&sign(
            b"whsec_other",
            &[b"1700000000.".as_slice(), body].concat(),
        ));
        let header = format!("t=1700000000,v1={other}");
        let wrong = signed(
            &stripe,
            &Signature(vec![("stripe-signature", &header)], body),
            1_700_000_100,
        );
        assert_eq!(reason(wrong), "the signature doesn't match the request");

        // A header described in the config: base64, as Shopify writes it.
        use base64::Engine;
        let scheme = WebhookScheme::new(
            "hooks",
            b"shpss".to_vec(),
            Signed::Body {
                provider: None,
                header: "x-shopify-hmac-sha256".into(),
                prefix: String::new(),
                base64: true,
            },
            300,
        );
        let schemes = BTreeMap::from([("hooks".to_string(), Arc::new(Scheme::Webhook(scheme)))]);
        let sig = base64::engine::general_purpose::STANDARD.encode(sign(b"shpss", b"{}"));
        let ok = signed(
            &schemes,
            &Signature(vec![("x-shopify-hmac-sha256", &sig)], b"{}"),
            0,
        );
        assert_eq!(
            ok.unwrap().unwrap().claims,
            json!({ "type": "webhook" }).as_object().unwrap().clone()
        );
        // Not a signature at all, and no signature.
        let junk = signed(
            &schemes,
            &Signature(vec![("x-shopify-hmac-sha256", "not base64!")], b"{}"),
            0,
        );
        assert!(reason(junk).contains("isn't written the way"));
        let none = signed(&schemes, &Signature(Vec::new(), b"{}"), 0);
        assert_eq!(reason(none), "missing credentials");
        // A scheme asked about a body nobody read fails closed.
        let unread = signed(&schemes, &Req(vec![("x-shopify-hmac-sha256", sig)]), 0);
        assert!(reason(unread).contains("has to be read first"));
    }
}
