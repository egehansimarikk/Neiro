//! How the running binary was installed, which decides how it can be updated.

use std::{
    io,
    path::{Path, PathBuf},
    process::Stdio,
};

use tokio::process::Command;

const DPKG: &str = "/usr/bin/dpkg";
const RPM: &str = "/usr/bin/rpm";
const PACMAN: &str = "/usr/bin/pacman";
/// The name of our own packages.
const PACKAGE: &str = "neiro";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallKind {
    Deb,
    Rpm,
    Arch,
    /// No package manager owns the binary: the `.tar.gz` build.
    Portable,
    /// Owned by someone else's package (a distribution or AUR build): never self-update.
    Managed,
}

/// The kernel appends " (deleted)" to the path once the running file has been replaced.
fn strip_deleted(path: PathBuf) -> PathBuf {
    match path.to_str().and_then(|p| p.strip_suffix(" (deleted)")) {
        Some(stripped) => PathBuf::from(stripped),
        None => path,
    }
}

pub fn current_exe() -> io::Result<PathBuf> {
    std::env::current_exe().map(strip_deleted)
}

/// The package named in a successful query.
fn owner(kind: InstallKind, stdout: &str) -> Option<&str> {
    let line = stdout
        .lines()
        .find(|l| !l.is_empty() && !l.starts_with("diversion "))?;
    let name = match kind {
        // "neiro: /usr/bin/neiro", "libfoo:amd64: /…", "a, b: /…"
        InstallKind::Deb => line.split_once(": ")?.0.split([',', ':']).next()?,
        _ => line,
    };
    Some(name.trim())
}

pub async fn detect(exe: &Path) -> InstallKind {
    let queries: [(&str, &[&str], InstallKind); 3] = [
        (DPKG, &["-S"], InstallKind::Deb),
        (
            RPM,
            &["-qf", "--queryformat", "%{NAME}\n"],
            InstallKind::Rpm,
        ),
        (PACMAN, &["-Qoq"], InstallKind::Arch),
    ];
    for (tool, args, kind) in queries {
        if !Path::new(tool).exists() {
            continue;
        }
        let output = Command::new(tool)
            .args(args)
            .arg(exe)
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .output()
            .await;
        match output {
            Ok(output) if output.status.success() => {
                let stdout = String::from_utf8_lossy(&output.stdout);
                return if owner(kind, &stdout) == Some(PACKAGE) {
                    kind
                } else {
                    InstallKind::Managed
                };
            }
            Ok(_) => {}
            Err(err) => tracing::debug!(%err, tool, "could not ask the package manager"),
        }
    }
    InstallKind::Portable
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_owning_package() {
        let deb = |s| owner(InstallKind::Deb, s);
        assert_eq!(deb("neiro: /usr/bin/neiro\n"), Some("neiro"));
        assert_eq!(deb("neiro:amd64: /usr/bin/neiro\n"), Some("neiro"));
        assert_eq!(deb("neiro-git: /usr/bin/neiro\n"), Some("neiro-git"));
        assert_eq!(
            deb("diversion by x from: /usr/bin/neiro\nneiro, x: /usr/bin/neiro\n"),
            Some("neiro")
        );
        assert_eq!(owner(InstallKind::Rpm, "neiro\n"), Some("neiro"));
        assert_eq!(owner(InstallKind::Arch, "neiro-bin\n"), Some("neiro-bin"));
        assert_eq!(owner(InstallKind::Arch, ""), None);
    }

    #[test]
    fn strips_the_deleted_marker() {
        assert_eq!(
            strip_deleted("/usr/bin/neiro (deleted)".into()),
            PathBuf::from("/usr/bin/neiro")
        );
        assert_eq!(
            strip_deleted("/usr/bin/neiro".into()),
            PathBuf::from("/usr/bin/neiro")
        );
    }
}
