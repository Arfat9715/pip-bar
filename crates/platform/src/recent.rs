//! Recently used files, from the shortcuts Windows keeps in `%APPDATA%\Microsoft\Windows\Recent`.
//!
//! The `.lnk` target is read straight out of the shortcut file (the Shell Link format), so this
//! module is pure `std`: no COM, no shell, and nothing to initialise before calling it. It also
//! compiles and tests off Windows, which the COM route in [`crate::apps`] cannot.
//!
//! Entries whose target is gone, or whose shortcut cannot be understood, are still listed — with
//! `target: None` or `exists: Some(false)` — so the caller decides whether to show them. A target
//! on a network share is never touched just to list it, so its `exists` stays `None`.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// One entry from the Recent folder, newest first when returned by [`list`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecentFile {
    /// Display name: the target's file name, or the shortcut's name without `.lnk` if unresolved.
    pub name: String,
    /// What to open: the resolved target, or the shortcut itself when it could not be resolved
    /// (opening the `.lnk` still works, the shell follows it).
    pub path: PathBuf,
    /// The file or folder the shortcut points at, if it could be read from the `.lnk`.
    pub target: Option<PathBuf>,
    /// The shortcut in the Recent folder this entry came from.
    pub link: PathBuf,
    /// When the shortcut was last written, which is when Windows last recorded the file as used.
    pub modified: SystemTime,
    /// Whether the target is a folder. `false` when the target is missing or was not checked.
    pub folder: bool,
    /// Whether the target is still there. `None` when it was not checked: unresolved, or on a
    /// network share (`\\server\share\...`), which is not woken up just to list it.
    pub exists: Option<bool>,
}

/// The folder Windows keeps recent-file shortcuts in: `%APPDATA%\Microsoft\Windows\Recent`,
/// falling back to `%USERPROFILE%\AppData\Roaming\...` when `APPDATA` is unset.
pub fn recent_dir() -> Option<PathBuf> {
    let roaming = std::env::var_os("APPDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()).map(|home| PathBuf::from(home).join("AppData").join("Roaming")))?;
    Some(roaming.join("Microsoft").join("Windows").join("Recent"))
}

/// The `limit` most recently used files, newest first. Duplicates pointing at the same target
/// (compared case-insensitively, as Windows paths are) appear once, at their newest position.
/// A missing Recent folder, or `limit == 0`, gives an empty list rather than an error.
pub fn list(limit: usize) -> Vec<RecentFile> {
    recent_dir().map_or_else(Vec::new, |dir| list_in(&dir, limit))
}

/// Alias for [`list`], for call sites that read better as `recent::recent(6)`.
pub fn recent(limit: usize) -> Vec<RecentFile> {
    list(limit)
}

/// [`list`] over a given folder instead of the user's Recent folder. Only `.lnk` files count;
/// the `AutomaticDestinations`/`CustomDestinations` subfolders and anything else in there are
/// ignored.
pub fn list_in(dir: &Path, limit: usize) -> Vec<RecentFile> {
    if limit == 0 {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    // (modified, tie-break key, link) — sorted newest first, then by path so equal times are stable.
    let mut links: Vec<(SystemTime, String, PathBuf)> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext.to_string_lossy().eq_ignore_ascii_case("lnk")))
        .filter_map(|path| {
            let meta = std::fs::metadata(&path).ok().filter(|meta| meta.is_file())?;
            Some((meta.modified().unwrap_or(SystemTime::UNIX_EPOCH), path.to_string_lossy().to_lowercase(), path))
        })
        .collect();
    links.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<RecentFile> = Vec::with_capacity(limit.min(links.len()));
    for (modified, _, link) in links {
        let target = resolve_link(&link);
        let key = target.as_deref().unwrap_or(&link).to_string_lossy().replace('/', "\\").trim_end_matches('\\').to_lowercase();
        if !seen.insert(key) {
            continue;
        }
        let (exists, folder) = match target.as_deref() {
            Some(target) if !is_network_path(&target.to_string_lossy()) => match std::fs::metadata(target) {
                Ok(meta) => (Some(true), meta.is_dir()),
                Err(_) => (Some(false), false),
            },
            _ => (None, false),
        };
        let name = target
            .as_deref()
            .map(|target| base_name(&target.to_string_lossy()))
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| link_stem(&link));
        out.push(RecentFile { name, path: target.clone().unwrap_or_else(|| link.clone()), target, link, modified, folder, exists });
        if out.len() == limit {
            break;
        }
    }
    out
}

