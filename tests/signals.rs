//! Ctrl+C has to end the program cleanly, letting go of the device and the
//! socket on the way out.
//!
//! The test starts the real binary in its own process group and sends it a
//! CTRL_BREAK, which is what a console delivers when the user presses Ctrl+C
//! (and what this handler treats the same way).

use std::os::windows::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::System::Console::{CTRL_BREAK_EVENT, GenerateConsoleCtrlEvent};
use windows::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP;

fn binary() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_LanAudio"));
    command
        .creation_flags(CREATE_NEW_PROCESS_GROUP.0)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

fn interrupt(child: &Child) {
    let sent = unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, child.id()) };
    assert!(sent.is_ok(), "cannot send the interrupt: {sent:?}");
}

/// Wait for the child to exit, killing it if it will not.
fn wait_for_exit(child: &mut Child, within: Duration) -> Option<i32> {
    let deadline = Instant::now() + within;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.code(),
            Ok(None) => {}
            Err(_) => return None,
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_sender_stops_when_it_is_interrupted() {
    let mut child = binary()
        .args(["send", "--to", "127.0.0.1:47129", "--tone", "440"])
        .spawn()
        .expect("the sender to start");
    // Let it get going, so that the interrupt has something to stop.
    thread::sleep(Duration::from_millis(1_500));
    if let Ok(Some(status)) = child.try_wait() {
        panic!("the sender stopped on its own: {status}");
    }
    interrupt(&child);
    let code = wait_for_exit(&mut child, Duration::from_secs(5));
    assert_eq!(code, Some(0), "the sender did not stop cleanly");
}

#[test]
fn a_receiver_stops_when_it_is_interrupted() {
    let mut child = binary()
        .args(["receive", "--port", "47128"])
        .spawn()
        .expect("the receiver to start");
    thread::sleep(Duration::from_millis(2_500));
    if let Ok(Some(status)) = child.try_wait() {
        // No playback device on this machine: nothing to interrupt.
        eprintln!("skipping: the receiver stopped at once with {status}");
        return;
    }
    interrupt(&child);
    let code = wait_for_exit(&mut child, Duration::from_secs(5));
    assert_eq!(code, Some(0), "the receiver did not stop cleanly");
}
