use std::ffi::OsString;
use std::marker::PhantomData;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::Path;
use std::ptr;

use windows::Win32::Foundation::{
    APPMODEL_ERROR_NO_APPLICATION, CloseHandle, ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, HANDLE,
    PROPERTYKEY, S_FALSE, S_OK,
};
use windows::Win32::Media::Audio::IMMDevice;
use windows::Win32::Storage::Packaging::Appx::GetApplicationUserModelId;
use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PropVariantClear};
use windows::Win32::System::Com::{
    COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize, STGM_READ,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_SET_VALUE, REG_BINARY, REG_DWORD,
    REG_EXPAND_SZ, REG_OPTION_NON_VOLATILE, REG_SZ, REG_VALUE_TYPE, RegCloseKey, RegCreateKeyExW,
    RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::System::Variant::VT_LPWSTR;
use windows::core::{Error, GUID, PCSTR, PCWSTR, PWSTR, Result};

/// Standard `PKEY_Device_FriendlyName` (`{a45c254e-df1c-4efd-8020-67d146a850e0}`, pid 14).
const PKEY_DEVICE_FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xa45c_254e_df1c_4efd_8020_67d1_46a8_50e0),
    pid: 14,
};

/// RAII guard for a COM multithreaded apartment on the current thread.
///
/// `!Send` and `!Sync` via `PhantomData<*mut ()>` so `CoUninitialize` is always
/// called on the exact thread that called `CoInitializeEx`.
pub struct ComGuard {
    _not_send_sync: PhantomData<*mut ()>,
}

impl ComGuard {
    pub fn init_mta() -> Result<Self> {
        // SAFETY: Passing null reserved pointer with `COINIT_MULTITHREADED` is valid
        // on any thread that has not initialized a conflicting COM apartment.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr == S_OK || hr == S_FALSE {
            Ok(Self {
                _not_send_sync: PhantomData,
            })
        } else {
            Err(Error::from_hresult(hr))
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        // SAFETY: `ComGuard` is `!Send` and only constructed after a successful
        // `CoInitializeEx` returning `S_OK` or `S_FALSE`.
        unsafe {
            CoUninitialize();
        }
    }
}

/// RAII guard that frees a COM-allocated `PWSTR` with `CoTaskMemFree`.
struct CoTaskMemPwstr(PWSTR);

impl Drop for CoTaskMemPwstr {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: The pointer was returned by a COM method documented to allocate
            // via `CoTaskMemAlloc` and is freed exactly once here.
            unsafe {
                CoTaskMemFree(Some(self.0.0.cast()));
            }
        }
    }
}

/// Converts a COM task-memory `PWSTR` into a `String` and frees it via `CoTaskMemFree`.
pub fn take_co_task_mem_pwstr(ptr: PWSTR) -> String {
    let guard = CoTaskMemPwstr(ptr);
    if guard.0.is_null() {
        return String::new();
    }
    // SAFETY: Non-null NUL-terminated UTF-16 string returned by COM; `guard` stays
    // alive until after conversion completes.
    unsafe { guard.0.to_string().unwrap_or_default() }
}

/// RAII wrapper around a Win32 `HANDLE`.
pub struct OwnedHandle(pub HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            // SAFETY: Handle is owned exclusively by this wrapper and closed once.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

/// RAII wrapper around a Win32 registry `HKEY`.
pub struct OwnedHkey(pub HKEY);

impl Drop for OwnedHkey {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: Registry handle is owned exclusively by this wrapper.
            let _ = unsafe { RegCloseKey(self.0) };
        }
    }
}

