//! Windows startup registry helper (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run`).
use std::io;
use std::os::windows::ffi::OsStrExt;
use windows_sys::core::w;
use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegSetValueExW, HKEY_CURRENT_USER, KEY_SET_VALUE,
    REG_SZ,
};

pub fn sync_startup(enabled: bool) -> io::Result<()> {
    let exe = std::env::current_exe()?;
    if exe.as_os_str().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "empty exe path",
        ));
    }
    let mut quoted = vec![b'"' as u16];
    quoted.extend(exe.as_os_str().encode_wide());
    quoted.extend([b'"' as u16, 0]);
    let mut key = std::ptr::null_mut();
    // SAFETY: static UTF-16 names are NUL terminated and the quoted command
    // lives through RegSetValueExW. The handle is closed on both paths.
    unsafe {
        let status = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run"),
            0,
            KEY_SET_VALUE,
            &mut key,
        );
        if status != ERROR_SUCCESS {
            if !enabled && status == ERROR_FILE_NOT_FOUND {
                return Ok(());
            }
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        let result = if enabled {
            RegSetValueExW(
                key,
                w!("GifWalker"),
                0,
                REG_SZ,
                quoted.as_ptr().cast(),
                (quoted.len() * 2) as u32,
            )
        } else {
            RegDeleteValueW(key, w!("GifWalker"))
        };
        RegCloseKey(key);
        if result == ERROR_SUCCESS || (!enabled && result == ERROR_FILE_NOT_FOUND) {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(result as i32))
        }
    }
}
