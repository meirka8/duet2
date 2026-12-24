// SPDX-License-Identifier: MIT
//! The program's own answer to the argument that asks for the SVG helper
//! (`duet_ui::svg_helper`): it draws, and is no Duet otherwise.

use std::io::{Read as _, Write as _};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};

/// Starts the helper in an empty home and with that home as its only
/// environment. Returns what it sends for one drawing, and whether it
/// ended well.
fn draw(parent: u32) -> (Vec<u8>, bool) {
    let home = tempfile::tempdir().unwrap();
    let (mut stream, theirs) = UnixStream::pair().unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_duet"));
    command
        .arg(format!("--svg-helper={parent}"))
        .env_clear()
        .env("HOME", home.path())
        .current_dir(home.path())
        .stdin(Stdio::from(OwnedFd::from(theirs)))
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for dir in ["STATE_HOME", "CONFIG_HOME", "CACHE_HOME", "RUNTIME_DIR"] {
        command.env(format!("XDG_{dir}"), home.path());
    }
    let mut child = command.spawn().unwrap();
    // The command holds the child's end of the socket too.
    drop(command);

    let svg = b"<svg xmlns='http://www.w3.org/2000/svg' width='2' height='1'>\
                <rect width='2' height='1' fill='#f00'/></svg>";
    let mut request = b"DSVG".to_vec();
    for word in [0, 0, svg.len() as u32] {
        request.extend(word.to_le_bytes());
    }
    request.extend(svg);
    let _ = stream.write_all(&request);
    let _ = stream.shutdown(std::net::Shutdown::Write);
    let mut reply = Vec::new();
    let _ = stream.read_to_end(&mut reply);
    let ended_well = child.wait().unwrap().success();
    assert_eq!(
        std::fs::read_dir(home.path()).unwrap().count(),
        0,
        "the helper wrote something"
    );
    (reply, ended_well)
}

#[test]
fn the_program_draws_an_svg_when_asked_to_and_nothing_else() {
    let mut expected = b"DPIX".to_vec();
    for word in [0u32, 2, 1] {
        expected.extend(word.to_le_bytes());
    }
    expected.extend([0, 0, 255, 255].repeat(2));
    assert_eq!(draw(std::process::id()), (expected, true));
}

/// As when the parent died before the child could ask to die with it.
#[test]
fn the_helper_does_not_outlive_a_parent_that_is_gone() {
    assert_eq!(draw(1), (Vec::new(), false));
}
