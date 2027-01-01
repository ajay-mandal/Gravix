//! Site logins for HTTP Basic auth, each kept for the origin (scheme, host,
//! port) that asked for it: remembered in the Keychain (macOS), or for this
//! session only. Nothing of them goes to the database, events, logs or argv.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use keyring_core::{CredentialStore, Entry};
use reqwest::Url;

use crate::error::{CoreError, ErrorCode, Result};

/// The Keychain item's service; its account is the origin.
const SERVICE: &str = "Gravix site login";

/// A user name and password. Neither `Serialize` nor a revealing `Debug`, so
/// it can't reach the database, events or logs by accident.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Credentials {
    pub username: String,
    pub password: String,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Credentials(<hidden>)")
    }
}

/// `https://host[:port]`: what a login is kept for.
pub(crate) fn origin_of(url: &Url) -> String {
    url.origin().ascii_serialization()
}

/// The origin a user typed or a link names, for saving or removing a login.
///
/// # Errors
/// `InvalidUrl` for anything but an http(s) URL with a host.
pub(crate) fn parse_origin(input: &str) -> Result<String> {
    let invalid = || CoreError::new(ErrorCode::InvalidUrl, "a login needs an http(s) site address");
    let url = Url::parse(input.trim()).map_err(|_| invalid())?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err(invalid());
    }
    Ok(origin_of(&url))
}

/// Saved logins: this session's, then the Keychain's.
pub(crate) struct Logins {
    /// `None` where no secure store exists: logins last for the session.
    store: Option<Arc<CredentialStore>>,
    session: Mutex<HashMap<String, Credentials>>,
}

impl Logins {
    pub(crate) fn new(store: Option<Arc<CredentialStore>>) -> Self {
        Self {
            store,
            session: Mutex::new(HashMap::new()),
        }
    }

    fn session(&self) -> std::sync::MutexGuard<'_, HashMap<String, Credentials>> {
        self.session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The login for `origin`, if one is saved. A Keychain that can't be read
    /// counts as none (with a warning), so the server's refusal is shown.
    pub(crate) async fn get(&self, origin: &str) -> Option<Credentials> {
        if let Some(c) = self.session().get(origin) {
            return Some(c.clone());
        }
        let store = self.store.clone()?;
        let origin = origin.to_owned();
        let read = tokio::task::spawn_blocking(move || -> std::result::Result<String, &'static str> {
            let entry = Entry::new_in_store(&store, SERVICE, &origin).map_err(|_| "no Keychain item")?;
            match entry.get_password() {
                Ok(secret) => Ok(secret),
                Err(keyring_core::Error::NoEntry) => Err(""),
                // Some errors carry the secret's bytes: never print them.
                Err(_) => Err("the Keychain could not be read"),
            }
        })
        .await;
        match read {
            Ok(Ok(secret)) => decode(&secret),
            Ok(Err("")) => None,
            Ok(Err(why)) => {
                tracing::warn!("{why}");
                None
            }
            Err(_) => None,
        }
    }

    /// Keep a login for `origin`: in the Keychain with `remember`, else for
    /// this session.
    ///
    /// # Errors
    /// `InvalidSettings` for a user name with a colon (Basic auth can't carry
    /// one) or `remember` where no Keychain exists; `Storage` when the
    /// Keychain refuses.
    pub(crate) async fn save(&self, origin: &str, credentials: Credentials, remember: bool) -> Result<()> {
        if credentials.username.contains(':') {
            return Err(CoreError::new(
                ErrorCode::InvalidSettings,
                "a user name can't contain a colon",
            ));
        }
        if !remember {
            self.session().insert(origin.to_owned(), credentials);
            return Ok(());
        }
        let Some(store) = self.store.clone() else {
            return Err(CoreError::new(
                ErrorCode::InvalidSettings,
                "logins can't be remembered on this system",
            ));
        };
        let secret = encode(&credentials);
        let key = origin.to_owned();
        let saved = tokio::task::spawn_blocking(move || {
            Entry::new_in_store(&store, SERVICE, &key).and_then(|e| e.set_password(&secret))
        })
        .await;
        match saved {
            Ok(Ok(())) => {
                // The remembered one takes over from a session one.
                self.session().remove(origin);
                Ok(())
            }
            _ => Err(CoreError::new(
                ErrorCode::Storage,
                "the login could not be saved in the Keychain",
            )),
        }
    }

    /// Forget the login for `origin`, in this session and in the Keychain.
    ///
    /// # Errors
    /// `Storage` when the Keychain refuses.
    pub(crate) async fn remove(&self, origin: &str) -> Result<()> {
        self.session().remove(origin);
        let Some(store) = self.store.clone() else {
            return Ok(());
        };
        let key = origin.to_owned();
        let removed = tokio::task::spawn_blocking(move || {
            Entry::new_in_store(&store, SERVICE, &key).and_then(|e| e.delete_credential())
        })
        .await;
        match removed {
            Ok(Ok(()) | Err(keyring_core::Error::NoEntry)) => Ok(()),
            _ => Err(CoreError::new(
                ErrorCode::Storage,
                "the login could not be removed from the Keychain",
            )),
        }
    }
}

