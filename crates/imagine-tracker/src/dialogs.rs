//! The two file dialogs the page can ask for (C# `OpenFileDialog` / `SaveFileDialog`), made with the Windows
//! common item dialogs and modal to the app's window. They block the calling (worker) thread, not the window's.

use std::path::{Path, PathBuf};
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::*;
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::*;
use windows::core::{HSTRING, PCWSTR};

struct ComScope(bool);
impl ComScope {
    fn new() -> ComScope {
        // the worker thread may not have COM yet; S_FALSE (already initialized) is fine too
        ComScope(unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok() })
    }
}
impl Drop for ComScope {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() }
        }
    }
}

fn result_path(dialog: &IFileDialog) -> Option<PathBuf> {
    unsafe {
        let item = dialog.GetResult().ok()?;
        let name = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let s = name.to_string().ok();
        CoTaskMemFree(Some(name.as_ptr() as *const _));
        s.map(PathBuf::from)
    }
}

fn folder_item(dir: &Path) -> Option<IShellItem> {
    unsafe { SHCreateItemFromParsingName(&HSTRING::from(dir.as_os_str()), None::<&IBindCtx>).ok() }
}

/// `OpenFileDialog { Title, Filter = "Images (*.png;*.jpg;*.jpeg;*.bmp;*.gif)|*.png;*.jpg;*.jpeg;*.bmp;*.gif" }`
pub fn open_image(owner: HWND, title: &str) -> Option<PathBuf> {
    let _com = ComScope::new();
    unsafe {
        let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let base: IFileDialog = windows::core::Interface::cast(&dialog).ok()?;
        let name = HSTRING::from("Images (*.png;*.jpg;*.jpeg;*.bmp;*.gif)");
        let spec = HSTRING::from("*.png;*.jpg;*.jpeg;*.bmp;*.gif");
        let filters = [COMDLG_FILTERSPEC { pszName: PCWSTR(name.as_ptr()), pszSpec: PCWSTR(spec.as_ptr()) }];
        base.SetFileTypes(&filters).ok()?;
        base.SetTitle(&HSTRING::from(title)).ok()?;
        let opts = base.GetOptions().ok()?;
        base.SetOptions(opts | FOS_FORCEFILESYSTEM | FOS_FILEMUSTEXIST | FOS_PATHMUSTEXIST).ok()?;
        base.Show(Some(owner)).ok()?; // cancel is an error (HRESULT_FROM_WIN32(ERROR_CANCELLED))
        result_path(&base)
    }
}

/// Pick IMAGINATION: its IMAGINATION.exe, or main.py in a source checkout (the Bots page, bots.rs).
/// Ok(None) when the person cancelled; Err when Windows couldn't show the dialog (said on the page, not swallowed:
/// a dialog that silently fails looks like a button that does nothing).
pub fn open_imagination(owner: HWND, initial_dir: Option<&Path>) -> windows::core::Result<Option<PathBuf>> {
    let _com = ComScope::new();
    unsafe {
        let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        let base: IFileDialog = windows::core::Interface::cast(&dialog)?;
        let (n1, s1) = (HSTRING::from("IMAGINATION (IMAGINATION.exe, main.py)"), HSTRING::from("IMAGINATION*.exe;main.py"));
        let (n2, s2) = (HSTRING::from("Programs (*.exe)"), HSTRING::from("*.exe"));
        let filters = [
            COMDLG_FILTERSPEC { pszName: PCWSTR(n1.as_ptr()), pszSpec: PCWSTR(s1.as_ptr()) },
            COMDLG_FILTERSPEC { pszName: PCWSTR(n2.as_ptr()), pszSpec: PCWSTR(s2.as_ptr()) },
        ];
        base.SetFileTypes(&filters)?;
        base.SetTitle(&HSTRING::from("Where is IMAGINATION?"))?;
        let opts = base.GetOptions()?;
        base.SetOptions(opts | FOS_FORCEFILESYSTEM | FOS_FILEMUSTEXIST | FOS_PATHMUSTEXIST)?;
        if let Some(dir) = initial_dir {
            if let Some(item) = folder_item(dir) {
                let _ = base.SetFolder(&item);
            }
        }
        // a window owned by the app's window stays in front of it
        if let Err(e) = base.Show(Some(owner)) {
            // HRESULT_FROM_WIN32(ERROR_CANCELLED): the person closed it
            return if e.code().0 as u32 == 0x8007_04C7 { Ok(None) } else { Err(e) };
        }
        Ok(result_path(&base))
    }
}

