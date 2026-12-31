//! The self-updater: look for a release periodically or when asked, download, install, restart.

use std::{path::PathBuf, sync::Arc};

use serde::{Deserialize, Serialize};
use slint::ComponentHandle;

use crate::{
    platform::update::{self, InstallKind, Outcome, Release, STARTUP_MAX_AGE, Updater, unix_now},
    storage::Store,
    ui::{NoticeKind, UpdateCheck, UpdateError, UpdateStage, UpdateState},
};

use super::{Controller, Msg, Trigger};

/// Database key.
const KEY: &str = "update";

/// When GitHub was last asked, and what it offered then.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Memory {
    checked_at: u64,
    retry_until: u64,
    release: Option<Release>,
}

/// What a check found out.
pub(super) struct Checked {
    kind: InstallKind,
    trigger: Trigger,
    /// The newer release if there is one, or why GitHub could not tell.
    result: Result<Option<Release>, String>,
    /// GitHub was asked just now, rather than remembered.
    fresh: bool,
    retry_until: u64,
}

#[derive(Default)]
pub(super) struct UpdateFlow {
    updater: Option<Arc<Updater>>,
    /// Where the last check is remembered.
    store: Option<Arc<Store>>,
    checking: bool,
    retry_until: u64,
    kind: Option<InstallKind>,
    release: Option<Release>,
    /// Downloading or installing.
    task: Option<tokio::task::JoinHandle<()>>,
    /// Restart once the window has closed.
    pub restart: bool,
}

impl UpdateFlow {
    pub fn new(
        updates_dir: PathBuf,
        #[cfg(target_os = "linux")] exe: Option<PathBuf>,
        store: Option<Arc<Store>>,
    ) -> Self {
        #[cfg(target_os = "linux")]
        let result = exe.map(|exe| Updater::new(updates_dir, exe));
        #[cfg(target_os = "windows")]
        let result = Some(Updater::new(updates_dir));
        let updater = result.and_then(|result| match result {
            Ok(updater) => Some(Arc::new(updater)),
            Err(err) => {
                tracing::warn!(%err, "updates are unavailable");
                None
            }
        });
        Self {
            updater,
            store,
            ..Self::default()
        }
    }

    /// Let go of the database, so a restarted Neiro finds it free.
    pub fn close(&mut self) {
        self.store = None;
    }
}

/// What the dialog shows when something goes wrong: kind, detail, command to run by hand.
pub(super) struct UpdateFailure {
    kind: UpdateError,
    detail: String,
    command: String,
}

impl From<update::Error> for UpdateFailure {
    fn from(err: update::Error) -> Self {
        let detail = err.to_string();
        let (kind, detail, command) = match err {
            update::Error::Checksum => (UpdateError::Checksum, String::new(), String::new()),
            #[cfg(target_os = "linux")]
            update::Error::NotAuthorised { command } => {
                (UpdateError::Authorisation, String::new(), command)
            }
            update::Error::Install { detail, command } => (UpdateError::Install, detail, command),
            _ => (UpdateError::Download, detail, String::new()),
        };
        Self {
            kind,
            detail,
            command,
        }
    }
}

impl Memory {
    fn due(&self, trigger: Trigger, now: u64) -> bool {
        now >= self.retry_until
            && (trigger != Trigger::Automatic
                || self.checked_at == 0
                || now.saturating_sub(self.checked_at) > STARTUP_MAX_AGE.as_secs())
    }
}

