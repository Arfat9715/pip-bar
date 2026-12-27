//! Battery health, and the GPU temperature Windows will not tell us.
//!
//! Battery health comes from the battery driver itself: enumerate the battery
//! device interfaces with SetupAPI, open each one, ask for its tag with
//! `IOCTL_BATTERY_QUERY_TAG`, then for `BatteryInformation` with
//! `IOCTL_BATTERY_QUERY_INFORMATION`. That reports the design capacity and
//! the current full-charge capacity, whose ratio is the health figure
//! `powercfg /batteryreport` shows. `setupapi.dll` is loaded at run time, as
//! `powrprof.dll` is in `power.rs`, so this needs no new dependency and no
//! extra `windows` crate feature.
//!
//! Honest limits:
//! - The numbers are whatever the firmware/driver reports. Some batteries
//!   report no capacity (`BATTERY_UNKNOWN_CAPACITY`), a design capacity that
//!   makes health read over 100% when new, or a cycle count of zero meaning
//!   "not reported". All of those surface as `None`/unclamped values here
//!   rather than being papered over.
//! - Capacities are milliwatt-hours unless the driver sets
//!   `BATTERY_CAPACITY_RELATIVE`, in which case they are in arbitrary units
//!   that are only comparable with each other; the ratio is still valid.
//!   Use [`BatteryHealth::design_mwh`]/[`BatteryHealth::full_charge_mwh`] if
//!   the unit matters.
//! - A desktop, a VM, or a driver that exposes no battery device yields
//!   `None`/an empty list. A UPS may appear in the list; its
//!   [`BatteryHealth::system`] flag is false, and [`battery_health`] prefers
//!   a real system battery over it.
//! - Enumeration plus two IOCTLs per battery is normally a few milliseconds
//!   but is driver-paced, and health changes over weeks, not seconds. Call
//!   this on a worker thread and cache the answer; do not poll it per frame.
//!
//! GPU temperature is [`gpu_temperature_c`], which currently always returns
//! `None`: there is no vendor-neutral Windows API for it. DXGI can enumerate
//! adapters but reports no temperature, and the WMI/ACPI thermal zones
//! (`MSAcpi_ThermalZoneTemperature`) are chassis/CPU zones that need admin
//! rights and are often stale — labelling one of those "GPU" would be a lie.
//! A real reading needs a vendor library (NVML for NVIDIA, ADL for AMD,
//! IGCL/Level Zero for Intel), none of which this shell bundles or loads.
//! If one is ever added, it can fill in that function without changing its
//! signature or its callers.
use std::ffi::c_void;
use std::sync::OnceLock;
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::System::IO::DeviceIoControl;
use windows::Win32::System::LibraryLoader::*;

/// One battery's health, as its driver reports it.
#[derive(Clone, Debug, PartialEq)]
pub struct BatteryHealth {
    /// Capacity when new. Milliwatt-hours unless `relative_capacity`.
    /// `None` when the driver does not report it.
    pub design_capacity: Option<u32>,
    /// Capacity at a full charge now, in the same unit as `design_capacity`.
    /// `None` when the driver does not report it.
    pub full_charge_capacity: Option<u32>,
    /// True when the capacities are in arbitrary relative units, not mWh.
    pub relative_capacity: bool,
    /// `full_charge / design * 100`. Deliberately not clamped to 100: a new
    /// battery can genuinely report a little over its design capacity, and
    /// the interface can clamp for display if it wants to. `None` when
    /// either capacity is unknown or the ratio is implausible (> 200%),
    /// which means the firmware numbers cannot be trusted as a pair.
    pub health_percent: Option<f32>,
    /// Charge cycles so far. `None` when the driver reports zero, which in
    /// practice means "not reported" far more often than a brand-new pack.
    pub cycle_count: Option<u32>,
    /// Four-character chemistry from the driver, e.g. `Li-I` or `LION`.
    /// Empty when it reports nothing usable.
    pub chemistry: String,
    /// Rechargeable, as opposed to a primary (disposable) battery.
    pub rechargeable: bool,
    /// The machine's own battery, as opposed to e.g. a UPS on USB.
    pub system: bool,
}

