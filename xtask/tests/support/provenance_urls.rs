// SPDX-License-Identifier: MPL-2.0

/// `provenance` with every http(s) URL in the Source column of a table row removed. A row cites
/// a third-party page by its real address, and an address can carry the old draft name; the name
/// stays banned everywhere else, including the prose of the same cell and the other columns.
pub(crate) fn without_cited_urls(provenance: &str) -> String {
    let mut out = String::with_capacity(provenance.len());
    for line in provenance.split_inclusive('\n') {
        if !line.trim_start().starts_with('|') {
            out.push_str(line);
            continue;
        }
        // Cell boundaries are the pipes that are not escaped as `\|`.
        let bytes = line.as_bytes();
        let pipes: Vec<usize> = (0..bytes.len())
            .filter(|&i| bytes[i] == b'|' && (i == 0 || bytes[i - 1] != b'\\'))
            .collect();
        // Columns: Area | What | Source | Notes; the Source cell lies between the third and
        // fourth pipe.
        let (Some(&start), Some(&end)) = (pipes.get(2), pipes.get(3)) else {
            out.push_str(line);
            continue;
        };
        out.push_str(&line[..start]);
        let mut cell = &line[start..end];
        while let Some(at) = ["https://", "http://"].iter().filter_map(|s| cell.find(s)).min() {
            out.push_str(&cell[..at]);
            let rest = &cell[at..];
            let len = rest.find(char::is_whitespace).unwrap_or(rest.len());
            let url = rest[..len].trim_end_matches([')', ']', '>', ',', '.', ';']);
            cell = &rest[url.len()..];
        }
        out.push_str(cell);
        out.push_str(&line[end..]);
    }
    out
}
