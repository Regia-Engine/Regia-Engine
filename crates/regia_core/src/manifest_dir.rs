// SPDX-License-Identifier: MPL-2.0
//! Sample directories and plain-cargo path remaps, resolved when the program runs (ADR-10606).
//!
//! `env!("CARGO_MANIFEST_DIR")` is expanded by rustc before `--remap-path-prefix` runs, so a
//! sample that bakes it ships the build machine's directory. [`sample_manifest_dir`] reads the
//! variable cargo sets for `cargo run` and `cargo test`, and otherwise walks up from the
//! executable. A packaged game finds neither and returns `None`.

use std::path::{Path, PathBuf};

/// How many parents above the executable to search for `samples/<name>/Cargo.toml`.
const EXE_WALK_ANCESTORS: usize = 8;

/// Crate directory of a workspace sample, resolved when the program runs.
///
/// `cargo run` and `cargo test` set `CARGO_MANIFEST_DIR`. A bare binary finds
/// `samples/<sample>/Cargo.toml` by walking up from the executable (host layout
/// `target/<profile>/<bin>` and cross layout `target/<triple>/<profile>/<bin>`).
/// A packaged game returns `None`.
///
/// `sample` is a single path component (the sample directory name). A name that
/// contains a separator is refused.
#[must_use]
pub fn sample_manifest_dir(sample: &str) -> Option<PathBuf> {
    let manifest = std::env::var_os("CARGO_MANIFEST_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let exe = std::env::current_exe().ok();
    sample_manifest_dir_from(sample, manifest.as_deref(), exe.as_deref(), |path| path.is_file())
}

/// `relative` joined onto [`sample_manifest_dir`]. `None` when that directory cannot be resolved.
#[must_use]
pub fn sample_manifest_path(sample: &str, relative: &str) -> Option<PathBuf> {
    Some(sample_manifest_dir(sample)?.join(relative))
}

/// [`sample_manifest_dir`] with the environment, the executable and the filesystem injected.
fn sample_manifest_dir_from(
    sample: &str,
    manifest_env: Option<&Path>,
    exe: Option<&Path>,
    mut is_file: impl FnMut(&Path) -> bool,
) -> Option<PathBuf> {
    if !sample_component_ok(sample) {
        return None;
    }
    if let Some(dir) = manifest_env {
        return Some(dir.to_path_buf());
    }
    let mut dir = exe?.parent()?;
    for _ in 0..EXE_WALK_ANCESTORS {
        let project = dir.join("samples").join(sample);
        if is_file(&project.join("Cargo.toml")) {
            return Some(project);
        }
        dir = dir.parent()?;
    }
    None
}

/// A sample directory name: one component, not `.` or `..`.
fn sample_component_ok(sample: &str) -> bool {
    !sample.is_empty() && sample != "." && sample != ".." && !sample.contains(['/', '\\', '\0'])
}

/// Apply rustc `--remap-path-prefix` rules to `path`.
///
/// Each pair is `(from, to)`. A prefix matches the original path as a byte-string prefix
/// (not a path-component boundary). The last matching pair wins. Pairs are not chained.
#[cfg(test)]
fn apply_remap_prefixes(prefixes: &[(String, String)], path: &str) -> String {
    let mut out = path.to_string();
    for (from, to) in prefixes {
        if from.is_empty() {
            continue;
        }
        if let Some(rest) = path.strip_prefix(from.as_str()) {
            out = format!("{to}{rest}");
        }
    }
    out
}

/// `true` when `body` (the inside of an attribute) marks a test-only item.
#[cfg(test)]
fn attribute_is_test_only(body: &str) -> bool {
    let compact: String = body.chars().filter(|c| !c.is_whitespace()).collect();
    let bytes = compact.as_bytes();
    let mut index = 0;
    while index + 4 <= bytes.len() {
        if &bytes[index..index + 4] == b"test" {
            let prev_ok =
                index == 0 || (!bytes[index - 1].is_ascii_alphanumeric() && bytes[index - 1] != b'_');
            let next = index + 4;
            let next_ok =
                next == bytes.len() || (!bytes[next].is_ascii_alphanumeric() && bytes[next] != b'_');
            let preceded_by_not = index >= 4 && &bytes[index - 4..index] == b"not(";
            if prev_ok && next_ok && !preceded_by_not {
                return true;
            }
        }
        index += 1;
    }
    false
}

/// Line numbers (1-based) where runtime code embeds `env!("CARGO_MANIFEST_DIR")`.
///
/// Comments, string data and `#[cfg(test)]` / `#[test]` items are ignored. `#[cfg(not(test))]`
/// is not test-only. `std::env!("CARGO_MANIFEST_DIR")` counts.
#[cfg(test)]
fn runtime_manifest_macro_lines(source: &str) -> Vec<usize> {
    let mut bytes = source.as_bytes().to_vec();
    blank_comments(&mut bytes);
    blank_test_items(&mut bytes);
    let mut lines = Vec::new();
    let mut offset = 0;
    while let Some(found) = find_subsequence(&bytes[offset..], b"CARGO_MANIFEST_DIR") {
        let at = offset + found;
        if manifest_macro_at(&bytes, at) {
            lines.push(line_number(&bytes, at));
        }
        offset = at + b"CARGO_MANIFEST_DIR".len();
    }
    lines
}

#[cfg(test)]
fn line_number(bytes: &[u8], index: usize) -> usize {
    bytes[..index].iter().filter(|byte| **byte == b'\n').count() + 1
}

#[cfg(test)]
fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|window| window == needle)
}