/// The target of one `.lnk` file, if it can be read. Relative targets are resolved against the
/// folder the shortcut sits in.
pub fn resolve_link(link: &Path) -> Option<PathBuf> {
    // Real shortcuts are a few kilobytes; refuse anything absurd rather than read it whole.
    if std::fs::metadata(link).ok()?.len() > 4 * 1024 * 1024 {
        return None;
    }
    parse_link(&std::fs::read(link).ok()?, link.parent())
}

/// The target recorded in the bytes of a `.lnk` file, without touching the disk. A target stored
/// only as a path relative to the shortcut comes back unresolved, as written; use [`resolve_link`]
/// to have it made absolute.
pub fn parse_link_target(data: &[u8]) -> Option<PathBuf> {
    parse_link(data, None)
}

// ---- Shell Link (.lnk) parsing --------------------------------------------------------------
//
// Layout (MS-SHLLINK): a 76-byte header, an optional ID list, an optional LinkInfo block holding
// the absolute target, counted strings (name, relative path, working directory, arguments, icon),
// then extra data blocks, one of which may hold the target with %VARIABLES% in it. Every read is
// bounds-checked: a truncated or corrupt shortcut yields `None`, never a panic.

const HAS_ID_LIST: u32 = 0x0000_0001;
const HAS_LINK_INFO: u32 = 0x0000_0002;
const HAS_NAME: u32 = 0x0000_0004;
const HAS_RELATIVE_PATH: u32 = 0x0000_0008;
const HAS_WORKING_DIR: u32 = 0x0000_0010;
const HAS_ARGUMENTS: u32 = 0x0000_0020;
const HAS_ICON_LOCATION: u32 = 0x0000_0040;
const IS_UNICODE: u32 = 0x0000_0080;
/// `00021401-0000-0000-C000-000000000046`, as stored little-endian after the header size.
const LINK_CLSID: [u8; 16] = [0x01, 0x14, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46];
/// Extra-data block holding the target as an unexpanded `%VARIABLE%` path.
const ENVIRONMENT_BLOCK: u32 = 0xA000_0001;

fn u16_at(data: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(data.get(at..at.checked_add(2)?)?.try_into().ok()?))
}
fn u32_at(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(data.get(at..at.checked_add(4)?)?.try_into().ok()?))
}
/// A NUL-terminated ANSI string at `at`, decoded as Windows-1252 (the Unicode form of a field is
/// preferred wherever the format offers one, so this only carries names ANSI can represent).
fn ansi_at(data: &[u8], at: usize) -> Option<String> {
    let bytes = data.get(at..)?;
    let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
    Some(decode_ansi(&bytes[..end]))
}
/// A NUL-terminated UTF-16LE string at `at`.
fn utf16_at(data: &[u8], at: usize) -> Option<String> {
    let bytes = data.get(at..)?;
    let units: Vec<u16> = bytes.as_chunks::<2>().0.iter().map(|pair| u16::from_le_bytes(*pair)).take_while(|unit| *unit != 0).collect();
    Some(String::from_utf16_lossy(&units))
}
fn decode_ansi(bytes: &[u8]) -> String {
    // 0x80..=0x9F is where Windows-1252 differs from Latin-1; the five gaps keep their control code.
    const HIGH: [char; 32] = [
        '\u{20AC}', '\u{0081}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}',
        '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{008D}', '\u{017D}', '\u{008F}',
        '\u{0090}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}',
        '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}', '\u{0153}', '\u{009D}', '\u{017E}', '\u{0178}',
    ];
    bytes.iter().map(|b| if (0x80..0xA0).contains(b) { HIGH[(b - 0x80) as usize] } else { *b as char }).collect()
}

