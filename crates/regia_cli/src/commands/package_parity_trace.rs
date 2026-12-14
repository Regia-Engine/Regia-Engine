// SPDX-License-Identifier: MPL-2.0
//! LD_PRELOAD-free process file-read audit (ADR-11298).
use serde_json::{Value, json};
use std::{collections::BTreeSet, fs, path::Path};

// Splits strace's task prefix from a trace line and returns `(pid, body)`. `-f -o FILE` prints
// `PID ` (left-aligned, space padded), `-f` to stderr prints `[pid PID] ` once more than one task
// exists, and a single task prints no prefix (pid ""). The pid pairs an `<unfinished ...>` line
// with its `<... resumed>` line, so both prefix forms must yield the same key.
fn task(line: &str) -> (&str, &str) {
    let line = line.trim_start();
    if let Some((pid, body)) = line.strip_prefix("[pid").and_then(|rest| rest.split_once(']')) {
        let pid = pid.trim();
        if !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()) {
            return (pid, body.trim_start());
        }
    }
    let digits = line.bytes().take_while(u8::is_ascii_digit).count();
    if digits > 0 && line[digits..].starts_with(char::is_whitespace) {
        return (&line[..digits], line[digits..].trim_start());
    }
    ("", line)
}

// strace -y annotates successful open return descriptors with the resolved path.
// Failed opens and write-only calls do not count. Incomplete successful rows fail closed.
fn reads(text: &str) -> Result<BTreeSet<String>, &'static str> {
    let mut paths = BTreeSet::new();
    let mut unfinished = std::collections::BTreeMap::new();
    for raw in text.lines() {
        let (pid, raw) = task(raw);
        let mut line = raw.to_owned();
        if let Some(prefix) = raw.strip_suffix("<unfinished ...>") {
            if (prefix.contains("open(") || prefix.contains("openat(") || prefix.contains("openat2("))
                && unfinished.insert(pid.to_owned(), prefix.to_owned()).is_some()
            {
                return Err("parity_system_trace_incomplete");
            }
            continue;
        }
        if let Some((_, suffix)) = raw.split_once("resumed>") {
            if let Some(prefix) = unfinished.remove(pid) {
                line = prefix + suffix;
            } else if raw.contains("open") {
                return Err("parity_system_trace_incomplete");
            }
        }
        if !(line.contains("open(") || line.contains("openat(") || line.contains("openat2(")) {
            continue;
        }
        if line.contains("O_WRONLY") || line.contains("O_PATH") || line.contains("O_DIRECTORY") {
            continue;
        }
        let Some((_, result)) = line.rsplit_once("= ") else {
            return Err("parity_system_trace_incomplete");
        };
        if result.starts_with('-') {
            continue;
        }
        let Some((fd, path)) = result.split_once('<') else {
            return Err("parity_system_trace_incomplete");
        };
        if fd.trim().parse::<u32>().is_err() {
            return Err("parity_system_trace_incomplete");
        }
        let path = path.strip_suffix('>').ok_or("parity_system_trace_incomplete")?;
        if !path.starts_with('/') || path.contains("...") || path.contains('\\') {
            return Err("parity_system_trace_incomplete");
        }
        paths.insert(path.to_owned());
    }
    if !unfinished.is_empty() {
        return Err("parity_system_trace_incomplete");
    }
    Ok(paths)
}