async fn check(
    updater: Arc<Updater>,
    store: Option<Arc<Store>>,
    trigger: Trigger,
    retry_until: u64,
) -> Msg {
    let kind = updater.detect().await;
    let done = |result, fresh, retry_until| {
        Msg::UpdateChecked(Checked {
            kind,
            trigger,
            result,
            fresh,
            retry_until,
        })
    };
    if kind.managed() || (trigger == Trigger::Automatic && store.is_none()) {
        return done(Ok(None), false, retry_until);
    }
    let mut memory = if let Some(reading) = store.clone() {
        tokio::task::spawn_blocking(move || reading.get::<Memory>(KEY))
            .await
            .ok()
            .and_then(Result::ok)
            .flatten()
            .unwrap_or_default()
    } else {
        Memory::default()
    };
    // The in-memory deadline also covers manual checks without a writable database.
    memory.retry_until = memory.retry_until.max(retry_until);
    let now = unix_now();
    if !memory.due(trigger, now) {
        let result = if trigger == Trigger::Automatic {
            Ok(memory.release.filter(Release::is_newer))
        } else {
            Err(update::Error::RateLimited {
                until: memory.retry_until,
            }
            .to_string())
        };
        return done(result, false, memory.retry_until);
    }
    memory.retry_until = 0;
    let result = updater.check(kind).await.map_err(|err| {
        if let update::Error::RateLimited { until } = &err {
            memory.retry_until = *until;
        }
        tracing::warn!(%err, "could not check for updates");
        match err {
            // The address is always the same and would crowd out the reason.
            update::Error::Network(err) => update::Error::Network(err.without_url()).to_string(),
            err => err.to_string(),
        }
    });
    let retry_until = memory.retry_until;
    if let Some(store) = store
        && (result.is_ok() || trigger == Trigger::Automatic || retry_until != 0)
    {
        memory.checked_at = now;
        if let Ok(release) = &result {
            memory.release.clone_from(release);
        }
        let saved = tokio::task::spawn_blocking(move || store.put(KEY, &memory)).await;
        if let Ok(Err(err)) = saved {
            tracing::warn!(%err, "could not remember the update check");
        }
    }
    done(result, true, retry_until)
}

