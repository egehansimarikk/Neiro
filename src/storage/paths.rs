//! XDG base directories for Neiro. This is the only place that knows where files live.

use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};

use super::Error;

/// Directory name under the XDG base directories.
pub const APP_DIR: &str = "neiro";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppPaths {
    /// `$XDG_CONFIG_HOME/neiro`: settings, EQ presets, OAuth tokens, database.
    pub config_dir: PathBuf,
    /// `$XDG_CACHE_HOME/neiro`: audio, artwork and player-script caches.
    pub cache_dir: PathBuf,
    /// `$XDG_CONFIG_HOME/koondsp/profiles`: sound presets shared with Kōon DSP, where it keeps
    /// them.
    pub shared_presets_dir: PathBuf,
}

/// The user's own base directories: what Neiro's are under, and where other programs (the web
/// browsers) keep theirs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserDirs {
    pub home: PathBuf,
    /// `$XDG_CONFIG_HOME`, else `~/.config`.
    pub config: PathBuf,
}

impl UserDirs {
    /// Resolve from the process environment.
    pub fn from_env() -> Result<Self, Error> {
        let env = |key: &str| std::env::var_os(key);
        let home = home(env).ok_or(Error::NoHome)?;
        let config = base(env, "XDG_CONFIG_HOME", ".config")?;
        Ok(Self { home, config })
    }
}

fn home(env: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    env("HOME").filter(|h| !h.is_empty()).map(PathBuf::from)
}

/// Per the XDG spec, relative or empty `XDG_*_HOME` values are invalid and ignored in favour of
/// the `$HOME` defaults.
fn base(
    env: impl Fn(&str) -> Option<OsString>,
    var: &str,
    fallback: &str,
) -> Result<PathBuf, Error> {
    match env(var).map(PathBuf::from).filter(|p| p.is_absolute()) {
        Some(dir) => Ok(dir),
        None => home(env).map(|h| h.join(fallback)).ok_or(Error::NoHome),
    }
}

impl AppPaths {
    /// Resolve from the process environment.
    pub fn from_env() -> Result<Self, Error> {
        Self::resolve(|key| std::env::var_os(key))
    }

    /// Resolve with an injectable environment lookup.
    pub fn resolve(env: impl Fn(&str) -> Option<OsString>) -> Result<Self, Error> {
        Ok(Self {
            config_dir: base(&env, "XDG_CONFIG_HOME", ".config")?.join(APP_DIR),
            cache_dir: base(&env, "XDG_CACHE_HOME", ".cache")?.join(APP_DIR),
            shared_presets_dir: base(&env, "XDG_CONFIG_HOME", ".config")?.join("koondsp/profiles"),
        })
    }

    /// The OAuth token file (mode 0600).
    pub fn oauth_file(&self) -> PathBuf {
        self.config_dir.join("oauth.json")
    }

    /// The browser session used to change playlists, if one was connected (mode 0600).
    pub fn browser_file(&self) -> PathBuf {
        self.config_dir.join("browser.json")
    }

    /// The signed-in account's name and picture address, kept until sign-out (mode 0600).
    pub fn account_file(&self) -> PathBuf {
        self.cache_dir.join("account.json")
    }

    /// The key the cached audio is sealed with (mode 0600).
    pub fn cache_key_file(&self) -> PathBuf {
        self.config_dir.join("cache.key")
    }

    /// Cached player scripts and the prepared signature solver.
    pub fn player_cache_dir(&self) -> PathBuf {
        self.cache_dir.join("player")
    }

    /// Settings database.
    pub fn database_file(&self) -> PathBuf {
        self.config_dir.join("neiro.redb")
    }

    /// Index of the artwork, audio and metadata caches kept beside it.
    pub fn cache_index_file(&self) -> PathBuf {
        self.cache_dir.join("cache.redb")
    }

    /// Downloaded updates, until they are installed.
    pub fn updates_dir(&self) -> PathBuf {
        self.cache_dir.join("updates")
    }

    /// Create both directories if they do not exist yet.
    pub fn ensure_dirs(&self) -> Result<(), Error> {
        create_dir(&self.config_dir)?;
        create_dir(&self.cache_dir)
    }
}

fn create_dir(path: &Path) -> Result<(), Error> {
    std::fs::create_dir_all(path).map_err(|source| Error::CreateDir {
        path: path.to_owned(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |key| {
            vars.iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| OsString::from(v))
        }
    }

    #[test]
    fn uses_xdg_variables_when_absolute() {
        let paths = AppPaths::resolve(env(&[
            ("HOME", "/home/u"),
            ("XDG_CONFIG_HOME", "/cfg"),
            ("XDG_CACHE_HOME", "/cache"),
        ]))
        .unwrap();
        assert_eq!(paths.config_dir, PathBuf::from("/cfg/neiro"));
        assert_eq!(paths.cache_dir, PathBuf::from("/cache/neiro"));
        assert_eq!(
            paths.shared_presets_dir,
            PathBuf::from("/cfg/koondsp/profiles")
        );
    }

    #[test]
    fn falls_back_to_home_and_ignores_relative_values() {
        let paths = AppPaths::resolve(env(&[
            ("HOME", "/home/u"),
            ("XDG_CONFIG_HOME", "relative/dir"),
            ("XDG_CACHE_HOME", ""),
        ]))
        .unwrap();
        assert_eq!(paths.config_dir, PathBuf::from("/home/u/.config/neiro"));
        assert_eq!(paths.cache_dir, PathBuf::from("/home/u/.cache/neiro"));
    }

    #[test]
    fn errors_without_home() {
        assert!(matches!(AppPaths::resolve(env(&[])), Err(Error::NoHome)));
    }

    #[test]
    fn ensure_dirs_creates_both() {
        let root = std::env::temp_dir().join(format!("neiro-paths-test-{}", std::process::id()));
        let paths = AppPaths {
            config_dir: root.join("config/neiro"),
            cache_dir: root.join("cache/neiro"),
            shared_presets_dir: root.join("config/koondsp/profiles"),
        };
        paths.ensure_dirs().unwrap();
        assert!(paths.config_dir.is_dir());
        assert!(paths.cache_dir.is_dir());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
