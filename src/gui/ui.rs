//! The Win32 window, controls, message loop and tray icon.
//!
//! Everything here runs on the window thread. It reads atomics and posts one
//! message to the audio thread's controller; it never handles a sample.

use std::ffi::c_void;
use std::mem::size_of;
use std::sync::Arc;

use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateFontW, CreateSolidBrush, DEFAULT_CHARSET,
    DeleteObject, FW_BOLD, FW_NORMAL, HBRUSH, HDC, HFONT, HGDIOBJ, OUT_DEFAULT_PRECIS, SetBkMode,
    SetTextColor, TRANSPARENT, UpdateWindow,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{
    ICC_BAR_CLASSES, INITCOMMONCONTROLSEX, InitCommonControlsEx, TBM_SETPOS, TBM_SETRANGE,
    TBS_NOTICKS,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForSystem, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION,
    NIN_SELECT, NOTIFYICON_VERSION_4, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

use crate::output;
use crate::volume::VolumeControl;

use super::config::{Config, Role};
use super::engine::{Engine, RunSettings, SESSION_DONE, Snapshot};

const CLASS_NAME: PCWSTR = w!("LanAudioSettingsV3");
const WINDOW_TITLE: PCWSTR = w!("LanAudio V0.3");
const WM_TRAY: u32 = WM_APP + 1;
const TIMER_ID: usize = 1;
/// `WM_USER` on the trackbar control; the windows crate does not export this
/// one, and its value is fixed by the common-controls ABI.
const TBM_GETPOS: u32 = 0x0400;

const ID_TITLE: i32 = 100;
const ID_SUBTITLE: i32 = 101;
const ID_ROLE_RECEIVE: i32 = 110;
const ID_ROLE_SEND: i32 = 111;
const ID_RX_GROUP: i32 = 120;
const ID_PORT_LABEL: i32 = 121;
const ID_PORT: i32 = 122;
const ID_DEVICE_LABEL: i32 = 123;
const ID_DEVICE: i32 = 124;
const ID_BUFFER_LABEL: i32 = 125;
const ID_BUFFER: i32 = 126;
const ID_VOLUME_LABEL: i32 = 127;
const ID_VOLUME: i32 = 128;
const ID_VOLUME_VALUE: i32 = 129;
const ID_MUTE: i32 = 130;
const ID_TX_GROUP: i32 = 140;
const ID_HOST_LABEL: i32 = 141;
const ID_HOST: i32 = 142;
const ID_TARGET_PORT_LABEL: i32 = 143;
const ID_TARGET_PORT: i32 = 144;
const ID_CAPTURE_LABEL: i32 = 145;
const ID_CAPTURE_DEVICE: i32 = 146;
const ID_STATUS: i32 = 160;
const ID_START: i32 = 170;
const ID_SAVE: i32 = 171;
const ID_NOTICE: i32 = 172;

const MENU_OPEN: i32 = 2001;
const MENU_START: i32 = 2002;
const MENU_STOP: i32 = 2003;
const MENU_MUTE: i32 = 2004;
const MENU_EXIT: i32 = 2005;

const RX_CONTROLS: &[i32] = &[
    ID_RX_GROUP,
    ID_PORT_LABEL,
    ID_PORT,
    ID_DEVICE_LABEL,
    ID_DEVICE,
    ID_BUFFER_LABEL,
    ID_BUFFER,
    ID_VOLUME_LABEL,
    ID_VOLUME,
    ID_VOLUME_VALUE,
    ID_MUTE,
];
const TX_CONTROLS: &[i32] = &[
    ID_TX_GROUP,
    ID_HOST_LABEL,
    ID_HOST,
    ID_TARGET_PORT_LABEL,
    ID_TARGET_PORT,
    ID_CAPTURE_LABEL,
    ID_CAPTURE_DEVICE,
];

pub fn run() -> Result<(), String> {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = wasapi::initialize_mta();
        let common = INITCOMMONCONTROLSEX {
            dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_BAR_CLASSES,
        };
        let _ = InitCommonControlsEx(&common);

        let module = GetModuleHandleW(None).map_err(|error| error.to_string())?;
        let instance = HINSTANCE(module.0);
        // Resource id 1 is the icon compiled by build.rs. If the resource is
        // missing (for example in a test harness), fall back to the Windows
        // application icon rather than refusing to start.
        let icon = LoadIconW(Some(instance), PCWSTR(std::ptr::without_provenance(1)))
            .or_else(|_| LoadIconW(None, IDI_APPLICATION))
            .map_err(|error| error.to_string())?;
        let cursor = LoadCursorW(None, IDC_ARROW).map_err(|error| error.to_string())?;
        let brush = CreateSolidBrush(COLORREF(0x00f7f7f7));
        if brush.is_invalid() {
            return Err("cannot make the window background brush".to_owned());
        }

        let class = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance,
            hIcon: icon,
            hCursor: cursor,
            hbrBackground: brush,
            lpszMenuName: PCWSTR::null(),
            lpszClassName: CLASS_NAME,
        };
        if RegisterClassW(&class) == 0 {
            let _ = DeleteObject(HGDIOBJ(brush.0));
            return Err("cannot register the settings window class".to_owned());
        }

        let (config, warning) = Config::load();
        let devices = output::playback_devices().unwrap_or_default();
        let mut app = App::new(config, devices, icon, brush)?;

        let (width, height) = (app.s(480.0), app.s(650.0));
        let mut frame = RECT {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        };
        let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
        let _ = AdjustWindowRectEx(&mut frame, style, false, WINDOW_EX_STYLE::default());
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            CLASS_NAME,
            WINDOW_TITLE,
            style,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            frame.right - frame.left,
            frame.bottom - frame.top,
            None,
            None,
            Some(instance),
            None,
        )
        .map_err(|error| error.to_string())?;
        app.hwnd = hwnd;
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, &mut app as *mut App as isize);
        app.create_controls()?;
        app.add_tray()?;
        app.apply_config();
        if let Some(warning) = warning {
            app.notice = Some(format!("配置：{warning}"));
        }
        app.update_ui();
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = UpdateWindow(hwnd);
        let _ = SetTimer(Some(hwnd), TIMER_ID, 1_000, None);

        let mut message = MSG::default();
        while GetMessageW(&mut message, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
        app.engine.shutdown();
        Ok(())
    }
}

