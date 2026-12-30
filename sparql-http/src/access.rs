//! Deny-by-default access policy for HTTP callers, keyed by caller identity and
//! dataset. Read and write grants are independent so that the query endpoint
//! and a future Graph Store endpoint can share one policy.

use std::{
    collections::{HashMap, HashSet},
    net::IpAddr,
};

use axum::http::{header, header::GetAll, HeaderMap, HeaderName, HeaderValue};
use base64::Engine;
use serde::Deserialize;
use sha2::{Digest, Sha256};

/// A permission on one dataset. A write grant does not imply a read grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Grant {
    Read,
    Write,
}

/// An HTTP caller.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct User {
    /// Lowercase hex SHA-256 of the caller's secret token. Without it the
    /// caller can only be identified by a trusted proxy.
    #[serde(default)]
    pub token_sha256: Option<String>,
}

/// A reverse proxy that authenticates callers and names them in a header.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrustedProxy {
    /// Header that carries the caller's user name.
    pub header: String,
    /// Peer addresses whose header is trusted. The header is ignored from
    /// every other address.
    pub addresses: Vec<IpAddr>,
}

/// A public dataset name mapped to one graph key.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Dataset {
    pub graph: String,
    #[serde(default)]
    pub read: Vec<String>,
    #[serde(default)]
    pub write: Vec<String>,
}

/// Why access was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Denial {
    UnknownDataset,
    Forbidden,
}

struct Grants {
    graph: String,
    read: HashSet<String>,
    write: HashSet<String>,
}

pub struct Policy {
    users: HashMap<String, Option<[u8; 32]>>,
    proxy: Option<(HeaderName, HashSet<IpAddr>)>,
    datasets: HashMap<String, Grants>,
}

