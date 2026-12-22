//! Would a daemon take this price file? `takes NEW HELD` asks for a daemon with
//! this checkout's built-in table and for one with the file HELD in use, and
//! says why not. The scheduled price job asks before it publishes.

use std::time::{SystemTime, UNIX_EPOCH};

use rosetta_pricing::{Book, current};

fn read(path: Option<String>) -> Result<Book, String> {
    let path = path.ok_or("usage: takes NEW HELD")?;
    let text = std::fs::read_to_string(&path).map_err(|error| format!("{path}: {error}"))?;
    Book::parse(&text).map_err(|why| format!("{path}: {why}"))
}

fn main() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let (new, held) = (read(args.next())?, read(args.next())?);
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    let now_ms = now.map_err(|error| error.to_string())?.as_millis() as i64;
    for book in [current(), &held] {
        new.replaces(book, now_ms)?;
    }
    println!("{} is taken", new.version());
    Ok(())
}
