//! Console-only `ctru-rs` input and dual-screen text shell driving [`crate::app::App`] (#624,
//! #731).
//!
//! Uses only APIs verified against `rust3ds/ctru-rs` at pinned commit
//! `618776d02995444b00b84a5518240f16ea9c2c5e`. Built in CI's `threeds-console` job; not run on a
//! real 3DS console yet.

use crate::app::{
    App, AppConfig, AppPaths, ConsoleBackend, ConsoleTitleEntry, NextcloudField, PadButton,
    ScreenText, Screens, StepControl,
};
use crate::ctr_am::CtrTarget;
use crate::ctr_fs::CtrConsole;
use crate::http::CurlTransport;
use crate::install::InstallTarget;
use crate::skip;
use crate::sync::{ArchiveKind, Console as SyncConsole, ConsoleCloud};
use ctru::applets::swkbd::{
    Button as SwkbdButton, ButtonConfig, Filters, Kind, PasswordMode, SoftwareKeyboard, ValidInput,
};
use ctru::prelude::*;
use ctru::services::romfs::RomFS;
use ctru_sys::{amExit, amInit, AM_GetTitleCount, AM_GetTitleList, MEDIATYPE_SD, R_FAILED};
use save_relay::error::Error;
use save_relay::http::Transport;
use save_relay::stamp::{self, Clock};
use save_relay::threeds::layout::{TitleId, APPLICATION_HIGH};
use std::io::Write;
use std::sync::Arc;
use std::time::Duration;
use zeroize::Zeroize;

/// Console hardware implementation of [`ConsoleBackend`].
struct HorizonBackend {
    transport: Option<Arc<CurlTransport>>,
    fs_console: CtrConsole,
    am_target: Option<CtrTarget>,
}

impl HorizonBackend {
    /// Initialize libcurl TLS transport, FSUSER archive access, and the `am:net`/`am:u` install target.
    fn new() -> Self {
        let ua = format!("save-relay-3ds/{}", env!("CARGO_PKG_VERSION"));
        let transport = CurlTransport::new(&ua).ok().map(Arc::new);
        let am_target = CtrTarget::new().ok();
        Self {
            transport,
            fs_console: CtrConsole,
            am_target,
        }
    }
}

impl ConsoleBackend for HorizonBackend {
    /// Return the wall-clock Unix timestamp provider (`stamp::now`).
    fn clock(&self) -> Clock {
        stamp::now
    }

    /// Block the current thread for `secs` seconds between OAuth device-code polls.
    fn sleep(&self, secs: u64) {
        std::thread::sleep(Duration::from_secs(secs));
    }

    /// Return the shared `CurlTransport` handle, or `Error::Unreachable` if Wi-Fi/TLS failed to start.
    fn transport_for(&self, _cloud: ConsoleCloud) -> save_relay::Result<Arc<dyn Transport>> {
        match &self.transport {
            Some(t) => Ok(t.clone()),
            None => Err(Error::Unreachable(
                "Wi-Fi or TLS transport could not start".into(),
            )),
        }
    }

    /// Enumerate SD-installed 3DS application titles with readable save archives (plus skipped titles) and probe default extdata.
    fn list_titles(&self) -> Vec<ConsoleTitleEntry> {
        let mut out = Vec::new();
        for id in list_sd_application_titles() {
            let name = format!("Title {:08X}", id as u32);
            if skip::skipped(id).is_some() {
                out.push(ConsoleTitleEntry {
                    title_id: id,
                    name,
                    extdata_ids: Vec::new(),
                });
                continue;
            }
            if self
                .fs_console
                .open(ArchiveKind::SaveData { title_id: id })
                .is_err()
            {
                continue;
            }
            let mut extdata_ids = Vec::new();
            if let Ok(tid) = TitleId::new(id) {
                if let Some(default_ext) = tid.default_extdata() {
                    let raw = u64::from(default_ext.value());
                    if self
                        .fs_console
                        .open(ArchiveKind::ExtData { extdata_id: raw })
                        .is_ok()
                    {
                        extdata_ids.push(raw);
                    }
                }
            }
            out.push(ConsoleTitleEntry {
                title_id: id,
                name,
                extdata_ids,
            });
        }
        out
    }

