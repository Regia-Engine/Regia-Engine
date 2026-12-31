// SPDX-License-Identifier: MPL-2.0
//! The glob matcher of the upload plan and the grouping rules.
//!
//! `*` is any run without `/`, `?` one byte other than `/`, and `**` any run. The pattern is read as a
//! nondeterministic automaton whose states are the positions between its tokens, and the path is read once while
//! the set of reachable states is kept (Thompson, "Regular Expression Search Algorithm", CACM 11(6), 1968). The
//! time is the pattern length times the path length for every input; trying each split in turn is exponential.

/// What `**/` matches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Folders {
    /// Zero or more whole folders: `**/a.txt` matches `a.txt` and `x/a.txt`, not `xa.txt`.
    Whole,
    /// Any run of bytes, as `**` without the slash does: `**/a.txt` also matches `xa.txt`.
    AnyRun,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Token {
    /// `**/`.
    Folders,
    /// `**`.
    AnyRun,
    /// `*`.
    Star,
    /// `?`.
    One,
    Byte(u8),
}

fn tokens(pattern: &[u8]) -> Vec<Token> {
    let mut out = Vec::with_capacity(pattern.len());
    let mut rest = pattern;
    loop {
        rest = match rest {
            [] => return out,
            [b'*', b'*', b'/', tail @ ..] => {
                out.push(Token::Folders);
                tail
            }
            [b'*', b'*', tail @ ..] => {
                out.push(Token::AnyRun);
                tail
            }
            [b'*', tail @ ..] => {
                out.push(Token::Star);
                tail
            }
            [b'?', tail @ ..] => {
                out.push(Token::One);
                tail
            }
            [byte, tail @ ..] => {
                out.push(Token::Byte(*byte));
                tail
            }
        };
    }
}

/// Whether `pattern` matches all of `path`.
pub(crate) fn matches(pattern: &str, path: &str, folders: Folders) -> bool {
    let tokens = tokens(pattern.as_bytes());
    // `reached[i]`: the path read so far can be matched by the first `i` tokens.
    let mut reached = vec![false; tokens.len() + 1];
    reached[0] = true;
    let mut at_folder_start = true;
    skip_empty_runs(&tokens, &mut reached, folders, at_folder_start);
    for byte in path.bytes() {
        let mut next = vec![false; reached.len()];
        for (index, token) in tokens.iter().enumerate() {
            if !reached[index] {
                continue;
            }
            match token {
                Token::Folders | Token::AnyRun => next[index] = true,
                Token::Star => next[index] |= byte != b'/',
                Token::One => next[index + 1] |= byte != b'/',
                Token::Byte(want) => next[index + 1] |= byte == *want,
            }
        }
        at_folder_start = byte == b'/';
        skip_empty_runs(&tokens, &mut next, folders, at_folder_start);
        reached = next;
    }
    reached[tokens.len()]
}

/// Steps past every reached token that may match nothing more.
fn skip_empty_runs(tokens: &[Token], reached: &mut [bool], folders: Folders, at_folder_start: bool) {
    for (index, token) in tokens.iter().enumerate() {
        let may_end = match token {
            Token::AnyRun | Token::Star => true,
            Token::Folders => folders == Folders::AnyRun || at_folder_start,
            Token::One | Token::Byte(_) => false,
        };
        if may_end && reached[index] {
            reached[index + 1] = true;
        }
    }
}