impl BatteryHealth {
    /// Design capacity in milliwatt-hours, when that is really its unit.
    pub fn design_mwh(&self) -> Option<u32> {
        (!self.relative_capacity).then_some(self.design_capacity).flatten()
    }
    /// Full-charge capacity in milliwatt-hours, when that is really its unit.
    pub fn full_charge_mwh(&self) -> Option<u32> {
        (!self.relative_capacity).then_some(self.full_charge_capacity).flatten()
    }
    /// How much capacity has been lost, `100 - health_percent`. Negative for
    /// a battery reporting over 100% health; `None` when health is unknown.
    pub fn wear_percent(&self) -> Option<f32> {
        self.health_percent.map(|h| 100.0 - h)
    }
}

/// Every battery Windows exposes, system batteries and UPSes alike, in
/// enumeration order. Empty when there is none or SetupAPI is unavailable.
pub fn battery_health_all() -> Vec<BatteryHealth> {
    let Some(api) = setup_api() else { return vec![] };
    battery_paths(api).iter().filter_map(|p| query_battery(p)).collect()
}

/// The machine's own battery: the first system battery, or the first battery
/// of any kind if none claims to be one. `None` on a machine with no battery.
///
/// With two system batteries (some laptops) this is only the first; use
/// [`battery_health_all`] and add the capacities up if a combined figure is
/// wanted.
pub fn battery_health() -> Option<BatteryHealth> {
    let all = battery_health_all();
    all.iter().find(|b| b.system).cloned().or_else(|| all.into_iter().next())
}

/// GPU temperature in degrees Celsius.
///
/// Always `None` for now — see the module docs. There is no vendor-neutral
/// Windows API for this, and guessing from an ACPI thermal zone would report
/// some other sensor's temperature under the GPU's name.
pub fn gpu_temperature_c() -> Option<f32> {
    None
}

// --- The battery driver interface (batclass.h), declared by hand. ---

/// `CTL_CODE(FILE_DEVICE_BATTERY, 0x10, METHOD_BUFFERED, FILE_READ_ACCESS)`.
const IOCTL_BATTERY_QUERY_TAG: u32 = 0x0029_4040;
/// `CTL_CODE(FILE_DEVICE_BATTERY, 0x11, METHOD_BUFFERED, FILE_READ_ACCESS)`.
const IOCTL_BATTERY_QUERY_INFORMATION: u32 = 0x0029_4044;
/// `BATTERY_QUERY_INFORMATION_LEVEL::BatteryInformation`.
const BATTERY_INFORMATION_LEVEL: u32 = 0;
const BATTERY_SYSTEM_BATTERY: u32 = 0x8000_0000;
const BATTERY_CAPACITY_RELATIVE: u32 = 0x4000_0000;
const BATTERY_UNKNOWN_CAPACITY: u32 = u32::MAX;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct BatteryQueryInformation {
    tag: u32,
    information_level: u32,
    /// Only meaningful for the estimated-time level; zero here.
    at_rate: i32,
}

/// `BATTERY_INFORMATION`. The alert/bias fields are read because they are in
/// the middle of the structure, not because anything uses them.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct BatteryInformationRaw {
    capabilities: u32,
    /// 0 = non-rechargeable, 1 = rechargeable.
    technology: u8,
    reserved: [u8; 3],
    chemistry: [u8; 4],
    designed_capacity: u32,
    full_charged_capacity: u32,
    default_alert1: u32,
    default_alert2: u32,
    critical_bias: u32,
    cycle_count: u32,
}

/// Bytes through `full_charged_capacity`: the least a reply must contain for
/// the health figure to mean anything, if a driver returns a short structure.
const BATTERY_INFORMATION_MIN: usize = 20;

fn capacity(v: u32) -> Option<u32> {
    (v != 0 && v != BATTERY_UNKNOWN_CAPACITY).then_some(v)
}

