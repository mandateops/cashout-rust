//! Authentication: HS256 JWTs for people, constant-time static tokens for service accounts.
//! Authorisation is by role; every query is also scoped to the principal's tenant.

use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use serde::Deserialize;
use subtle::ConstantTimeEq;
use thiserror::Error;

use crate::config::ServiceTokens;

/// The JWT issuer this API accepts.
const ISSUER: &str = "cashout";
/// The JWT audience this API accepts.
const AUDIENCE: &str = "cashout-api";
/// Subjects with this prefix belong to service accounts and are refused in JWTs.
const SERVICE_PREFIX: &str = "svc-";

/// What a principal may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// Holds a wallet: adds own bank accounts and payees, cashes out from own wallet.
    WalletUser,
    /// Verifies bank accounts, records deposits when enabled, settles parked withdrawals.
    Operator,
    /// Reads cash-out history and capacity; changes nothing.
    Viewer,
}

/// An authenticated caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Principal {
    /// The tenant every query is scoped to.
    pub tenant: String,
    /// Stable subject: a wallet user's subject is their wallet owner identity.
    pub subject: String,
    roles: Vec<Role>,
}

impl Principal {
    /// Whether the principal holds `role`.
    #[must_use]
    pub fn has(&self, role: Role) -> bool {
        self.roles.contains(&role)
    }
}

/// Why a request was not authenticated. The client sees only "unauthorised".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum AuthError {
    /// No bearer token.
    #[error("missing bearer token")]
    Missing,
    /// The token is not valid.
    #[error("invalid token")]
    Invalid,
}

#[derive(Deserialize)]
struct Claims {
    sub: String,
    tenant: String,
    roles: Vec<Role>,
}

/// Verifies bearer tokens.
#[derive(Clone)]
pub struct Authenticator {
    jwt: Option<(DecodingKey, Validation)>,
    services: Option<ServiceTokens>,
}

impl std::fmt::Debug for Authenticator {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Authenticator")
            .field("jwt", &self.jwt.is_some())
            .field("services", &self.services)
            .finish()
    }
}

impl Authenticator {
    /// Builds an authenticator from the configured secret and service tokens.
    #[must_use]
    pub fn new(jwt_secret: Option<&str>, services: Option<ServiceTokens>) -> Self {
        let jwt = jwt_secret.map(|secret| {
            let mut validation = Validation::new(Algorithm::HS256);
            validation.set_issuer(&[ISSUER]);
            validation.set_audience(&[AUDIENCE]);
            validation.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
            let key = DecodingKey::from_secret(secret.as_bytes())
                .unwrap_or_else(|error| panic!("invalid JWT secret: {error}"));
            (key, validation)
        });
        Self { jwt, services }
    }

    /// Authenticates an `Authorization` header value.
    ///
    /// # Errors
    /// [`AuthError`] when the header is absent or the token is not valid.
    pub fn authenticate(&self, header: Option<&str>) -> Result<Principal, AuthError> {
        let token = header
            .and_then(|value| value.strip_prefix("Bearer "))
            .ok_or(AuthError::Missing)?;
        if let Some(principal) = self.service_principal(token) {
            return Ok(principal);
        }
        let (key, validation) = self.jwt.as_ref().ok_or(AuthError::Invalid)?;
        let claims = jsonwebtoken::decode::<Claims>(token, key, validation)
            .map_err(|_| AuthError::Invalid)?
            .claims;
        let valid = !claims.sub.is_empty()
            && !claims.sub.starts_with(SERVICE_PREFIX)
            && !claims.tenant.is_empty()
            && !claims.roles.is_empty();
        if !valid {
            return Err(AuthError::Invalid);
        }
        Ok(Principal {
            tenant: claims.tenant,
            subject: claims.sub,
            roles: claims.roles,
        })
    }