/// `SaveFileDialog { Title, Filter = "CSV files (*.csv)|*.csv", OverwritePrompt = false, FileName, InitialDirectory }`:
/// an existing file is added to, never replaced, so there is no "replace?" question.
pub fn save_csv(owner: HWND, title: &str, file_name: &str, initial_dir: Option<&Path>) -> Option<PathBuf> {
    let _com = ComScope::new();
    unsafe {
        let dialog: IFileSaveDialog = CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let base: IFileDialog = windows::core::Interface::cast(&dialog).ok()?;
        let name = HSTRING::from("CSV files (*.csv)");
        let spec = HSTRING::from("*.csv");
        let filters = [COMDLG_FILTERSPEC { pszName: PCWSTR(name.as_ptr()), pszSpec: PCWSTR(spec.as_ptr()) }];
        base.SetFileTypes(&filters).ok()?;
        base.SetTitle(&HSTRING::from(title)).ok()?;
        base.SetDefaultExtension(&HSTRING::from("csv")).ok()?;
        base.SetFileName(&HSTRING::from(file_name)).ok()?;
        let mut opts = base.GetOptions().ok()?;
        opts &= !FOS_OVERWRITEPROMPT;
        base.SetOptions(opts | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST).ok()?;
        if let Some(dir) = initial_dir {
            if let Some(item) = folder_item(dir) {
                let _ = base.SetFolder(&item);
            }
        }
        base.Show(Some(owner)).ok()?;
        result_path(&base)
    }
}

/// The Desktop folder (the support bundle's default place), or None when Windows doesn't say.
pub fn desktop_dir() -> Option<PathBuf> {
    unsafe {
        let p = SHGetKnownFolderPath(&FOLDERID_Desktop, KF_FLAG_DEFAULT, None).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.as_ptr() as *const _));
        s.map(PathBuf::from).filter(|d| d.is_dir())
    }
}

/// A save dialog for the support bundle: "Zip files (*.zip)", asking before it replaces a file.
pub fn save_zip(owner: HWND, title: &str, file_name: &str, initial_dir: Option<&Path>) -> Option<PathBuf> {
    let _com = ComScope::new();
    unsafe {
        let dialog: IFileSaveDialog = CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let base: IFileDialog = windows::core::Interface::cast(&dialog).ok()?;
        let name = HSTRING::from("Zip files (*.zip)");
        let spec = HSTRING::from("*.zip");
        let filters = [COMDLG_FILTERSPEC { pszName: PCWSTR(name.as_ptr()), pszSpec: PCWSTR(spec.as_ptr()) }];
        base.SetFileTypes(&filters).ok()?;
        base.SetTitle(&HSTRING::from(title)).ok()?;
        base.SetDefaultExtension(&HSTRING::from("zip")).ok()?;
        base.SetFileName(&HSTRING::from(file_name)).ok()?;
        let opts = base.GetOptions().ok()?;
        base.SetOptions(opts | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST | FOS_OVERWRITEPROMPT).ok()?;
        if let Some(dir) = initial_dir {
            if let Some(item) = folder_item(dir) {
                let _ = base.SetFolder(&item);
            }
        }
        base.Show(Some(owner)).ok()?;
        result_path(&base)
    }
}