impl Controller {
    fn set_update(&self, set: impl FnOnce(UpdateState<'_>)) {
        if let Some(window) = self.window() {
            set(window.global::<UpdateState>());
        }
    }

    pub(super) fn start_update_check(&mut self, trigger: Trigger) {
        self.set_update(|state| {
            state.set_current_version(update::running_version().to_string().into());
        });
        self.check_for_update(trigger);
    }

    /// Does nothing while a check or an update is already under way.
    pub(super) fn check_for_update(&mut self, trigger: Trigger) {
        let installed = self
            .window()
            .is_some_and(|w| w.global::<UpdateState>().get_installed());
        if self.update.checking || self.update.task.is_some() || installed {
            return;
        }
        let Some(updater) = self.update.updater.clone() else {
            if trigger != Trigger::Automatic {
                self.set_update(|state| state.set_check(UpdateCheck::Unavailable));
            }
            if trigger == Trigger::CommandLine {
                self.notice(NoticeKind::UpdateUnavailable, "", "");
            }
            return;
        };
        self.update.checking = true;
        self.set_update(|state| state.set_check(UpdateCheck::Checking));
        self.spawn(check(
            updater,
            self.update.store.clone(),
            trigger,
            self.update.retry_until,
        ));
    }

    pub(super) fn on_update_checked(&mut self, checked: Checked) {
        let Checked {
            kind,
            trigger,
            result,
            fresh,
            retry_until,
        } = checked;
        tracing::debug!(?kind, ?trigger, ?result, "update check");
        self.update.checking = false;
        self.update.retry_until = retry_until;
        self.update.kind = Some(kind);
        let managed = kind.managed();
        let manual = trigger != Trigger::Automatic;
        let (status, detail) = match &result {
            Err(err) if manual => (UpdateCheck::Failed, err.as_str()),
            Ok(None) if manual && !managed => (UpdateCheck::UpToDate, ""),
            _ => (UpdateCheck::Idle, ""),
        };
        // A failed check says nothing about the release already on offer.
        if let Ok(release) = &result {
            self.update.release.clone_from(release);
        }
        let found = self.update.release.as_ref();
        self.set_update(|state| {
            state.set_managed(managed);
            state.set_check(status);
            state.set_check_detail(detail.into());
            state.set_available(found.is_some());
            if let Some(release) = found {
                state.set_version(release.version.as_str().into());
                state.set_notes(release.notes.as_str().into());
                state.set_stage(UpdateStage::Available);
                // Only the answer of a fresh check opens the dialog by itself.
                if fresh && result.is_ok() {
                    state.set_dialog_open(true);
                }
            }
        });
        if trigger != Trigger::CommandLine {
            return;
        }
        match status {
            UpdateCheck::UpToDate => {
                tracing::info!("you are on the latest version");
                self.notice(NoticeKind::UpdateLatest, "", "");
            }
            UpdateCheck::Failed => self.notice(NoticeKind::UpdateCheckFailed, "", detail),
            _ if managed => {
                tracing::info!("updates are managed by your package manager");
                self.notice(NoticeKind::UpdateManaged, "", "");
            }
            _ => {}
        }
    }

    /// Reopen the dialog from Settings.
    pub(super) fn show_update(&self) {
        if self.update.release.is_some() {
            self.set_update(|state| state.set_dialog_open(true));
        }
    }

    pub(super) fn install_update(&mut self) {
        let (Some(updater), Some(kind), Some(release)) = (
            self.update.updater.clone(),
            self.update.kind,
            self.update.release.clone(),
        ) else {
            return;
        };
        if self.update.task.is_some() {
            return;
        }
        self.set_update(|state| {
            state.set_progress(0.0);
            state.set_stage(UpdateStage::Downloading);
        });
        let tx = self.tx.clone();
        self.update.task = Some(self.runtime.spawn(async move {
            let result = async {
                let progress = tx.clone();
                // The receiver only disappears when the app is closing.
                let file = updater
                    .download(&release, move |done| {
                        let _ = progress.send(Msg::UpdateProgress(done));
                    })
                    .await?;
                let _ = tx.send(Msg::UpdateInstalling);
                updater.install(kind, &file).await
            }
            .await;
            let _ = tx.send(Msg::UpdateDone(result.map_err(UpdateFailure::from)));
        }));
    }

    pub(super) fn on_update_progress(&self, done: f32) {
        self.set_update(|state| state.set_progress(done));
    }

    pub(super) fn on_update_installing(&self) {
        // The message may have been queued just before a "Cancel" stopped the task.
        if self.update.task.is_some() {
            self.set_update(|state| state.set_stage(UpdateStage::Installing));
        }
    }

    pub(super) fn on_update_done(&mut self, result: Result<Outcome, UpdateFailure>) {
        self.update.task = None;
        match result {
            #[cfg(target_os = "windows")]
            Ok(Outcome::Launched) => self.quit(),
            #[cfg(target_os = "linux")]
            Ok(Outcome::Installed) => self.set_update(|state| {
                state.set_stage(UpdateStage::Done);
                state.set_available(false);
                state.set_installed(true);
                state.set_dialog_open(true);
            }),
            #[cfg(target_os = "linux")]
            Ok(Outcome::Dismissed) => {
                self.set_update(|state| state.set_stage(UpdateStage::Available))
            }
            Err(failure) => self.set_update(|state| {
                tracing::warn!(kind = ?failure.kind, detail = %failure.detail, "update failed");
                state.set_error(failure.kind);
                state.set_error_detail(failure.detail.into());
                state.set_command(failure.command.into());
                state.set_stage(UpdateStage::Failed);
                state.set_dialog_open(true);
            }),
        }
    }

    /// "Later", "Cancel" or "Close". An install waiting for authorisation cannot be cancelled.
    pub(super) fn dismiss_update(&mut self) {
        let Some(window) = self.window() else { return };
        let state = window.global::<UpdateState>();
        match state.get_stage() {
            UpdateStage::Installing => return,
            UpdateStage::Downloading => {
                if let Some(task) = self.update.task.take() {
                    task.abort();
                }
                state.set_stage(UpdateStage::Available);
            }
            UpdateStage::Failed => state.set_stage(UpdateStage::Available),
            UpdateStage::Available | UpdateStage::Done => {}
        }
        state.set_dialog_open(false);
    }

    pub(super) fn restart_to_update(&mut self) {
        self.update.restart = true;
        self.quit();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_threshold_and_periodic_interval_are_independent() {
        let memory: Memory = serde_json::from_str(r#"{"checked_at":100}"#).unwrap();
        assert!(!memory.due(Trigger::Automatic, 3700));
        assert!(memory.due(Trigger::Automatic, 3701));
        assert!(memory.due(Trigger::Button, 101));
        assert!(Memory::default().due(Trigger::Automatic, 1));
        assert_eq!(update::CHECK_EVERY.as_secs(), 14_400);
    }

    #[test]
    fn saved_backoff_applies_to_all_triggers() {
        let memory = Memory {
            retry_until: 5000,
            ..Memory::default()
        };
        let memory: Memory = serde_json::from_slice(&serde_json::to_vec(&memory).unwrap()).unwrap();
        for trigger in [Trigger::Button, Trigger::CommandLine, Trigger::Automatic] {
            assert!(!memory.due(trigger, 4999));
            assert!(memory.due(trigger, 5000));
        }
    }
}
