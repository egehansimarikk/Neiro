//! The directory of preset files Neiro shares with Kōon DSP. Text in and out; the format is
//! `audio::shared`'s. All of it blocks: never call it on the UI thread.

use std::{fs, io, io::Read as _, path::PathBuf, time::SystemTime};

/// A preset is a few kilobytes.
const MAX_BYTES: u64 = 256 * 1024;
const EXTENSION: &str = ".toml";

/// What tells whether a preset has changed since it was read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stamp {
    pub name: String,
    modified: Option<SystemTime>,
    size: u64,
}

#[derive(Debug, Clone)]
pub struct PresetDir(PathBuf);

/// Names double as file names, so they must not be able to leave the directory. The same rule
/// as Kōon DSP's.
fn is_valid_name(name: &str) -> bool {
    #[cfg(target_os = "windows")]
    if name.contains(['\\', ':', '*', '?', '"', '<', '>', '|']) || name.ends_with('.') {
        return false;
    }
    #[cfg(target_os = "windows")]
    {
        // Device names stay reserved even with an extension.
        let base = name
            .split('.')
            .next()
            .unwrap_or_default()
            .trim_end()
            .to_ascii_uppercase();
        if matches!(
            base.as_str(),
            "AUX" | "CON" | "PRN" | "NUL" | "CONIN$" | "CONOUT$"
        ) || base
            .strip_prefix("COM")
            .or_else(|| base.strip_prefix("LPT"))
            .is_some_and(|n| {
                matches!(
                    n,
                    "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            })
        {
            return false;
        }
    }
    !name.is_empty()
        && name.len() <= 200
        && name.trim() == name
        && !name.starts_with('.')
        && !name.contains(|c: char| c == '/' || c.is_control())
}

impl PresetDir {
    pub fn new(path: PathBuf) -> Self {
        Self(path)
    }

    fn path(&self, name: &str) -> io::Result<PathBuf> {
        if is_valid_name(name) {
            Ok(self.0.join(format!("{name}{EXTENSION}")))
        } else {
            Err(io::ErrorKind::InvalidFilename.into())
        }
    }

    /// The presets there are, by name; the directory is made if it is missing.
    pub fn list(&self) -> io::Result<Vec<Stamp>> {
        fs::create_dir_all(&self.0)?;
        let mut found = Vec::new();
        for entry in fs::read_dir(&self.0)? {
            let entry = entry?;
            let file = entry.file_name();
            let Some(name) = file.to_str().and_then(|n| n.strip_suffix(EXTENSION)) else {
                continue;
            };
            if !is_valid_name(name) {
                continue;
            }
            // Follows links; one that leads nowhere is no preset.
            let Ok(meta) = fs::metadata(entry.path()) else {
                continue;
            };
            if meta.is_file() && meta.len() <= MAX_BYTES {
                found.push(Stamp {
                    name: name.to_owned(),
                    modified: meta.modified().ok(),
                    size: meta.len(),
                });
            }
        }
        found.sort_by_key(|s| s.name.to_lowercase());
        Ok(found)
    }

    /// `None` if there is no such preset.
    pub fn read(&self, name: &str) -> io::Result<Option<String>> {
        let mut text = String::new();
        match fs::File::open(self.path(name)?) {
            Ok(file) => file.take(MAX_BYTES).read_to_string(&mut text)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        Ok(Some(text))
    }

    /// Replaces the file in one step, so that no reader sees half of it.
    pub fn write(&self, name: &str, text: &str) -> io::Result<()> {
        fs::create_dir_all(&self.0)?;
        let path = self.path(name)?;
        let temporary = self.0.join(format!("{name}{EXTENSION}.tmp"));
        fs::write(&temporary, text)?;
        fs::rename(&temporary, path)
    }

    pub fn remove(&self, name: &str) -> io::Result<()> {
        fs::remove_file(self.path(name)?)
    }

    /// `wanted` made into a name that no preset has yet: "Mine", "Mine (2)", …
    pub fn free_name(&self, wanted: &str) -> io::Result<String> {
        let cleaned: String = wanted
            .chars()
            .filter(|&c| c != '/' && !c.is_control())
            .take(48)
            .collect();
        let stem = cleaned.trim().trim_start_matches('.').trim();
        let stem = if !is_valid_name(stem) { "Preset" } else { stem };
        let mut name = stem.to_owned();
        let mut number = 1;
        while self.path(&name)?.try_exists()? {
            number += 1;
            name = format!("{stem} ({number})");
        }
        Ok(name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(target_os = "windows")]
    fn rejects_windows_paths_and_device_names() {
        for name in [
            r"..\escape",
            r"C:\profile",
            "NUL",
            "Aux.v2",
            "com1",
            "a:stream",
            "LPT²",
        ] {
            assert!(!is_valid_name(name));
        }
        assert!(is_valid_name("Comfort 2"));
    }

    #[test]
    fn keeps_presets_by_name_inside_its_directory() {
        let root = std::env::temp_dir().join(format!("neiro-presets-{}", std::process::id()));
        let dir = PresetDir::new(root.join("koondsp/profiles"));
        assert!(dir.list().unwrap().is_empty());
        dir.write("b", "one").unwrap();
        dir.write("Kulaklık v1.2", "two").unwrap();
        fs::write(root.join("koondsp/profiles/note.txt"), "").unwrap();
        let names: Vec<String> = dir.list().unwrap().into_iter().map(|s| s.name).collect();
        assert_eq!(names, ["b", "Kulaklık v1.2"]);
        assert_eq!(dir.read("b").unwrap().as_deref(), Some("one"));
        assert_eq!(dir.read("c").unwrap(), None);
        assert!(dir.write("../b", "x").is_err() && dir.read(".hidden").is_err());
        assert_eq!(dir.free_name("b").unwrap(), "b (2)");
        assert_eq!(dir.free_name(" ../a/b ").unwrap(), "ab");
        dir.remove("b").unwrap();
        assert_eq!(dir.list().unwrap().len(), 1);
        fs::remove_dir_all(&root).unwrap();
    }
}
