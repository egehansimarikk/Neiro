//! Signing in and out, and likes.

#[cfg(target_os = "linux")]
use std::process::Stdio;
use std::{sync::Arc, time::Instant};

use slint::ComponentHandle;

use crate::{
    ui::{self, AuthState, NoticeKind, SignInError, SignInState},
    ytm::{self, auth::DeviceCode},
};

use super::{Controller, Msg, content::FeedKind};

#[cfg(target_os = "linux")]
const XDG_OPEN: &str = "/usr/bin/xdg-open";
/// Also in `.github/FUNDING.yml`.
const SUPPORT_URL: &str = "https://kreosus.com/egehansimarikk";

#[derive(Default)]
pub(super) struct SignIn {
    /// The running device flow; aborting it cancels the sign-in.
    task: Option<tokio::task::JoinHandle<()>>,
    /// Drops answers of a flow that was cancelled.
    generation: u64,
    deadline: Option<Instant>,
    url: String,
}

/// Why a sign-in ended without a token.
#[derive(Debug)]
pub(super) enum SignInFailure {
    Denied,
    Expired,
    Other(String),
}

impl From<ytm::Error> for SignInFailure {
    fn from(err: ytm::Error) -> Self {
        match err {
            ytm::Error::AccessDenied => Self::Denied,
            ytm::Error::CodeExpired => Self::Expired,
            other => Self::Other(other.to_string()),
        }
    }
}

/// "https://www.google.com/device" → "google.com/device".
fn short_url(url: &str) -> &str {
    let url = url.strip_prefix("https://").unwrap_or(url);
    url.strip_prefix("www.").unwrap_or(url)
}