fn scaled(value: f32) -> i32 {
    (value * (unsafe { GetDpiForSystem() }.max(96) as f32 / 96.0)).round() as i32
}

fn ws(value: i32) -> WINDOW_STYLE {
    WINDOW_STYLE(value as u32)
}

struct App {
    hwnd: HWND,
    engine: Engine,
    config: Config,
    devices: Vec<output::DeviceInfo>,
    brush: HBRUSH,
    font: HFONT,
    title_font: HFONT,
    icon: HICON,
    scale: f32,
    tray_added: bool,
    last_tip: String,
    last_status: String,
    last_notice: String,
    last_start: String,
    last_muted: Option<bool>,
    last_running: Option<bool>,
    notice: Option<String>,
    status_error: bool,
}

impl App {
    fn new(
        config: Config,
        devices: Vec<output::DeviceInfo>,
        icon: HICON,
        brush: HBRUSH,
    ) -> Result<Self, String> {
        let scale = unsafe { GetDpiForSystem() }.max(96) as f32 / 96.0;
        let font = unsafe {
            CreateFontW(
                -scaled(16.0),
                0,
                0,
                0,
                FW_NORMAL.0 as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                CLEARTYPE_QUALITY,
                0,
                w!("Segoe UI"),
            )
        };
        let title_font = unsafe {
            CreateFontW(
                -scaled(23.0),
                0,
                0,
                0,
                FW_BOLD.0 as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                CLEARTYPE_QUALITY,
                0,
                w!("Segoe UI"),
            )
        };
        if font.is_invalid() || title_font.is_invalid() {
            return Err("cannot create the window fonts".to_owned());
        }
        let volume = Arc::new(VolumeControl::new(config.receiver.volume.clamp(0.0, 1.0)));
        volume.set_muted(config.receiver.muted);
        let engine = Engine::new(config.role, volume);
        Ok(Self {
            hwnd: HWND::default(),
            engine,
            config,
            devices,
            brush,
            font,
            title_font,
            icon,
            scale,
            tray_added: false,
            last_tip: String::new(),
            last_status: String::new(),
            last_notice: String::new(),
            last_start: String::new(),
            last_muted: None,
            last_running: None,
            notice: None,
            status_error: false,
        })
    }

    fn s(&self, value: f32) -> i32 {
        (value * self.scale).round() as i32
    }

    fn ctrl(&self, id: i32) -> HWND {
        unsafe { GetDlgItem(Some(self.hwnd), id).unwrap_or_default() }
    }

