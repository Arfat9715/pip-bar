//! Startup apps: registry Run keys + Startup folders, toggled the way
//! Windows itself does it (StartupApproved), removable in place.
use crate::util::{reg_bytes, reg_delete};
use std::path::PathBuf;
use windows::core::*;
use windows::Win32::System::Registry::*;

const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const APPROVED_RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
const APPROVED_FOLDER: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\StartupFolder";

#[derive(Clone, Debug)]
pub struct Entry {
    /// Encoded id: "hkcu:<name>", "hklm:<name>" or "folder:<path>".
    pub id: String,
    pub name: String,
    pub command: String,
    pub enabled: bool,
    pub removable: bool,
}

fn values(root: HKEY, path: &str) -> Vec<(String, String)> {
    let mut out = vec![];
    unsafe {
        let mut k = HKEY::default();
        if RegOpenKeyExW(root, &HSTRING::from(path), None, KEY_READ, &mut k).is_err() {
            return out;
        }
        for i in 0..512u32 {
            let (mut nb, mut nl) = ([0u16; 512], 512u32);
            let (mut vb, mut vl, mut ty) = (vec![0u8; 4096], 4096u32, 0u32);
            if RegEnumValueW(k, i, Some(PWSTR(nb.as_mut_ptr())), &mut nl, None, Some(&mut ty), Some(vb.as_mut_ptr()), Some(&mut vl)).is_err() {
                break;
            }
            let name = String::from_utf16_lossy(&nb[..nl as usize]);
            if name.is_empty() {
                continue;
            }
            let units: Vec<u16> = vb[..vl as usize].as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
            out.push((name, crate::util::text(&units)));
        }
        let _ = RegCloseKey(k);
    }
    out
}

/// StartupApproved: first byte 2 = enabled, 3 = disabled; absent = enabled.
fn approved(name: &str, folder: bool) -> bool {
    let path = if folder { APPROVED_FOLDER } else { APPROVED_RUN };
    reg_bytes(HKEY_CURRENT_USER, path, name).and_then(|b| b.first().copied()).is_none_or(|b| b != 3)
}

fn set_approved(name: &str, folder: bool, on: bool) {
    let path = if folder { APPROVED_FOLDER } else { APPROVED_RUN };
    // 12 bytes like Windows writes: state byte + padding/timestamp.
    let mut v = [0u8; 12];
    v[0] = if on { 2 } else { 3 };
    unsafe {
        let _ = RegSetKeyValueW(HKEY_CURRENT_USER, &HSTRING::from(path), &HSTRING::from(name), REG_BINARY.0, Some(v.as_ptr() as _), v.len() as u32);
    }
}

fn startup_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![];
    if let Some(appdata) = std::env::var_os("APPDATA") {
        dirs.push(PathBuf::from(appdata).join(r"Microsoft\Windows\Start Menu\Programs\Startup"));
    }
    if let Some(programdata) = std::env::var_os("ProgramData") {
        dirs.push(PathBuf::from(programdata).join(r"Microsoft\Windows\Start Menu\Programs\Startup"));
    }
    dirs
}

pub fn list() -> Vec<Entry> {
    let mut out = vec![];
    for (root, tag) in [(HKEY_CURRENT_USER, "hkcu"), (HKEY_LOCAL_MACHINE, "hklm")] {
        for (name, command) in values(root, RUN) {
            out.push(Entry { enabled: approved(&name, false), removable: tag == "hkcu", id: format!("{tag}:{name}"), name, command });
        }
    }
    for dir in startup_dirs() {
        let Ok(read) = std::fs::read_dir(&dir) else { continue };
        for e in read.flatten() {
            let path = e.path();
            let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            if name.is_empty() || name.eq_ignore_ascii_case("desktop.ini") {
                continue;
            }
            let display = path.file_stem().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| name.clone());
            out.push(Entry {
                enabled: approved(&name, true),
                removable: true,
                command: path.to_string_lossy().into_owned(),
                id: format!("folder:{}", path.to_string_lossy()),
                name: display,
            });
        }
    }
    out.sort_by_key(|e| e.name.to_lowercase());
    out
}

fn split(id: &str) -> Option<(&str, &str)> {
    id.split_once(':')
}

pub fn toggle(id: &str) {
    let Some((kind, rest)) = split(id) else { return };
    match kind {
        "hkcu" | "hklm" => set_approved(rest, false, !approved(rest, false)),
        "folder" => {
            let name = PathBuf::from(rest).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            set_approved(&name, true, !approved(&name, true));
        }
        _ => {}
    }
}

/// Removes the entry itself (Run value or Startup-folder file). HKCU/folder
/// only; HKLM entries need admin and are left to Windows Settings.
pub fn remove(id: &str) {
    let Some((kind, rest)) = split(id) else { return };
    match kind {
        "hkcu" => {
            reg_delete(HKEY_CURRENT_USER, RUN, rest);
            reg_delete(HKEY_CURRENT_USER, APPROVED_RUN, rest);
        }
        "folder" => {
            let _ = std::fs::remove_file(rest);
            let name = PathBuf::from(rest).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            reg_delete(HKEY_CURRENT_USER, APPROVED_FOLDER, &name);
        }
        _ => {}
    }
}
