//! The closed list of SQL steps that walk to a session's children.
//!
//! SQLite gathers statistics only when an import is finalized or a projection
//! rebuilt (`bulk::build_indexes`). A projection whose import held no child
//! session keeps a statistic that says `session_parent` holds one key, however
//! many children arrive later, and from it SQLite plans a step keyed on a
//! parent id as a scan of the whole session table, or an automatic index built
//! over all of it, once per member. So no plan for such a step may depend on
//! the statistic: every one names `INDEXED BY session_parent` on the table it
//! seeks children in (`crate::activity::FAMILY_INDEX`).
//!
//! This test reads every SQL string literal in `crates/*/src/**/*.rs`, finds
//! each step that looks up a session's children (`<alias>.parent_session_id =
//! ?N` or `<alias>.parent_session_id = <alias>.id`, either way round; an
//! assignment in a `SET` list is not a lookup), and holds both rules: each
//! names the index, and the list of them, by file with counts, is exactly
//! [`PARENT_WALKS`]. A step added without the hint fails the first; a step
//! added with it, or a new file, fails the second until it is listed here.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Every file that holds a step walking to a session's children, and how
/// many it holds. A change that adds one adds it here, with the hint.
const PARENT_WALKS: &[(&str, usize)] = &[
    // FAMILY_ACTIVITY, ADMITTED_FAMILY_ACTIVITY: a session's family rollup.
    ("crates/store/src/activity.rs", 2),
    // The purge's tree: every session reached from a root by its children.
    ("crates/store/src/purge.rs", 1),
    // PROFILES, PROFILES_ADMITTED: a Workflow run's child profiles.
    ("crates/store/src/queries/workflows.rs", 2),
    // The Workflow meta statement's children owned through the journal.
    ("crates/store/src/timeline_meta.rs", 1),
    // FAMILY_ROWS, ADMITTED_FAMILY_ROWS: the activity route's family rows.
    ("crates/store/src/turns.rs", 2),
];

/// One step found: where, which table alias it seeks children in (`None`
/// when the column is not qualified), and whether it names the index there.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Walk {
    line: usize,
    alias: Option<String>,
    hinted: bool,
    excerpt: String,
}

/// The repository's root, from this crate's manifest.
fn repository() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Every `.rs` file under `crates/<crate>/src/`, relative to the repository,
/// with `/` separators, in order.
fn sources(root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut crates: Vec<PathBuf> = std::fs::read_dir(root.join("crates"))
        .expect("crates/")
        .map(|entry| entry.expect("an entry").path())
        .collect();
    crates.sort();
    for krate in crates {
        let src = krate.join("src");
        if !src.is_dir() {
            continue;
        }
        let mut stack = vec![src];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).expect("a readable folder") {
                let path = entry.expect("an entry").path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    let relative = path.strip_prefix(root).expect("under the root");
                    out.push(relative.to_string_lossy().replace('\\', "/"));
                }
            }
        }
    }
    out.sort();
    out
}