/// `at` points at `CARGO_MANIFEST_DIR`. The call is a manifest macro when `env!` and a
/// string opening sit immediately before it.
#[cfg(test)]
fn manifest_macro_at(bytes: &[u8], at: usize) -> bool {
    let Some(quote) = bytes[..at].iter().rposition(|byte| !byte.is_ascii_whitespace()) else {
        return false;
    };
    if bytes[quote] != b'"' {
        return false;
    }
    let Some(paren) = bytes[..quote]
        .iter()
        .rposition(|byte| !byte.is_ascii_whitespace())
    else {
        return false;
    };
    if bytes[paren] != b'(' {
        return false;
    }
    let Some(bang) = bytes[..paren]
        .iter()
        .rposition(|byte| !byte.is_ascii_whitespace())
    else {
        return false;
    };
    if bytes[bang] != b'!' {
        return false;
    }
    if bang < 3 || &bytes[bang - 3..bang] != b"env" {
        return false;
    }
    let before = bang - 3;
    if before > 0 && (bytes[before - 1].is_ascii_alphanumeric() || bytes[before - 1] == b'_') {
        return false;
    }
    true
}

#[cfg(test)]
fn blank_comments(bytes: &mut [u8]) {
    let mut index = 0;
    while index < bytes.len() {
        if starts_raw_or_cooked_string(bytes, index) {
            index = skip_string(bytes, index);
            continue;
        }
        if bytes[index] == b'/' && index + 1 < bytes.len() && bytes[index + 1] == b'/' {
            while index < bytes.len() && bytes[index] != b'\n' {
                bytes[index] = b' ';
                index += 1;
            }
            continue;
        }
        if bytes[index] == b'/' && index + 1 < bytes.len() && bytes[index + 1] == b'*' {
            bytes[index] = b' ';
            bytes[index + 1] = b' ';
            index += 2;
            while index + 1 < bytes.len() && !(bytes[index] == b'*' && bytes[index + 1] == b'/') {
                if bytes[index] != b'\n' {
                    bytes[index] = b' ';
                }
                index += 1;
            }
            if index + 1 < bytes.len() {
                bytes[index] = b' ';
                bytes[index + 1] = b' ';
                index += 2;
            }
            continue;
        }
        index += 1;
    }
}