    fn create_controls(&mut self) -> Result<(), String> {
        self.label(ID_TITLE, "LanAudio", 22.0, 14.0, 220.0, 30.0, true)?;
        self.label(
            ID_SUBTITLE,
            "局域网音频传输  ·  V0.3",
            24.0,
            47.0,
            300.0,
            22.0,
            false,
        )?;

        self.radio(ID_ROLE_RECEIVE, "接收声音", 24.0, 82.0, 120.0, 26.0)?;
        self.radio(ID_ROLE_SEND, "发送声音", 154.0, 82.0, 120.0, 26.0)?;

        self.group(ID_RX_GROUP, "接收设置", 20.0, 118.0, 440.0, 300.0)?;
        self.label(ID_PORT_LABEL, "监听端口", 38.0, 148.0, 100.0, 24.0, false)?;
        self.edit(ID_PORT, "47120", 150.0, 145.0, 90.0, 26.0, true)?;
        self.label(ID_DEVICE_LABEL, "播放设备", 38.0, 187.0, 100.0, 24.0, false)?;
        self.combo(ID_DEVICE, 150.0, 184.0, 286.0, 240.0)?;
        self.label(ID_BUFFER_LABEL, "接收缓冲", 38.0, 226.0, 100.0, 24.0, false)?;
        self.combo(ID_BUFFER, 150.0, 223.0, 110.0, 160.0)?;
        self.label(ID_VOLUME_LABEL, "直播音量", 38.0, 268.0, 100.0, 24.0, false)?;
        self.trackbar(ID_VOLUME, 150.0, 264.0, 230.0, 32.0)?;
        self.label(ID_VOLUME_VALUE, "100%", 388.0, 268.0, 50.0, 24.0, false)?;
        self.checkbox(ID_MUTE, "静音", 150.0, 302.0, 90.0, 24.0)?;

        self.group(ID_TX_GROUP, "发送设置", 20.0, 118.0, 440.0, 190.0)?;
        self.label(
            ID_HOST_LABEL,
            "游戏电脑 IP",
            38.0,
            148.0,
            100.0,
            24.0,
            false,
        )?;
        self.edit(ID_HOST, "192.168.1.100", 150.0, 145.0, 286.0, 26.0, false)?;
        self.label(
            ID_TARGET_PORT_LABEL,
            "目标端口",
            38.0,
            187.0,
            100.0,
            24.0,
            false,
        )?;
        self.edit(ID_TARGET_PORT, "47120", 150.0, 184.0, 90.0, 26.0, true)?;
        self.label(
            ID_CAPTURE_LABEL,
            "采集设备",
            38.0,
            226.0,
            100.0,
            24.0,
            false,
        )?;
        self.combo(ID_CAPTURE_DEVICE, 150.0, 223.0, 286.0, 160.0)?;

        self.label(ID_STATUS, "状态：未启动", 24.0, 438.0, 430.0, 24.0, false)?;
        self.label(ID_NOTICE, "", 24.0, 466.0, 430.0, 42.0, false)?;
        self.button(ID_START, "启动接收", 24.0, 530.0, 130.0, 32.0)?;
        self.button(ID_SAVE, "保存设置", 330.0, 530.0, 130.0, 32.0)?;

        self.fill_devices();
        self.fill_buffers();
        unsafe {
            let _ = SendMessageW(
                self.ctrl(ID_VOLUME),
                TBM_SETRANGE,
                Some(WPARAM(1)),
                Some(LPARAM((100 << 16) as isize)),
            );
            let _ = SendMessageW(
                self.ctrl(ID_VOLUME),
                TBM_SETPOS,
                Some(WPARAM(1)),
                Some(LPARAM(100)),
            );
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn make(
        &self,
        class: PCWSTR,
        text: PCWSTR,
        style: WINDOW_STYLE,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        id: i32,
    ) -> Result<HWND, String> {
        let control = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                class,
                text,
                WS_CHILD | WS_VISIBLE | style,
                self.s(x),
                self.s(y),
                self.s(w),
                self.s(h),
                Some(self.hwnd),
                Some(HMENU(id as isize as *mut c_void)),
                None,
                None,
            )
        }
        .map_err(|error| error.to_string())?;
        let font = if id == ID_TITLE {
            self.title_font
        } else {
            self.font
        };
        unsafe {
            SendMessageW(
                control,
                WM_SETFONT,
                Some(WPARAM(font.0 as usize)),
                Some(LPARAM(1)),
            );
        }
        Ok(control)
    }

    #[allow(clippy::too_many_arguments)]
    fn label(
        &self,
        id: i32,
        text: &str,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        title: bool,
    ) -> Result<(), String> {
        let wide = to_wide(text);
        let _ = title;
        self.make(
            w!("STATIC"),
            PCWSTR(wide.as_ptr()),
            WINDOW_STYLE(0),
            x,
            y,
            w,
            h,
            id,
        )?;
        Ok(())
    }

    fn radio(&self, id: i32, text: &str, x: f32, y: f32, w: f32, h: f32) -> Result<(), String> {
        let wide = to_wide(text);
        self.make(
            w!("BUTTON"),
            PCWSTR(wide.as_ptr()),
            ws(BS_AUTORADIOBUTTON) | WS_TABSTOP,
            x,
            y,
            w,
            h,
            id,
        )?;
        Ok(())
    }

