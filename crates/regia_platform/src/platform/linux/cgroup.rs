// SPDX-License-Identifier: MPL-2.0
//! The finite memory ceilings between this process and its cgroup v2 mount root.

use std::path::{Component, Path, PathBuf};

pub(crate) fn process_memory_limit_bytes() -> Option<u64> {
    let membership = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    let mounts = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
    memory_limit(&membership, &mounts, |path| std::fs::read_to_string(path).ok())
}

fn mount_path(field: &str) -> PathBuf {
    // mountinfo escapes space, tab, newline and backslash. Decode the backslash last.
    PathBuf::from(
        field
            .replace("\\040", " ")
            .replace("\\011", "\t")
            .replace("\\012", "\n")
            .replace("\\134", "\\"),
    )
}

fn memory_limit(membership: &str, mounts: &str, read: impl Fn(&Path) -> Option<String>) -> Option<u64> {
    let path = Path::new(membership.lines().find_map(|line| line.strip_prefix("0::"))?);
    if !path.is_absolute() || path.components().any(|part| part == Component::ParentDir) {
        return None;
    }
    mounts
        .lines()
        .filter_map(|line| {
            let (mount, fs) = line.split_once(" - ")?;
            if fs.split_ascii_whitespace().next()? != "cgroup2" {
                return None;
            }
            let mut fields = mount.split_ascii_whitespace().skip(3);
            let root = mount_path(fields.next()?);
            let mount = mount_path(fields.next()?);
            let relative = if let Ok(relative) = path.strip_prefix(&root) {
                relative
            } else {
                // A bind mount inherited across a cgroup namespace boundary can name the host's
                // root in mountinfo while /proc/self/cgroup names a path relative to that root.
                // Verify membership before using a mount of a potentially unrelated subtree.
                let relative = path.strip_prefix("/").ok()?;
                let processes = read(&mount.join(relative).join("cgroup.procs"))?;
                if !processes
                    .lines()
                    .any(|pid| pid.parse::<u32>() == Ok(std::process::id()))
                {
                    return None;
                }
                relative
            };
            relative
                .ancestors()
                .filter_map(|ancestor| {
                    read(&mount.join(ancestor).join("memory.max"))?
                        .trim()
                        .parse::<u64>()
                        .ok()
                })
                .min()
        })
        .min()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cgroup_limit_includes_ancestors_and_decodes_the_mount_point() {
        let mounts =
            "12 1 0:9 / /old rw - cgroup memory rw\n13 1 0:8 /slice /mount\\040point rw - cgroup2 cgroup rw";
        let limit = |membership| {
            memory_limit(membership, mounts, |p| {
                Some(
                    match p.to_str()? {
                        "/mount point/job/worker/memory.max" => "max",
                        "/mount point/job/memory.max" => "2621440000\n",
                        "/mount point/memory.max" => "8589934592",
                        _ => return None,
                    }
                    .into(),
                )
            })
        };
        assert_eq!(
            limit("5:memory:/unrelated\n0::/slice/job/worker"),
            Some(2500 << 20)
        );
        assert_eq!(limit("0::/slice"), Some(8 << 30));
        assert_eq!(limit("0::/other"), None);
        assert_eq!(limit("0::/slice/../outside"), None);
        assert_eq!(limit("5:memory:/slice/job"), None);
    }

    #[test]
    fn a_namespaced_mount_with_a_host_root_requires_membership() {
        let mounts = "2 1 0:8 /host/container /cg rw - cgroup2 cgroup rw";
        let sample = |pid: u32| {
            memory_limit("0::/worker", mounts, |path| match path.to_str()? {
                "/cg/worker/cgroup.procs" => Some(format!("{pid}\n")),
                "/cg/worker/memory.max" => Some("max".into()),
                "/cg/memory.max" => Some("104857600".into()),
                _ => None,
            })
        };
        assert_eq!(sample(std::process::id()), Some(100 << 20));
        assert_eq!(sample(0), None);
    }
}