fn parse_sha256(hex: &str) -> Option<[u8; 32]> {
    let bytes = hex.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let mut digest = [0; 32];
    for (byte, pair) in digest.iter_mut().zip(bytes.chunks(2)) {
        *byte = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(digest)
}

/// Shortest token accepted. Tokens are random secrets, which is why a fast
/// digest is enough; the minimum keeps short human passwords out.
pub const MIN_TOKEN_LEN: usize = 32;

/// Longest token accepted, so that hashing a presented credential stays cheap.
pub const MAX_TOKEN_LEN: usize = 1024;

/// The digest of a presented token, or `None` if its length rules it out.
fn token_digest(token: &[u8]) -> Option<[u8; 32]> {
    (MIN_TOKEN_LEN..=MAX_TOKEN_LEN)
        .contains(&token.len())
        .then(|| Sha256::digest(token).into())
}

fn digests_equal(actual: &[u8; 32], expected: &[u8; 32]) -> bool {
    actual
        .iter()
        .zip(expected)
        .fold(0, |difference, (a, b)| difference | (a ^ b))
        == 0
}

impl Policy {
    pub fn new(
        users: HashMap<String, User>,
        proxy: Option<TrustedProxy>,
        datasets: HashMap<String, Dataset>,
    ) -> Result<Self, String> {
        let proxy = proxy
            .map(|proxy| {
                let name = HeaderName::try_from(proxy.header.as_str())
                    .map_err(|_| format!("invalid trusted proxy header {:?}", proxy.header))?;
                if name == header::AUTHORIZATION || name == header::COOKIE {
                    return Err(format!("trusted proxy header cannot be {name}"));
                }
                if proxy.addresses.is_empty() {
                    return Err("trusted proxy needs at least one address".into());
                }
                Ok((name, proxy.addresses.into_iter().collect()))
            })
            .transpose()?;
        let users = users
            .into_iter()
            .map(|(name, user)| {
                if name.is_empty() || name.contains([':', ',']) {
                    return Err(format!("invalid user name {name:?}"));
                }
                let token = user
                    .token_sha256
                    .map(|hex| {
                        parse_sha256(&hex.to_ascii_lowercase()).ok_or_else(|| {
                            format!("user {name}: token_sha256 must be 64 hex digits")
                        })
                    })
                    .transpose()?;
                if token.is_none() && proxy.is_none() {
                    return Err(format!(
                        "user {name} has no token_sha256 and there is no trusted proxy"
                    ));
                }
                Ok((name, token))
            })
            .collect::<Result<HashMap<_, _>, String>>()?;
        let mut tokens = HashSet::new();
        if !users.values().flatten().all(|token| tokens.insert(token)) {
            return Err("two users have the same token".into());
        }
        if datasets.is_empty() {
            return Err("at least one dataset is required".into());
        }
        let datasets = datasets
            .into_iter()
            .map(|(name, dataset)| {
                if name.is_empty() || name.contains('/') {
                    return Err(format!("invalid dataset name {name:?}"));
                }
                if dataset.graph.is_empty() {
                    return Err(format!("dataset {name} has an empty graph key"));
                }
                for user in dataset.read.iter().chain(&dataset.write) {
                    if !users.contains_key(user) {
                        return Err(format!("dataset {name} grants unknown user {user}"));
                    }
                }
                let grants = Grants {
                    graph: dataset.graph,
                    read: dataset.read.into_iter().collect(),
                    write: dataset.write.into_iter().collect(),
                };
                Ok((name, grants))
            })
            .collect::<Result<_, String>>()?;
        Ok(Self {
            users,
            proxy,
            datasets,
        })
    }

    /// The header with the user from the trusted proxy, if this request comes from there and has it
    fn proxy_user<'a>(
        &self,
        peer: IpAddr,
        headers: &'a HeaderMap,
    ) -> Option<GetAll<'a, HeaderValue>> {
        let (name, addresses) = self.proxy.as_ref()?;
        let is_set = addresses.contains(&peer) && headers.contains_key(name);
        is_set.then(|| headers.get_all(name))
    }

    /// Whether a Bearer token decides which user [`Self::authenticate`] returns
    pub fn uses_token(&self, peer: IpAddr, headers: &HeaderMap) -> bool {
        let scheme = headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().split_once(' '));
        scheme.is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
            && self.proxy_user(peer, headers).is_none()
    }

    /// The configured user this request authenticates as, if any.
    pub fn authenticate(&self, peer: IpAddr, headers: &HeaderMap) -> Option<&str> {
        if let Some(values) = self.proxy_user(peer, headers) {
            let mut values = values.iter();
            let value = values.next()?;
            // More than one value means a client value reached us
            // next to the proxy's, so neither can be trusted.
            if values.next().is_some() || value.as_bytes().contains(&b',') {
                return None;
            }
            let user = value.to_str().ok()?;
            return self
                .users
                .get_key_value(user)
                .map(|(name, _)| name.as_str());
        }
        let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
        let (scheme, credentials) = value.trim().split_once(' ')?;
        let credentials = credentials.trim();
        if scheme.eq_ignore_ascii_case("bearer") {
            // Hash once, then compare with every user so the time taken does
            // not depend on which one matches.
            let digest = token_digest(credentials.as_bytes())?;
            let mut found = None;
            for (name, token) in &self.users {
                if token
                    .as_ref()
                    .is_some_and(|token| digests_equal(&digest, token))
                {
                    found = Some(name.as_str());
                }
            }
            found
        } else if scheme.eq_ignore_ascii_case("basic") {
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(credentials)
                .ok()?;
            let decoded = String::from_utf8(decoded).ok()?;
            let (user, password) = decoded.split_once(':')?;
            let (name, token) = self.users.get_key_value(user)?;
            let token = token.as_ref()?;
            let digest = token_digest(password.as_bytes())?;
            digests_equal(&digest, token).then_some(name.as_str())
        } else {
            None
        }
    }

    /// The graph key of `dataset`, if `user` holds `grant` on it.
    pub fn authorize(&self, user: &str, dataset: &str, grant: Grant) -> Result<&str, Denial> {
        let grants = self.datasets.get(dataset).ok_or(Denial::UnknownDataset)?;
        let granted = match grant {
            Grant::Read => &grants.read,
            Grant::Write => &grants.write,
        };
        if granted.contains(user) {
            Ok(&grants.graph)
        } else {
            Err(Denial::Forbidden)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALICE_TOKEN: &str = "alice-0123456789abcdef0123456789abcdef";
    const BOB_TOKEN: &str = "bob-0123456789abcdef0123456789abcdef";

    fn hash(token: &str) -> String {
        Sha256::digest(token.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    fn user(token: Option<&str>) -> User {
        User {
            token_sha256: token.map(hash),
        }
    }

    fn policy(proxy: Option<TrustedProxy>) -> Policy {
        let users = [
            ("alice".to_owned(), user(Some(ALICE_TOKEN))),
            ("bob".to_owned(), user(Some(BOB_TOKEN))),
            ("carol".to_owned(), user(None)),
        ]
        .into_iter()
        .collect();
        let datasets = [(
            "one".to_owned(),
            Dataset {
                graph: "graph-one".into(),
                read: vec!["alice".into(), "carol".into()],
                write: vec!["bob".into()],
            },
        )]
        .into_iter()
        .collect();
        let proxy = proxy.or(Some(TrustedProxy {
            header: "x-remote-user".into(),
            addresses: vec!["10.0.0.1".parse().unwrap()],
        }));
        Policy::new(users, proxy, datasets).unwrap()
    }

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        pairs
            .iter()
            .map(|(name, value)| (HeaderName::try_from(*name).unwrap(), value.parse().unwrap()))
            .collect()
    }

    fn basic(user: &str, password: &str) -> String {
        let encoded =
            base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"));
        format!("Basic {encoded}")
    }

    const CLIENT: &str = "192.0.2.7";
    const PROXY: &str = "10.0.0.1";

    #[test]
    fn tokens_authenticate_only_their_user() {
        let policy = policy(None);
        let client = CLIENT.parse().unwrap();
        let bearer = format!("Bearer {ALICE_TOKEN}");
        assert_eq!(
            policy.authenticate(client, &headers(&[("authorization", &bearer)])),
            Some("alice")
        );
        let basic_alice = basic("alice", ALICE_TOKEN);
        assert_eq!(
            policy.authenticate(client, &headers(&[("authorization", &basic_alice)])),
            Some("alice")
        );
        for value in [
            basic("bob", ALICE_TOKEN),
            basic("carol", ""),
            basic("nobody", ALICE_TOKEN),
            "Bearer wrong".into(),
            "Bearer ".into(),
            format!("Digest {ALICE_TOKEN}"),
        ] {
            assert_eq!(
                policy.authenticate(client, &headers(&[("authorization", &value)])),
                None,
                "{value}"
            );
        }
        assert_eq!(policy.authenticate(client, &HeaderMap::new()), None);

        let long = "x".repeat(MAX_TOKEN_LEN + 1);
        let users = [("erin".to_owned(), user(Some(&long)))]
            .into_iter()
            .collect();
        let datasets = [(
            "one".to_owned(),
            Dataset {
                graph: "g".into(),
                read: vec!["erin".into()],
                write: vec![],
            },
        )]
        .into_iter()
        .collect();
        let policy_long = Policy::new(users, None, datasets).unwrap();
        let bearer = format!("Bearer {long}");
        assert_eq!(
            policy_long.authenticate(client, &headers(&[("authorization", &bearer)])),
            None
        );

        let short = "too-short-to-be-a-random-token";
        let users = [("dave".to_owned(), user(Some(short)))]
            .into_iter()
            .collect();
        let datasets = [(
            "one".to_owned(),
            Dataset {
                graph: "g".into(),
                read: vec!["dave".into()],
                write: vec![],
            },
        )]
        .into_iter()
        .collect();
        let policy = Policy::new(users, None, datasets).unwrap();
        let bearer = format!("Bearer {short}");
        assert_eq!(
            policy.authenticate(client, &headers(&[("authorization", &bearer)])),
            None
        );
    }

    #[test]
    fn identity_header_is_trusted_only_from_proxy_addresses() {
        let policy = policy(None);
        let carol = headers(&[("x-remote-user", "carol")]);
        assert_eq!(
            policy.authenticate(PROXY.parse().unwrap(), &carol),
            Some("carol")
        );
        assert_eq!(policy.authenticate(CLIENT.parse().unwrap(), &carol), None);
        let unknown = headers(&[("x-remote-user", "mallory")]);
        assert_eq!(policy.authenticate(PROXY.parse().unwrap(), &unknown), None);
        let mut appended = headers(&[("x-remote-user", "mallory")]);
        appended.append("x-remote-user", "carol".parse().unwrap());
        assert_eq!(policy.authenticate(PROXY.parse().unwrap(), &appended), None);
        let joined = headers(&[("x-remote-user", "alice, carol")]);
        assert_eq!(policy.authenticate(PROXY.parse().unwrap(), &joined), None);
    }

    #[test]
    fn grants_are_deny_by_default_and_independent() {
        let policy = policy(None);
        assert_eq!(
            policy.authorize("alice", "one", Grant::Read),
            Ok("graph-one")
        );
        assert_eq!(
            policy.authorize("alice", "one", Grant::Write),
            Err(Denial::Forbidden)
        );
        assert_eq!(
            policy.authorize("bob", "one", Grant::Read),
            Err(Denial::Forbidden)
        );
        assert_eq!(
            policy.authorize("bob", "one", Grant::Write),
            Ok("graph-one")
        );
        assert_eq!(
            policy.authorize("alice", "two", Grant::Read),
            Err(Denial::UnknownDataset)
        );
    }

    #[test]
    fn invalid_policies_are_rejected() {
        let dataset = |user: &str| {
            [(
                "one".to_owned(),
                Dataset {
                    graph: "g".into(),
                    read: vec![user.into()],
                    write: vec![],
                },
            )]
            .into_iter()
            .collect::<HashMap<_, _>>()
        };
        let users = || {
            [("alice".to_owned(), user(Some(ALICE_TOKEN)))]
                .into_iter()
                .collect::<HashMap<_, _>>()
        };
        assert!(Policy::new(users(), None, dataset("alice")).is_ok());
        assert!(Policy::new(users(), None, dataset("ghost")).is_err());
        assert!(Policy::new(users(), None, HashMap::new()).is_err());
        let tokenless = [("carol".to_owned(), user(None))].into_iter().collect();
        assert!(Policy::new(tokenless, None, dataset("carol")).is_err());
        let bad_hash = [(
            "alice".to_owned(),
            User {
                token_sha256: Some("abc".into()),
            },
        )]
        .into_iter()
        .collect();
        assert!(Policy::new(bad_hash, None, dataset("alice")).is_err());
        let proxy = TrustedProxy {
            header: "authorization".into(),
            addresses: vec![PROXY.parse().unwrap()],
        };
        assert!(Policy::new(users(), Some(proxy), dataset("alice")).is_err());
    }
}