fn health_from(raw: &BatteryInformationRaw) -> BatteryHealth {
    let design_capacity = capacity(raw.designed_capacity);
    let full_charge_capacity = capacity(raw.full_charged_capacity);
    let health_percent = match (design_capacity, full_charge_capacity) {
        (Some(design), Some(full)) => {
            let percent = full as f32 / design as f32 * 100.0;
            (percent.is_finite() && percent <= 200.0).then_some(percent)
        }
        _ => None,
    };
    let chemistry_bytes: Vec<u8> = raw.chemistry.iter().copied().take_while(|b| *b != 0).collect();
    let chemistry = if chemistry_bytes.iter().all(|b| b.is_ascii_graphic() || *b == b' ') {
        String::from_utf8_lossy(&chemistry_bytes).trim().to_string()
    } else {
        String::new()
    };
    BatteryHealth {
        design_capacity,
        full_charge_capacity,
        relative_capacity: raw.capabilities & BATTERY_CAPACITY_RELATIVE != 0,
        health_percent,
        cycle_count: (raw.cycle_count != 0).then_some(raw.cycle_count),
        chemistry,
        rechargeable: raw.technology == 1,
        system: raw.capabilities & BATTERY_SYSTEM_BATTERY != 0,
    }
}

/// Open one battery device and ask it for its information. The tag is asked
/// for afresh on a retry, because it changes when a battery is swapped and a
/// stale tag makes the information query fail.
fn query_battery(path: &str) -> Option<BatteryHealth> {
    unsafe {
        // Read access is what the query IOCTLs ask for; some drivers insist
        // on the read/write open the Microsoft sample uses, so fall back.
        let handle = [GENERIC_READ.0, GENERIC_READ.0 | GENERIC_WRITE.0]
            .into_iter()
            .find_map(|access| CreateFileW(&HSTRING::from(path), access, FILE_SHARE_READ | FILE_SHARE_WRITE, None, OPEN_EXISTING, Default::default(), None).ok())?;
        let mut out = None;
        for _ in 0..2 {
            // Input is how long to wait for the battery to be ready; zero
            // means answer now or fail, and the retry covers a slow start.
            let (wait, mut tag, mut returned) = (0u32, 0u32, 0u32);
            let tagged = DeviceIoControl(
                handle,
                IOCTL_BATTERY_QUERY_TAG,
                Some(&wait as *const u32 as _),
                size_of::<u32>() as u32,
                Some(&mut tag as *mut u32 as _),
                size_of::<u32>() as u32,
                Some(&mut returned),
                None,
            );
            if tagged.is_err() || returned < size_of::<u32>() as u32 || tag == 0 {
                continue;
            }
            let query = BatteryQueryInformation { tag, information_level: BATTERY_INFORMATION_LEVEL, at_rate: 0 };
            let (mut raw, mut returned) = (BatteryInformationRaw::default(), 0u32);
            if DeviceIoControl(
                handle,
                IOCTL_BATTERY_QUERY_INFORMATION,
                Some(&query as *const BatteryQueryInformation as _),
                size_of::<BatteryQueryInformation>() as u32,
                Some(&mut raw as *mut BatteryInformationRaw as _),
                size_of::<BatteryInformationRaw>() as u32,
                Some(&mut returned),
                None,
            )
            .is_ok()
                && returned as usize >= BATTERY_INFORMATION_MIN
            {
                out = Some(health_from(&raw));
                break;
            }
        }
        let _ = CloseHandle(handle);
        out
    }
}

// --- SetupAPI, loaded at run time (setupapi.dll is not behind a feature
// this workspace enables, and adding one for four functions is not worth
// touching the shared Cargo.toml). ---

/// `GUID_DEVCLASS_BATTERY`, which is also the battery device-interface GUID.
const GUID_BATTERY: GUID = GUID::from_u128(0x7263_1e54_78a4_11d0_bc7f_00aa_00b7_b32a);
const DIGCF_PRESENT: u32 = 0x0000_0002;
const DIGCF_DEVICEINTERFACE: u32 = 0x0000_0010;