    fn group(&self, id: i32, text: &str, x: f32, y: f32, w: f32, h: f32) -> Result<(), String> {
        let wide = to_wide(text);
        self.make(
            w!("BUTTON"),
            PCWSTR(wide.as_ptr()),
            ws(BS_GROUPBOX),
            x,
            y,
            w,
            h,
            id,
        )?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn edit(
        &self,
        id: i32,
        text: &str,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        number: bool,
    ) -> Result<(), String> {
        let wide = to_wide(text);
        let style = WS_BORDER
            | ws(ES_AUTOHSCROLL)
            | WS_TABSTOP
            | if number {
                ws(ES_NUMBER)
            } else {
                WINDOW_STYLE(0)
            };
        self.make(w!("EDIT"), PCWSTR(wide.as_ptr()), style, x, y, w, h, id)?;
        Ok(())
    }

    fn combo(&self, id: i32, x: f32, y: f32, w: f32, h: f32) -> Result<(), String> {
        self.make(
            w!("COMBOBOX"),
            PCWSTR::null(),
            ws(CBS_DROPDOWNLIST) | WS_VSCROLL | WS_TABSTOP,
            x,
            y,
            w,
            h,
            id,
        )?;
        Ok(())
    }

    fn trackbar(&self, id: i32, x: f32, y: f32, w: f32, h: f32) -> Result<(), String> {
        self.make(
            w!("msctls_trackbar32"),
            PCWSTR::null(),
            WINDOW_STYLE(TBS_NOTICKS) | WS_TABSTOP,
            x,
            y,
            w,
            h,
            id,
        )?;
        Ok(())
    }

    fn checkbox(&self, id: i32, text: &str, x: f32, y: f32, w: f32, h: f32) -> Result<(), String> {
        let wide = to_wide(text);
        self.make(
            w!("BUTTON"),
            PCWSTR(wide.as_ptr()),
            ws(BS_AUTOCHECKBOX) | WS_TABSTOP,
            x,
            y,
            w,
            h,
            id,
        )?;
        Ok(())
    }

    fn button(&self, id: i32, text: &str, x: f32, y: f32, w: f32, h: f32) -> Result<(), String> {
        let wide = to_wide(text);
        self.make(
            w!("BUTTON"),
            PCWSTR(wide.as_ptr()),
            ws(BS_PUSHBUTTON) | WS_TABSTOP,
            x,
            y,
            w,
            h,
            id,
        )?;
        Ok(())
    }

    fn fill_buffers(&self) {
        let combo = self.ctrl(ID_BUFFER);
        for ms in [40u32, 60, 80, 120, 200] {
            let text = to_wide(&format!("{ms} ms"));
            let index = unsafe {
                SendMessageW(
                    combo,
                    CB_ADDSTRING,
                    Some(WPARAM(0)),
                    Some(LPARAM(text.as_ptr() as isize)),
                )
            }
            .0;
            unsafe {
                SendMessageW(
                    combo,
                    CB_SETITEMDATA,
                    Some(WPARAM(index as usize)),
                    Some(LPARAM(ms as isize)),
                );
            }
        }
    }

    fn fill_devices(&self) {
        for id in [ID_DEVICE, ID_CAPTURE_DEVICE] {
            let combo = self.ctrl(id);
            let default = to_wide("系统默认播放设备");
            unsafe {
                SendMessageW(
                    combo,
                    CB_ADDSTRING,
                    Some(WPARAM(0)),
                    Some(LPARAM(default.as_ptr() as isize)),
                );
            }
            for device in &self.devices {
                let text = to_wide(&device.name);
                unsafe {
                    SendMessageW(
                        combo,
                        CB_ADDSTRING,
                        Some(WPARAM(0)),
                        Some(LPARAM(text.as_ptr() as isize)),
                    );
                }
            }
        }
    }

    fn apply_config(&mut self) {
        self.check_role(self.config.role);
        self.set_text(ID_PORT, &self.config.receiver.port.to_string());
        self.set_text(ID_HOST, &self.config.sender.host);
        self.set_text(ID_TARGET_PORT, &self.config.sender.port.to_string());
        self.select_buffer(self.config.receiver.buffer_ms);
        self.select_device(ID_DEVICE, self.config.receiver.device.as_deref());
        self.select_device(ID_CAPTURE_DEVICE, self.config.sender.device.as_deref());
        let position = (self.config.receiver.volume.clamp(0.0, 1.0) * 100.0).round() as isize;
        unsafe {
            let _ = SendMessageW(
                self.ctrl(ID_VOLUME),
                TBM_SETPOS,
                Some(WPARAM(1)),
                Some(LPARAM(position)),
            );
            let _ = SendMessageW(
                self.ctrl(ID_MUTE),
                BM_SETCHECK,
                Some(WPARAM(if self.config.receiver.muted { 1 } else { 0 })),
                Some(LPARAM(0)),
            );
        }
        self.engine.set_role(self.config.role);
        self.show_role(self.config.role);
        self.volume_label(position as u32);
    }

    fn select_buffer(&self, ms: u32) {
        let combo = self.ctrl(ID_BUFFER);
        let count = unsafe { SendMessageW(combo, CB_GETCOUNT, None, None) }.0 as usize;
        for index in 0..count {
            let value = unsafe {
                SendMessageW(combo, CB_GETITEMDATA, Some(WPARAM(index)), Some(LPARAM(0)))
            }
            .0 as u32;
            if value == ms {
                unsafe {
                    let _ = SendMessageW(combo, CB_SETCURSEL, Some(WPARAM(index)), Some(LPARAM(0)));
                }
                return;
            }
        }
        unsafe {
            let _ = SendMessageW(combo, CB_SETCURSEL, Some(WPARAM(1)), Some(LPARAM(0)));
        }
    }

    fn select_device(&self, id: i32, wanted: Option<&str>) {
        let combo = self.ctrl(id);
        let index = wanted
            .and_then(|wanted| self.devices.iter().position(|device| device.id == wanted))
            .map(|index| index + 1)
            .unwrap_or(0);
        unsafe {
            let _ = SendMessageW(combo, CB_SETCURSEL, Some(WPARAM(index)), Some(LPARAM(0)));
        }
    }

    fn selected_device(&self, id: i32) -> Option<String> {
        let combo = self.ctrl(id);
        let index = unsafe { SendMessageW(combo, CB_GETCURSEL, None, None) }.0;
        if index <= 0 {
            return None;
        }
        self.devices
            .get(index as usize - 1)
            .map(|device| device.id.clone())
    }

    fn selected_buffer(&self) -> u32 {
        let combo = self.ctrl(ID_BUFFER);
        let index = unsafe { SendMessageW(combo, CB_GETCURSEL, None, None) }.0;
        if index < 0 {
            return 60;
        }
        let value = unsafe {
            SendMessageW(
                combo,
                CB_GETITEMDATA,
                Some(WPARAM(index as usize)),
                Some(LPARAM(0)),
            )
        }
        .0 as u32;
        if value == 0 { 60 } else { value }
    }

    fn text(&self, id: i32) -> String {
        let control = self.ctrl(id);
        let mut buffer = [0u16; 512];
        let length = unsafe { GetWindowTextW(control, &mut buffer) };
        String::from_utf16_lossy(&buffer[..length.max(0) as usize])
    }

    fn set_text(&self, id: i32, text: &str) {
        let wide = to_wide(text);
        unsafe {
            let _ = SetWindowTextW(self.ctrl(id), PCWSTR(wide.as_ptr()));
        }
    }

    fn set_enabled(&self, id: i32, enabled: bool) {
        unsafe {
            let _ = SendMessageW(
                self.ctrl(id),
                WM_ENABLE,
                Some(WPARAM(if enabled { 1 } else { 0 })),
                None,
            );
        }
    }

    fn checked(&self, id: i32) -> bool {
        unsafe { SendMessageW(self.ctrl(id), BM_GETCHECK, None, None).0 == 1 }
    }

    fn volume_label(&self, percent: u32) {
        self.set_text(ID_VOLUME_VALUE, &format!("{percent}%"));
    }

    fn check_role(&self, role: Role) {
        for (id, checked) in [
            (ID_ROLE_RECEIVE, role == Role::Receive),
            (ID_ROLE_SEND, role == Role::Send),
        ] {
            unsafe {
                let _ = SendMessageW(
                    self.ctrl(id),
                    BM_SETCHECK,
                    Some(WPARAM(if checked { 1 } else { 0 })),
                    Some(LPARAM(0)),
                );
            }
        }
    }

    fn show_role(&self, role: Role) {
        for id in RX_CONTROLS {
            let _ = unsafe {
                ShowWindow(
                    self.ctrl(*id),
                    if role == Role::Receive {
                        SW_SHOW
                    } else {
                        SW_HIDE
                    },
                )
            };
        }
        for id in TX_CONTROLS {
            let _ = unsafe {
                ShowWindow(
                    self.ctrl(*id),
                    if role == Role::Send { SW_SHOW } else { SW_HIDE },
                )
            };
        }
    }

    fn collect_config(&self) -> Result<Config, String> {
        let role = if self.checked(ID_ROLE_SEND) {
            Role::Send
        } else {
            Role::Receive
        };
        let port = if role == Role::Receive {
            let port = self
                .text(ID_PORT)
                .trim()
                .parse::<u16>()
                .map_err(|_| "监听端口必须是 1–65535 的数字".to_owned())?;
            if port == 0 {
                return Err("监听端口不能是 0".to_owned());
            }
            port
        } else {
            self.config.receiver.port
        };
        let target_port = if role == Role::Send {
            let port = self
                .text(ID_TARGET_PORT)
                .trim()
                .parse::<u16>()
                .map_err(|_| "目标端口必须是 1–65535 的数字".to_owned())?;
            if port == 0 {
                return Err("目标端口不能是 0".to_owned());
            }
            port
        } else {
            self.config.sender.port
        };
        let host = self.text(ID_HOST).trim().to_owned();
        if role == Role::Send && host.is_empty() {
            return Err("请填写游戏电脑的 IP 或主机名".to_owned());
        }
        let volume =
            unsafe { SendMessageW(self.ctrl(ID_VOLUME), TBM_GETPOS, None, None).0 as f32 / 100.0 };
        Ok(Config {
            role,
            receiver: super::config::ReceiverConfig {
                port,
                device: self.selected_device(ID_DEVICE),
                buffer_ms: self.selected_buffer(),
                volume,
                muted: self.checked(ID_MUTE),
            },
            sender: super::config::SenderConfig {
                host,
                port: target_port,
                device: self.selected_device(ID_CAPTURE_DEVICE),
            },
        })
    }

    fn start_current(&mut self) {
        let config = match self.collect_config() {
            Ok(config) => config,
            Err(why) => {
                self.notice = Some(why);
                self.update_ui();
                return;
            }
        };
        self.config = config.clone();
        self.engine.set_role(config.role);
        self.engine.volume().set_gain(config.receiver.volume);
        self.engine.volume().set_muted(config.receiver.muted);
        let settings = match config.role {
            Role::Receive => RunSettings::Receive {
                port: config.receiver.port,
                device: config.receiver.device.clone(),
                buffer_ms: config.receiver.buffer_ms,
            },
            Role::Send => RunSettings::Send {
                host: config.sender.host.clone(),
                port: config.sender.port,
                device: config.sender.device.clone(),
            },
        };
        self.notice = None;
        if let Err(why) = self.engine.start(settings, self.hwnd) {
            self.notice = Some(why);
        }
        self.update_ui();
    }

    fn toggle_start(&mut self) {
        if self.engine.is_running() {
            self.engine.stop();
        } else {
            self.start_current();
        }
        self.update_ui();
    }

    fn save(&mut self) {
        match self.collect_config() {
            Ok(config) => {
                self.config = config;
                match self.config.save() {
                    Ok(()) => self.notice = Some("设置已保存到程序目录的 config.ini".to_owned()),
                    Err(why) => self.notice = Some(why),
                }
            }
            Err(why) => self.notice = Some(why),
        }
        self.update_ui();
    }

    fn update_ui(&mut self) {
        let _ = self.engine.poll();
        let snapshot = self.engine.snapshot();
        self.status_error = snapshot.error.is_some();
        let text = if let Some(error) = &snapshot.error {
            format!("状态：错误 — {error}")
        } else if !self.engine.is_running() {
            if let Some(notice) = &self.notice {
                format!("状态：{notice}")
            } else {
                format!("状态：{}", snapshot.detail)
            }
        } else {
            let elapsed = snapshot
                .elapsed
                .map(|duration| {
                    let seconds = duration.as_secs();
                    format!("  ·  {:02}:{:02}", seconds / 60, seconds % 60)
                })
                .unwrap_or_default();
            format!("状态：{}{}", snapshot.detail, elapsed)
        };
        if text != self.last_status {
            self.set_text(ID_STATUS, &text);
            self.last_status = text;
        }
        let notice = self.notice.as_deref().unwrap_or("");
        if notice != self.last_notice {
            self.set_text(ID_NOTICE, notice);
            self.last_notice = notice.to_owned();
        }
        let running = self.engine.is_running();
        let start = if running {
            match self.engine.role() {
                Role::Receive => "停止接收",
                Role::Send => "停止发送",
            }
        } else {
            match self.engine.role() {
                Role::Receive => "启动接收",
                Role::Send => "启动发送",
            }
        };
        if start != self.last_start {
            self.set_text(ID_START, start);
            self.last_start = start.to_owned();
        }
        let muted = self.engine.volume().muted();
        if self.last_muted != Some(muted) {
            unsafe {
                let _ = SendMessageW(
                    self.ctrl(ID_MUTE),
                    BM_SETCHECK,
                    Some(WPARAM(if muted { 1 } else { 0 })),
                    Some(LPARAM(0)),
                );
            }
            self.last_muted = Some(muted);
        }
        if self.last_running != Some(running) {
            for id in [
                ID_ROLE_RECEIVE,
                ID_ROLE_SEND,
                ID_PORT,
                ID_DEVICE,
                ID_BUFFER,
                ID_HOST,
                ID_TARGET_PORT,
                ID_CAPTURE_DEVICE,
            ] {
                self.set_enabled(id, !running);
            }
            self.set_enabled(ID_VOLUME, true);
            self.set_enabled(ID_MUTE, true);
            self.set_enabled(ID_START, true);
            self.last_running = Some(running);
        }
        self.update_tray(&snapshot);
    }

    fn update_tray(&mut self, snapshot: &Snapshot) {
        if !self.tray_added {
            return;
        }
        let tip = format!("LanAudio V0.3 — {}", snapshot.detail);
        if tip == self.last_tip {
            return;
        }
        let mut data = self.tray_data();
        data.uFlags = NIF_TIP | NIF_SHOWTIP;
        copy_wide(&mut data.szTip, &tip);
        if unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) }.0 != 0 {
            self.last_tip = tip;
        }
    }

    fn tray_data(&self) -> NOTIFYICONDATAW {
        let mut data = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: 1,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP,
            uCallbackMessage: WM_TRAY,
            hIcon: self.icon,
            ..Default::default()
        };
        copy_wide(&mut data.szTip, "LanAudio V0.3");
        data
    }

    fn add_tray(&mut self) -> Result<(), String> {
        let data = self.tray_data();
        if unsafe { Shell_NotifyIconW(NIM_ADD, &data) }.0 == 0 {
            return Err("cannot add the notification-area icon".to_owned());
        }
        let mut version = data;
        version.Anonymous.uVersion = NOTIFYICON_VERSION_4;
        let _ = unsafe { Shell_NotifyIconW(NIM_SETVERSION, &version) };
        self.tray_added = true;
        self.last_tip = "LanAudio V0.3".to_owned();
        Ok(())
    }

    fn remove_tray(&mut self) {
        if !self.tray_added {
            return;
        }
        let data = self.tray_data();
        let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &data) };
        self.tray_added = false;
    }

    fn show_window(&mut self) {
        let _ = unsafe { ShowWindow(self.hwnd, SW_SHOW) };
        let _ = unsafe { SetForegroundWindow(self.hwnd) };
        let _ = unsafe { SetTimer(Some(self.hwnd), TIMER_ID, 1_000, None) };
        self.update_ui();
    }

    fn hide_window(&mut self) {
        let _ = unsafe { ShowWindow(self.hwnd, SW_HIDE) };
        let _ = unsafe { KillTimer(Some(self.hwnd), TIMER_ID) };
    }

    fn tray_message(&mut self, wparam: WPARAM, lparam: LPARAM) {
        let event = (lparam.0 & 0xffff) as u32;
        let x = (wparam.0 & 0xffff) as u16 as i16 as i32;
        let y = ((wparam.0 >> 16) & 0xffff) as u16 as i16 as i32;
        match event {
            WM_LBUTTONUP | WM_LBUTTONDBLCLK | NIN_SELECT => self.show_window(),
            WM_RBUTTONUP | WM_CONTEXTMENU => self.show_menu(x, y),
            _ => {}
        }
    }

    fn show_menu(&mut self, x: i32, y: i32) {
        let (x, y) = if x == 0 && y == 0 {
            let mut point = POINT::default();
            unsafe {
                let _ = GetCursorPos(&mut point);
            }
            (point.x, point.y)
        } else {
            (x, y)
        };
        let menu = match unsafe { CreatePopupMenu() } {
            Ok(menu) => menu,
            Err(_) => return,
        };
        let _ = self.engine.poll();
        let snapshot = self.engine.snapshot();
        let status = to_wide(&format!("状态：{}", snapshot.detail));
        let _ = unsafe { AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, PCWSTR(status.as_ptr())) };
        let _ = unsafe { AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null()) };
        let open = to_wide("打开设置");
        let _ = unsafe { AppendMenuW(menu, MF_STRING, MENU_OPEN as usize, PCWSTR(open.as_ptr())) };
        let start = to_wide(if self.engine.is_running() {
            "停止"
        } else {
            "启动"
        });
        let _ = unsafe {
            AppendMenuW(
                menu,
                MF_STRING,
                if self.engine.is_running() {
                    MENU_STOP as usize
                } else {
                    MENU_START as usize
                },
                PCWSTR(start.as_ptr()),
            )
        };
        if self.engine.role() == Role::Receive {
            let muted = self.engine.volume().muted();
            let text = to_wide(if muted { "取消静音" } else { "静音" });
            let _ = unsafe {
                AppendMenuW(
                    menu,
                    MF_STRING | if muted { MF_CHECKED } else { MF_STRING },
                    MENU_MUTE as usize,
                    PCWSTR(text.as_ptr()),
                )
            };
        }
        let _ = unsafe { AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null()) };
        let exit = to_wide("退出");
        let _ = unsafe { AppendMenuW(menu, MF_STRING, MENU_EXIT as usize, PCWSTR(exit.as_ptr())) };
        let _ = unsafe { SetForegroundWindow(self.hwnd) };
        let command = unsafe {
            TrackPopupMenu(
                menu,
                TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
                x,
                y,
                None,
                self.hwnd,
                None,
            )
        }
        .0 as i32;
        let _ = unsafe { DestroyMenu(menu) };
        let _ = unsafe { PostMessageW(Some(self.hwnd), WM_NULL, WPARAM(0), LPARAM(0)) };
        self.command(command);
    }

    fn command(&mut self, command: i32) {
        match command {
            MENU_OPEN => self.show_window(),
            MENU_START => self.start_current(),
            MENU_STOP => {
                self.engine.stop();
                self.update_ui();
            }
            MENU_MUTE => {
                let muted = self.engine.volume().toggle_muted();
                self.config.receiver.muted = muted;
                self.notice = None;
                self.update_ui();
            }
            MENU_EXIT => {
                let _ = unsafe { DestroyWindow(self.hwnd) };
            }
            _ => {}
        }
    }

    fn session_done(&mut self) {
        let result = self.engine.poll();
        if let Some(Err(why)) = result {
            self.notice = Some(why);
            self.show_window();
        }
        self.update_ui();
    }

    fn control_color(&self, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        let hdc = HDC(wparam.0 as *mut c_void);
        unsafe {
            let _ = SetBkMode(hdc, TRANSPARENT);
            let control = HWND(lparam.0 as *mut c_void);
            let error = self.status_error && GetDlgCtrlID(control) == ID_STATUS;
            let _ = SetTextColor(
                hdc,
                if error {
                    COLORREF(0x000000c0)
                } else {
                    COLORREF(0x00202020)
                },
            );
        }
        LRESULT(self.brush.0 as isize)
    }

    fn destroy(&mut self) {
        self.remove_tray();
        self.engine.shutdown();
        unsafe {
            let _ = DeleteObject(HGDIOBJ(self.font.0));
            let _ = DeleteObject(HGDIOBJ(self.title_font.0));
            let _ = DeleteObject(HGDIOBJ(self.brush.0));
        }
    }
}

