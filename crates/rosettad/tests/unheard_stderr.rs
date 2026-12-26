//! A daemon whose parent died writes to a pipe nobody reads. What it has to
//! say there is lost, never its own end: the exit it was about to make stands.

use std::process::{Command, Stdio};

fn code(stderr: Stdio) -> Option<i32> {
    Command::new(env!("CARGO_BIN_EXE_rosettad"))
        .arg("no-such-command")
        .stdout(Stdio::null())
        .stderr(stderr)
        .status()
        .unwrap()
        .code()
}

#[test]
fn words_nobody_can_read_do_not_change_how_the_program_ends() {
    let heard = code(Stdio::null());
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    assert_ne!(heard, Some(0));
    assert_eq!(code(writer.into()), heard);
}