/// `SP_DEVICE_INTERFACE_DATA`.
#[repr(C)]
#[derive(Clone, Copy)]
struct DeviceInterfaceData {
    cb_size: u32,
    interface_class_guid: GUID,
    flags: u32,
    reserved: usize,
}

/// `SP_DEVICE_INTERFACE_DETAIL_DATA_W`, only for its size: the real thing is
/// variable-length, with the path running past the one character declared.
#[repr(C)]
struct DeviceInterfaceDetailData {
    cb_size: u32,
    device_path: [u16; 1],
}

type SetupDiGetClassDevsW = unsafe extern "system" fn(*const GUID, PCWSTR, HWND, u32) -> HANDLE;
type SetupDiEnumDeviceInterfaces = unsafe extern "system" fn(HANDLE, *mut c_void, *const GUID, u32, *mut DeviceInterfaceData) -> BOOL;
type SetupDiGetDeviceInterfaceDetailW = unsafe extern "system" fn(HANDLE, *mut DeviceInterfaceData, *mut u8, u32, *mut u32, *mut c_void) -> BOOL;
type SetupDiDestroyDeviceInfoList = unsafe extern "system" fn(HANDLE) -> BOOL;

#[derive(Clone, Copy)]
struct SetupApi {
    get_class_devs: SetupDiGetClassDevsW,
    enum_interfaces: SetupDiEnumDeviceInterfaces,
    interface_detail: SetupDiGetDeviceInterfaceDetailW,
    destroy_list: SetupDiDestroyDeviceInfoList,
}

