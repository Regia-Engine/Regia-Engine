// SPDX-License-Identifier: MPL-2.0
//! The known name nearest to a mistyped one.

/// Longest method name echoed back in an error; longer names are cut (a request may be 32 MiB).
#[doc(hidden)]
pub const MAX_ECHOED_METHOD_BYTES: usize = 128;

/// The known name (a method, or a parameter of one) nearest to `method` by edit distance, when it is
/// close enough to be a typo: at most a third of the name's length, and at most 4 edits. Names longer than
/// `MAX_ECHOED_METHOD_BYTES` are never compared (no quadratic work on a hostile name).
#[doc(hidden)]
pub fn closest_method(method: &str, names: &[&'static str]) -> Option<&'static str> {
    if method.is_empty() || method.len() > MAX_ECHOED_METHOD_BYTES {
        return None;
    }
    let budget = (method.chars().count() / 3).clamp(1, 4);
    names
        .iter()
        .map(|name| (edit_distance(method, name), *name))
        .filter(|(distance, _)| *distance <= budget)
        .min_by_key(|(distance, name)| (*distance, *name))
        .map(|(_, name)| name)
}

/// Edit distance over characters where a swap of two neighbors is one edit, like an insertion, a
/// deletion or a replacement (Damerau 1964; the Wagner–Fischer table with two rows kept).
#[doc(hidden)]
pub fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut before: Vec<usize> = Vec::new();
    let mut above: Vec<usize> = (0..=b.len()).collect();
    for i in 1..=a.len() {
        let mut row = vec![i; b.len() + 1];
        for j in 1..=b.len() {
            let replaced = above[j - 1] + usize::from(a[i - 1] != b[j - 1]);
            row[j] = replaced.min(above[j] + 1).min(row[j - 1] + 1);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                row[j] = row[j].min(before[j - 2] + 1);
            }
        }
        before = std::mem::replace(&mut above, row);
    }
    above[b.len()]
}