/// Encode a Rust string slice as a NUL-terminated UTF-16 vector.
pub fn to_wide_null(s: &str) -> Vec<u16> {
    OsString::from(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// Identity metadata queried for a Windows process ID.
#[derive(Debug, Clone, Default)]
pub struct ProcessInfo {
    pid: u32,
    pub exe_name: Option<String>,
    pub aumid: Option<String>,
}

impl ProcessInfo {
    pub fn query(pid: u32) -> Self {
        Self::query_inner(pid, true)
    }

    /// Queries only the executable filename (skipping packaged AUMID lookup).
    pub fn query_exe_only(pid: u32) -> Self {
        Self::query_inner(pid, false)
    }

    fn query_inner(pid: u32, include_aumid: bool) -> Self {
        if pid == 0 {
            return Self {
                pid,
                ..Self::default()
            };
        }

        // SAFETY: `OpenProcess` with `PROCESS_QUERY_LIMITED_INFORMATION` is read-only
        // and safe for any PID; handle is wrapped immediately in `OwnedHandle`.
        let Ok(raw_handle) =
            (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) })
        else {
            return Self {
                pid,
                ..Self::default()
            };
        };
        let handle = OwnedHandle(raw_handle);

        let exe_path = query_process_image_path(handle.0);
        let exe_name = exe_path
            .as_deref()
            .and_then(|p| Path::new(p).file_name())
            .map(|n| n.to_string_lossy().into_owned());
        let aumid = if include_aumid {
            query_process_aumid(handle.0)
        } else {
            None
        };

        Self {
            pid,
            exe_name,
            aumid,
        }
    }

    pub fn display_name(&self) -> String {
        if let Some(name) = &self.exe_name {
            name.clone()
        } else {
            format!("pid:{}", self.pid)
        }
    }
}

/// Returns true on Windows 10 1903 (build 18362) or newer, checked via `ntdll!RtlGetNtVersionNumbers`.
pub fn is_win10_1903_or_newer() -> bool {
    type RtlGetNtVersionNumbersFn = unsafe extern "system" fn(*mut u32, *mut u32, *mut u32);

    let ntdll_w = to_wide_null("ntdll.dll");
    // SAFETY: `ntdll.dll` is always mapped into every Win32 process.
    let Ok(module) = (unsafe { GetModuleHandleW(PCWSTR(ntdll_w.as_ptr())) }) else {
        return false;
    };
    // SAFETY: Querying standard `ntdll.dll` export `RtlGetNtVersionNumbers`.
    let Some(proc_addr) =
        (unsafe { GetProcAddress(module, PCSTR(c"RtlGetNtVersionNumbers".as_ptr().cast())) })
    else {
        return false;
    };
    // SAFETY: `RtlGetNtVersionNumbers` takes three `u32` out pointers with the `system` ABI.
    let rtl_get_version: RtlGetNtVersionNumbersFn = unsafe { std::mem::transmute(proc_addr) };

    let mut major = 0u32;
    let mut minor = 0u32;
    let mut build = 0u32;
    // SAFETY: Valid mutable pointers to stack `u32`s.
    unsafe {
        rtl_get_version(&mut major, &mut minor, &mut build);
    }
    let build_number = build & 0x0FFF_FFFF;
    major > 10 || (major == 10 && build_number >= 18362)
}

fn query_process_image_path(handle: HANDLE) -> Option<String> {
    let mut cap = 512usize;
    loop {
        let mut buf = vec![0u16; cap];
        let mut len = u32::try_from(buf.len()).ok()?;
        // SAFETY: `buf` is valid writable UTF-16 memory of length `len`.
        let res = unsafe {
            QueryFullProcessImageNameW(
                handle,
                PROCESS_NAME_WIN32,
                PWSTR(buf.as_mut_ptr()),
                &mut len,
            )
        };
        match res {
            Ok(()) => {
                let slice = &buf[..usize::try_from(len).ok()?];
                return Some(OsString::from_wide(slice).to_string_lossy().into_owned());
            }
            Err(e) if e.code() == ERROR_INSUFFICIENT_BUFFER.to_hresult() && cap < 8192 => {
                cap *= 2;
            }
            Err(_) => return None,
        }
    }
}

fn query_process_aumid(handle: HANDLE) -> Option<String> {
    let mut len = 0u32;
    // SAFETY: Passing `None` with `len = 0` queries the required buffer size.
    let err = unsafe { GetApplicationUserModelId(handle, &mut len, None) };
    if err == APPMODEL_ERROR_NO_APPLICATION
        || (err != ERROR_INSUFFICIENT_BUFFER && err != ERROR_SUCCESS)
    {
        return None;
    }
    if len == 0 {
        return None;
    }

    let mut buf = vec![0u16; usize::try_from(len).ok()?];
    // SAFETY: `buf` has at least `len` elements as requested by the previous call.
    let err = unsafe { GetApplicationUserModelId(handle, &mut len, Some(PWSTR(buf.as_mut_ptr()))) };
    if err != ERROR_SUCCESS {
        return None;
    }
    let trimmed_len = usize::try_from(len).ok()?.saturating_sub(1);
    let slice = &buf[..trimmed_len.min(buf.len())];
    let text = OsString::from_wide(slice).to_string_lossy().into_owned();
    if text.is_empty() { None } else { Some(text) }
}