fn setup_api() -> Option<SetupApi> {
    static API: OnceLock<Option<SetupApi>> = OnceLock::new();
    *API.get_or_init(|| unsafe {
        let dll = LoadLibraryExW(w!("setupapi.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
        Some(SetupApi {
            get_class_devs: std::mem::transmute(GetProcAddress(dll, s!("SetupDiGetClassDevsW"))?),
            enum_interfaces: std::mem::transmute(GetProcAddress(dll, s!("SetupDiEnumDeviceInterfaces"))?),
            interface_detail: std::mem::transmute(GetProcAddress(dll, s!("SetupDiGetDeviceInterfaceDetailW"))?),
            destroy_list: std::mem::transmute(GetProcAddress(dll, s!("SetupDiDestroyDeviceInfoList"))?),
        })
    })
}

/// The device paths of every battery present, e.g. `\\?\ACPI#PNP0C0A#...`.
fn battery_paths(api: SetupApi) -> Vec<String> {
    unsafe {
        let list = (api.get_class_devs)(&GUID_BATTERY, PCWSTR::null(), HWND::default(), DIGCF_PRESENT | DIGCF_DEVICEINTERFACE);
        if list.is_invalid() {
            return vec![];
        }
        let mut paths = vec![];
        // No machine has anywhere near this many batteries; the cap only
        // guards against a driver that never says "no more".
        for index in 0..16u32 {
            let mut interface = DeviceInterfaceData { cb_size: size_of::<DeviceInterfaceData>() as u32, interface_class_guid: GUID::zeroed(), flags: 0, reserved: 0 };
            if !(api.enum_interfaces)(list, std::ptr::null_mut(), &GUID_BATTERY, index, &mut interface).as_bool() {
                break;
            }
            // First call sizes the buffer (and fails, as documented, with
            // the required size filled in); second call fills it.
            let mut required = 0u32;
            let _ = (api.interface_detail)(list, &mut interface, std::ptr::null_mut(), 0, &mut required, std::ptr::null_mut());
            if required as usize <= size_of::<u32>() || required > 64 * 1024 {
                continue;
            }
            // u32 backing keeps the buffer aligned for the cb_size it starts
            // with; the path follows it as UTF-16.
            let mut buffer = vec![0u32; (required as usize).div_ceil(size_of::<u32>())];
            buffer[0] = size_of::<DeviceInterfaceDetailData>() as u32;
            let mut filled = 0u32;
            if !(api.interface_detail)(list, &mut interface, buffer.as_mut_ptr() as *mut u8, required, &mut filled, std::ptr::null_mut()).as_bool() {
                continue;
            }
            let units = (required as usize - size_of::<u32>()) / size_of::<u16>();
            let path = std::slice::from_raw_parts(buffer.as_ptr().add(1) as *const u16, units);
            let path = String::from_utf16_lossy(&path[..path.iter().position(|c| *c == 0).unwrap_or(path.len())]);
            if !path.is_empty() {
                paths.push(path);
            }
        }
        let _ = (api.destroy_list)(list);
        paths
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(designed: u32, full: u32) -> BatteryInformationRaw {
        BatteryInformationRaw {
            capabilities: BATTERY_SYSTEM_BATTERY,
            technology: 1,
            chemistry: *b"Li-I",
            designed_capacity: designed,
            full_charged_capacity: full,
            cycle_count: 412,
            ..Default::default()
        }
    }

    #[test]
    fn health_is_full_over_design() {
        let h = health_from(&raw(50_000, 41_000));
        assert_eq!(h.health_percent, Some(82.0));
        assert_eq!(h.wear_percent(), Some(18.0));
        assert_eq!((h.design_mwh(), h.full_charge_mwh()), (Some(50_000), Some(41_000)));
        assert_eq!((h.cycle_count, h.chemistry.as_str(), h.rechargeable, h.system), (Some(412), "Li-I", true, true));
    }

    #[test]
    fn unknown_and_implausible_capacities_have_no_health() {
        for (designed, full) in [(0, 41_000), (50_000, 0), (BATTERY_UNKNOWN_CAPACITY, 41_000), (50_000, BATTERY_UNKNOWN_CAPACITY), (10_000, 50_000)] {
            assert_eq!(health_from(&raw(designed, full)).health_percent, None, "{designed}/{full}");
        }
        assert_eq!(health_from(&raw(0, 41_000)).design_capacity, None);
        // A new battery reporting a little over design is believed, unclamped.
        assert_eq!(health_from(&raw(50_000, 51_500)).health_percent, Some(103.0));
    }

    #[test]
    fn relative_capacity_is_not_milliwatt_hours() {
        let mut r = raw(100, 80);
        r.capabilities |= BATTERY_CAPACITY_RELATIVE;
        let h = health_from(&r);
        assert!(h.relative_capacity);
        assert_eq!((h.design_capacity, h.full_charge_capacity, h.health_percent), (Some(100), Some(80), Some(80.0)));
        assert_eq!((h.design_mwh(), h.full_charge_mwh()), (None, None));
    }

    #[test]
    fn unreported_cycle_count_and_chemistry_are_empty() {
        let mut r = raw(50_000, 41_000);
        r.cycle_count = 0;
        r.chemistry = [0; 4];
        r.capabilities = 0;
        r.technology = 0;
        let h = health_from(&r);
        assert_eq!((h.cycle_count, h.chemistry.as_str(), h.rechargeable, h.system), (None, "", false, false));
        r.chemistry = [0xFF, b'L', 0, 0];
        assert_eq!(health_from(&r).chemistry, "");
    }

    #[test]
    fn structures_have_the_size_windows_expects() {
        assert_eq!(size_of::<BatteryQueryInformation>(), 12);
        assert_eq!(size_of::<BatteryInformationRaw>(), 36);
        assert_eq!(std::mem::offset_of!(BatteryInformationRaw, designed_capacity), 12);
        assert_eq!(std::mem::offset_of!(BatteryInformationRaw, full_charged_capacity), 16);
        assert_eq!(std::mem::offset_of!(BatteryInformationRaw, cycle_count), 32);
        assert_eq!(size_of::<DeviceInterfaceDetailData>(), 8);
        #[cfg(target_pointer_width = "64")]
        assert_eq!(size_of::<DeviceInterfaceData>(), 32);
        #[cfg(target_pointer_width = "32")]
        assert_eq!(size_of::<DeviceInterfaceData>(), 28);
    }

    #[test]
    fn gpu_temperature_is_honestly_unknown() {
        assert_eq!(gpu_temperature_c(), None);
    }
}
