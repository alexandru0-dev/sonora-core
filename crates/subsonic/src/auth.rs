use std::path::PathBuf;

use anyhow::{Context as _, Result};
use music::{Library, credentials};
use opensubsonic::Auth;
use serde::{Deserialize, Serialize};

/// How a stored Subsonic sign-in authenticates: either an OpenSubsonic API key (`apiKey` alone)
/// or a Subsonic username and password with a cached cover signature.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum StoredAuth {
    ApiKey {
        api_key: String,
        /// Username resolved via OpenSubsonic's `tokenInfo`, when the server supports it.
        #[serde(skip_serializing_if = "Option::is_none")]
        username: Option<String>,
    },
    Password {
        username: String,
        password: String,
        /// The token and salt every cover url is signed with. Made once at sign-in and kept, so a
        /// cover keeps one url across launches and the image caches can hold it.
        #[serde(default)]
        signature: Option<Signature>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Credentials {
    pub server: String,
    #[serde(flatten)]
    pub auth: StoredAuth,
    /// What the user calls this connection, shown in place of the username.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The one library an account was scoped to before several could be chosen. Loading moves
    /// it into `libraries`, so it is never written again.
    #[serde(default, skip_serializing)]
    pub library: Option<Library>,
    /// The libraries the account is scoped to, empty for the whole server. Accounts signed in
    /// before a library could be chosen have no field here and keep reading everything.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub libraries: Vec<Library>,
}

impl Credentials {
    /// The username associated with this account, if known.
    pub fn username(&self) -> Option<&str> {
        match &self.auth {
            StoredAuth::Password { username, .. } => (!username.is_empty()).then_some(username),
            StoredAuth::ApiKey { username, .. } => {
                username.as_deref().filter(|name| !name.is_empty())
            }
        }
    }

    /// Moves a library kept the old way into `libraries`, so the next write keeps it.
    fn settled(mut self) -> Self {
        if let Some(library) = self.library.take()
            && self.libraries.is_empty()
        {
            self.libraries.push(library);
        }
        self
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Signature {
    pub token: String,
    pub salt: String,
}

/// Signs once with a fresh salt, the way the server expects each request to be signed.
pub fn sign(username: &str, password: &str) -> Signature {
    let mut signature = Signature {
        token: String::new(),
        salt: String::new(),
    };
    for (key, value) in Auth::token(username, password).params() {
        match key {
            "t" => signature.token = value,
            "s" => signature.salt = value,
            _ => {}
        }
    }
    signature
}

/// Stable non-reversible fingerprint of a secret, used to tell apart two API-key accounts on the
/// same server when the server does not report a username.
pub fn fingerprint(secret: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in secret.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// Where the account with slug `slug` keeps its sign-in.
fn path(slug: &str) -> PathBuf {
    credentials::dir(slug).join(credentials::FILE)
}

pub fn normalize_server(raw: &str) -> Result<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        anyhow::bail!("the server address is empty");
    }
    let with_scheme = match trimmed.contains("://") {
        true => trimmed.to_owned(),
        false => format!("http://{trimmed}"),
    };
    Ok(with_scheme)
}

/// The sign-in kept for the account `slug`, or `None` when there is none or its credentials are
/// empty.
pub fn load(slug: &str) -> Option<Credentials> {
    let bytes = std::fs::read(path(slug)).ok()?;
    let mut credentials = serde_json::from_slice::<Credentials>(&bytes)
        .ok()?
        .settled();
    credentials.server = normalize_server(&credentials.server).ok()?;
    let usable = match &credentials.auth {
        StoredAuth::Password { username, .. } => !username.is_empty(),
        StoredAuth::ApiKey { api_key, .. } => !api_key.is_empty(),
    };
    usable.then_some(credentials)
}

pub fn store(slug: &str, stored: &Credentials) -> Result<()> {
    let bytes =
        serde_json::to_vec_pretty(stored).context("cannot serialize subsonic credentials")?;
    credentials::write(&path(slug), &bytes).context("cannot store subsonic credentials")
}

pub fn forget(slug: &str) {
    credentials::remove(&path(slug));
}

#[cfg(test)]
mod tests {
    use super::{Credentials, Library, Signature, StoredAuth};

    /// Accounts written before libraries could be chosen carry no `library` field. They must
    /// still load, scoped to the whole server as they always were.
    #[test]
    fn credentials_without_a_library_still_load() {
        let stored = r#"{
            "server": "https://music.example.com",
            "username": "ada",
            "password": "secret",
            "signature": { "token": "abc", "salt": "xyz" }
        }"#;
        let credentials: Credentials = serde_json::from_str(stored).unwrap();
        assert_eq!(credentials.server, "https://music.example.com");
        assert_eq!(
            credentials.auth,
            StoredAuth::Password {
                username: "ada".to_owned(),
                password: "secret".to_owned(),
                signature: Some(Signature {
                    token: "abc".to_owned(),
                    salt: "xyz".to_owned(),
                }),
            }
        );
        assert!(credentials.settled().libraries.is_empty());
    }

    /// Even older accounts have no `signature` field either.
    #[test]
    fn credentials_without_signature_or_library_still_load() {
        let stored = r#"{
            "server": "https://music.example.com",
            "username": "ada",
            "password": "secret"
        }"#;
        let credentials: Credentials = serde_json::from_str(stored).unwrap();
        assert_eq!(
            credentials.auth,
            StoredAuth::Password {
                username: "ada".to_owned(),
                password: "secret".to_owned(),
                signature: None,
            }
        );
        assert!(credentials.settled().libraries.is_empty());
    }

    #[test]
    fn a_scoped_account_keeps_its_library() {
        let credentials = Credentials {
            server: "https://music.example.com".to_owned(),
            auth: StoredAuth::Password {
                username: "ada".to_owned(),
                password: "secret".to_owned(),
                signature: Some(Signature {
                    token: "abc".to_owned(),
                    salt: "xyz".to_owned(),
                }),
            },
            name: None,
            library: None,
            libraries: vec![Library {
                id: 7,
                name: Some("Classical".to_owned()),
            }],
        };
        let bytes = serde_json::to_vec(&credentials).unwrap();
        let read: Credentials = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            read.settled().libraries,
            vec![Library {
                id: 7,
                name: Some("Classical".to_owned()),
            }]
        );
    }

    /// A folder the server never named is kept by id alone.
    #[test]
    fn a_library_needs_no_name() {
        let stored = r#"{
            "server": "https://music.example.com",
            "username": "ada",
            "password": "secret",
            "library": { "id": 3 }
        }"#;
        let credentials: Credentials = serde_json::from_str(stored).unwrap();
        assert_eq!(
            credentials.settled().libraries,
            vec![Library { id: 3, name: None }]
        );
    }

    #[test]
    fn api_key_credentials_round_trip_without_password() {
        let stored = r#"{
            "server": "https://music.example.com",
            "api_key": "os-secret-key",
            "name": "Airsonic"
        }"#;
        let credentials: Credentials = serde_json::from_str(stored).unwrap();
        assert_eq!(
            credentials.auth,
            StoredAuth::ApiKey {
                api_key: "os-secret-key".to_owned(),
                username: None,
            }
        );
        assert_eq!(credentials.username(), None);
        let written = serde_json::to_string(&credentials).unwrap();
        assert!(!written.contains("\"password\""));
    }

    #[test]
    fn api_key_credentials_with_resolved_username_stay_api_key() {
        let stored = r#"{
            "server": "https://music.example.com",
            "api_key": "os-secret-key",
            "username": "ada"
        }"#;
        let credentials: Credentials = serde_json::from_str(stored).unwrap();
        assert_eq!(
            credentials.auth,
            StoredAuth::ApiKey {
                api_key: "os-secret-key".to_owned(),
                username: Some("ada".to_owned()),
            }
        );
        assert_eq!(credentials.username(), Some("ada"));
        let written = serde_json::to_string(&credentials).unwrap();
        assert!(!written.contains("\"password\""));
        assert!(!written.contains("\"signature\""));
    }
}
