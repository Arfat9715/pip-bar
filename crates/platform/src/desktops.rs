//! Virtual desktops: how many there are, which one is showing, and moving between them.
//!
//! Windows documents no way to list or switch desktops: `IVirtualDesktopManager` only says
//! which desktop a window is on. So the list comes from the values Explorer keeps in the
//! registry, the current desktop is worked out from the windows on it (with the registry as
//! a last resort, for a desktop with nothing on it), and switching is the Win+Ctrl+arrow
//! shortcut Windows itself uses, sent as keys.
use crate::util::reg_bytes;
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Registry::HKEY_CURRENT_USER;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

const KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\VirtualDesktops";

/// The desktops, in the order Windows shows them, by the id Explorer gives each one.
fn ids() -> Vec<GUID> {
    reg_bytes(HKEY_CURRENT_USER, KEY, "VirtualDesktopIDs").map(|b| b.as_chunks::<16>().0.iter().map(guid).collect()).unwrap_or_default()
}
/// One id as Explorer stores it: the first three parts of the GUID little-endian, the rest as they are.
fn guid(b: &[u8; 16]) -> GUID {
    GUID { data1: u32::from_le_bytes(b[0..4].try_into().unwrap()), data2: u16::from_le_bytes(b[4..6].try_into().unwrap()), data3: u16::from_le_bytes(b[6..8].try_into().unwrap()), data4: b[8..16].try_into().unwrap() }
}
fn at(ids: &[GUID], id: GUID) -> Option<usize> {
    ids.iter().position(|i| *i == id)
}

/// How many desktops there are. There is always at least one, even if Explorer has not
/// written the list yet.
pub fn count() -> usize {
    ids().len().max(1)
}

/// Which desktop is showing, counted from 0, or `None` if it cannot be told. The window in
/// front is on it, unless it is pinned to every desktop; then any other window on it says
/// so, and failing that the registry does. Asking Windows needs COM on the calling thread,
/// as elsewhere in this crate; without it only the registry answer is left.
pub fn current() -> Option<usize> {
    let ids = ids();
    if ids.len() <= 1 {
        return Some(0);
    }
    if let Some(m) = manager() {
        let front = unsafe { GetForegroundWindow() };
        if !front.is_invalid() {
            if let Ok(id) = unsafe { m.GetWindowDesktopId(front) } {
                if let Some(at) = at(&ids, id) {
                    return Some(at);
                }
            }
        }
        let mut scan = Scan { m: &m, ids: &ids, at: None };
        unsafe {
            let _ = EnumWindows(Some(look), LPARAM(&mut scan as *mut _ as isize));
        }
        if scan.at.is_some() {
            return scan.at;
        }
    }
    let b = reg_bytes(HKEY_CURRENT_USER, KEY, "CurrentVirtualDesktop")?;
    at(&ids, guid(b.first_chunk::<16>()?))
}

fn manager() -> Option<IVirtualDesktopManager> {
    unsafe { CoCreateInstance(&VirtualDesktopManager, None, CLSCTX_ALL).ok() }
}
struct Scan<'a> {
    m: &'a IVirtualDesktopManager,
    ids: &'a [GUID],
    at: Option<usize>,
}
unsafe extern "system" fn look(h: HWND, l: LPARAM) -> BOOL {
    unsafe {
        let s = &mut *(l.0 as *mut Scan);
        // A window pinned to every desktop is on this one too, but its id names none of them.
        if s.m.IsWindowOnCurrentVirtualDesktop(h).is_ok_and(|b| b.as_bool()) {
            if let Ok(id) = s.m.GetWindowDesktopId(h) {
                s.at = at(s.ids, id);
            }
        }
        s.at.is_none().into()
    }
}

/// Show the desktop counted from 0. True if it is already showing, or if every step towards
/// it was sent; false if there is no such desktop, if the current one cannot be told, or if
/// Windows would not take the keys. Steps are spaced out so Windows keeps up, so this can
/// take a moment over several desktops: call it off the interface thread.
pub fn switch_to(index: usize) -> bool {
    if index >= count() {
        return false;
    }
    let Some(now) = current() else { return false };
    let (key, steps) = if index > now { (VK_RIGHT, index - now) } else { (VK_LEFT, now - index) };
    (0..steps).all(|i| {
        if i > 0 {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        step(key)
    })
}

/// Show the next desktop. At the last one Windows stays where it is. True if the keys were sent.
pub fn switch_next() -> bool {
    step(VK_RIGHT)
}
/// Show the previous desktop. At the first one Windows stays where it is. True if the keys were sent.
pub fn switch_prev() -> bool {
    step(VK_LEFT)
}

/// Win+Ctrl+arrow, the shortcut Windows itself answers.
fn step(key: VIRTUAL_KEY) -> bool {
    unsafe { SendInput(&[press(VK_LWIN, false), press(VK_CONTROL, false), press(key, false), press(key, true), press(VK_CONTROL, true), press(VK_LWIN, true)], size_of::<INPUT>() as i32) == 6 }
}

/// The same mark `keys.rs` puts on its keys, so its hook leaves these alone.
const OURS: usize = 0x534d_4f4f;

fn press(v: VIRTUAL_KEY, up: bool) -> INPUT {
    INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: v, dwFlags: if up { KEYEVENTF_KEYUP } else { Default::default() }, dwExtraInfo: OURS, ..Default::default() } } }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_as_explorer_stores_them() {
        let b = [0x33, 0x22, 0x11, 0x00, 0x55, 0x44, 0x77, 0x66, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff];
        assert_eq!(guid(&b), GUID::from_u128(0x0011_2233_4455_6677_8899_aabb_ccdd_eeff));
        let ids = [GUID::from_u128(1), guid(&b)];
        assert_eq!(at(&ids, guid(&b)), Some(1));
        assert_eq!(at(&ids, GUID::zeroed()), None, "a pinned window names no desktop");
    }
}