fn parse_link(data: &[u8], link_dir: Option<&Path>) -> Option<PathBuf> {
    if data.len() < 76 || u32_at(data, 0)? != 76 || data.get(4..20)? != LINK_CLSID {
        return None;
    }
    let flags = u32_at(data, 20)?;
    let mut at = 76usize;

    if flags & HAS_ID_LIST != 0 {
        // IDListSize counts the ID list itself, not the two bytes holding the size.
        at = at.checked_add(2)?.checked_add(u16_at(data, at)? as usize)?;
        if at > data.len() {
            return None;
        }
    }

    let mut target: Option<String> = None;
    if flags & HAS_LINK_INFO != 0 {
        let size = u32_at(data, at)? as usize;
        let info = data.get(at..at.checked_add(size)?)?;
        target = link_info_target(info);
        at += size;
    }

    // Counted strings, in a fixed order; only the relative path is of use here, as a fallback.
    let mut relative: Option<String> = None;
    for flag in [HAS_NAME, HAS_RELATIVE_PATH, HAS_WORKING_DIR, HAS_ARGUMENTS, HAS_ICON_LOCATION] {
        if flags & flag == 0 {
            continue;
        }
        let Some(count) = u16_at(data, at).map(usize::from) else { break };
        at += 2;
        let width = if flags & IS_UNICODE != 0 { 2 } else { 1 };
        let Some(bytes) = count.checked_mul(width).and_then(|len| data.get(at..at.checked_add(len)?)) else { break };
        if flag == HAS_RELATIVE_PATH {
            relative = Some(if width == 2 {
                String::from_utf16_lossy(&bytes.as_chunks::<2>().0.iter().map(|pair| u16::from_le_bytes(*pair)).collect::<Vec<_>>())
            } else {
                decode_ansi(bytes)
            });
        }
        at += bytes.len();
    }

    // Extra data blocks, ending in a block smaller than its own size field.
    let mut expanded: Option<String> = None;
    while let Some(size) = u32_at(data, at).map(|size| size as usize).filter(|size| *size >= 8) {
        let Some(block) = at.checked_add(size).and_then(|end| data.get(at..end)) else { break };
        if u32_at(block, 4) == Some(ENVIRONMENT_BLOCK) {
            // 260 ANSI bytes, then the same again as 260 UTF-16 units; prefer the Unicode form.
            expanded = utf16_at(block, 8 + 260).filter(|s| !s.is_empty()).or_else(|| ansi_at(block, 8).filter(|s| !s.is_empty()));
        }
        at += size;
    }

    if let Some(target) = target.filter(|target| !target.is_empty()) {
        return Some(PathBuf::from(target));
    }
    if let Some(expanded) = expanded {
        return Some(PathBuf::from(expand_env(&expanded)));
    }
    let relative = relative.filter(|relative| !relative.is_empty())?;
    Some(match link_dir {
        Some(dir) if !is_absolute_windows(&relative) => resolve_relative(dir, &relative),
        _ => PathBuf::from(relative),
    })
}

/// The absolute target in a LinkInfo block: a local base path or a network share name, with the
/// common path suffix appended to either. Offsets are from the start of the block; the Unicode
/// forms exist only when the block header is at least 0x24 bytes.
fn link_info_target(info: &[u8]) -> Option<String> {
    if info.len() < 0x1C {
        return None;
    }
    let header = u32_at(info, 4)? as usize;
    let flags = u32_at(info, 8)?;
    let offset = |at: usize| u32_at(info, at).map(|value| value as usize).filter(|value| *value != 0);
    let text = |ansi: usize, unicode: usize| -> Option<String> {
        if header >= 0x24 {
            if let Some(text) = offset(unicode).and_then(|at| utf16_at(info, at)).filter(|text| !text.is_empty()) {
                return Some(text);
            }
        }
        offset(ansi).and_then(|at| ansi_at(info, at))
    };
    let suffix = text(24, 32).unwrap_or_default();
    if flags & 0x1 != 0 {
        if let Some(base) = text(16, 28).filter(|base| !base.is_empty()) {
            return Some(join_windows(&base, &suffix));
        }
    }
    if flags & 0x2 != 0 {
        if let Some(at) = offset(20) {
            if let Some(share) = network_name(info.get(at..)?).filter(|share| !share.is_empty()) {
                return Some(join_windows(&share, &suffix));
            }
        }
    }
    None
}

/// The `\\server\share` name in a CommonNetworkRelativeLink block. Its Unicode offsets are present
/// only when the ANSI name starts past the fixed 0x14-byte header.
fn network_name(block: &[u8]) -> Option<String> {
    let name_at = u32_at(block, 8)? as usize;
    if name_at > 0x14 {
        if let Some(name) = u32_at(block, 20).map(|value| value as usize).filter(|value| *value != 0).and_then(|at| utf16_at(block, at)).filter(|name| !name.is_empty()) {
            return Some(name);
        }
    }
    ansi_at(block, name_at)
}

/// `base` + `\` + `suffix`, without doubling or dropping the separator at a root like `C:\`.
fn join_windows(base: &str, suffix: &str) -> String {
    let suffix = suffix.trim_start_matches(['\\', '/']);
    if suffix.is_empty() {
        return base.to_string();
    }
    format!("{}\\{suffix}", base.trim_end_matches(['\\', '/']))
}