fn is_ident(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// The string literals of a Rust source, each with the line it opens on and
/// its text (escapes that matter to SQL decoded). Comments, char literals and
/// lifetimes are stepped over; raw and byte strings are read as strings.
fn string_literals(source: &str) -> Vec<(usize, String)> {
    let chars: Vec<char> = source.chars().collect();
    let mut out = Vec::new();
    let mut line = 1;
    let mut i = 0;
    let advance = |i: &mut usize, line: &mut usize, n: usize| {
        for _ in 0..n {
            if chars.get(*i) == Some(&'\n') {
                *line += 1;
            }
            *i += 1;
        }
    };
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        if c == '/' && next == Some('/') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && next == Some('*') {
            let mut depth = 0;
            while i < chars.len() {
                if chars[i] == '/' && chars.get(i + 1) == Some(&'*') {
                    depth += 1;
                    advance(&mut i, &mut line, 2);
                } else if chars[i] == '*' && chars.get(i + 1) == Some(&'/') {
                    depth -= 1;
                    advance(&mut i, &mut line, 2);
                    if depth == 0 {
                        break;
                    }
                } else {
                    advance(&mut i, &mut line, 1);
                }
            }
        } else if c == '\'' {
            if next == Some('\\') {
                // An escaped char literal: its closing quote comes after the
                // escaped character itself.
                let mut j = i + 3;
                while j < chars.len() && chars[j] != '\'' {
                    j += 1;
                }
                let width = j + 1 - i;
                advance(&mut i, &mut line, width);
            } else if chars.get(i + 2) == Some(&'\'') {
                advance(&mut i, &mut line, 3);
            } else {
                // A lifetime or a label.
                i += 1;
            }
        } else if c == '"' {
            let opened = line;
            advance(&mut i, &mut line, 1);
            let mut text = String::new();
            while i < chars.len() && chars[i] != '"' {
                if chars[i] == '\\' {
                    match chars.get(i + 1) {
                        Some('n') => text.push('\n'),
                        Some('t') => text.push('\t'),
                        Some('\n') => {
                            // A continuation: the newline and the indent
                            // after it are not part of the string.
                            advance(&mut i, &mut line, 2);
                            while i < chars.len() && chars[i].is_whitespace() {
                                advance(&mut i, &mut line, 1);
                            }
                            continue;
                        }
                        Some(other) => text.push(*other),
                        None => {}
                    }
                    advance(&mut i, &mut line, 2);
                } else {
                    text.push(chars[i]);
                    advance(&mut i, &mut line, 1);
                }
            }
            advance(&mut i, &mut line, 1);
            out.push((opened, text));
        } else if is_ident(c) && (i == 0 || !is_ident(chars[i - 1])) {
            let start = i;
            while i < chars.len() && is_ident(chars[i]) {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            if matches!(word.as_str(), "r" | "br" | "cr") {
                let mut hashes = 0;
                while chars.get(i + hashes) == Some(&'#') {
                    hashes += 1;
                }
                if chars.get(i + hashes) == Some(&'"') {
                    let opened = line;
                    advance(&mut i, &mut line, hashes + 1);
                    let mut text = String::new();
                    while i < chars.len() {
                        if chars[i] == '"'
                            && (0..hashes).all(|k| chars.get(i + 1 + k) == Some(&'#'))
                        {
                            advance(&mut i, &mut line, hashes + 1);
                            break;
                        }
                        text.push(chars[i]);
                        advance(&mut i, &mut line, 1);
                    }
                    out.push((opened, text));
                }
            }
        } else {
            advance(&mut i, &mut line, 1);
        }
    }
    out
}

/// `sql` without its `--` comments.
fn without_comments(sql: &str) -> String {
    sql.lines()
        .map(|line| line.split_once("--").map_or(line, |(code, _)| code))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Whether `word` stands at `at` in `chars` as a whole word, any case.
fn word_at(chars: &[char], at: usize, word: &str) -> bool {
    let len = word.chars().count();
    at + len <= chars.len()
        && chars[at..at + len]
            .iter()
            .zip(word.chars())
            .all(|(a, b)| a.eq_ignore_ascii_case(&b))
        && (at == 0 || !is_ident(chars[at - 1]))
        && chars.get(at + len).is_none_or(|c| !is_ident(*c))
}

/// The identifier that ends just before `end`, and where it starts.
fn ident_before(chars: &[char], end: usize) -> Option<(usize, String)> {
    let mut start = end;
    while start > 0 && is_ident(chars[start - 1]) {
        start -= 1;
    }
    (start < end).then(|| (start, chars[start..end].iter().collect()))
}

/// Whether the operand that starts at `at` is a bound parameter (`?`, `?N`,
/// `:name`, `@name`, `$name`) or another table's id (`<alias>.id`).
fn parent_key_at(chars: &[char], at: usize) -> bool {
    match chars.get(at) {
        Some('?') => chars
            .get(at + 1)
            .is_none_or(|c| !is_ident(*c) || c.is_ascii_digit()),
        Some(':' | '@' | '$') => chars.get(at + 1).is_some_and(|c| is_ident(*c)),
        Some(c) if is_ident(*c) => {
            let mut end = at;
            while end < chars.len() && is_ident(chars[end]) {
                end += 1;
            }
            chars.get(end) == Some(&'.') && word_at(chars, end + 1, "id")
        }
        _ => false,
    }
}

/// Whether the operand that ends just before `end` is a bound parameter or
/// another table's id: the left side of `?1 = child.parent_session_id`.
fn parent_key_before(chars: &[char], end: usize) -> bool {
    let Some((start, word)) = ident_before(chars, end) else {
        // `?` alone.
        return end > 0 && chars[end - 1] == '?';
    };
    if start > 0 && matches!(chars[start - 1], '?' | ':' | '@' | '$') {
        return true;
    }
    word.eq_ignore_ascii_case("id")
        && start > 0
        && chars[start - 1] == '.'
        && ident_before(chars, start - 1).is_some()
}

fn skip_space(chars: &[char], mut at: usize) -> usize {
    while at < chars.len() && chars[at].is_whitespace() {
        at += 1;
    }
    at
}

fn skip_space_back(chars: &[char], mut end: usize) -> usize {
    while end > 0 && chars[end - 1].is_whitespace() {
        end -= 1;
    }
    end
}

/// Whether position `at` sits in a `SET` list: a `SET` keyword before it with
/// no `WHERE` between, so a `column = value` there assigns.
fn in_set_list(chars: &[char], at: usize) -> bool {
    let set = (0..at).rev().find(|&k| word_at(chars, k, "SET"));
    set.is_some_and(|set| !(set..at).any(|k| word_at(chars, k, "WHERE")))
}

/// Whether `sql` names `session_parent` on `alias`: `session [AS] <alias>
/// INDEXED BY session_parent` (`session INDEXED BY session_parent` for a
/// column that is not qualified).
fn names_the_index(sql: &str, alias: Option<&str>) -> bool {
    let tokens: Vec<&str> = sql
        .split(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | ',' | ';'))
        .filter(|token| !token.is_empty())
        .collect();
    let is = |token: &str, word: &str| token.eq_ignore_ascii_case(word);
    tokens.iter().enumerate().any(|(k, token)| {
        if !is(token, "session") {
            return false;
        }
        let mut rest = &tokens[k + 1..];
        match alias {
            Some(alias) if !is(alias, "session") => {
                if rest.first().is_some_and(|token| is(token, "AS")) {
                    rest = &rest[1..];
                }
                if rest.first() != Some(&alias) {
                    return false;
                }
                rest = &rest[1..];
            }
            _ => {}
        }
        rest.len() >= 3
            && is(rest[0], "INDEXED")
            && is(rest[1], "BY")
            && rest[2] == "session_parent"
    })
}

/// The steps in one SQL text that look up a session's children.
fn walks_in(sql: &str) -> Vec<(Option<String>, bool)> {
    let sql = without_comments(sql);
    let chars: Vec<char> = sql.chars().collect();
    let column: Vec<char> = "parent_session_id".chars().collect();
    let mut out = Vec::new();
    let mut at = 0;
    while at + column.len() <= chars.len() {
        if chars[at..at + column.len()] != column[..] || !word_at(&chars, at, "parent_session_id") {
            at += 1;
            continue;
        }
        let end = at + column.len();
        let (start, alias) = if at > 0 && chars[at - 1] == '.' {
            match ident_before(&chars, at - 1) {
                Some((start, alias)) => (start, Some(alias)),
                None => (at, None),
            }
        } else {
            (at, None)
        };
        // `<column> = <key>`, or `<key> = <column>`.
        let after = skip_space(&chars, end);
        let forward = chars.get(after) == Some(&'=') && {
            let operand = if chars.get(after + 1) == Some(&'=') {
                after + 2
            } else {
                after + 1
            };
            parent_key_at(&chars, skip_space(&chars, operand))
        };
        let before = skip_space_back(&chars, start);
        let backward = before > 0
            && chars[before - 1] == '='
            && !(before > 1 && matches!(chars[before - 2], '!' | '<' | '>'))
            && {
                let operand_end = if before > 1 && chars[before - 2] == '=' {
                    before - 2
                } else {
                    before - 1
                };
                parent_key_before(&chars, skip_space_back(&chars, operand_end))
            };
        if (forward || backward) && !(forward && in_set_list(&chars, start)) {
            let hinted = names_the_index(&sql, alias.as_deref());
            out.push((alias, hinted));
        }
        at = end;
    }
    out
}

/// Every step in a Rust source that looks up a session's children.
fn walks(source: &str) -> Vec<Walk> {
    let mut out = Vec::new();
    for (line, sql) in string_literals(source) {
        for (alias, hinted) in walks_in(&sql) {
            let excerpt = sql
                .lines()
                .find(|text| text.contains("parent_session_id"))
                .unwrap_or_default()
                .trim()
                .to_owned();
            out.push(Walk {
                line,
                alias,
                hinted,
                excerpt,
            });
        }
    }
    out
}

#[test]
fn every_walk_to_a_session_s_children_names_its_index_and_is_listed() {
    let root = repository();
    let mut found: BTreeMap<String, usize> = BTreeMap::new();
    let mut unhinted = Vec::new();
    for file in sources(&root) {
        let source = std::fs::read_to_string(root.join(&file)).expect("a readable source");
        for walk in walks(&source) {
            *found.entry(file.clone()).or_default() += 1;
            if !walk.hinted {
                unhinted.push(format!(
                    "{file}:{} (alias {}): {}",
                    walk.line,
                    walk.alias.as_deref().unwrap_or("none"),
                    walk.excerpt
                ));
            }
        }
    }
    assert!(
        unhinted.is_empty(),
        "a step that walks to a session's children must name `INDEXED BY session_parent` on the \
         table it seeks them in, so no statistic can plan it as a scan:\n{}",
        unhinted.join("\n")
    );
    let known: BTreeMap<String, usize> = PARENT_WALKS
        .iter()
        .map(|(file, count)| (file.to_string(), *count))
        .collect();
    assert_eq!(
        found, known,
        "the steps that walk to a session's children changed: list each file and its count in \
         PARENT_WALKS (crates/store/tests/parent_walks.rs)"
    );
}

#[test]
fn the_reader_finds_lookups_and_passes_over_everything_else() {
    let source = r####"
        // child.parent_session_id = ?1 in a comment is not code.
        /* nor in a block /* nested */ child.parent_session_id = ?1 */
        const QUOTE: char = '"';
        const ESCAPED: char = '\'';
        fn lifetime<'a>(x: &'a str) -> &'a str { x }
        const HINTED: &str = "SELECT c.id FROM session c INDEXED BY session_parent
                              WHERE c.parent_session_id = ?1";
        const RAW: &str = r#"WITH RECURSIVE f(id) AS (SELECT id FROM session WHERE id = ?1
             UNION SELECT child.id FROM f CROSS JOIN session AS child INDEXED BY session_parent
             ON child.parent_session_id = f.id) SELECT id FROM f"#;
        const BARE: &str = "SELECT id FROM session child WHERE child.parent_session_id = ?2";
        const ESCAPES: &str = "SELECT \"x\" FROM session k WHERE k.parent_session_id=?";
        const REVERSED: &str = "SELECT 1 FROM session p JOIN session c ON p.id = c.parent_session_id";
        const UNQUALIFIED: &str = "SELECT id FROM session WHERE parent_session_id = :parent";
        const ELSEWHERE: &str = "FROM session p INDEXED BY session_parent
                                 JOIN session c ON c.parent_session_id = p.id";
        const SET: &str = "UPDATE session SET parent_session_id = ?2 WHERE id = ?1";
        const SET_THEN_WHERE: &str =
            "UPDATE session SET title = ?2 WHERE session.parent_session_id = ?1";
        const CASE: &str = "ON CONFLICT(id) DO UPDATE SET parent_session_id = CASE
             WHEN excluded.parent_session_id IS NULL THEN session.parent_session_id END";
        const NOT_A_LOOKUP: &str = "SELECT s.parent_session_id FROM session s
             WHERE s.parent_session_id IS NOT NULL AND s.parent_session_id >= ?1
             AND s.parent_session_id != ?2 AND child.parent_session_id = roots.session_id";
        const COMMENTED: &str = "SELECT id FROM session -- c.parent_session_id = ?1
             WHERE id = ?1";
        const CONTINUED: &str = "SELECT id FROM session c \
             WHERE c.parent_session_id = ?1";
    "####;
    let found = walks(source);
    let summary: Vec<(Option<&str>, bool)> = found
        .iter()
        .map(|walk| (walk.alias.as_deref(), walk.hinted))
        .collect();
    assert_eq!(
        summary,
        vec![
            (Some("c"), true),
            (Some("child"), true),
            (Some("child"), false),
            (Some("k"), false),
            (Some("c"), false),
            (None, false),
            (Some("c"), false),
            (Some("session"), false),
            (Some("c"), false),
        ],
        "{found:#?}"
    );
    assert_eq!(found[0].line, 7);
    assert_eq!(found[1].line, 9);
    assert_eq!(found.last().unwrap().line, 28);
    assert_eq!(
        found[3].excerpt,
        "SELECT \"x\" FROM session k WHERE k.parent_session_id=?"
    );
}

#[test]
fn the_index_must_be_named_on_the_table_the_children_are_sought_in() {
    assert!(names_the_index(
        "FROM session child INDEXED BY session_parent",
        Some("child")
    ));
    assert!(names_the_index(
        "FROM session AS child INDEXED BY session_parent",
        Some("child")
    ));
    assert!(names_the_index(
        "FROM session INDEXED BY session_parent",
        None
    ));
    assert!(names_the_index(
        "FROM session INDEXED BY session_parent",
        Some("session")
    ));
    assert!(!names_the_index(
        "FROM session parent INDEXED BY session_parent JOIN session child",
        Some("child")
    ));
    assert!(!names_the_index(
        "FROM session child INDEXED BY session_root",
        Some("child")
    ));
    assert!(!names_the_index("FROM session child", Some("child")));
}