    /// Return the FSUSER save and extdata archive opener (`CtrConsole`).
    fn console(&self) -> &dyn SyncConsole {
        &self.fs_console
    }

    /// Return the console's SD CIA install target (`CtrTarget`), or `Error::Io` if AM failed to initialize.
    fn install_target(&mut self) -> save_relay::Result<&mut dyn InstallTarget> {
        match self.am_target.as_mut() {
            Some(target) => Ok(target),
            None => Err(Error::Io("AM install service unavailable".into())),
        }
    }
}

/// Enumerates SD-installed application title IDs via `AM_GetTitleCount` and `AM_GetTitleList`.
fn list_sd_application_titles() -> Vec<u64> {
    // SAFETY: amInit is reference-counted in libctru and paired with amExit before returning.
    if R_FAILED(unsafe { amInit() }) {
        return Vec::new();
    }
    let ids = (|| {
        let mut count: u32 = 0;
        // SAFETY: `count` is a valid out pointer.
        if R_FAILED(unsafe { AM_GetTitleCount(MEDIATYPE_SD as _, &mut count) }) || count == 0 {
            return Vec::new();
        }
        let mut buf = vec![0u64; count as usize];
        let mut read: u32 = 0;
        // SAFETY: `buf` has capacity `count`; `read` is a valid out pointer.
        if R_FAILED(unsafe {
            AM_GetTitleList(&mut read, MEDIATYPE_SD as _, count, buf.as_mut_ptr())
        }) {
            return Vec::new();
        }
        buf.truncate(read as usize);
        buf.retain(|&id| (id >> 32) as u32 == APPLICATION_HIGH);
        buf.sort_unstable();
        buf
    })();
    // SAFETY: paired with successful amInit above.
    unsafe { amExit() };
    ids
}

/// Select `console`, clear its text buffer, and print each 1-indexed row of `screen`.
fn draw_console(console: &Console<'_>, screen: &ScreenText) {
    console.select();
    console.clear();
    for (row, line) in screen.lines.iter().enumerate() {
        print!("\x1b[{};1H{}", row + 1, line);
    }
    let _ = std::io::stdout().flush();
}

/// Render both the 50x30 top text screen and 40x30 bottom text screen.
fn draw_screens(top: &Console<'_>, bottom: &Console<'_>, screens: &Screens) {
    draw_console(top, &screens.top);
    draw_console(bottom, &screens.bottom);
}

/// Open the 3DS system software keyboard in masked password mode to collect a Dropbox authorization code.
fn prompt_auth_code(apt: &Apt, gfx: &Gfx) -> Option<String> {
    let mut keyboard = SoftwareKeyboard::new(Kind::Normal, ButtonConfig::LeftRight);
    keyboard.set_max_text_len(256);
    // `set_max_text_len` sets `FixedLen` in ctru-rs 0.7.1, so restore `NotEmptyNotBlank` after it.
    keyboard.set_validation(ValidInput::NotEmptyNotBlank, Filters::empty());
    keyboard.set_password_mode(PasswordMode::HideDelay);
    keyboard.set_hint_text(Some("Dropbox code"));
    match keyboard.launch(apt, gfx) {
        Ok((text, SwkbdButton::Right)) => Some(text),
        _ => None,
    }
}

/// Open the software keyboard for one field of the Nextcloud sign-in, masked for the password.
fn prompt_nextcloud(apt: &Apt, gfx: &Gfx, field: NextcloudField) -> Option<String> {
    let mut keyboard = SoftwareKeyboard::new(Kind::Normal, ButtonConfig::LeftRight);
    keyboard.set_max_text_len(256);
    // As in `prompt_auth_code`: set after the length.
    keyboard.set_validation(ValidInput::NotEmptyNotBlank, Filters::empty());
    keyboard.set_hint_text(Some(match field {
        NextcloudField::Server => "https://cloud.example.org",
        NextcloudField::User => "Nextcloud user name",
        NextcloudField::Password => "App password",
    }));
    if field == NextcloudField::Password {
        keyboard.set_password_mode(PasswordMode::HideDelay);
    }
    match keyboard.launch(apt, gfx) {
        Ok((text, SwkbdButton::Right)) => Some(text),
        _ => None,
    }
}