fn is_absolute_windows(path: &str) -> bool {
    let bytes = path.as_bytes();
    path.starts_with(['\\', '/']) || (bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && (bytes[2] == b'\\' || bytes[2] == b'/'))
}
/// A UNC path, but not the `\\?\` / `\\.\` extended-length forms, which are local.
fn is_network_path(path: &str) -> bool {
    (path.starts_with("\\\\") || path.starts_with("//")) && !path.starts_with("\\\\?\\") && !path.starts_with("\\\\.\\")
}

/// `%NAME%` expansion against the environment, matched case-insensitively as Windows matches it.
/// A variable that is not set is left as written.
fn expand_env(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find('%') {
        let Some(close) = rest[open + 1..].find('%').map(|at| open + 1 + at) else { break };
        let name = &rest[open + 1..close];
        if name.is_empty() {
            break;
        }
        out.push_str(&rest[..open]);
        match env_var(name) {
            Some(value) => out.push_str(&value),
            None => out.push_str(&rest[open..=close]),
        }
        rest = &rest[close + 1..];
    }
    out.push_str(rest);
    out
}
fn env_var(name: &str) -> Option<String> {
    if let Some(value) = std::env::var_os(name) {
        return Some(value.to_string_lossy().into_owned());
    }
    std::env::vars_os().find(|(key, _)| key.to_string_lossy().eq_ignore_ascii_case(name)).map(|(_, value)| value.to_string_lossy().into_owned())
}

/// `relative` (with `\` separators, `.`/`..` parts) resolved against the shortcut's folder,
/// lexically: nothing on disk is consulted, so a target that has moved still resolves as written.
fn resolve_relative(dir: &Path, relative: &str) -> PathBuf {
    let raw = dir.to_string_lossy();
    let sep = if raw.contains('\\') { '\\' } else { '/' };
    let mut out = raw.trim_end_matches(['\\', '/']).to_string();
    if out.is_empty() && raw.starts_with(['\\', '/']) {
        out.push(sep); // the folder was a root, `/` or `\`
    }
    for part in relative.split(['\\', '/']) {
        match part {
            "" | "." => {}
            ".." => {
                // Step up one folder, but never past a root such as `C:` or the leading `/`.
                if let Some(at) = out.rfind(['\\', '/']) {
                    out.truncate(at.max(1));
                } else if !out.ends_with(':') {
                    out.clear();
                }
            }
            part => {
                if !out.is_empty() && !out.ends_with(['\\', '/']) {
                    out.push(sep);
                }
                out.push_str(part);
            }
        }
    }
    PathBuf::from(if out.is_empty() { sep.to_string() } else { out })
}

