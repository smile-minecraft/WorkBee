//! Host platform classification helpers shared by diagnostics.
//!
//! The classification is pure: callers inject the observed proc strings and
//! environment values, so WSL1/WSL2 detection can be unit-tested on any host
//! without a real WSL installation.

use std::path::{Component, Path};

/// Which WSL generation the host is running under, if any.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WslKind {
    /// Not running under WSL.
    None,
    /// WSL1: no Linux namespaces, so Landlock is unavailable.
    Wsl1,
    /// WSL2: a real Linux kernel, so Landlock can work.
    Wsl2,
    /// WSL was detected, but the generation could not be determined.
    Unknown,
}

impl WslKind {
    /// Stable snake_case label for reports and JSON output.
    pub fn label(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Wsl1 => "wsl1",
            Self::Wsl2 => "wsl2",
            Self::Unknown => "unknown",
        }
    }
}

/// Classifies the WSL generation from observed host strings.
///
/// Detection follows the usual signals: the osrelease file under proc sys
/// kernel (WSL2 contains microsoft-standard-WSL2; WSL1 typically ends with
/// -Microsoft), the proc version string, and the WSL_DISTRO_NAME environment
/// variable that WSL sets inside the distribution.
pub fn classify_wsl(
    osrelease: Option<&str>,
    proc_version: Option<&str>,
    distro_name: Option<&str>,
) -> WslKind {
    let osrelease = osrelease.unwrap_or_default();
    let lowered = osrelease.to_ascii_lowercase();
    let version_hit = proc_version
        .unwrap_or_default()
        .to_ascii_lowercase()
        .contains("microsoft");
    let distro_hit = distro_name.is_some_and(|name| !name.trim().is_empty());
    let in_wsl =
        (!lowered.is_empty() && lowered.contains("microsoft")) || version_hit || distro_hit;
    if !in_wsl {
        return WslKind::None;
    }
    // Early WSL2 kernels report `-microsoft-standard` without the `-WSL2` suffix;
    // WSL1 never ships a `standard` kernel, so either marker means WSL2.
    if lowered.contains("wsl2") || lowered.contains("microsoft-standard") {
        return WslKind::Wsl2;
    }
    if lowered.trim_end().ends_with("-microsoft") {
        return WslKind::Wsl1;
    }
    WslKind::Unknown
}

/// Returns the mounted Windows drive letter when the path lives under
/// /mnt/<drive>/ (the 9P bridge into the Windows filesystem), else None.
///
/// Requires an absolute path whose first component is mnt and whose second
/// component is a single ASCII drive letter.
pub fn windows_drive_mount(path: &Path) -> Option<char> {
    let mut components = path.components();
    if !matches!(components.next(), Some(Component::RootDir)) {
        return None;
    }
    if !matches!(components.next(), Some(Component::Normal(name)) if name == "mnt") {
        return None;
    }
    match components.next() {
        Some(Component::Normal(name)) => {
            let text = name.to_str()?;
            let mut chars = text.chars();
            match (chars.next(), chars.next()) {
                (Some(letter), None) if letter.is_ascii_alphabetic() => Some(letter),
                _ => None,
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WSL2_OSRELEASE: &str = "5.15.153.1-microsoft-standard-WSL2";
    const WSL1_OSRELEASE: &str = "4.4.0-19041-Microsoft";

    #[test]
    fn wsl2_osrelease_is_classified_as_wsl2() {
        assert_eq!(
            classify_wsl(Some(WSL2_OSRELEASE), None, None),
            WslKind::Wsl2
        );
        assert_eq!(
            classify_wsl(
                Some("6.8.33.1-microsoft-standard-WSL2"),
                None,
                Some("Ubuntu")
            ),
            WslKind::Wsl2
        );
    }

    #[test]
    fn wsl1_osrelease_is_classified_as_wsl1() {
        assert_eq!(
            classify_wsl(Some(WSL1_OSRELEASE), None, None),
            WslKind::Wsl1
        );
    }

    #[test]
    fn an_early_wsl2_kernel_without_the_suffix_is_wsl2() {
        assert_eq!(
            classify_wsl(Some("4.19.128-microsoft-standard"), None, None),
            WslKind::Wsl2
        );
    }

    #[test]
    fn a_non_wsl_kernel_is_none() {
        assert_eq!(
            classify_wsl(Some("6.8.0-generic"), Some("Linux version 6.8.0"), None),
            WslKind::None
        );
        assert_eq!(classify_wsl(None, None, None), WslKind::None);
    }

    #[test]
    fn distro_env_alone_marks_wsl_but_not_generation() {
        assert_eq!(classify_wsl(None, None, Some("Debian")), WslKind::Unknown);
    }

    #[test]
    fn mnt_drive_paths_are_detected() {
        assert_eq!(windows_drive_mount(Path::new("/mnt/c")), Some('c'));
        assert_eq!(
            windows_drive_mount(Path::new("/mnt/d/projects/app")),
            Some('d')
        );
    }

    #[test]
    fn ordinary_paths_are_not_drive_mounts() {
        assert_eq!(windows_drive_mount(Path::new("/home/user/repo")), None);
        assert_eq!(windows_drive_mount(Path::new("/mnt/data/repo")), None);
        assert_eq!(windows_drive_mount(Path::new("relative/repo")), None);
        assert_eq!(windows_drive_mount(Path::new("/")), None);
    }
}