/// Translate newly pressed `ctru` `KeyPad` bits into a single logical `PadButton` action.
fn map_keys(down: KeyPad) -> Option<PadButton> {
    if down.intersects(KeyPad::UP) {
        Some(PadButton::Up)
    } else if down.intersects(KeyPad::DOWN) {
        Some(PadButton::Down)
    } else if down.intersects(KeyPad::LEFT) {
        Some(PadButton::Left)
    } else if down.intersects(KeyPad::RIGHT) {
        Some(PadButton::Right)
    } else if down.contains(KeyPad::A) {
        Some(PadButton::A)
    } else if down.contains(KeyPad::B) {
        Some(PadButton::B)
    } else if down.contains(KeyPad::X) {
        Some(PadButton::X)
    } else if down.contains(KeyPad::Y) {
        Some(PadButton::Y)
    } else if down.contains(KeyPad::L) {
        Some(PadButton::L)
    } else if down.contains(KeyPad::R) {
        Some(PadButton::R)
    } else if down.contains(KeyPad::SELECT) {
        Some(PadButton::Select)
    } else {
        None
    }
}

/// Entry point of the 3DS homebrew app (`save-relay-3ds`).
pub fn run() {
    let apt = Apt::new().expect("APT service");
    let gfx = Gfx::new().expect("GFX service");
    let mut hid = Hid::new().expect("HID service");
    let _romfs = RomFS::new().ok();
    let _soc = Soc::new().ok();

    let top_console = Console::new(gfx.top_screen.borrow_mut());
    let bottom_console = Console::new(gfx.bottom_screen.borrow_mut());

    let mut backend = HorizonBackend::new();
    let mut app = App::new(AppPaths::sdmc(), AppConfig::default(), &mut backend);
    let mut dirty = true;

    while apt.main_loop() {
        if dirty {
            let screens = app.render();
            draw_screens(&top_console, &bottom_console, &screens);
            dirty = false;
        }

        hid.scan_input();
        let down = hid.keys_down();
        if down.contains(KeyPad::START) {
            break;
        }

        if app.is_dropbox_signin_open() && down.contains(KeyPad::Y) {
            if let Some(mut code) = prompt_auth_code(&apt, &gfx) {
                app.set_auth_code(&code);
                code.zeroize();
            }
            dirty = true;
            gfx.wait_for_vblank();
            continue;
        }

        if let Some(field) = app.nextcloud_field().filter(|_| down.contains(KeyPad::Y)) {
            if let Some(mut text) = prompt_nextcloud(&apt, &gfx, field) {
                app.set_nextcloud_field(&text);
                text.zeroize();
            }
            dirty = true;
            gfx.wait_for_vblank();
            continue;
        }

        if let Some(button) = map_keys(down) {
            app.handle_button_with(button, &mut backend, &mut |progress_screens| {
                draw_screens(&top_console, &bottom_console, progress_screens);
                hid.scan_input();
                if !apt.main_loop() || hid.keys_down().contains(KeyPad::B) {
                    StepControl::Cancel
                } else {
                    StepControl::Continue
                }
            });
            dirty = true;
        }

        gfx.wait_for_vblank();
    }
}

/// POSIX `fchown` stub missing from devkitARM's `libsysbase` (which provides `fchmod` but not
/// `fchown`). `craft-atomic` references `std::os::unix::fs::fchown` on Unix-family targets and
/// falls back cleanly when `fchown` reports `ENOSYS`.
///
/// # Safety
/// Sets thread-local `errno` via `ctru_sys::__errno()`.
#[no_mangle]
pub unsafe extern "C" fn fchown(
    fd: libc::c_int,
    _owner: libc::uid_t,
    _group: libc::gid_t,
) -> libc::c_int {
    *ctru_sys::__errno() = if fd < 0 { libc::EBADF } else { libc::ENOSYS };
    -1
}
