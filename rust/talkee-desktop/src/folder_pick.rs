//! Windows' own "choose a folder" dialog, for sharing a folder with other devices. Blocks until the
//! person picks one or cancels: call it from a thread, never the window's.

use std::path::PathBuf;

/// The folder chosen, or `None` when cancelled.
#[cfg(windows)]
#[allow(unsafe_code)]
pub fn pick_folder(title: &str) -> Option<PathBuf> {
    use windows_sys::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, COINIT_APARTMENTTHREADED};
    use windows_sys::Win32::UI::Shell::{
        SHBrowseForFolderW, SHGetPathFromIDListW, BIF_NEWDIALOGSTYLE, BIF_RETURNONLYFSDIRS, BROWSEINFOW,
    };

    let title: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    let mut name = [0u16; 260];
    // SAFETY: COM is initialised for this thread first; every pointer handed over points at a
    // buffer that outlives the call; the returned item list is freed with CoTaskMemFree.
    unsafe {
        CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as _);
        let mut info: BROWSEINFOW = std::mem::zeroed();
        info.pszDisplayName = name.as_mut_ptr();
        info.lpszTitle = title.as_ptr();
        info.ulFlags = BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE;
        let list = SHBrowseForFolderW(&info);
        if list.is_null() {
            return None;
        }
        let mut path = [0u16; 1024];
        let ok = SHGetPathFromIDListW(list, path.as_mut_ptr()) != 0;
        CoTaskMemFree(list as _);
        if !ok {
            return None;
        }
        let len = path.iter().position(|&c| c == 0).unwrap_or(path.len());
        Some(PathBuf::from(String::from_utf16_lossy(&path[..len])))
    }
}

#[cfg(not(windows))]
pub fn pick_folder(_: &str) -> Option<PathBuf> {
    None
}