fn encode(c: &Credentials) -> String {
    serde_json::json!({ "username": c.username, "password": c.password }).to_string()
}

fn decode(secret: &str) -> Option<Credentials> {
    let v: serde_json::Value = serde_json::from_str(secret).ok()?;
    Some(Credentials {
        username: v.get("username")?.as_str()?.to_owned(),
        password: v.get("password")?.as_str()?.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    fn login(user: &str, pass: &str) -> Credentials {
        Credentials {
            username: user.into(),
            password: pass.into(),
        }
    }

    fn mock() -> Arc<CredentialStore> {
        keyring_core::mock::Store::new().unwrap()
    }

    const ORIGIN: &str = "https://files.test";

    #[tokio::test]
    async fn remembered_login_is_read_back_by_another_instance() {
        let store = mock();
        Logins::new(Some(store.clone()))
            .save(ORIGIN, login("me", "pw"), true)
            .await
            .unwrap();

        let got = Logins::new(Some(store)).get(ORIGIN).await;

        assert_eq!(got, Some(login("me", "pw")));
    }

    #[tokio::test]
    async fn session_login_stays_out_of_the_store() {
        let store = mock();
        let logins = Logins::new(Some(store.clone()));
        logins.save(ORIGIN, login("me", "pw"), false).await.unwrap();

        let (here, elsewhere) = (
            logins.get(ORIGIN).await,
            Logins::new(Some(store)).get(ORIGIN).await,
        );

        assert_eq!((here, elsewhere), (Some(login("me", "pw")), None));
    }

    #[tokio::test]
    async fn removed_login_is_gone_from_both() {
        let store = mock();
        let logins = Logins::new(Some(store.clone()));
        logins.save(ORIGIN, login("me", "pw"), true).await.unwrap();
        logins.save(ORIGIN, login("me", "session"), false).await.unwrap();

        logins.remove(ORIGIN).await.unwrap();

        assert_eq!(
            (
                logins.get(ORIGIN).await,
                Logins::new(Some(store)).get(ORIGIN).await
            ),
            (None, None)
        );
    }

    #[tokio::test]
    async fn removing_a_login_never_saved_is_fine() {
        assert!(Logins::new(Some(mock())).remove(ORIGIN).await.is_ok());
    }

    /// Saving to the Keychain replaces a session login, which would
    /// otherwise be found first.
    #[tokio::test]
    async fn remembering_replaces_the_session_login() {
        let logins = Logins::new(Some(mock()));
        logins.save(ORIGIN, login("me", "old"), false).await.unwrap();

        logins.save(ORIGIN, login("me", "new"), true).await.unwrap();

        assert_eq!(logins.get(ORIGIN).await, Some(login("me", "new")));
    }

    #[tokio::test]
    async fn logins_are_kept_per_origin() {
        let logins = Logins::new(Some(mock()));
        logins.save(ORIGIN, login("me", "pw"), true).await.unwrap();

        assert_eq!(logins.get("https://other.test").await, None);
    }

    #[tokio::test]
    async fn unreadable_keychain_counts_as_no_login() {
        let store = mock();
        let logins = Logins::new(Some(store.clone()));
        logins.save(ORIGIN, login("me", "pw"), true).await.unwrap();
        let entry = Entry::new_in_store(&store, SERVICE, ORIGIN).unwrap();
        let cred: &keyring_core::mock::Cred = entry.as_any().downcast_ref().unwrap();
        cred.set_error(keyring_core::Error::PlatformFailure("locked".into()));

        assert_eq!(logins.get(ORIGIN).await, None);
    }

    #[tokio::test]
    async fn keychain_refusing_a_save_is_a_storage_error() {
        let store = mock();
        let entry = Entry::new_in_store(&store, SERVICE, ORIGIN).unwrap();
        let cred: &keyring_core::mock::Cred = entry.as_any().downcast_ref().unwrap();
        cred.set_error(keyring_core::Error::PlatformFailure("locked".into()));

        let e = Logins::new(Some(store))
            .save(ORIGIN, login("me", "pw"), true)
            .await
            .unwrap_err();

        assert_eq!(e.code, ErrorCode::Storage);
    }

    #[tokio::test]
    async fn keychain_refusing_a_removal_is_a_storage_error() {
        let store = mock();
        let entry = Entry::new_in_store(&store, SERVICE, ORIGIN).unwrap();
        let cred: &keyring_core::mock::Cred = entry.as_any().downcast_ref().unwrap();
        cred.set_error(keyring_core::Error::PlatformFailure("locked".into()));

        let e = Logins::new(Some(store)).remove(ORIGIN).await.unwrap_err();

        assert_eq!(e.code, ErrorCode::Storage);
    }

    #[tokio::test]
    async fn without_a_store_logins_last_for_the_session_only() {
        let logins = Logins::new(None);
        logins.save(ORIGIN, login("me", "pw"), false).await.unwrap();

        let remembered = logins
            .save(ORIGIN, login("me", "pw"), true)
            .await
            .map_err(|e| e.code);

        assert_eq!(
            (
                logins.get(ORIGIN).await,
                remembered,
                logins.remove(ORIGIN).await.is_ok()
            ),
            (Some(login("me", "pw")), Err(ErrorCode::InvalidSettings), true)
        );
    }

    #[tokio::test]
    async fn without_a_store_nothing_saved_is_no_login() {
        assert_eq!(Logins::new(None).get(ORIGIN).await, None);
    }

    #[tokio::test]
    async fn user_name_with_a_colon_is_refused() {
        let e = Logins::new(None)
            .save(ORIGIN, login("me:you", "pw"), false)
            .await
            .unwrap_err();

        assert_eq!(e.code, ErrorCode::InvalidSettings);
    }

    #[rstest]
    #[case::not_json("pw")]
    #[case::no_password(r#"{"username":"me"}"#)]
    #[case::no_user(r#"{"password":"pw"}"#)]
    #[case::user_not_text(r#"{"username":1,"password":"pw"}"#)]
    #[case::password_not_text(r#"{"username":"me","password":2}"#)]
    fn unreadable_secret_is_no_login(#[case] secret: &str) {
        assert_eq!(decode(secret), None);
    }

    #[test]
    fn debug_hides_the_login() {
        assert_eq!(format!("{:?}", login("me", "pw")), "Credentials(<hidden>)");
    }

    /// Writes to the real login keychain (macOS may ask to allow it), so it
    /// runs only by hand: `cargo test -p gravix-core real_keychain -- --ignored`.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    #[ignore = "writes to the real login keychain"]
    async fn real_keychain_round_trip() {
        let store: Arc<CredentialStore> = apple_native_keyring_store::keychain::Store::new().unwrap();
        let origin = "https://gravix-keychain-test.invalid";
        Logins::new(Some(store.clone()))
            .save(origin, login("me", "pw"), true)
            .await
            .unwrap();

        let got = Logins::new(Some(store.clone())).get(origin).await;
        Logins::new(Some(store.clone())).remove(origin).await.unwrap();
        let after = Logins::new(Some(store)).get(origin).await;

        assert_eq!((got, after), (Some(login("me", "pw")), None));
    }

    #[rstest]
    #[case("https://files.test/a/b.zip?x=1", "https://files.test")]
    #[case("http://files.test:8080", "http://files.test:8080")]
    #[case("https://files.test:443/", "https://files.test")]
    #[case(" HTTPS://Files.Test ", "https://files.test")]
    fn origin_of_a_typed_address(#[case] input: &str, #[case] expected: &str) {
        assert_eq!(parse_origin(input), Ok(expected.to_owned()));
    }

    #[rstest]
    #[case("files.test")]
    #[case("ftp://files.test")]
    #[case("file:///etc")]
    fn typed_address_that_is_no_site_is_refused(#[case] input: &str) {
        assert_eq!(
            parse_origin(input).map_err(|e| e.code),
            Err(ErrorCode::InvalidUrl)
        );
    }
}
