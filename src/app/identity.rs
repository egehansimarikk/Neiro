//! Who is signed in (name and picture for the navigation rail), and importing browser cookies.

use std::{io::Read as _, path::Path, sync::Arc};

use slint::{ComponentHandle, Image};

use crate::{
    linux::portal,
    ui::{AuthState, CookieError, CookieState},
    ytm::{
        self, YtMusic,
        model::{self, Account},
    },
};

use super::{Controller, Msg};

/// Pixels of the profile picture (40 px on screen, sharp on high-density displays).
const AVATAR: u32 = 88;
/// A `cookies.txt` of a whole browser profile is a few hundred KiB.
const MAX_COOKIE_FILE: u64 = 4 * 1024 * 1024;

#[derive(Default)]
pub(super) struct Identity {
    /// Drops answers about an account that has since signed out.
    generation: u64,
    avatar_url: Option<String>,
    importing: bool,
}

/// Why cookies were not imported.
pub(super) type CookieFailure = (CookieError, String);

/// "Deniz Örnek" → "DÖ".
fn initials(name: &str) -> String {
    name.split_whitespace()
        .filter_map(|word| word.chars().find(|c| c.is_alphanumeric()))
        .take(2)
        .flat_map(char::to_uppercase)
        .collect()
}

fn read_file(path: &Path) -> std::io::Result<String> {
    let mut text = String::new();
    std::fs::File::open(path)?
        .take(MAX_COOKIE_FILE)
        .read_to_string(&mut text)?;
    Ok(text)
}

fn other(err: impl std::fmt::Display) -> CookieFailure {
    (CookieError::Other, err.to_string())
}

async fn import(yt: &Arc<YtMusic>, text: &str) -> Result<bool, CookieFailure> {
    match yt.import_cookies(text).await {
        Ok(()) => Ok(true),
        Err(ytm::Error::CookieFormat) => Err((CookieError::Format, String::new())),
        Err(ytm::Error::CookiesRejected) => Err((CookieError::Rejected, String::new())),
        Err(err) => Err(other(err)),
    }
}

impl Controller {
    fn auth(&self, set: impl FnOnce(AuthState<'_>)) {
        if let Some(window) = self.window() {
            set(window.global::<AuthState>());
        }
    }

    // ── Name and picture ────────────────────────────────────────────────────

    /// Show the remembered name at once, then ask again.
    pub(super) fn load_account(&mut self) {
        if !self.yt.session().is_signed_in() && !self.yt.has_cookies() {
            self.clear_account();
            return;
        }
        self.identity.generation += 1;
        let generation = self.identity.generation;
        let (yt, tx) = (Arc::clone(&self.yt), self.tx.clone());
        self.runtime.spawn(async move {
            let send = |account| {
                // The receiver only disappears when the app is closing.
                let _ = tx.send(Msg::Account {
                    generation,
                    account,
                });
            };
            if let Some(account) = yt.cached_account() {
                send(account);
            }
            match yt.account().await {
                Ok(account) => send(account),
                Err(err) => tracing::warn!(%err, "could not read the account's name"),
            }
        });
    }

    pub(super) fn on_account(&mut self, generation: u64, account: &Account) {
        if generation != self.identity.generation {
            return;
        }
        let url = account
            .avatar
            .as_deref()
            .map(|url| model::sized_thumbnail(url, AVATAR));
        // Blank while it downloads, and for good if it fails: the initials show then.
        let picture = url
            .as_deref()
            .map_or_else(Image::default, |url| self.covers.image(url));
        self.identity.avatar_url = url;
        self.auth(|auth| {
            auth.set_account_name(account.name.as_str().into());
            auth.set_account_initials(initials(&account.name).into());
            auth.set_avatar(picture);
        });
    }

    pub(super) fn apply_avatar(&self, url: &str, image: &Image) {
        if self.identity.avatar_url.as_deref() == Some(url) {
            self.auth(|auth| auth.set_avatar(image.clone()));
        }
    }

    pub(super) fn clear_account(&mut self) {
        self.identity.generation += 1;
        if let Some(url) = self.identity.avatar_url.take() {
            self.covers.forget(&url);
        }
        self.auth(|auth| {
            auth.set_account_name("".into());
            auth.set_account_initials("".into());
            auth.set_avatar(Image::default());
        });
    }

    // ── Browser cookies ─────────────────────────────────────────────────────

    pub(super) fn sync_cookie_state(&self) {
        let state = if self.identity.importing {
            CookieState::Checking
        } else if !self.yt.has_cookies() {
            CookieState::None
        } else if self.yt.cookies_rejected() {
            CookieState::Expired
        } else {
            CookieState::Active
        };
        self.auth(|auth| auth.set_cookie_state(state));
    }

    /// Whether an import may start now (one at a time).
    fn begin_import(&mut self) -> bool {
        if std::mem::replace(&mut self.identity.importing, true) {
            return false;
        }
        self.auth(|auth| auth.set_cookie_error(CookieError::None));
        self.sync_cookie_state();
        true
    }

    /// `title` is the (translated) title of the file dialog.
    pub(super) fn import_cookie_file(&mut self, title: String) {
        if !self.begin_import() {
            return;
        }
        let yt = Arc::clone(&self.yt);
        self.spawn(async move {
            let result = async {
                let Some(path) = portal::pick_file(&title).await.map_err(other)? else {
                    return Ok(false);
                };
                let text = tokio::task::spawn_blocking(move || read_file(&path))
                    .await
                    .map_err(other)?
                    .map_err(other)?;
                import(&yt, &text).await
            };
            Msg::CookiesImported(result.await)
        });
    }

    pub(super) fn import_cookie_text(&mut self, text: String) {
        if text.trim().is_empty() || !self.begin_import() {
            return;
        }
        let yt = Arc::clone(&self.yt);
        self.spawn(async move { Msg::CookiesImported(import(&yt, &text).await) });
    }

    pub(super) fn on_cookies_imported(&mut self, result: Result<bool, CookieFailure>) {
        self.identity.importing = false;
        self.sync_cookie_state();
        match result {
            Ok(true) => {
                self.load_account();
                self.reload_content();
            }
            // The file dialog was cancelled.
            Ok(false) => {}
            Err((kind, detail)) => {
                tracing::warn!(?kind, %detail, "could not import the cookies");
                self.auth(|auth| {
                    auth.set_cookie_error(kind);
                    auth.set_cookie_error_detail(detail.into());
                });
            }
        }
    }

    pub(super) fn remove_cookies(&mut self) {
        let yt = Arc::clone(&self.yt);
        self.spawn(async move {
            yt.remove_cookies().await;
            Msg::CookiesRemoved
        });
    }

    pub(super) fn on_cookies_removed(&mut self) {
        self.sync_cookie_state();
        self.clear_account();
        self.load_account();
        self.clear_feeds();
        self.reload_content();
    }
}

#[cfg(test)]
mod tests {
    use super::initials;

    #[test]
    fn takes_up_to_two_initials() {
        assert_eq!(initials("Deniz Örnek"), "DÖ");
        assert_eq!(initials("ada"), "A");
        assert_eq!(initials("  (Kaan)  de  Vries "), "KD");
        assert_eq!(initials("♪"), "");
    }
}