/// RAII guard that calls `PropVariantClear` on drop to prevent COM memory leaks.
struct OwnedPropVariant(PROPVARIANT);

impl Drop for OwnedPropVariant {
    fn drop(&mut self) {
        // SAFETY: `self.0` is an initialized `PROPVARIANT` returned by `IPropertyStore::GetValue`.
        let _ = unsafe { PropVariantClear(&mut self.0) };
    }
}

/// Reads a device's friendly display name from its property store, falling back to its ID.
pub fn device_friendly_name(device: &IMMDevice, fallback_id: &str) -> String {
    // SAFETY: Read-only property store query on a live `IMMDevice`.
    let Ok(store) = (unsafe { device.OpenPropertyStore(STGM_READ) }) else {
        return fallback_id.to_owned();
    };
    // SAFETY: Standard `PKEY_Device_FriendlyName` lookup on an opened property store.
    let Ok(raw_val) = (unsafe { store.GetValue(&PKEY_DEVICE_FRIENDLY_NAME) }) else {
        return fallback_id.to_owned();
    };
    let val = OwnedPropVariant(raw_val);
    // SAFETY: Checking variant discriminant `vt == VT_LPWSTR` before reading `pwszVal`.
    let name = unsafe {
        if val.0.Anonymous.Anonymous.vt == VT_LPWSTR {
            let ptr = val.0.Anonymous.Anonymous.Anonymous.pwszVal;
            if !ptr.is_null() {
                ptr.to_string().unwrap_or_default()
            } else {
                String::new()
            }
        } else {
            String::new()
        }
    };
    if name.is_empty() {
        fallback_id.to_owned()
    } else {
        name
    }
}

/// Looks up `Software\Classes\AppUserModelId\<aumid>` in HKCU/HKLM to recover an
/// associated `.exe` filename from `IconUri` or `IconResource` (used by Firefox, LibreWolf, Electron apps).
pub fn resolve_aumid_registry_exe(aumid: &str) -> Option<String> {
    if aumid.is_empty() || aumid.contains('\\') {
        return None;
    }
    let subkey = format!("Software\\Classes\\AppUserModelId\\{aumid}");
    for root in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
        for value_name in ["IconUri", "IconResource"] {
            if let Some(icon_uri) = read_reg_string(root, &subkey, value_name)
                && let Some(exe) = extract_exe_from_icon_uri(&icon_uri)
            {
                return Some(exe);
            }
        }
    }
    None
}

/// Extracts an `.exe` filename from a Windows `IconUri` or path string (stripping
/// `file:///`, quotes, and trailing `,index` resource selectors).
pub fn extract_exe_from_icon_uri(uri: &str) -> Option<String> {
    let trimmed = uri.trim().trim_matches('"');
    let without_scheme = trimmed
        .strip_prefix("file:///")
        .or_else(|| trimmed.strip_prefix("FILE:///"))
        .unwrap_or(trimmed);
    let before_comma = without_comma_index(without_scheme);
    let candidate = before_comma.rsplit(['\\', '/']).next().map(str::trim)?;
    if candidate.to_ascii_lowercase().ends_with(".exe") && candidate.len() > 4 {
        Some(candidate.to_owned())
    } else {
        None
    }
}

fn without_comma_index(s: &str) -> &str {
    match s.rsplit_once(',') {
        Some((prefix, suffix))
            if !suffix.is_empty()
                && suffix
                    .trim()
                    .trim_start_matches('-')
                    .chars()
                    .all(|c| c.is_ascii_digit()) =>
        {
            prefix.trim().trim_matches('"')
        }
        _ => s,
    }
}

