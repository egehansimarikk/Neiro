//! Imported EQ profiles: choose a file, read it, keep it in the list.

use std::{io::Read as _, path::Path};

use crate::{
    audio::{autoeq, eq::Profile},
    linux::portal,
    ui::NoticeKind,
};

use super::{Controller, Msg, settings::MAX_PROFILES};

/// An AutoEQ file is a dozen lines.
const MAX_FILE_BYTES: u64 = 64 * 1024;

/// The notice to show instead of a profile.
type Failure = (NoticeKind, String);

fn read_profile(path: &Path) -> Result<Profile, Failure> {
    let failed = |err: std::io::Error| (NoticeKind::ImportFailed, err.to_string());
    let mut text = String::new();
    std::fs::File::open(path)
        .map_err(failed)?
        .take(MAX_FILE_BYTES)
        .read_to_string(&mut text)
        .map_err(failed)?;
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    autoeq::parse(&autoeq::name_from_file(&stem), &text).map_err(|err| {
        let kind = match err {
            autoeq::Error::TooManyFilters => NoticeKind::ImportTooMany,
            autoeq::Error::NotParametric | autoeq::Error::BadLine(_) => NoticeKind::ImportFormat,
        };
        (kind, err.to_string())
    })
}

impl Controller {
    /// `title` is the (translated) title of the file dialog.
    pub(super) fn import_profile(&mut self, title: String) {
        if std::mem::replace(&mut self.importing, true) {
            return;
        }
        self.spawn(async move {
            let path = match portal::pick_file(&title).await {
                Ok(Some(path)) => path,
                Ok(None) => return Msg::ImportDone(None),
                Err(err) => return Msg::Failed(NoticeKind::ImportFailed, err.to_string()),
            };
            match tokio::task::spawn_blocking(move || read_profile(&path)).await {
                Ok(Ok(profile)) => Msg::ImportDone(Some(profile)),
                Ok(Err((kind, detail))) => Msg::Failed(kind, detail),
                Err(err) => Msg::Failed(NoticeKind::ImportFailed, err.to_string()),
            }
        });
    }

    pub(super) fn on_import_done(&mut self, profile: Option<Profile>) {
        self.importing = false;
        let Some(profile) = profile else { return };
        // Importing a file again replaces what it gave before.
        self.profiles.retain(|p| p.name != profile.name);
        if self.profiles.len() >= MAX_PROFILES {
            self.profiles.remove(0);
        }
        self.profiles.push(profile.clone());
        self.player.eq.apply_profile(profile);
        self.eq_changed();
    }

    pub(super) fn select_profile(&mut self, index: i32) {
        let profile = usize::try_from(index)
            .ok()
            .and_then(|i| self.profiles.get(i));
        if let Some(profile) = profile.cloned() {
            self.player.eq.apply_profile(profile);
            self.eq_changed();
        }
    }

    pub(super) fn remove_profile(&mut self, index: i32) {
        let Some(index) = usize::try_from(index)
            .ok()
            .filter(|&i| i < self.profiles.len())
        else {
            return;
        };
        let removed = self.profiles.remove(index);
        if self.player.eq.profile.as_ref().map(|p| &p.name) == Some(&removed.name) {
            self.player.eq.apply_preset(crate::audio::eq::Preset::Flat);
        }
        self.eq_changed();
    }
}