impl Controller {
    fn set_auth(&self, set: impl FnOnce(AuthState<'_>)) {
        if let Some(window) = self.window() {
            set(window.global::<AuthState>());
        }
    }

    /// Read the saved sign-in at startup.
    pub(super) fn restore_session(&self) {
        let yt = Arc::clone(&self.yt);
        self.spawn(async move { Msg::Restored(yt.restore().await) });
    }

    pub(super) fn on_restored(&mut self, signed_in: bool) {
        self.offline.ready = true;
        self.request_offline();
        self.set_auth(|auth| auth.set_signed_in(signed_in));
        self.show_browser_link();
        if signed_in {
            // Needed for the hearts everywhere, not only for the Library page.
            self.load_library();
        }
        self.prepare_streams();
        self.load_account();
        // Explore may have been opened before the sign-in was read, and asked as nobody.
        if signed_in && self.content.explore_requested {
            self.reload_content();
        } else {
            self.load_feed(FeedKind::Home);
        }
    }

    /// Off the UI thread; nothing waits for it.
    fn prepare_streams(&self) {
        let yt = Arc::clone(&self.yt);
        self.runtime.spawn(async move { yt.prepare().await });
    }

    pub(super) fn sign_in(&mut self) {
        self.stop_sign_in();
        self.set_auth(|auth| {
            auth.set_state(SignInState::Requesting);
            auth.set_user_code("".into());
            auth.set_dialog_open(true);
        });
        let generation = self.sign_in.generation;
        let (yt, tx) = (Arc::clone(&self.yt), self.tx.clone());
        self.sign_in.task = Some(self.runtime.spawn(async move {
            let result = async {
                let code = yt.session().request_code().await?;
                // The receiver only disappears when the app is closing.
                let _ = tx.send(Msg::DeviceCode {
                    generation,
                    code: Box::new(code.clone()),
                });
                yt.session().wait_for_approval(&code).await?;
                // This may be another account than the last one.
                yt.forget_library().await;
                Ok::<_, ytm::Error>(())
            }
            .await;
            let _ = tx.send(Msg::SignInDone {
                generation,
                result: result.map_err(SignInFailure::from),
            });
        }));
    }

    fn stop_sign_in(&mut self) {
        if let Some(task) = self.sign_in.task.take() {
            task.abort();
        }
        self.sign_in.generation += 1;
        self.sign_in.deadline = None;
    }

    pub(super) fn cancel_sign_in(&mut self) {
        self.stop_sign_in();
        self.set_auth(|auth| auth.set_dialog_open(false));
    }

    pub(super) fn on_device_code(&mut self, generation: u64, code: &DeviceCode) {
        if generation != self.sign_in.generation {
            return;
        }
        self.sign_in.deadline = Some(Instant::now() + code.expires_in);
        self.sign_in.url.clone_from(&code.verification_url);
        self.set_auth(|auth| {
            auth.set_user_code(code.user_code.as_str().into());
            auth.set_verification_url(short_url(&code.verification_url).into());
            auth.set_state(SignInState::Waiting);
        });
        self.tick_sign_in();
    }

    pub(super) fn on_sign_in_done(&mut self, generation: u64, result: Result<(), SignInFailure>) {
        if generation != self.sign_in.generation {
            return;
        }
        self.sign_in.deadline = None;
        self.sign_in.task = None;
        match result {
            Ok(()) => {
                self.set_auth(|auth| {
                    auth.set_signed_in(true);
                    auth.set_dialog_open(false);
                });
                self.yt.signed_in();
                // This may be another account than the one a browser was connected for (a
                // sign-in revoked on the way does not pass through `on_signed_out`).
                self.disconnect_browser();
                self.prepare_streams();
                self.drop_library_answers();
                self.load_library();
                self.load_account();
                // The public feeds must not stay on screen, even if the account's fail to load.
                self.clear_feeds();
                self.reload_content();
            }
            Err(failure) => {
                let (kind, detail) = match failure {
                    SignInFailure::Denied => (SignInError::Denied, String::new()),
                    SignInFailure::Expired => (SignInError::Expired, String::new()),
                    SignInFailure::Other(detail) => (SignInError::Other, detail),
                };
                tracing::warn!(?kind, %detail, "sign-in failed");
                self.set_auth(|auth| {
                    auth.set_error(kind);
                    auth.set_error_detail(detail.into());
                    auth.set_state(SignInState::Failed);
                });
            }
        }
    }

    /// Count the code's remaining time down.
    pub(super) fn tick_sign_in(&self) {
        let Some(deadline) = self.sign_in.deadline else {
            return;
        };
        let left = deadline.saturating_duration_since(Instant::now());
        self.set_auth(|auth| {
            auth.set_remaining_text(ui::format_time(left.as_secs_f64()).into());
        });
    }

    pub(super) fn open_browser(&self) {
        // It came from Google's answer.
        self.open_url(self.sign_in.url.clone());
    }

    pub(super) fn open_support(&self) {
        self.open_url(SUPPORT_URL.to_owned());
    }

    fn open_url(&self, url: String) {
        // Only ever hand a web address to the desktop.
        if !url.starts_with("https://") {
            return;
        }
        #[cfg(target_os = "windows")]
        self.runtime.spawn_blocking(move || {
            if let Err(err) = webbrowser::open(&url) {
                tracing::warn!(%err, "could not open the browser");
            }
        });
        #[cfg(target_os = "linux")]
        self.runtime.spawn(async move {
            let status = tokio::process::Command::new(XDG_OPEN)
                .arg(&url)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
            match status {
                Ok(status) if status.success() => {}
                Ok(status) => tracing::warn!(%status, "xdg-open could not open the browser"),
                Err(err) => tracing::warn!(%err, "could not run xdg-open"),
            }
        });
    }

    pub(super) fn sign_out(&mut self) {
        // Nothing may be downloading while what was kept is deleted.
        self.offline.stop();
        self.forget_playback();
        let yt = Arc::clone(&self.yt);
        self.spawn(async move {
            if let Err(err) = yt.sign_out().await {
                tracing::warn!(%err, "sign-out failed");
            }
            Msg::SignedOut
        });
    }

    pub(super) fn on_signed_out(&mut self) {
        // Also for a sign-in that was revoked.
        self.forget_playback();
        let yt = Arc::clone(&self.yt);
        self.runtime.spawn(async move { yt.forget_library().await });
        self.offline.ready = true;
        self.request_offline();
        self.set_auth(|auth| auth.set_signed_in(self.yt.session().is_signed_in()));
        self.liked.clear();
        self.clear_library();
        self.clear_playlists();
        // The browser session went with the account.
        self.close_browser_dialog();
        self.apply_status();
        self.refresh_player();
        // Nothing of the account stays on screen.
        self.clear_account();
        self.load_account();
        self.clear_feeds();
        self.reload_content();
    }

    pub(super) fn toggle_like(&mut self, id: &str) {
        let Some(video_id) = self
            .tracks
            .index_of(id)
            .and_then(|i| self.tracks.song(i))
            .map(|s| s.video_id.clone())
        else {
            return;
        };
        if !self.yt.session().is_signed_in() {
            self.sign_in();
            return;
        }
        // Show it at once, undo if YouTube says no.
        let liked = !self.liked.contains(&video_id);
        self.show_like(&video_id, liked);
        let yt = Arc::clone(&self.yt);
        self.spawn(async move {
            let result = yt.set_liked(&video_id, liked).await;
            Msg::Liked {
                video_id,
                liked,
                result: result.map_err(|e| e.to_string()),
            }
        });
    }

    fn show_like(&mut self, video_id: &str, liked: bool) {
        if liked {
            self.liked.insert(video_id.to_owned());
        } else {
            self.liked.remove(video_id);
        }
        if let Some(index) = self.tracks.index_of(video_id) {
            self.set_in_liked_list(index, liked);
        }
        self.apply_status();
        self.refresh_player();
    }

    pub(super) fn on_liked(&mut self, video_id: &str, liked: bool, result: Result<(), String>) {
        if let Err(err) = result {
            self.show_like(video_id, !liked);
            self.notice(NoticeKind::Request, "", &err);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::short_url;

    #[test]
    fn shortens_the_verification_url() {
        assert_eq!(
            short_url("https://www.google.com/device"),
            "google.com/device"
        );
        assert_eq!(short_url("google.com/device"), "google.com/device");
    }
}