    fn service_principal(&self, token: &str) -> Option<Principal> {
        let services = self.services.as_ref()?;
        let accounts = [
            (&services.client, "svc-client", Role::WalletUser),
            (&services.operator, "svc-operator", Role::Operator),
            (&services.viewer, "svc-viewer", Role::Viewer),
        ];
        let mut matched = None;
        // Compare against every configured token so timing does not reveal which one matched.
        for (configured, subject, role) in accounts {
            if let Some(expected) = configured
                && bool::from(expected.as_bytes().ct_eq(token.as_bytes()))
            {
                matched = Some((subject, role));
            }
        }
        matched.map(|(subject, role)| Principal {
            tenant: services.tenant.clone(),
            subject: subject.to_owned(),
            roles: vec![role],
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jsonwebtoken::{EncodingKey, Header};
    use serde::Serialize;

    const SECRET: &str = "test-secret-0123456789-0123456789";

    #[derive(Serialize)]
    struct TestClaims<'claims> {
        sub: &'claims str,
        tenant: &'claims str,
        roles: Vec<&'claims str>,
        iss: &'claims str,
        aud: &'claims str,
        exp: i64,
    }

    fn token(claims: &TestClaims<'_>, algorithm: Algorithm, secret: &str) -> String {
        let key = EncodingKey::from_secret(secret.as_bytes())
            .unwrap_or_else(|error| panic!("invalid test JWT secret: {error}"));
        jsonwebtoken::encode(&Header::new(algorithm), claims, &key).unwrap_or_default()
    }

    fn valid() -> TestClaims<'static> {
        TestClaims {
            sub: "user-1",
            tenant: "tenant-a",
            roles: vec!["wallet_user"],
            iss: ISSUER,
            aud: AUDIENCE,
            exp: chrono::Utc::now().timestamp() + 600,
        }
    }

    fn authenticator() -> Authenticator {
        Authenticator::new(
            Some(SECRET),
            Some(ServiceTokens {
                tenant: "audit-tenant".to_owned(),
                client: Some("client-token-0123456789abcdef".to_owned()),
                operator: None,
                viewer: Some("viewer-token-0123456789abcdef".to_owned()),
            }),
        )
    }

    fn bearer(token: &str) -> String {
        format!("Bearer {token}")
    }

    #[test]
    fn accepts_a_valid_jwt() {
        let header = bearer(&token(&valid(), Algorithm::HS256, SECRET));
        let principal = authenticator().authenticate(Some(&header));
        assert!(
            matches!(principal, Ok(ref found) if found.subject == "user-1" && found.has(Role::WalletUser))
        );
    }

    #[test]
    fn refuses_bad_jwts() {
        let expired = TestClaims {
            exp: chrono::Utc::now().timestamp() - 600,
            ..valid()
        };
        let audience = TestClaims {
            aud: "other",
            ..valid()
        };
        let tenantless = TestClaims {
            tenant: "",
            ..valid()
        };
        let service = TestClaims {
            sub: "svc-client",
            ..valid()
        };
        let roleless = TestClaims {
            roles: vec![],
            ..valid()
        };
        for claims in [expired, audience, tenantless, service, roleless] {
            let header = bearer(&token(&claims, Algorithm::HS256, SECRET));
            assert_eq!(
                authenticator().authenticate(Some(&header)),
                Err(AuthError::Invalid)
            );
        }
        let wrong_key = bearer(&token(
            &valid(),
            Algorithm::HS256,
            "another-secret-0123456789-012345",
        ));
        assert_eq!(
            authenticator().authenticate(Some(&wrong_key)),
            Err(AuthError::Invalid)
        );
        let wrong_algorithm = bearer(&token(&valid(), Algorithm::HS384, SECRET));
        assert_eq!(
            authenticator().authenticate(Some(&wrong_algorithm)),
            Err(AuthError::Invalid)
        );
        let unsigned = bearer("unsigned-token");
        assert_eq!(
            authenticator().authenticate(Some(&unsigned)),
            Err(AuthError::Invalid)
        );
        assert_eq!(authenticator().authenticate(None), Err(AuthError::Missing));
        assert_eq!(
            authenticator().authenticate(Some("Basic abc")),
            Err(AuthError::Missing)
        );
    }

    #[test]
    fn service_tokens_map_to_their_roles() {
        let client = authenticator().authenticate(Some("Bearer client-token-0123456789abcdef"));
        assert!(
            matches!(client, Ok(ref found) if found.subject == "svc-client" && found.has(Role::WalletUser) && !found.has(Role::Viewer))
        );
        let viewer = authenticator().authenticate(Some("Bearer viewer-token-0123456789abcdef"));
        assert!(
            matches!(viewer, Ok(ref found) if found.has(Role::Viewer) && found.tenant == "audit-tenant")
        );
        assert_eq!(
            authenticator().authenticate(Some("Bearer client-token-0123456789abcdeX")),
            Err(AuthError::Invalid)
        );
    }
}