pub fn read_reg_string(root: HKEY, subkey: &str, value_name: &str) -> Option<String> {
    let subkey_w = to_wide_null(subkey);
    let mut raw_key = HKEY::default();
    // SAFETY: Null-terminated UTF-16 subkey and out pointer for `RegOpenKeyExW`.
    let err = unsafe {
        RegOpenKeyExW(
            root,
            PCWSTR(subkey_w.as_ptr()),
            None,
            KEY_READ,
            &mut raw_key,
        )
    };
    if err != ERROR_SUCCESS {
        return None;
    }
    let key = OwnedHkey(raw_key);

    let val_w = to_wide_null(value_name);
    let mut reg_type = REG_VALUE_TYPE::default();
    let mut byte_len = 0u32;
    // SAFETY: Querying required byte length with null data pointer.
    let err = unsafe {
        RegQueryValueExW(
            key.0,
            PCWSTR(val_w.as_ptr()),
            None,
            Some(&mut reg_type),
            None,
            Some(&mut byte_len),
        )
    };
    if err != ERROR_SUCCESS || byte_len == 0 || (reg_type != REG_SZ && reg_type != REG_EXPAND_SZ) {
        return None;
    }

    let u16_len = usize::try_from(byte_len).ok()?.div_ceil(2);
    let mut buf = vec![0u16; u16_len];
    let mut actual_bytes = u32::try_from(buf.len() * 2).ok()?;
    // SAFETY: `buf` has enough bytes (`actual_bytes`) to hold the queried UTF-16 string.
    let err = unsafe {
        RegQueryValueExW(
            key.0,
            PCWSTR(val_w.as_ptr()),
            None,
            Some(&mut reg_type),
            Some(buf.as_mut_ptr().cast()),
            Some(&mut actual_bytes),
        )
    };
    if err != ERROR_SUCCESS {
        return None;
    }
    let valid_u16 = (usize::try_from(actual_bytes).ok()? / 2).min(buf.len());
    let slice = &buf[..valid_u16];
    let nul_pos = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
    Some(
        OsString::from_wide(&slice[..nul_pos])
            .to_string_lossy()
            .into_owned(),
    )
}

pub fn read_reg_dword(root: HKEY, subkey: &str, value_name: &str) -> Option<u32> {
    let subkey_w = to_wide_null(subkey);
    let mut raw_key = HKEY::default();
    // SAFETY: Null-terminated UTF-16 subkey and valid out pointer.
    let err = unsafe {
        RegOpenKeyExW(
            root,
            PCWSTR(subkey_w.as_ptr()),
            None,
            KEY_READ,
            &mut raw_key,
        )
    };
    if err != ERROR_SUCCESS {
        return None;
    }
    let key = OwnedHkey(raw_key);

    let val_w = to_wide_null(value_name);
    let mut reg_type = REG_VALUE_TYPE::default();
    let mut data = 0u32;
    let mut byte_len = u32::try_from(std::mem::size_of::<u32>()).ok()?;
    // SAFETY: `data` is a 4-byte aligned buffer matching `byte_len`.
    let err = unsafe {
        RegQueryValueExW(
            key.0,
            PCWSTR(val_w.as_ptr()),
            None,
            Some(&mut reg_type),
            Some(ptr::addr_of_mut!(data).cast()),
            Some(&mut byte_len),
        )
    };
    if err == ERROR_SUCCESS && reg_type == REG_DWORD && byte_len == 4 {
        Some(data)
    } else {
        None
    }
}

