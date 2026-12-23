//! A price file to offer a process, for the tests of every crate that takes
//! one: the built-in book's, some hours newer, with what the test changes.

use serde_json::Value;
use sha2::{Digest, Sha256};

pub const BUILT_IN: &str = include_str!("../../src/prices.json");

pub fn price_file(hours_newer: u8, change: impl FnOnce(&mut Value)) -> String {
    let mut book: Value = serde_json::from_str(BUILT_IN).unwrap();
    // The same clock reading west of Greenwich is that many hours later.
    let date = book["date"].as_str().unwrap();
    book["date"] = date.replace('Z', &format!("-{hours_newer:02}:00")).into();
    change(&mut book);
    book["hash"] = "".into();
    let text = serde_json::to_string_pretty(&book).unwrap();
    let hash = format!("\"hash\": \"{:x}\"", Sha256::digest(&text));
    text.replacen("\"hash\": \"\"", &hash, 1)
}

/// One model of a book, by its id.
pub fn model<'a>(book: &'a mut Value, id: &str) -> &'a mut Value {
    let models = book["models"].as_array_mut().unwrap();
    models.iter_mut().find(|model| model["id"] == id).unwrap()
}
