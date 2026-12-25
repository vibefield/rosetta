//! One serializer for a database's result rows.
//!
//! Every read of an agent's database runs its declared statements through
//! this module, so the same rows give the same bytes whichever way the
//! database was read: a revision hashed over them cannot tell the reads
//! apart.

use std::collections::BTreeSet;

use rusqlite::types::ValueRef;
use rusqlite::{Connection, Row, Statement};
use serde_json::{Map, Value};

use crate::CaptureError;

/// Why a declared statement failed, and at which step. SQLite's own error is
/// kept so a caller can tell a busy database from a broken statement.
#[derive(Debug)]
pub(super) enum RowsError {
    Prepare(rusqlite::Error),
    Run(rusqlite::Error),
    Row(rusqlite::Error),
    Column {
        name: String,
        error: rusqlite::Error,
    },
}

impl RowsError {
    pub(super) fn sqlite(&self) -> &rusqlite::Error {
        match self {
            Self::Prepare(error) | Self::Run(error) | Self::Row(error) => error,
            Self::Column { error, .. } => error,
        }
    }

    /// The step that failed.
    pub(super) fn what(&self) -> String {
        match self {
            Self::Prepare(_) => "preparing query".to_string(),
            Self::Run(_) => "running query".to_string(),
            Self::Row(_) => "reading row".to_string(),
            Self::Column { name, .. } => format!("reading column {name}"),
        }
    }

    pub(super) fn into_capture(self) -> CaptureError {
        CaptureError::InvalidConfig(format!("{}: {}", self.what(), self.sqlite()))
    }
}

/// The names of a database's tables (`sqlite_master`, type `table`): the one
/// table lister every read of an agent's database goes through, the copy's
/// and the in-place reader's alike, so a plan chosen by them is chosen on the
/// same list.
pub(super) fn tables(conn: &Connection) -> rusqlite::Result<BTreeSet<String>> {
    let mut stmt = conn.prepare("SELECT name FROM sqlite_master WHERE type = 'table'")?;
    stmt.query_map([], |row| row.get::<_, String>(0))?.collect()
}

pub(super) fn prepare<'c>(conn: &'c Connection, sql: &str) -> Result<Statement<'c>, RowsError> {
    conn.prepare(sql).map_err(RowsError::Prepare)
}

/// Run one prepared statement with an optional single text binding (`?1`),
/// and serialize each result row to a dense JSON object keyed by column name.
/// Blobs become `{"$base64": "..."}`; everything else maps to its natural JSON
/// type. Serialization is deterministic: serde_json orders object keys, so
/// identical rows always produce identical bytes — the property the
/// per-session revision hash depends on.
pub(super) fn collect(
    stmt: &mut Statement<'_>,
    bind: Option<&str>,
) -> Result<Vec<String>, RowsError> {
    let column_names: Vec<String> = stmt.column_names().map(str::to_owned).collect();
    let mut rows = match bind {
        Some(value) => stmt.query(rusqlite::params![value]),
        None => stmt.query([]),
    }
    .map_err(RowsError::Run)?;

    let mut out = Vec::new();
    while let Some(row) = rows.next().map_err(RowsError::Row)? {
        out.push(serialize(row, &column_names)?);
    }
    Ok(out)
}

