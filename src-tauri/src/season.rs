//! Christmas hat on the logo from 1 December to 6 January, then back to the
//! normal one. Covers the tray icon, the widget's logo and TakeOff's window
//! icons. The taskbar / Start menu / shortcut icon comes from the installed
//! exe and can't change by date.
//!
//! TakeOff runs for weeks without restarting, so this is re-checked hourly,
//! not just at startup.

use tauri::{Emitter, Manager};

/// 1 Dec – 6 Jan inclusive, by the PC's local date.
pub fn is_holiday_season() -> bool {
    let (month, day) = local_month_day();
    in_season(month, day)
}

fn in_season(month: u32, day: u32) -> bool {
    month == 12 || (month == 1 && day <= 6)
}

pub fn tray_icon(holiday: bool) -> tauri::image::Image<'static> {
    if holiday { tauri::include_image!("icons/tray-xmas.png") } else { tauri::include_image!("icons/32x32.png") }
}

pub fn window_icon(holiday: bool) -> tauri::image::Image<'static> {
    if holiday { tauri::include_image!("icons/icon-xmas.png") } else { tauri::include_image!("icons/icon.png") }
}

/// Puts the right icon on the tray, every open window and the widget logo.
pub fn apply(app: &tauri::AppHandle, holiday: bool) {
    if let Some(tray) = app.tray_by_id("main-tray") {
        let _ = tray.set_icon(Some(tray_icon(holiday)));
    }
    for w in app.webview_windows().values() {
        let _ = w.set_icon(window_icon(holiday));
    }
    let _ = app.emit("holiday-season-changed", holiday);
}

/// Hourly check, so the hat goes on and comes off without a restart.
pub fn watch(app: tauri::AppHandle) {
    std::thread::spawn(move || {
        let mut last = is_holiday_season();
        loop {
            std::thread::sleep(std::time::Duration::from_secs(3600));
            let now = is_holiday_season();
            if now != last {
                last = now;
                let app2 = app.clone();
                let _ = app.run_on_main_thread(move || apply(&app2, now));
            }
        }
    });
}

#[cfg(target_os = "windows")]
fn local_month_day() -> (u32, u32) {
    #[repr(C)]
    struct SystemTime { year: u16, month: u16, dow: u16, day: u16, hour: u16, min: u16, sec: u16, ms: u16 }
    extern "system" { fn GetLocalTime(t: *mut SystemTime); }
    let mut t = SystemTime { year: 0, month: 0, dow: 0, day: 0, hour: 0, min: 0, sec: 0, ms: 0 };
    unsafe { GetLocalTime(&mut t); }
    (t.month as u32, t.day as u32)
}

#[cfg(not(target_os = "windows"))]
fn local_month_day() -> (u32, u32) {
    // glibc's struct tm; only the leading int fields are read.
    #[repr(C)]
    struct Tm { sec: i32, min: i32, hour: i32, mday: i32, mon: i32, year: i32, wday: i32, yday: i32, isdst: i32, gmtoff: i64, zone: *const u8 }
    extern "C" {
        fn time(t: *mut i64) -> i64;
        fn localtime_r(t: *const i64, out: *mut Tm) -> *mut Tm;
    }
    let mut tm = Tm { sec: 0, min: 0, hour: 0, mday: 0, mon: 0, year: 0, wday: 0, yday: 0, isdst: 0, gmtoff: 0, zone: std::ptr::null() };
    unsafe {
        let now = time(std::ptr::null_mut());
        if localtime_r(&now, &mut tm).is_null() { return (0, 0); }
    }
    (tm.mon as u32 + 1, tm.mday as u32)
}

#[cfg(test)]
mod tests {
    use super::in_season;

    #[test]
    fn season_runs_dec_1_to_jan_6() {
        assert!(!in_season(11, 30));
        assert!(in_season(12, 1));
        assert!(in_season(12, 25));
        assert!(in_season(12, 31));
        assert!(in_season(1, 1));
        assert!(in_season(1, 6));
        assert!(!in_season(1, 7));
        assert!(!in_season(7, 4));
    }
}