pub(super) fn audit(system: &Path, asset: &Path, root: &Path) -> anyhow::Result<Value> {
    let text = fs::read_to_string(system)?;
    if text.trim().is_empty() {
        anyhow::bail!("parity_system_trace_incomplete: empty syscall trace");
    }
    let paths = reads(&text).map_err(anyhow::Error::msg)?;
    if paths.is_empty() {
        anyhow::bail!("parity_system_trace_incomplete: no resolved read opens");
    }
    let asset_text = match fs::read_to_string(asset) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error.into()),
    };
    let asset_paths: BTreeSet<String> = asset_text
        .lines()
        .filter_map(|l| l.strip_prefix("ok open "))
        .map(|p| serde_json::from_str(p).unwrap_or_else(|_| p.to_owned()))
        .collect();
    let bypass: Vec<_> = paths
        .iter()
        .filter(|p| Path::new(p).starts_with(root) && !asset_paths.contains(*p))
        .map(|p| {
            Path::new(p)
                .strip_prefix(root)
                .unwrap_or(Path::new(p))
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    let trace = paths
        .iter()
        .map(|p| format!("ok open {}\n", serde_json::to_string(p).unwrap_or_default()))
        .collect::<String>();
    fs::write(system.with_extension("normalized.trace"), trace)?;
    Ok(
        json!({"coverage":"process_open_syscalls","bypass_reads_checked":true,"opened":paths.len(),"outside_asset_server":bypass}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn resolved_descriptors_cover_direct_io_and_relative_dirfd_without_preload() {
        let result = reads("12 openat(4</project>, \"assets/x\", O_RDONLY) = 8</project/assets/x>\n12 openat(AT_FDCWD, \"x\", O_RDONLY) = -1 ENOENT\n12 openat(AT_FDCWD, \"out\", O_WRONLY) = 9</project/out>\n").expect("parse");
        assert_eq!(result, BTreeSet::from(["/project/assets/x".into()]));
        assert_eq!(
            reads("openat(AT_FDCWD, \"x\", O_RDONLY) = 3").expect_err("no annotation"),
            "parity_system_trace_incomplete"
        );
    }
}

// Lines copied from `strace -f -qq -y -e trace=open,openat,openat2 -o FILE` (strace 6.15, Linux
// x86_64) around a shell that starts concurrent readers: two opens split across other tasks'
// syscalls, one write-only and one read. The trace ended past this excerpt, so the last resume line
// is written in the same form as the captured ones.
#[cfg(test)]
mod real_trace_tests {
    use super::*;
    const DASH_O_FOLLOW_FORKS: &str = "3600349 openat(AT_FDCWD</home/deck/regia-test/stfmt.FsqO>, \"/usr/lib/libc.so.6\", O_RDONLY|O_CLOEXEC) = 4</usr/lib/libc.so.6>
3600351 openat(AT_FDCWD</home/deck/regia-test/stfmt.FsqO>, \"/dev/null\", O_WRONLY|O_CREAT|O_TRUNC, 0666 <unfinished ...>
3600350 openat(AT_FDCWD</home/deck/regia-test/stfmt.FsqO>, \"/etc/ld.so.cache\", O_RDONLY|O_CLOEXEC <unfinished ...>
3600351 <... openat resumed>)           = 4</dev/null>
3600350 <... openat resumed>)           = 4</etc/ld.so.cache>
";

    #[test]
    fn split_opens_in_a_dash_o_follow_forks_trace_keep_the_resolved_read() {
        let paths = reads(DASH_O_FOLLOW_FORKS).expect("real -o -f trace");
        assert_eq!(
            paths,
            BTreeSet::from(["/etc/ld.so.cache".into(), "/usr/lib/libc.so.6".into()])
        );
    }

    #[test]
    fn stderr_pid_brackets_key_each_task_separately() {
        let trace = "[pid  77] openat(AT_FDCWD</w>, \"/w/a\", O_RDONLY <unfinished ...>
[pid  78] openat(AT_FDCWD</w>, \"/w/b\", O_RDONLY <unfinished ...>
[pid  78] <... openat resumed>) = 3</w/b>
[pid  77] <... openat resumed>) = 4</w/a>
";
        assert_eq!(
            reads(trace).expect("[pid N] form"),
            BTreeSet::from(["/w/a".into(), "/w/b".into()])
        );
    }

    #[test]
    fn a_single_task_trace_without_a_pid_prefix_pairs_its_resume() {
        let trace = "openat(AT_FDCWD</w>, \"/w/a\", O_RDONLY <unfinished ...>
<... openat resumed>) = 4</w/a>
";
        assert_eq!(reads(trace).expect("no prefix"), BTreeSet::from(["/w/a".into()]));
    }

    #[test]
    fn task_prefix_forms_share_one_key() {
        assert_eq!(task("123   openat(x"), ("123", "openat(x"));
        assert_eq!(task("[pid   123] openat(x"), ("123", "openat(x"));
        assert_eq!(task("openat(x"), ("", "openat(x"));
        assert_eq!(
            task("<... openat resumed>) = 3</a>"),
            ("", "<... openat resumed>) = 3</a>")
        );
    }
}

#[cfg(test)]
mod resumed_tests {
    use super::*;
    #[test]
    fn resumed_write_only_is_not_misclassified_as_read() {
        let paths = reads("12 openat(AT_FDCWD, \"out\", O_WRONLY <unfinished ...>\n13 openat(AT_FDCWD, \"in\", O_RDONLY) = 4</root/in>\n12 <... openat resumed>) = 5</root/out>\n").expect("resume");
        assert_eq!(paths, BTreeSet::from(["/root/in".into()]));
        assert!(reads("12 openat(AT_FDCWD, \"in\", O_RDONLY <unfinished ...>\n").is_err());
    }
}

// The fixture builds strace `-y` annotations from a temp directory. strace only annotates absolute
// POSIX paths, and `reads` refuses anything else, so the fixture is valid only where the temp
// directory is a POSIX path. `--system-trace` itself is Linux only.
#[cfg(all(test, unix))]
mod audit_tests {
    use super::*;
    #[test]
    fn process_opens_identify_asset_bypasses_and_feed_the_missing_file_gate() {
        let dir = regia_test_utils::unique_temp_dir("parity-system-audit");
        let dev = dir.join("dev");
        let pkg = dir.join("pkg");
        fs::create_dir(&dev).expect("dev");
        fs::create_dir(&pkg).expect("pkg");
        fs::write(dev.join("direct.bin"), b"source").expect("source");
        let system = dir.join("system.trace");
        let assets = dir.join("assets.trace");
        fs::write(
            &system,
            format!(
                "12 openat(AT_FDCWD, \"direct.bin\", O_RDONLY) = 3<{}>\n",
                dev.join("direct.bin").display()
            ),
        )
        .expect("trace");
        fs::write(&assets, b"").expect("asset trace");
        let report = audit(&system, &assets, &dev).expect("audit");
        assert_eq!(report["outside_asset_server"], json!(["direct.bin"]));
        let package_trace = dir.join("pkg.trace");
        fs::write(&package_trace, b"").expect("package trace");
        let missing = regia_asset::package_parity::diff_paths(
            &system.with_extension("normalized.trace"),
            &dev,
            &package_trace,
            &pkg,
        )
        .expect("diff");
        assert_eq!(missing.exit_code, 1);
        assert_eq!(missing.missing, vec!["direct.bin"]);
        fs::write(&system, "+++ exited with 0 +++\n").expect("empty opens");
        assert!(audit(&system, &assets, &dev).is_err());
        fs::remove_dir_all(dir).expect("cleanup");
    }
}
