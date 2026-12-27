//! Whether a system finishes only after a restart (#14).
//!
//! `switch-to-configuration` can activate almost everything in place, but
//! not the kernel: the running one keeps running, and it cannot load modules
//! built for another. A NixOS toplevel names the three things only a boot
//! switches as links of its own -- `kernel`, `initrd` and `kernel-modules`
//! -- so comparing those with `/run/booted-system`'s says whether a system
//! is what the machine booted, as far as a restart is concerned. A few
//! readlinks: nothing is evaluated or built.

use std::path::{Path, PathBuf};

/// The links of a toplevel that only a boot puts into effect.
const BOOT_LINKS: [&str; 3] = ["kernel", "initrd", "kernel-modules"];

/// Where each of [`BOOT_LINKS`] resolves to, or `None` for one that is
/// missing (or the system itself is). Resolved through every link, so the
/// `/run/booted-system` and profile symlinks in front make no difference.
fn boot_links(system: &Path) -> [Option<PathBuf>; 3] {
    BOOT_LINKS.map(|link| std::fs::canonicalize(system.join(link)).ok())
}

/// True when booting `system` would run a different kernel, initrd or set of
/// kernel modules than `booted` did.
///
/// Unknown is not a restart: when either side has no `kernel` to compare --
/// no `/run/booted-system` (a container, the build sandbox), or a path that
/// is not a bootable system -- this says false, since a claim the daemon
/// cannot back up would only be noise.
pub fn needs_restart(booted: &Path, system: &Path) -> bool {
    let booted = boot_links(booted);
    let system = boot_links(system);
    if booted[0].is_none() || system[0].is_none() {
        return false;
    }
    booted != system
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    /// A store with two kernels, initrds and module trees, and a toplevel
    /// built from whichever of each a test names.
    struct Store(PathBuf);

    impl Store {
        fn new(name: &str) -> Self {
            let root = crate::test_support::scratch_dir(&format!("boot-{name}"));
            let _ = std::fs::remove_dir_all(&root);
            for item in [
                "linux-6.12.4",
                "linux-6.12.9",
                "initrd-a",
                "initrd-b",
                "modules-6.12.4",
                "modules-6.12.9",
            ] {
                std::fs::create_dir_all(root.join("store").join(item)).unwrap();
            }
            Self(root)
        }

        /// A toplevel at `store/<name>` linking the three named items.
        fn system(&self, name: &str, kernel: &str, initrd: &str, modules: &str) -> PathBuf {
            let store = self.0.join("store");
            let top = store.join(name);
            std::fs::create_dir_all(&top).unwrap();
            for (link, target) in [
                ("kernel", kernel),
                ("initrd", initrd),
                ("kernel-modules", modules),
            ] {
                symlink(store.join(target), top.join(link)).unwrap();
            }
            top
        }

        /// A symlink to `target`, the way `/run/booted-system` and the
        /// system profile are.
        fn link(&self, name: &str, target: &Path) -> PathBuf {
            let path = self.0.join(name);
            symlink(target, &path).unwrap();
            path
        }
    }

    #[test]
    fn the_same_kernel_needs_no_restart() {
        let s = Store::new("same");
        let old = s.system("system-old", "linux-6.12.4", "initrd-a", "modules-6.12.4");
        // A different toplevel -- firefox moved -- on the same boot links.
        let new = s.system("system-new", "linux-6.12.4", "initrd-a", "modules-6.12.4");
        let booted = s.link("booted-system", &old);
        assert!(!needs_restart(&booted, &new));
        assert!(!needs_restart(&booted, &old));
    }

    #[test]
    fn a_changed_kernel_needs_a_restart() {
        let s = Store::new("kernel");
        let old = s.system("system-old", "linux-6.12.4", "initrd-a", "modules-6.12.4");
        let new = s.system("system-new", "linux-6.12.9", "initrd-b", "modules-6.12.9");
        let booted = s.link("booted-system", &old);
        assert!(needs_restart(&booted, &new));
        // Through a profile-style link on the other side too.
        let profile = s.link("system-profile", &new);
        assert!(needs_restart(&booted, &profile));
    }

    /// Each of the three is enough on its own: a new initrd alone (a changed
    /// `boot.initrd` module list) or new modules alone (an out-of-tree
    /// module rebuilt against the same kernel).
    #[test]
    fn any_one_of_the_three_links_is_enough() {
        let s = Store::new("each");
        let old = s.system("system-old", "linux-6.12.4", "initrd-a", "modules-6.12.4");
        let booted = s.link("booted-system", &old);
        let initrd = s.system("initrd-only", "linux-6.12.4", "initrd-b", "modules-6.12.4");
        let modules = s.system("modules-only", "linux-6.12.4", "initrd-a", "modules-6.12.9");
        assert!(needs_restart(&booted, &initrd));
        assert!(needs_restart(&booted, &modules));
    }

    #[test]
    fn nothing_to_compare_is_not_a_restart() {
        let s = Store::new("unknown");
        let new = s.system("system-new", "linux-6.12.9", "initrd-b", "modules-6.12.9");
        // No booted system at all (a container, the build sandbox).
        assert!(!needs_restart(&s.0.join("no-such-booted-system"), &new));
        // A "system" with no kernel link: not something that boots.
        let bare = s.0.join("store/not-a-system");
        std::fs::create_dir_all(&bare).unwrap();
        let booted = s.link("booted-system", &new);
        assert!(!needs_restart(&booted, &bare));
    }
}
