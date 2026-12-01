//! The programs the guest's system image must hold for the agent. The image build runs
//! `contena-agent check` against them, so a package that stops shipping one fails the build
//! instead of a guest that can't start.

use std::path::Path;

/// Every program the agent starts by name, and the ones Docker needs beside it.
pub const NEEDED: &[&str] = &[
    // The guest's init: the data disk.
    "mkfs.ext4",
    "resize2fs",
    // The network.
    "ip",
    "udhcpc",
    "iptables",
    // Docker and what it runs.
    "sh",
    "dockerd",
    "containerd",
    "containerd-shim-runc-v2",
    "runc",
    "docker-init",
    "docker-proxy",
    // Kubernetes, fetched on demand.
    "curl",
    "sha256sum",
];

/// The programs of `needed` that no folder of `path` (colon-separated, as `PATH`) holds, by
/// what `exists` says of each candidate file.
#[must_use]
pub fn missing<'a>(needed: &[&'a str], path: &str, exists: impl Fn(&Path) -> bool) -> Vec<&'a str> {
    needed
        .iter()
        .copied()
        .filter(|program| !path.split(':').any(|folder| exists(&Path::new(folder).join(program))))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_a_program_in_any_folder_of_the_path() {
        let exists = |file: &Path| file == Path::new("/usr/sbin/resize2fs");
        assert!(missing(&["resize2fs"], "/usr/local/bin:/usr/sbin", exists).is_empty());
    }

    #[test]
    fn names_each_program_no_folder_holds() {
        let exists = |file: &Path| file == Path::new("/sbin/mkfs.ext4");
        let found = missing(&["mkfs.ext4", "resize2fs", "dockerd"], "/sbin:/usr/sbin", exists);
        assert_eq!(found, ["resize2fs", "dockerd"]);
    }

    #[test]
    fn the_data_disk_tools_are_needed() {
        assert!(NEEDED.contains(&"mkfs.ext4") && NEEDED.contains(&"resize2fs"));
    }
}