unsafe extern "system" fn wndproc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let app = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut App;
    if app.is_null() {
        return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) };
    }
    let app = unsafe { &mut *app };
    match message {
        WM_COMMAND => {
            let id = (wparam.0 & 0xffff) as i32;
            match id {
                ID_ROLE_RECEIVE | ID_ROLE_SEND => {
                    if !app.engine.is_running() {
                        let role = if id == ID_ROLE_SEND {
                            Role::Send
                        } else {
                            Role::Receive
                        };
                        app.config.role = role;
                        app.engine.set_role(role);
                        app.check_role(role);
                        app.show_role(role);
                        app.update_ui();
                    }
                }
                ID_START => app.toggle_start(),
                ID_SAVE => app.save(),
                ID_MUTE => {
                    let muted = app.engine.volume().toggle_muted();
                    app.config.receiver.muted = muted;
                    app.update_ui();
                }
                ID_VOLUME => {
                    let position = unsafe {
                        SendMessageW(app.ctrl(ID_VOLUME), TBM_GETPOS, None, None).0 as u32
                    };
                    app.engine.volume().set_gain(position as f32 / 100.0);
                    app.volume_label(position);
                }
                MENU_OPEN => app.show_window(),
                MENU_START | MENU_STOP => app.toggle_start(),
                MENU_MUTE => {
                    let muted = app.engine.volume().toggle_muted();
                    app.config.receiver.muted = muted;
                    app.update_ui();
                }
                MENU_EXIT => {
                    let _ = unsafe { DestroyWindow(hwnd) };
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_HSCROLL => {
            let trackbar = app.ctrl(ID_VOLUME);
            if HWND(lparam.0 as *mut c_void) == trackbar {
                let position = unsafe { SendMessageW(trackbar, TBM_GETPOS, None, None) }.0 as u32;
                app.engine.volume().set_gain(position as f32 / 100.0);
                app.volume_label(position);
            }
            LRESULT(0)
        }
        WM_TIMER => {
            app.update_ui();
            LRESULT(0)
        }
        WM_CLOSE => {
            app.hide_window();
            LRESULT(0)
        }
        WM_DESTROY => {
            app.destroy();
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        WM_CTLCOLORSTATIC => app.control_color(wparam, lparam),
        WM_TRAY => {
            app.tray_message(wparam, lparam);
            LRESULT(0)
        }
        SESSION_DONE => {
            app.session_done();
            LRESULT(0)
        }
        _ if message == taskbar_created() => {
            app.tray_added = false;
            let _ = app.add_tray();
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

fn taskbar_created() -> u32 {
    static mut MESSAGE: u32 = 0;
    static INIT: std::sync::Once = std::sync::Once::new();
    unsafe {
        INIT.call_once(|| {
            MESSAGE = RegisterWindowMessageW(w!("TaskbarCreated"));
        });
        MESSAGE
    }
}

fn to_wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn copy_wide(destination: &mut [u16], text: &str) {
    let encoded: Vec<u16> = text.encode_utf16().collect();
    let count = encoded.len().min(destination.len().saturating_sub(1));
    destination[..count].copy_from_slice(&encoded[..count]);
    if let Some(last) = destination.get_mut(count) {
        *last = 0;
    }
}
