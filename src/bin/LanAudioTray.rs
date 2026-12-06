//! The windowed entry point. It has no console; the CLI stays in LanAudio.exe.
#![windows_subsystem = "windows"]

fn main() -> std::process::ExitCode {
    match lanaudio::gui::run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(why) => {
            // Startup failures happen before the window exists, so there is
            // nothing else that can show them.
            use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
            let text: Vec<u16> = format!("LanAudio Tray: {why}")
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let title: Vec<u16> = "LanAudio V0.3"
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            unsafe {
                MessageBoxW(
                    None,
                    windows::core::PCWSTR(text.as_ptr()),
                    windows::core::PCWSTR(title.as_ptr()),
                    MB_OK | MB_ICONERROR,
                );
            }
            std::process::ExitCode::FAILURE
        }
    }
}