#[cfg(test)]
fn blank_test_items(bytes: &mut [u8]) {
    let mut index = 0;
    while index < bytes.len() {
        if starts_raw_or_cooked_string(bytes, index) {
            index = skip_string(bytes, index);
            continue;
        }
        if let Some((hash_at, end)) = attribute_span(bytes, index) {
            let mut cursor = index;
            let mut test_only = false;
            let mut after_attrs = end;
            while let Some((hash_at, end)) = attribute_span(bytes, cursor) {
                let body = attribute_body(bytes, hash_at, end);
                if attribute_is_test_only(body) {
                    test_only = true;
                }
                after_attrs = end;
                let next = skip_ws(bytes, end);
                if attribute_span(bytes, next).is_none() {
                    break;
                }
                cursor = next;
            }
            if test_only {
                let item_end = skip_item(bytes, skip_ws(bytes, after_attrs));
                blank_range(bytes, hash_at.min(index), item_end);
                index = item_end;
                continue;
            }
            index = end;
            continue;
        }
        index += 1;
    }
}

/// `(index of '#', index just past ']')` when an attribute starts at or after `index`.
#[cfg(test)]
fn attribute_span(bytes: &[u8], index: usize) -> Option<(usize, usize)> {
    let start = skip_ws(bytes, index);
    if start >= bytes.len() || bytes[start] != b'#' {
        return None;
    }
    let mut cursor = skip_ws(bytes, start + 1);
    if cursor < bytes.len() && bytes[cursor] == b'!' {
        cursor = skip_ws(bytes, cursor + 1);
    }
    if cursor >= bytes.len() || bytes[cursor] != b'[' {
        return None;
    }
    let mut depth = 0i32;
    while cursor < bytes.len() {
        match bytes[cursor] {
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some((start, cursor + 1));
                }
            }
            _ => {}
        }
        cursor += 1;
    }
    None
}

#[cfg(test)]
fn attribute_body(bytes: &[u8], hash_at: usize, end: usize) -> &str {
    let mut open = hash_at + 1;
    while open < end && bytes[open] != b'[' {
        open += 1;
    }
    if open + 1 >= end {
        return "";
    }
    std::str::from_utf8(&bytes[open + 1..end - 1]).unwrap_or("")
}

#[cfg(test)]
fn skip_item(bytes: &[u8], mut index: usize) -> usize {
    let mut depth = 0i32;
    let mut seen_brace = false;
    while index < bytes.len() {
        if starts_raw_or_cooked_string(bytes, index) {
            index = skip_string(bytes, index);
            continue;
        }
        match bytes[index] {
            b'{' => {
                depth += 1;
                seen_brace = true;
            }
            b'}' => {
                depth -= 1;
                if seen_brace && depth == 0 {
                    return index + 1;
                }
            }
            b';' if depth == 0 && !seen_brace => return index + 1,
            _ => {}
        }
        index += 1;
    }
    bytes.len()
}

#[cfg(test)]
fn blank_range(bytes: &mut [u8], start: usize, end: usize) {
    let end = end.min(bytes.len());
    for byte in &mut bytes[start..end] {
        if *byte != b'\n' {
            *byte = b' ';
        }
    }
}

#[cfg(test)]
fn skip_ws(bytes: &[u8], mut index: usize) -> usize {
    while index < bytes.len() && bytes[index].is_ascii_whitespace() {
        index += 1;
    }
    index
}

/// `true` when `index` is the first byte of a cooked or raw string literal.
#[cfg(test)]
fn starts_raw_or_cooked_string(bytes: &[u8], index: usize) -> bool {
    string_span(bytes, index).is_some()
}

#[cfg(test)]
fn skip_string(bytes: &[u8], index: usize) -> usize {
    string_span(bytes, index).map(|(_, end)| end).unwrap_or(index + 1)
}

/// `(start, end)` of a string that begins at `index`, if one does.
#[cfg(test)]
fn string_span(bytes: &[u8], index: usize) -> Option<(usize, usize)> {
    if bytes.get(index) == Some(&b'"') && !byte_string_prefix(bytes, index) {
        return Some((index, end_cooked_string(bytes, index)));
    }
    let (prefix, hashes) = raw_string_prefix(bytes, index)?;
    let open = index + prefix + hashes;
    if bytes.get(open) != Some(&b'"') {
        return None;
    }
    let mut cursor = open + 1;
    let closer = vec![b'"']
        .into_iter()
        .chain(std::iter::repeat_n(b'#', hashes))
        .collect::<Vec<_>>();
    while cursor + closer.len() <= bytes.len() {
        if &bytes[cursor..cursor + closer.len()] == closer.as_slice() {
            return Some((index, cursor + closer.len()));
        }
        cursor += 1;
    }
    Some((index, bytes.len()))
}

