//! Who is signed in: name and picture for the navigation rail.

use std::sync::Arc;

use slint::{ComponentHandle, Image};

use crate::{
    ui::AuthState,
    ytm::model::{self, Account},
};

use super::{Controller, Msg};

/// Pixels of the profile picture (40 px on screen, sharp on high-density displays).
const AVATAR: u32 = 88;

#[derive(Default)]
pub(super) struct Identity {
    /// Drops answers about an account that has since signed out.
    generation: u64,
    avatar_url: Option<String>,
}

/// "Deniz Örnek" → "DÖ".
fn initials(name: &str) -> String {
    name.split_whitespace()
        .filter_map(|word| word.chars().find(|c| c.is_alphanumeric()))
        .take(2)
        .flat_map(char::to_uppercase)
        .collect()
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
        if !self.yt.session().is_signed_in() {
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
