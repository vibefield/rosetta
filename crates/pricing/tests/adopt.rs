//! The book in use is the whole process's, so the tests that change it are one
//! test in a program of its own.

mod price_file;

use price_file::{model, price_file};
use rosetta_pricing::{Request, adopt, current, list_cost, pricing_version, resolve, used};

const NOW_MS: i64 = 4_070_908_800_000; // 2099-01-01

fn opus_input_at(hours_newer: u8, input: i64) -> String {
    price_file(hours_newer, |book| {
        model(book, "claude-opus-5")["periods"][0]["input"] = input.into();
    })
}

#[test]
fn a_newer_book_prices_everything_from_then_on_and_a_refused_one_changes_nothing() {
    let request = Request {
        model: "claude-opus-5",
        at_ms: Some(NOW_MS),
        input: 1_000_000,
        ..Request::default()
    };
    let built_in = current();
    let version = pricing_version();
    assert!(built_in.is_built_in());
    assert_eq!(list_cost(&request), Ok(5_000_000_000_000));

    let newer = opus_input_at(2, 4_000_000);
    let book = adopt(&newer, NOW_MS).unwrap();
    assert!(std::ptr::eq(book, current()));
    assert!(!book.is_built_in());
    assert_ne!(pricing_version(), version);
    // This thread has resolved the name before; it finds the new book's model.
    assert_eq!(list_cost(&request), Ok(4_000_000_000_000));
    assert!(std::ptr::eq(
        resolve("claude-opus-5").unwrap(),
        book.resolve("claude-opus-5").unwrap()
    ));
    // Whoever holds the old book still prices by it, and so does whoever finds
    // rows of its version.
    assert_eq!(built_in.list_cost(&request), Ok(5_000_000_000_000));
    assert!(std::ptr::eq(used(version).unwrap(), built_in));
    assert!(std::ptr::eq(used(pricing_version()).unwrap(), book));
    assert!(used("another").is_none());

    assert!(std::ptr::eq(adopt(&newer, NOW_MS).unwrap(), book));
    let older = adopt(&opus_input_at(1, 4_500_000), NOW_MS);
    assert!(older.unwrap_err().contains("the one in use from"));
    let jump = adopt(&opus_input_at(3, 50_000_000), NOW_MS);
    assert!(jump.unwrap_err().contains("goes from 4000000 to 50000000"));
    assert!(std::ptr::eq(book, current()));
}