#[cfg(test)]
fn byte_string_prefix(bytes: &[u8], index: usize) -> bool {
    index > 0 && matches!(bytes[index - 1], b'r' | b'b' | b'c')
}

#[cfg(test)]
fn end_cooked_string(bytes: &[u8], open: usize) -> usize {
    let mut cursor = open + 1;
    while cursor < bytes.len() {
        if bytes[cursor] == b'\\' {
            cursor += 2;
            continue;
        }
        if bytes[cursor] == b'"' || bytes[cursor] == b'\n' {
            return cursor + 1;
        }
        cursor += 1;
    }
    bytes.len()
}

/// `(prefix_len, hash_count)` before the opening quote of a raw string, if `index` starts one.
#[cfg(test)]
fn raw_string_prefix(bytes: &[u8], index: usize) -> Option<(usize, usize)> {
    let rest = bytes.get(index..)?;
    let mut prefix = 0;
    if rest.first() == Some(&b'b') || rest.first() == Some(&b'c') {
        prefix = 1;
    }
    if rest.get(prefix) != Some(&b'r') {
        return None;
    }
    prefix += 1;
    let mut hashes = 0;
    while rest.get(prefix + hashes) == Some(&b'#') {
        hashes += 1;
    }
    if rest.get(prefix + hashes) != Some(&b'"') {
        return None;
    }
    Some((prefix, hashes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn last_matching_prefix_wins_and_is_not_chained() {
        let short = [("/home".to_string(), "/builder".to_string())];
        let path = "/home/privateacct/.cargo/registry/src/lib.rs";
        let leaked = apply_remap_prefixes(&short, path);
        assert_eq!(leaked, "/builder/privateacct/.cargo/registry/src/lib.rs");
        assert!(leaked.contains("privateacct"));

        let with_home = [
            ("/home".to_string(), "/builder".to_string()),
            ("/home/privateacct".to_string(), "/builder".to_string()),
        ];
        assert_eq!(
            apply_remap_prefixes(&with_home, path),
            "/builder/.cargo/registry/src/lib.rs"
        );
    }

    #[test]
    fn manifest_dir_uses_the_env_cargo_sets() {
        let dir = sample_manifest_dir_from(
            "hello_window",
            Some(Path::new("/work/samples/hello_window")),
            Some(Path::new("/work/target/release/hello_window")),
            |_| false,
        );
        assert_eq!(dir.as_deref(), Some(Path::new("/work/samples/hello_window")));
    }

    #[test]
    fn bare_binary_walks_to_the_sample_manifest() {
        let exe = Path::new("/work/target/x86_64-unknown-linux-gnu/release/hello_window");
        let found = sample_manifest_dir_from("hello_window", None, Some(exe), |path| {
            path == Path::new("/work/samples/hello_window/Cargo.toml")
        });
        assert_eq!(found.as_deref(), Some(Path::new("/work/samples/hello_window")));
    }

    #[test]
    fn packaged_game_has_no_sample_directory() {
        let exe = Path::new("/opt/game/bin/hello_window");
        let found = sample_manifest_dir_from("hello_window", None, Some(exe), |_| false);
        assert!(found.is_none());
    }

    #[test]
    fn a_sample_name_with_a_separator_is_refused() {
        let found = sample_manifest_dir_from("../secrets", Some(Path::new("/work")), None, |_| true);
        assert!(found.is_none());
    }

    #[test]
    fn the_scanner_ignores_comments_and_tests_and_flags_runtime_code() {
        let source = r#"
fn runtime() {
    let _ = env!("CARGO_MANIFEST_DIR");
}
/// docs mention env!("CARGO_MANIFEST_DIR") and must not count.
fn documented() {}
#[cfg(test)]
mod tests {
    #[test]
    fn inside() {
        let _ = env!("CARGO_MANIFEST_DIR");
    }
}
#[test]
fn only_a_test() {
    let _ = std::env!("CARGO_MANIFEST_DIR");
}
#[cfg(debug_assertions)]
fn dev_binary() {
    let _ = env!("CARGO_MANIFEST_DIR");
}
#[cfg(not(test))]
fn shipped() {
    let _ = concat!(env!("CARGO_MANIFEST_DIR"), "/Regia.toml");
}
"#;
        assert_eq!(runtime_manifest_macro_lines(source), vec![3, 20, 24]);
    }

    #[test]
    fn sample_runtime_sources_do_not_embed_cargo_manifest_dir() {
        let root = workspace_root();
        let mut hits = Vec::new();
        for relative in ["samples"] {
            let samples = root.join(relative);
            let Ok(entries) = std::fs::read_dir(&samples) else {
                continue;
            };
            let mut names: Vec<_> = entries.filter_map(|entry| entry.ok()).collect();
            names.sort_by_key(|entry| entry.file_name());
            for entry in names {
                collect_runtime_hits(&entry.path().join("src"), &root, &mut hits);
                collect_runtime_hits(&entry.path().join("examples"), &root, &mut hits);
            }
        }
        assert!(
            hits.is_empty(),
            "sample runtime code embeds env!(CARGO_MANIFEST_DIR):\n{}",
            hits.join("\n")
        );
    }

    #[test]
    fn plain_cargo_build_strips_the_account_name() {
        let home = "/home/privateacct";
        let path = "/home/privateacct/.cargo/registry/src/lib.rs";
        let prefixes = effective_plain_build_prefixes(home);
        let mapped = apply_remap_prefixes(&prefixes, path);
        assert!(
            !mapped.contains("privateacct"),
            "account name survived plain cargo remap: {mapped}"
        );
        assert_eq!(mapped, "/builder/.cargo/registry/src/lib.rs", "{mapped}");
    }

    #[test]
    fn package_remaps_stay_last_when_the_home_prefix_is_already_present() {
        let home = "/home/privateacct";
        let wrapper = workspace_root().join(".cargo/remap-rustc");
        let args = [
            "--remap-path-prefix=/home=/builder",
            "--remap-path-prefix=/home/privateacct=/builder",
            "--remap-path-prefix=/home/privateacct/.cargo=/cargo",
            "--remap-path-prefix=/work/regia=/regia",
            "--remap-path-prefix=/work/regia/target=/target",
            "src/lib.rs",
        ];
        let finished = wrapper_argv(&wrapper, home, &args);
        let home_flags = finished
            .iter()
            .filter(|arg| arg.as_str() == "--remap-path-prefix=/home/privateacct=/builder")
            .count();
        assert_eq!(
            home_flags, 1,
            "wrapper appended a second home prefix: {finished:?}"
        );
        let home_at = finished
            .iter()
            .position(|arg| arg.as_str() == "--remap-path-prefix=/home/privateacct=/builder");
        let target_at = finished
            .iter()
            .position(|arg| arg.as_str() == "--remap-path-prefix=/work/regia/target=/target");
        assert!(
            home_at.is_some_and(|home| target_at.is_some_and(|target| home < target)),
            "a later package prefix was no longer after the home prefix: {finished:?}"
        );
    }

    /// dash drops inherited variables whose names are not shell identifiers, and integration tests
    /// read `CARGO_BIN_EXE_<name>` with the hyphens of the binary's name.
    #[cfg(unix)]
    #[test]
    fn the_wrapper_passes_binary_paths_with_a_hyphen_on() {
        let output = std::process::Command::new(workspace_root().join(".cargo/remap-rustc"))
            .env("HOME", "/")
            .env_remove("USERPROFILE")
            .env_remove("REGIA_REMAP_RUSTC_DRY_RUN")
            .env("CARGO_BIN_EXE_some-tool", "/target dir/some-tool")
            .arg("env")
            .output();
        let Ok(output) = output else {
            panic!("the compiler wrapper starts: {output:?}");
        };
        let printed = String::from_utf8_lossy(&output.stdout);
        assert!(
            printed
                .lines()
                .any(|line| line == "CARGO_BIN_EXE_some-tool=/target dir/some-tool"),
            "the wrapper lost the variable (status {}):\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn workspace_root() -> PathBuf {
        let Ok(manifest) = std::env::var("CARGO_MANIFEST_DIR") else {
            panic!("cargo sets CARGO_MANIFEST_DIR for tests");
        };
        PathBuf::from(manifest).join("../..")
    }

    fn collect_runtime_hits(dir: &Path, root: &Path, hits: &mut Vec<String>) {
        if !dir.is_dir() {
            return;
        }
        let mut stack = vec![dir.to_path_buf()];
        while let Some(current) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&current) else {
                continue;
            };
            let mut names: Vec<_> = entries.filter_map(|entry| entry.ok()).collect();
            names.sort_by_key(|entry| entry.file_name());
            for entry in names {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                if path.extension().and_then(|ext| ext.to_str()) != Some("rs") {
                    continue;
                }
                let Ok(text) = std::fs::read_to_string(&path) else {
                    continue;
                };
                let relative = path.strip_prefix(root).unwrap_or(&path);
                for line in runtime_manifest_macro_lines(&text) {
                    hits.push(format!("{}:{line}", relative.display()));
                }
            }
        }
    }

    /// Prefixes a plain `cargo build` actually passes: the Linux target rustflags, then whatever
    /// `.cargo/remap-rustc` appends for `home`. A missing wrapper leaves the config prefixes, which
    /// keep the account name.
    fn effective_plain_build_prefixes(home: &str) -> Vec<(String, String)> {
        let root = workspace_root();
        let Ok(config) = std::fs::read_to_string(root.join(".cargo/config.toml")) else {
            panic!("workspace cargo config");
        };
        let config_flags = linux_remap_flags(&config);
        let wrapper = root.join(".cargo/remap-rustc");
        let mut args: Vec<String> = config_flags
            .iter()
            .map(|(from, to)| format!("--remap-path-prefix={from}={to}"))
            .collect();
        args.push("src/lib.rs".to_string());
        let finished = wrapper_argv(
            &wrapper,
            home,
            &args.iter().map(String::as_str).collect::<Vec<_>>(),
        );
        if finished.is_empty() {
            return config_flags;
        }
        finished.iter().filter_map(|arg| parse_remap_flag(arg)).collect()
    }

    fn wrapper_argv(wrapper: &Path, home: &str, args: &[&str]) -> Vec<String> {
        let output = std::process::Command::new(wrapper)
            .env("REGIA_REMAP_RUSTC_DRY_RUN", "1")
            .env("HOME", home)
            .env_remove("USERPROFILE")
            .arg("rustc")
            .args(args)
            .output();
        let Ok(output) = output else {
            return Vec::new();
        };
        if !output.status.success() {
            return Vec::new();
        }
        output
            .stdout
            .split(|byte| *byte == 0)
            .filter(|chunk| !chunk.is_empty())
            .map(|chunk| String::from_utf8_lossy(chunk).into_owned())
            .skip(1)
            .collect()
    }

    fn linux_remap_flags(config: &str) -> Vec<(String, String)> {
        let Some(start) = config.find("[target.x86_64-unknown-linux-gnu]") else {
            return Vec::new();
        };
        let rest = &config[start..];
        let end = rest[1..].find("\n[").map(|index| index + 1).unwrap_or(rest.len());
        let section = &rest[..end];
        section
            .lines()
            .filter_map(|line| parse_remap_flag(line.trim().trim_matches(',').trim_matches('"')))
            .collect()
    }

    fn parse_remap_flag(text: &str) -> Option<(String, String)> {
        let rest = text
            .trim()
            .trim_matches('"')
            .strip_prefix("--remap-path-prefix=")?;
        let (from, to) = rest.split_once('=')?;
        if from.is_empty() {
            return None;
        }
        Some((from.to_string(), to.to_string()))
    }
}
