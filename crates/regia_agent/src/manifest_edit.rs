// SPDX-License-Identifier: MPL-2.0
//! In-place edits of a project manifest: one key changes, every other byte (comments, key order,
//! line endings) is kept.

/// Splits a TOML table header into its dotted keys (quotes kept off; dots inside quotes kept).
#[must_use]
pub fn header_keys(header: &str) -> Vec<String> {
    let mut keys = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for c in header.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => current.push(c),
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c == '.' => keys.push(std::mem::take(&mut current).trim().to_string()),
            None => current.push(c),
        }
    }
    keys.push(current.trim().to_string());
    keys
}

/// `text` (a TOML document) with `key = value` (`value` in TOML form) in `table`: an existing
/// key's value is replaced, a missing key is added after the last key of the table with header
/// `[table]`, and every other byte is kept. `None` when the key is missing and the text has no such
/// header.
#[must_use]
pub fn set_table_key(text: &str, table: &str, key: &str, value: &str) -> Option<String> {
    // Parser spans locate real keys and complete multiline values, including quoted text
    // that resembles another table or an engine assignment. Never scan inside user strings.
    let document = toml::de::DeTable::parse(text).ok()?;
    let (table_key, table_value) = document
        .get_ref()
        .iter()
        .find(|(name, _)| name.get_ref() == table)?;
    let entries = table_value.get_ref().as_table()?;
    for (entry, current) in entries {
        let key_start = entry.span().start;
        let line_start = text[..key_start].rfind('\n').map_or(0, |i| i + 1);
        // `[table.key]` is a child table, not a value.
        if entry.get_ref() == key && !text[line_start..key_start].trim_start().starts_with('[') {
            let mut out = text.to_string();
            out.replace_range(current.span(), value);
            return Some(out);
        }
    }
    let key_start = table_key.span().start;
    let header_start = text[..key_start].rfind('\n').map_or(0, |i| i + 1);
    let header_end = text[key_start..]
        .find('\n')
        .map_or(text.len(), |i| key_start + i + 1);
    let header = text[header_start..header_end].trim();
    let keys = header_keys(header.strip_prefix('[')?.split(']').next()?);
    if header.starts_with("[[") || keys != [table] {
        return None;
    }
    let mut after = header_end;
    for (entry, current) in entries {
        let key_start = entry.span().start;
        let line_start = text[..key_start].rfind('\n').map_or(0, |i| i + 1);
        // A nested table belongs to `[table.child]`; adding the key there would be wrong.
        if text[line_start..key_start].trim_start().starts_with('[') {
            continue;
        }
        let end = current.span().end;
        let line_end = text[end..].find('\n').map_or(text.len(), |i| end + i + 1);
        after = after.max(line_end);
    }
    let ending = if text[header_start..header_end].ends_with("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let prefix = if text[..after].ends_with('\n') { "" } else { ending };
    let mut out = text.to_string();
    out.insert_str(after, &format!("{prefix}{key} = {value}{ending}"));
    Some(out)
}

/// As [`set_table_key`], and adds a `[table]` section at the end when the text has none.
///
/// # Errors
/// The text is not valid TOML, `table` names something else than a table, or the table is written
/// in a form that takes no added line (an inline table or dotted keys).
pub fn set_or_add_table_key(text: &str, table: &str, key: &str, value: &str) -> Result<String, String> {
    let doc: toml::Table = toml::from_str(text).map_err(|err| err.to_string())?;
    if doc.get(table).is_some_and(|section| !section.is_table()) {
        return Err(format!("{table} must be a table"));
    }
    if let Some(edited) = set_table_key(text, table, key, value) {
        return Ok(edited);
    }
    let ending = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let close = if text.is_empty() || text.ends_with('\n') {
        ""
    } else {
        ending
    };
    let blank = if text.is_empty() { "" } else { ending };
    let edited = format!("{text}{close}{blank}[{table}]{ending}{key} = {value}{ending}");
    toml::from_str::<toml::Table>(&edited)
        .map(|_| edited)
        .map_err(|_| format!("write {table} as a [{table}] section to set {table}.{key}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_key_changes_and_the_rest_of_the_manifest_stays() {
        let text = "# My game\n[project]\nname = \"G\" # menu title\n\n[agent]\nseat = \"off\" # for now\n";
        assert_eq!(
            set_or_add_table_key(text, "agent", "seat", "\"drive\"").as_deref(),
            Ok("# My game\n[project]\nname = \"G\" # menu title\n\n[agent]\nseat = \"drive\" # for now\n")
        );
        assert_eq!(
            set_or_add_table_key("[project]\r\nname = \"G\"", "agent", "seat", "\"off\"").as_deref(),
            Ok("[project]\r\nname = \"G\"\r\n\r\n[agent]\r\nseat = \"off\"\r\n")
        );
        assert_eq!(
            set_or_add_table_key("", "agent", "seat", "\"off\"").as_deref(),
            Ok("[agent]\nseat = \"off\"\n")
        );
    }

    #[test]
    fn an_existing_value_is_replaced_in_every_table_form() {
        for (text, edited) in [
            (
                "agent = { seat = \"off\", a = 1 }\n",
                "agent = { seat = \"drive\", a = 1 }\n",
            ),
            ("agent.seat = 'off' # now\n", "agent.seat = \"drive\" # now\n"),
        ] {
            assert_eq!(
                set_or_add_table_key(text, "agent", "seat", "\"drive\"").as_deref(),
                Ok(edited)
            );
        }
    }

    #[test]
    fn a_child_table_does_not_take_the_key() {
        assert_eq!(
            set_or_add_table_key("[agent.tools]\na = 1\n", "agent", "seat", "\"off\"").as_deref(),
            Ok("[agent.tools]\na = 1\n\n[agent]\nseat = \"off\"\n")
        );
    }

    #[test]
    fn a_manifest_that_takes_no_added_line_is_refused() {
        for text in ["agent = 1\n", "agent = { tools = true }\n", "[agent\n"] {
            assert!(
                set_or_add_table_key(text, "agent", "seat", "\"off\"").is_err(),
                "{text}"
            );
        }
    }
}