/// The last component of a Windows path, splitting on `\` as well as `/` so it works anywhere.
fn base_name(path: &str) -> String {
    path.trim_end_matches(['\\', '/']).rsplit(['\\', '/']).next().unwrap_or_default().to_string()
}
fn link_stem(link: &Path) -> String {
    let name = base_name(&link.to_string_lossy());
    name.get(..name.len().saturating_sub(4)).filter(|_| name.to_lowercase().ends_with(".lnk")).unwrap_or(&name).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// A shortcut header plus `body`, with the given LinkFlags.
    fn lnk(flags: u32, body: &[u8]) -> Vec<u8> {
        let mut data = Vec::new();
        data.extend_from_slice(&76u32.to_le_bytes());
        data.extend_from_slice(&LINK_CLSID);
        data.extend_from_slice(&flags.to_le_bytes());
        data.resize(76, 0);
        data.extend_from_slice(body);
        data
    }
    fn ansi(text: &str) -> Vec<u8> {
        text.bytes().chain([0]).collect()
    }
    fn utf16(text: &str) -> Vec<u8> {
        text.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect()
    }
    /// A LinkInfo block. `local`/`share` are the base path or `\\server\share`; with `unicode` the
    /// block also carries UTF-16 forms, which deliberately differ so tests can tell which was read.
    fn link_info(local: Option<&str>, share: Option<&str>, suffix: &str, unicode: bool) -> Vec<u8> {
        let header = if unicode { 0x24 } else { 0x1C };
        let mut tail: Vec<u8> = Vec::new();
        let at = |tail: &Vec<u8>| header + tail.len();
        let (mut local_at, mut share_at, mut local_u_at, mut suffix_u_at) = (0, 0, 0, 0);
        if let Some(local) = local {
            local_at = at(&tail);
            tail.extend(ansi(local));
        }
        if let Some(share) = share {
            share_at = at(&tail);
            // CommonNetworkRelativeLink: size, flags, name offset, device offset, provider, name.
            let name = ansi(share);
            tail.extend_from_slice(&((20 + name.len()) as u32).to_le_bytes());
            tail.extend_from_slice(&0u32.to_le_bytes());
            tail.extend_from_slice(&20u32.to_le_bytes());
            tail.extend_from_slice(&0u32.to_le_bytes());
            tail.extend_from_slice(&0u32.to_le_bytes());
            tail.extend(name);
        }
        let suffix_at = at(&tail);
        tail.extend(ansi(suffix));
        if unicode {
            if let Some(local) = local {
                local_u_at = at(&tail);
                tail.extend(utf16(&local.replace("ANSI", "UNICODE")));
            }
            suffix_u_at = at(&tail);
            tail.extend(utf16(&suffix.replace("ansi", "unicode")));
        }
        let flags = u32::from(local.is_some()) | (u32::from(share.is_some()) << 1);
        let mut info = Vec::new();
        for value in [(header + tail.len()) as u32, header as u32, flags, 0, local_at as u32, share_at as u32, suffix_at as u32] {
            info.extend_from_slice(&value.to_le_bytes());
        }
        if unicode {
            info.extend_from_slice(&(local_u_at as u32).to_le_bytes());
            info.extend_from_slice(&(suffix_u_at as u32).to_le_bytes());
        }
        info.extend(tail);
        info
    }
    /// A counted Unicode string, as StringData stores it (count first, no terminator).
    fn counted(text: &str) -> Vec<u8> {
        let units: Vec<u16> = text.encode_utf16().collect();
        let mut data = (units.len() as u16).to_le_bytes().to_vec();
        data.extend(units.iter().flat_map(|unit| unit.to_le_bytes()));
        data
    }

    #[test]
    fn local_target_from_link_info() {
        let info = link_info(Some(r"C:\Users\me"), None, r"Documents\report.docx", false);
        let data = lnk(HAS_LINK_INFO, &info);
        assert_eq!(parse_link_target(&data).unwrap(), PathBuf::from(r"C:\Users\me\Documents\report.docx"));
    }

    #[test]
    fn unicode_target_wins_over_ansi() {
        let info = link_info(Some(r"C:\ANSI"), None, r"ansi\file.txt", true);
        let data = lnk(HAS_LINK_INFO, &info);
        assert_eq!(parse_link_target(&data).unwrap(), PathBuf::from(r"C:\UNICODE\unicode\file.txt"));
    }

    #[test]
    fn network_target_from_link_info() {
        let info = link_info(None, Some(r"\\server\share"), r"team\plan.xlsx", false);
        let data = lnk(HAS_LINK_INFO, &info);
        assert_eq!(parse_link_target(&data).unwrap(), PathBuf::from(r"\\server\share\team\plan.xlsx"));
        assert!(is_network_path(r"\\server\share\team\plan.xlsx"));
        assert!(!is_network_path(r"\\?\C:\local\file.txt"));
    }

    #[test]
    fn id_list_and_counted_strings_are_skipped() {
        let mut body = Vec::new();
        body.extend_from_slice(&4u16.to_le_bytes()); // ID list size, then that many bytes
        body.extend_from_slice(&[0x14, 0x00, 0x1F, 0x50]);
        body.extend(link_info(Some(r"D:\"), None, "photo.jpg", false));
        body.extend(counted("a name")); // HasName comes before the relative path
        body.extend(counted(r".\photo.jpg"));
        let data = lnk(HAS_ID_LIST | HAS_LINK_INFO | HAS_NAME | HAS_RELATIVE_PATH | IS_UNICODE, &body);
        assert_eq!(parse_link_target(&data).unwrap(), PathBuf::from(r"D:\photo.jpg"));
    }

    #[test]
    fn relative_path_is_the_fallback() {
        let mut body = counted("notes");
        body.extend(counted(r"..\..\..\..\..\Documents\notes.txt"));
        let data = lnk(HAS_NAME | HAS_RELATIVE_PATH | IS_UNICODE, &body);
        assert_eq!(parse_link_target(&data).unwrap(), PathBuf::from(r"..\..\..\..\..\Documents\notes.txt"));
        let dir = Path::new(r"C:\Users\me\AppData\Roaming\Microsoft\Windows\Recent");
        assert_eq!(parse_link(&data, Some(dir)).unwrap(), PathBuf::from(r"C:\Users\me\Documents\notes.txt"));
        assert_eq!(resolve_relative(Path::new("/tmp"), "../etc/hosts"), PathBuf::from("/etc/hosts"));
        assert_eq!(resolve_relative(Path::new(r"C:\Recent"), r"..\..\file.txt"), PathBuf::from(r"C:\file.txt"));
    }

    #[test]
    fn environment_block_is_expanded() {
        std::env::set_var("PIPBAR_RECENT_TEST_HOME", r"C:\Users\me");
        let mut block = Vec::new();
        block.extend_from_slice(&788u32.to_le_bytes());
        block.extend_from_slice(&ENVIRONMENT_BLOCK.to_le_bytes());
        let mut ansi_field = ansi(r"%PIPBAR_RECENT_TEST_HOME%\ansi.txt");
        ansi_field.resize(260, 0);
        block.extend(ansi_field);
        let mut unicode_field = utf16(r"%pipbar_recent_test_home%\Documents\env.txt");
        unicode_field.resize(520, 0);
        block.extend(unicode_field);
        block.extend_from_slice(&0u32.to_le_bytes()); // terminal block
        let data = lnk(IS_UNICODE, &block);
        assert_eq!(parse_link_target(&data).unwrap(), PathBuf::from(r"C:\Users\me\Documents\env.txt"));
        std::env::remove_var("PIPBAR_RECENT_TEST_HOME");
        assert_eq!(expand_env(r"%NO_SUCH_VARIABLE_HERE%\x"), r"%NO_SUCH_VARIABLE_HERE%\x");
    }

    #[test]
    fn corrupt_shortcuts_do_not_panic() {
        let info = link_info(Some(r"C:\Users\me"), None, "file.txt", true);
        let valid = lnk(HAS_LINK_INFO | HAS_RELATIVE_PATH | IS_UNICODE, &[info, counted(r".\file.txt")].concat());
        for cut in 0..valid.len() {
            let _ = parse_link_target(&valid[..cut]);
        }
        for at in 0..valid.len() {
            let mut broken = valid.clone();
            broken[at] = 0xFF;
            let _ = parse_link_target(&broken);
        }
        assert_eq!(parse_link_target(b"not a shortcut at all"), None);
        assert_eq!(parse_link_target(&[]), None);
    }

    #[test]
    fn lists_newest_first_with_limit_and_no_duplicates() {
        let dir = std::env::temp_dir().join(format!("pipbar-recent-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("AutomaticDestinations")).unwrap();
        std::fs::create_dir_all(dir.join("folder.lnk")).unwrap(); // a directory, not a shortcut
        std::fs::write(dir.join("desktop.ini"), b"x").unwrap();

        let write = |name: &str, target: &str, modified: u64| {
            let path = dir.join(name);
            let info = link_info(Some(target), None, "", false);
            std::fs::write(&path, lnk(HAS_LINK_INFO, &info)).unwrap();
            let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            file.set_times(std::fs::FileTimes::new().set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(modified))).unwrap();
        };
        write("old.txt.lnk", r"C:\Docs\old.txt", 1_000);
        write("new.txt.lnk", r"C:\Docs\new.txt", 3_000);
        write("new again.txt.LNK", r"c:\docs\NEW.txt", 2_000); // same target, older: dropped
        write("mid.txt.lnk", r"C:\Docs\mid.txt", 2_500);
        std::fs::write(dir.join("broken.lnk"), b"junk").unwrap();
        let broken = std::fs::OpenOptions::new().write(true).open(dir.join("broken.lnk")).unwrap();
        broken.set_times(std::fs::FileTimes::new().set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(4_000))).unwrap();

        let all = list_in(&dir, 10);
        let names: Vec<&str> = all.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, ["broken", "new.txt", "mid.txt", "old.txt"]);
        assert_eq!(all[0].target, None);
        assert_eq!(all[0].path, dir.join("broken.lnk")); // unresolved: open the shortcut itself
        assert_eq!(all[0].exists, None);
        assert_eq!(all[1].target.as_deref(), Some(Path::new(r"C:\Docs\new.txt")));
        assert_eq!(all[1].path, PathBuf::from(r"C:\Docs\new.txt"));
        assert_eq!(all[1].exists, Some(false)); // no such file here, but it was checked
        assert!(!all[1].folder);

        assert_eq!(list_in(&dir, 2).len(), 2);
        assert!(list_in(&dir, 0).is_empty());
        assert!(list_in(&dir.join("no-such-folder"), 5).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
