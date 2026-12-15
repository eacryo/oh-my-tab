//! Which directories the Finder extension is told to monitor.
//!
//! Finder offers a Finder Sync menu only inside the directories the extension declares, and a
//! declared directory's subtree does not cross a filesystem boundary. `"/"` therefore covers the
//! boot volume only; every other mounted volume needs its own root in the set. Declaring one also
//! makes Finder show the extension's icon for that volume, so this is opt-in: the user's switch,
//! not the extension's own judgement, decides how far the set reaches.

use std::path::{Path, PathBuf};

use objc2::runtime::AnyObject;
use objc2::{class, msg_send};

use crate::ffi::nsstring_to_rust;

/// The boot volume's root, which the extension always monitors.
pub(crate) const BOOT_ROOT: &str = "/";

/// `NSVolumeEnumerationSkipHiddenVolumes`: system volumes, snapshots and `-nobrowse` images are
/// not user-visible mounts, and covering one would only change an icon nobody sees.
const SKIP_HIDDEN_VOLUMES: usize = 1 << 1;

/// The directories to declare, with `"/"` first.
///
/// Pure so the rule is asserted without a Finder: the boot volume is always covered, and every
/// mounted volume is added only when the user turned volume coverage on. Duplicates and trailing
/// slashes are normalised away, and the tail is sorted so an unchanged set compares equal and does
/// not reinstall itself on every mount notification.
pub(crate) fn monitored_roots(external_volumes: bool, mounted: &[PathBuf]) -> Vec<String> {
    let mut roots = vec![BOOT_ROOT.to_string()];
    if !external_volumes {
        return roots;
    }
    let mut extra: Vec<String> = mounted
        .iter()
        .filter_map(|path| normalise(path.as_path()))
        .filter(|path| path != BOOT_ROOT)
        .collect();
    extra.sort();
    extra.dedup();
    roots.append(&mut extra);
    roots
}

/// A volume path as the extension should see it: absolute, no trailing slash, `"/"` kept as is.
fn normalise(path: &Path) -> Option<String> {
    let text = path.to_str()?;
    let trimmed = text.trim_end_matches('/');
    if trimmed.is_empty() {
        return Some(BOOT_ROOT.to_string());
    }
    trimmed.starts_with('/').then(|| trimmed.to_string())
}

/// The roots the current configuration asks for.
pub(crate) fn current() -> Vec<String> {
    let external = {
        let config = crate::config::CONFIG.read().unwrap();
        // The switch is nested under the master switch on purpose: with the Finder menu off there
        // is nothing to show on a volume, so covering one would change its icon for no benefit.
        config.finder_menu.enabled && config.finder_menu.external_volumes
    };
    monitored_roots(external, &mounted_roots())
}

/// Every mounted volume visible to the user.
///
/// File Manager reports volume URLs, not their contents, so this needs no file access and works
/// in the unsandboxed app; hidden volumes are skipped by the enumeration option itself.
pub(crate) fn mounted_roots() -> Vec<PathBuf> {
    unsafe {
        let manager: *mut AnyObject = msg_send![class!(NSFileManager), defaultManager];
        if manager.is_null() {
            return Vec::new();
        }
        let urls: *mut AnyObject = msg_send![
            manager,
            mountedVolumeURLsIncludingResourceValuesForKeys: std::ptr::null::<AnyObject>(),
            options: SKIP_HIDDEN_VOLUMES
        ];
        if urls.is_null() {
            return Vec::new();
        }
        let count: usize = msg_send![urls, count];
        let mut roots = Vec::with_capacity(count);
        for index in 0..count {
            let url: *mut AnyObject = msg_send![urls, objectAtIndex: index];
            if url.is_null() {
                continue;
            }
            let path: *mut AnyObject = msg_send![url, path];
            let text = nsstring_to_rust(path);
            if !text.is_empty() {
                roots.push(PathBuf::from(text));
            }
        }
        roots
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn volumes(paths: &[&str]) -> Vec<PathBuf> {
        paths.iter().map(PathBuf::from).collect()
    }

    #[test]
    fn the_boot_volume_is_always_declared() {
        assert_eq!(
            monitored_roots(false, &volumes(&["/Volumes/vm"])),
            vec!["/"]
        );
        assert_eq!(monitored_roots(true, &[]), vec!["/"]);
    }

    #[test]
    fn switching_coverage_on_adds_every_mounted_volume() {
        let roots = monitored_roots(
            true,
            &volumes(&["/", "/Volumes/vm", "/Volumes/TimeMachine"]),
        );
        assert_eq!(
            roots,
            vec!["/", "/Volumes/TimeMachine", "/Volumes/vm"],
            "the boot volume is not repeated and the tail is sorted"
        );
    }

    #[test]
    fn duplicates_and_trailing_slashes_collapse() {
        let roots = monitored_roots(
            true,
            &volumes(&["/Volumes/vm/", "/Volumes/vm", "/Volumes/vm"]),
        );
        assert_eq!(roots, vec!["/", "/Volumes/vm"]);
    }

    #[test]
    fn a_relative_or_empty_path_is_not_declared() {
        assert_eq!(
            monitored_roots(true, &volumes(&["/Volumes/vm/", "/", ""])),
            vec!["/", "/Volumes/vm"]
        );
    }
}