pub fn read_reg_binary(root: HKEY, subkey: &str, value_name: &str) -> Option<Vec<u8>> {
    let subkey_w = to_wide_null(subkey);
    let mut raw_key = HKEY::default();
    // SAFETY: Null-terminated UTF-16 subkey and valid out pointer.
    let err = unsafe {
        RegOpenKeyExW(
            root,
            PCWSTR(subkey_w.as_ptr()),
            None,
            KEY_READ,
            &mut raw_key,
        )
    };
    if err != ERROR_SUCCESS {
        return None;
    }
    let key = OwnedHkey(raw_key);

    let val_w = to_wide_null(value_name);
    let mut reg_type = REG_VALUE_TYPE::default();
    let mut byte_len = 0u32;
    // SAFETY: Querying required byte length with null data pointer.
    let err = unsafe {
        RegQueryValueExW(
            key.0,
            PCWSTR(val_w.as_ptr()),
            None,
            Some(&mut reg_type),
            None,
            Some(&mut byte_len),
        )
    };
    if err != ERROR_SUCCESS || byte_len == 0 || reg_type != REG_BINARY {
        return None;
    }

    let mut buf = vec![0u8; usize::try_from(byte_len).ok()?];
    let mut actual = byte_len;
    // SAFETY: `buf` has `actual` writable bytes matching the queried size.
    let err = unsafe {
        RegQueryValueExW(
            key.0,
            PCWSTR(val_w.as_ptr()),
            None,
            Some(&mut reg_type),
            Some(buf.as_mut_ptr()),
            Some(&mut actual),
        )
    };
    if err != ERROR_SUCCESS {
        return None;
    }
    buf.truncate(usize::try_from(actual).ok()?);
    Some(buf)
}

pub fn write_reg_string(root: HKEY, subkey: &str, value_name: &str, data: &str) -> Result<()> {
    let subkey_w = to_wide_null(subkey);
    let mut raw_key = HKEY::default();
    // SAFETY: Creating or opening `subkey` with write access.
    let err = unsafe {
        RegCreateKeyExW(
            root,
            PCWSTR(subkey_w.as_ptr()),
            None,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut raw_key,
            None,
        )
    };
    if err != ERROR_SUCCESS {
        return Err(Error::from_hresult(err.to_hresult()));
    }
    let key = OwnedHkey(raw_key);
    let val_w = to_wide_null(value_name);
    let data_w = to_wide_null(data);
    // SAFETY: Reinterpreting contiguous UTF-16 `Vec<u16>` as bytes for `RegSetValueExW`.
    let bytes =
        unsafe { std::slice::from_raw_parts(data_w.as_ptr().cast::<u8>(), data_w.len() * 2) };
    // SAFETY: Writing NUL-terminated UTF-16 string to the opened key.
    let err = unsafe { RegSetValueExW(key.0, PCWSTR(val_w.as_ptr()), None, REG_SZ, Some(bytes)) };
    if err != ERROR_SUCCESS {
        return Err(Error::from_hresult(err.to_hresult()));
    }
    Ok(())
}

pub fn write_reg_dword(root: HKEY, subkey: &str, value_name: &str, data: u32) -> Result<()> {
    let subkey_w = to_wide_null(subkey);
    let mut raw_key = HKEY::default();
    // SAFETY: Creating or opening `subkey` with write access.
    let err = unsafe {
        RegCreateKeyExW(
            root,
            PCWSTR(subkey_w.as_ptr()),
            None,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut raw_key,
            None,
        )
    };
    if err != ERROR_SUCCESS {
        return Err(Error::from_hresult(err.to_hresult()));
    }
    let key = OwnedHkey(raw_key);
    let val_w = to_wide_null(value_name);
    let bytes = data.to_le_bytes();
    // SAFETY: Writing 4-byte little-endian `REG_DWORD` value to the opened key.
    let err =
        unsafe { RegSetValueExW(key.0, PCWSTR(val_w.as_ptr()), None, REG_DWORD, Some(&bytes)) };
    if err != ERROR_SUCCESS {
        return Err(Error::from_hresult(err.to_hresult()));
    }
    Ok(())
}

pub fn delete_reg_value(root: HKEY, subkey: &str, value_name: &str) {
    let subkey_w = to_wide_null(subkey);
    let mut raw_key = HKEY::default();
    // SAFETY: Opening `subkey` with write access to delete a single value; missing keys are a no-op.
    let err = unsafe {
        RegOpenKeyExW(
            root,
            PCWSTR(subkey_w.as_ptr()),
            None,
            KEY_SET_VALUE,
            &mut raw_key,
        )
    };
    if err != ERROR_SUCCESS {
        return;
    }
    let key = OwnedHkey(raw_key);
    let val_w = to_wide_null(value_name);
    // SAFETY: Removing `value_name` from the opened key; missing values are ignored.
    let _ = unsafe { RegDeleteValueW(key.0, PCWSTR(val_w.as_ptr())) };
}