fn serialize(row: &Row<'_>, column_names: &[String]) -> Result<String, RowsError> {
    let mut object = Map::with_capacity(column_names.len());
    for (index, name) in column_names.iter().enumerate() {
        let value = match row.get_ref(index).map_err(|error| RowsError::Column {
            name: name.clone(),
            error,
        })? {
            ValueRef::Null => Value::Null,
            ValueRef::Integer(value) => Value::from(value),
            ValueRef::Real(value) => Value::from(value),
            ValueRef::Text(text) => Value::from(String::from_utf8_lossy(text).into_owned()),
            ValueRef::Blob(bytes) => {
                let mut object = Map::with_capacity(1);
                object.insert("$base64".to_string(), Value::from(base64(bytes)));
                Value::Object(object)
            }
        };
        object.insert(name.clone(), value);
    }
    Ok(Value::Object(object).to_string())
}

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for at in 0..4 {
            if at <= chunk.len() {
                out.push(ALPHABET[((n >> (18 - 6 * at)) & 0x3F) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// A database holding one row of every value kind a row can carry: integers
/// at both ends of their range, reals (whole, tiny, huge, infinite), text
/// (empty, escaped, not UTF-8), blobs (empty and binary) and NULLs. Every
/// test of a database read that compares bytes uses it.
#[cfg(test)]
pub(super) fn seed_value_kinds(path: &std::path::Path) -> Connection {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        "CREATE TABLE kinds (id INTEGER PRIMARY KEY, session TEXT NOT NULL, label TEXT,
                             n INTEGER, r REAL, b BLOB);
         INSERT INTO kinds VALUES (1, 's-a', 'plain', 0, 0.5, x'0102');
         INSERT INTO kinds VALUES (2, 's-a', 'é ✓ \"quoted\"' || char(10) || 'line', -1,
                                   -1.25e300, x'');
         INSERT INTO kinds VALUES (3, 's-b', NULL, 9223372036854775807, 3.0, x'00ff10');
         INSERT INTO kinds VALUES (5, 's-c', CAST(x'ff41' AS TEXT), NULL, 9e999, NULL);",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO kinds VALUES (4, 's-b', '', ?1, 1e-7, NULL)",
        [i64::MIN],
    )
    .unwrap();
    conn
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn every_value_kind_serializes_to_its_natural_json() {
        let dir = TempDir::new().unwrap();
        let conn = seed_value_kinds(&dir.path().join("kinds.db"));
        let mut stmt = prepare(&conn, "SELECT * FROM kinds ORDER BY id").unwrap();
        let rows = collect(&mut stmt, None).unwrap();
        let expected = [
            json!({"id": 1, "session": "s-a", "label": "plain", "n": 0, "r": 0.5,
                   "b": {"$base64": "AQI="}}),
            json!({"id": 2, "session": "s-a", "label": "é ✓ \"quoted\"\nline", "n": -1,
                   "r": -1.25e300, "b": {"$base64": ""}}),
            json!({"id": 3, "session": "s-b", "label": null, "n": i64::MAX, "r": 3.0,
                   "b": {"$base64": "AP8Q"}}),
            json!({"id": 4, "session": "s-b", "label": "", "n": i64::MIN, "r": 1e-7, "b": null}),
            // Not UTF-8 is read lossily; an infinite real has no JSON number.
            json!({"id": 5, "session": "s-c", "label": "\u{FFFD}A", "n": null, "r": null,
                   "b": null}),
        ]
        .map(|value| value.to_string());
        assert_eq!(rows, expected);
        assert!(
            rows[0].starts_with(r#"{"b":{"$base64":"AQI="},"id":1,"#),
            "keys are ordered, so equal rows give equal bytes: {}",
            rows[0]
        );
    }

    #[test]
    fn one_text_binding_selects_and_errors_name_their_step() {
        let dir = TempDir::new().unwrap();
        let conn = seed_value_kinds(&dir.path().join("kinds.db"));
        let sql = "SELECT id FROM kinds WHERE session = ?1 ORDER BY id";
        let mut stmt = prepare(&conn, sql).unwrap();
        let rows = collect(&mut stmt, Some("s-b")).unwrap();
        assert_eq!(rows, [r#"{"id":3}"#, r#"{"id":4}"#]);

        let Err(error) = prepare(&conn, "SELECT nope FROM kinds") else {
            panic!("an unknown column cannot prepare");
        };
        assert!(matches!(error, RowsError::Prepare(_)));
        let message = error.into_capture().to_string();
        assert!(
            message.contains("preparing query: no such column: nope"),
            "{message}"
        );
    }

    #[test]
    fn base64_pads_like_the_standard_alphabet() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(&[0xfb, 0xff]), "+/8=");
    }
}
