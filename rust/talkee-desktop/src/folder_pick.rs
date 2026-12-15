//! Windows' own "choose a folder" and "open a file" dialogs. Blocks until the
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

/// The file chosen in Windows' "Open" dialog, or `None` when cancelled. Blocks: call it from a thread.
#[cfg(windows)]
#[allow(unsafe_code)]
pub fn pick_file(title: &str) -> Option<PathBuf> {
    use windows_sys::Win32::UI::Controls::Dialogs::{
        GetOpenFileNameW, OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR, OPENFILENAMEW,
    };

    let title: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    let mut path = vec![0u16; 4096];
    // SAFETY: the structure is zeroed and sized; every pointer in it points at a buffer that
    // outlives the call, and nMaxFile is that buffer's length.
    unsafe {
        let mut info: OPENFILENAMEW = std::mem::zeroed();
        info.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
        info.lpstrFile = path.as_mut_ptr();
        info.nMaxFile = path.len() as u32;
        info.lpstrTitle = title.as_ptr();
        info.Flags = OFN_EXPLORER | OFN_FILEMUSTEXIST | OFN_NOCHANGEDIR;
        if GetOpenFileNameW(&mut info) == 0 {
            return None;
        }
    }
    let len = path.iter().position(|&c| c == 0).unwrap_or(path.len());
    Some(PathBuf::from(String::from_utf16_lossy(&path[..len])))
}

#[cfg(not(windows))]
pub fn pick_file(_: &str) -> Option<PathBuf> {
    None
}
