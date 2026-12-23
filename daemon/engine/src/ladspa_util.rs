// Shared LADSPA plugin discovery, used by both the NC and VC filter-chain
// managers (`nc_manager.rs`, `vc_ladspa_chain.rs`).

use std::path::{Path, PathBuf};

const LADSPA_SEARCH_PATHS: &[&str] = &[
    "/usr/lib/ladspa",
    "/usr/lib64/ladspa",
    "/usr/local/lib/ladspa",
    "/usr/local/lib64/ladspa",
];

fn ladspa_search_paths() -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = std::env::var("LADSPA_PATH")
        .unwrap_or_default()
        .split(':')
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .collect();
    paths.extend(LADSPA_SEARCH_PATHS.iter().map(PathBuf::from));
    let home = std::env::var("HOME").unwrap_or_default();
    if !home.is_empty() {
        paths.push(PathBuf::from(home).join(".ladspa"));
    }
    paths
}

pub fn plugin_available(name: &str) -> bool {
    let filename = format!("{name}.so");
    ladspa_search_paths()
        .iter()
        .any(|d| d.join(&filename).is_file())
}

/// A plugin shipped with the application, for distros that do not package it:
/// `<prefix>/lib{,64}/linux-arctis-manager/ladspa/<name>.so`, the prefix being
/// the one `exe` (`<prefix>/bin/lam-daemon`) is installed in.
pub fn bundled_plugin(exe: &Path, name: &str) -> Option<PathBuf> {
    let prefix = exe.parent()?.parent()?;
    ["lib", "lib64"]
        .iter()
        .map(|libdir| {
            prefix
                .join(libdir)
                .join("linux-arctis-manager/ladspa")
                .join(format!("{name}.so"))
        })
        .find(|path| path.is_file())
}

/// Return the first `(plugin, label)` candidate whose `.so` is found on this system.
pub fn find_plugin(
    candidates: &[(&'static str, &'static str)],
) -> Option<(&'static str, &'static str)> {
    candidates
        .iter()
        .find(|(p, _)| plugin_available(p))
        .copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_available_false_for_unknown_plugin() {
        assert!(!plugin_available("definitely_not_a_real_ladspa_plugin_xyz"));
    }

    fn install_prefix(libdir: &str) -> tempfile::TempDir {
        let prefix = tempfile::tempdir().unwrap();
        let dir = prefix
            .path()
            .join(libdir)
            .join("linux-arctis-manager/ladspa");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("some_plugin.so"), b"").unwrap();
        prefix
    }

    #[test]
    fn bundled_plugin_is_found_next_to_the_executable_prefix() {
        for libdir in ["lib", "lib64"] {
            let prefix = install_prefix(libdir);
            let found = bundled_plugin(&prefix.path().join("bin/lam-daemon"), "some_plugin");
            assert_eq!(
                found,
                Some(
                    prefix
                        .path()
                        .join(libdir)
                        .join("linux-arctis-manager/ladspa/some_plugin.so")
                )
            );
        }
    }

    #[test]
    fn bundled_plugin_is_none_when_not_shipped() {
        let prefix = install_prefix("lib");
        let exe = prefix.path().join("bin/lam-daemon");
        assert!(bundled_plugin(&exe, "another_plugin").is_none());
    }

    #[test]
    fn find_plugin_returns_none_when_no_candidate_present() {
        let candidates: &[(&'static str, &'static str)] =
            &[("definitely_not_a_real_ladspa_plugin_xyz", "label")];
        assert!(find_plugin(candidates).is_none());
    }
}
