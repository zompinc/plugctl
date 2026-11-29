use std::fmt;

use crate::{Error, Result};

/// A cloud account login, such as the TP-Link account a KLAP plug was set up with.
#[derive(Clone, PartialEq, Eq)]
pub struct Credentials {
    /// Account name, usually an email address.
    pub username: String,
    password: String,
}

impl Credentials {
    /// A login from its parts.
    #[must_use]
    pub fn new(username: impl Into<String>, password: impl Into<String>) -> Self {
        Self {
            username: username.into(),
            password: password.into(),
        }
    }

    /// The password. A method rather than a field so it cannot end up in a `{:?}` by accident.
    #[must_use]
    pub fn password(&self) -> &str {
        &self.password
    }
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials")
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .finish()
    }
}

/// Somewhere a login can come from. Sources are tried in order until one has it.
pub trait CredentialSource: Send + Sync {
    /// A short name for messages, such as `env` or `keyring`.
    fn name(&self) -> &'static str;

    /// The login for `brand`, or `None` when this source has none.
    ///
    /// # Errors
    ///
    /// Only when the store itself fails; an empty store is `Ok(None)`.
    fn get(&self, brand: &str) -> Result<Option<Credentials>>;
}

/// Reads `PLUGCTL_<BRAND>_USERNAME` and `PLUGCTL_<BRAND>_PASSWORD`.
///
/// Each also has a `_FILE` form naming a file that holds the value, which is how Docker and
/// Kubernetes mount secrets. For Kasa, python-kasa's `KASA_USERNAME` and `KASA_PASSWORD` are
/// accepted too, so existing scripts keep working.
#[derive(Clone, Copy, Debug, Default)]
pub struct EnvCredentials;

impl EnvCredentials {
    /// The variable names checked for `brand`, for error messages.
    #[must_use]
    pub fn hint(brand: &str) -> String {
        let p = prefix(brand);
        format!("{p}_USERNAME and {p}_PASSWORD (or their _FILE forms)")
    }
}

fn prefix(brand: &str) -> String {
    format!("PLUGCTL_{}", brand.to_ascii_uppercase())
}

fn env_value(name: &str) -> Result<Option<String>> {
    if let Some(v) = std::env::var_os(name) {
        return Ok(Some(v.to_string_lossy().into_owned()));
    }
    let file_var = format!("{name}_FILE");
    match std::env::var_os(&file_var) {
        Some(path) => std::fs::read_to_string(&path)
            .map(|s| Some(s.trim_end_matches(['\r', '\n']).to_owned()))
            .map_err(|e| {
                Error::CredentialStore(format!("{file_var} names {}: {e}", path.to_string_lossy()))
            }),
        None => Ok(None),
    }
}

impl CredentialSource for EnvCredentials {
    fn name(&self) -> &'static str {
        "env"
    }

    fn get(&self, brand: &str) -> Result<Option<Credentials>> {
        let p = prefix(brand);
        let mut names = vec![(format!("{p}_USERNAME"), format!("{p}_PASSWORD"))];
        if brand == "kasa" {
            names.push(("KASA_USERNAME".into(), "KASA_PASSWORD".into()));
        }
        for (user_var, pass_var) in names {
            if let (Some(u), Some(pw)) = (env_value(&user_var)?, env_value(&pass_var)?) {
                return Ok(Some(Credentials::new(u, pw)));
            }
        }
        Ok(None)
    }
}

/// The OS credential store: Windows Credential Manager, macOS Keychain, or the Secret Service on
/// Linux desktops. One entry per brand, service `plugctl`, holding the login as JSON.
#[cfg(feature = "keyring")]
#[derive(Clone, Copy, Debug, Default)]
pub struct KeyringCredentials;

#[cfg(feature = "keyring")]
impl KeyringCredentials {
    const SERVICE: &'static str = "plugctl";

    fn entry(brand: &str) -> Result<keyring::Entry> {
        keyring::Entry::new(Self::SERVICE, brand).map_err(|e| Error::CredentialStore(e.to_string()))
    }

    /// Saves the login for `brand`, replacing any earlier one.
    ///
    /// # Errors
    ///
    /// When the OS store refuses the write.
    pub fn set(brand: &str, credentials: &Credentials) -> Result<()> {
        let json = serde_json::json!({
            "username": credentials.username,
            "password": credentials.password,
        });
        Self::entry(brand)?
            .set_password(&json.to_string())
            .map_err(|e| Error::CredentialStore(e.to_string()))
    }

    /// Removes the login for `brand`. Returns whether there was one.
    ///
    /// # Errors
    ///
    /// When the OS store fails for a reason other than the entry being absent.
    pub fn delete(brand: &str) -> Result<bool> {
        match Self::entry(brand)?.delete_credential() {
            Ok(()) => Ok(true),
            Err(keyring::Error::NoEntry) => Ok(false),
            Err(e) => Err(Error::CredentialStore(e.to_string())),
        }
    }
}

#[cfg(feature = "keyring")]
impl CredentialSource for KeyringCredentials {
    fn name(&self) -> &'static str {
        "keyring"
    }

    fn get(&self, brand: &str) -> Result<Option<Credentials>> {
        let secret = match Self::entry(brand)?.get_password() {
            Ok(s) => s,
            Err(keyring::Error::NoEntry) => return Ok(None),
            Err(e) => return Err(Error::CredentialStore(e.to_string())),
        };
        let v: serde_json::Value = serde_json::from_str(&secret)
            .map_err(|e| Error::CredentialStore(format!("keyring entry for {brand}: {e}")))?;
        let field = |k: &str| {
            v.get(k)
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        };
        match (field("username"), field("password")) {
            (Some(u), Some(p)) => Ok(Some(Credentials::new(u, p))),
            _ => Err(Error::CredentialStore(format!(
                "keyring entry for {brand} lacks username or password"
            ))),
        }
    }
}

/// The environment first, so a container or a one-off override wins, then the OS keyring when
/// this build has it.
#[must_use]
pub fn default_sources() -> Vec<Box<dyn CredentialSource>> {
    vec![
        Box::new(EnvCredentials),
        #[cfg(feature = "keyring")]
        Box::new(KeyringCredentials),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_hides_the_password() {
        let c = Credentials::new("someone@example.com", "hunter2");
        let shown = format!("{c:?}");
        assert!(shown.contains("someone@example.com"));
        assert!(!shown.contains("hunter2"));
    }

    #[test]
    fn hint_names_the_variables() {
        assert_eq!(
            EnvCredentials::hint("kasa"),
            "PLUGCTL_KASA_USERNAME and PLUGCTL_KASA_PASSWORD (or their _FILE forms)"
        );
    }
}
