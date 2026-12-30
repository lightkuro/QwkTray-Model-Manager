//! CPU temperature. Windows has no reading of its own that works on most PCs, and asking the CPU takes a driver and
//! administrator rights. So it comes from a monitoring program that's already running and shares its readings in
//! memory: QwkTray's own helper (Settings › Extensions, tempget.rs), MSI Afterburner, HWiNFO (with "Shared Memory
//! Support" on) or Core Temp. Without one there is no reading.

use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::System::Memory::*;

use crate::win::wide;

/// Whole °C, and the program it's from.
pub fn read() -> Option<(u32, &'static str)> {
    let from = |map: &str, parse: fn(&[u8]) -> Option<f64>, name| Some((celsius(parse(&shared(map)?)?)?, name));
    from(crate::temp_link::MAP, helper, "PawnIO")
        .or_else(|| from("MAHMSharedMemory", afterburner, "MSI Afterburner"))
        .or_else(|| from(r"Global\HWiNFO_SENS_SM2", hwinfo, "HWiNFO"))
        .or_else(|| from("CoreTempMappingObjectEx", core_temp, "Core Temp"))
}

fn helper(m: &[u8]) -> Option<f64> {
    crate::temp_link::unpack(m, unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount64() })
}

fn celsius(t: f64) -> Option<u32> {
    (t > 1.0 && t < 130.0).then(|| t.round() as u32)
}

/// A copy of a program's shared memory (None: that program isn't running).
fn shared(name: &str) -> Option<Vec<u8>> {
    unsafe {
        let map = OpenFileMappingW(FILE_MAP_READ, 0, wide(name).as_ptr());
        if map.is_null() {
            return None;
        }
        let view = MapViewOfFile(map, FILE_MAP_READ, 0, 0, 0);
        CloseHandle(map); // the view keeps it
        if view.Value.is_null() {
            return None;
        }
        let mut info: MEMORY_BASIC_INFORMATION = std::mem::zeroed();
        let known = VirtualQuery(view.Value, &mut info, std::mem::size_of::<MEMORY_BASIC_INFORMATION>()) != 0;
        let size = if known { info.RegionSize.min(4 << 20) } else { 0 };
        let mut out = vec![0u8; size];
        std::ptr::copy_nonoverlapping(view.Value as *const u8, out.as_mut_ptr(), size);
        UnmapViewOfFile(view);
        Some(out)
    }
}

fn bytes<const N: usize>(m: &[u8], at: usize) -> Option<[u8; N]> {
    m.get(at..at.checked_add(N)?)?.try_into().ok()
}
fn int(m: &[u8], at: usize) -> Option<usize> {
    bytes(m, at).map(|b| u32::from_le_bytes(b) as usize)
}
fn float(m: &[u8], at: usize) -> Option<f64> {
    bytes(m, at).map(|b| f32::from_le_bytes(b) as f64)
}

/// MAHMSharedMemory.h (in Afterburner's SDK folder): a header, then entries of five 260-byte texts, the value, its two
/// limits, flags, GPU and source id.
fn afterburner(m: &[u8]) -> Option<f64> {
    const CPU_TEMPERATURE: usize = 0x80;
    if int(m, 0)? != 0x4D41_484D || int(m, 4)? < 0x2_0000 {
        return None; // 'MAHM'; 0xDEAD while it closes
    }
    let (head, count, size) = (int(m, 8)?, int(m, 12)?.min(1000), int(m, 16)?);
    (0..count).map(|i| head + i * size).find(|e| int(m, e + 1320) == Some(CPU_TEMPERATURE)).and_then(|e| float(m, e + 1300))
}

/// HWiNFO's sensor memory: where the readings are and their size, then each one's kind (1: temperature), names and value.
fn hwinfo(m: &[u8]) -> Option<f64> {
    if m.get(..4)? == b"DEAD" {
        return None;
    }
    let (start, size, count) = (int(m, 32)?, int(m, 36)?, int(m, 40)?.min(5000));
    let temps: Vec<(String, f64)> = (0..count)
        .map(|i| start + i * size)
        .filter(|e| int(m, *e) == Some(1))
        .filter_map(|e| {
            let name = m.get(e + 12..e + 140)?;
            let end = name.iter().position(|c| *c == 0).unwrap_or(name.len());
            Some((String::from_utf8_lossy(&name[..end]).into_owned(), f64::from_le_bytes(bytes(m, e + 284)?)))
        })
        .collect();
    // AMD's own name for it, then Intel's
    ["CPU (Tctl/Tdie)", "CPU (Tdie)", "CPU (Tctl)", "CPU Package"].iter().find_map(|n| temps.iter().find(|t| t.0 == *n)).map(|t| t.1)
}

/// Core Temp's memory: the load of 256 cores, TjMax of 128 CPUs, the counts, the temperature of 256 cores…; the hottest counts.
fn core_temp(m: &[u8]) -> Option<f64> {
    let (cores, cpus) = (int(m, 1536)?, int(m, 1540)?);
    let (fahrenheit, below_max) = (*m.get(2684)? != 0, *m.get(2685)? != 0);
    let max = (0..(cores * cpus.max(1)).min(256))
        .filter_map(|i| {
            let t = float(m, 1544 + i * 4)?;
            Some(if below_max { int(m, 1024 + (i / cores.max(1)).min(127) * 4)? as f64 - t } else { t })
        })
        .fold(f64::MIN, f64::max);
    (max > f64::MIN).then(|| if fahrenheit { (max - 32.0) * 5.0 / 9.0 } else { max })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(m: &mut [u8], at: usize, b: &[u8]) {
        m[at..at + b.len()].copy_from_slice(b);
    }

    fn mahm() -> Vec<u8> {
        let mut m = vec![0u8; 32 + 3 * 1324];
        for (i, v) in [0x4D41_484Du32, 0x2_0000, 32, 3, 1324].iter().enumerate() {
            put(&mut m, i * 4, &v.to_le_bytes());
        }
        for (i, (id, v)) in [(0u32, 45.0f32), (0x80, 61.6), (0x90, 12.0)].iter().enumerate() {
            put(&mut m, 32 + i * 1324 + 1300, &v.to_le_bytes());
            put(&mut m, 32 + i * 1324 + 1320, &id.to_le_bytes());
        }
        m
    }

    #[test]
    fn afterburners_cpu_temperature() {
        let mut m = mahm();
        assert_eq!(afterburner(&m).and_then(celsius), Some(62));
        // no value right now (FLT_MAX), closing, cut short: no reading rather than a wrong one
        put(&mut m, 32 + 1324 + 1300, &f32::MAX.to_le_bytes());
        assert_eq!(afterburner(&m).and_then(celsius), None);
        assert_eq!(afterburner(&mahm()[..1400]), None);
        put(&mut m, 0, &0xDEADu32.to_le_bytes());
        assert_eq!(afterburner(&m), None);
        assert_eq!(afterburner(&[]), None);
    }

    #[test]
    fn hwinfos_cpu_temperature() {
        let mut m = vec![0u8; 44 + 3 * 300];
        put(&mut m, 0, b"SiWH");
        for (at, v) in [(32, 44u32), (36, 300), (40, 3)] {
            put(&mut m, at, &v.to_le_bytes());
        }
        for (i, (kind, name, v)) in [(1u32, "Motherboard", 33.0f64), (1, "CPU (Tctl/Tdie)", 58.4), (5, "CPU Package", 70.0)].iter().enumerate() {
            let e = 44 + i * 300;
            put(&mut m, e, &kind.to_le_bytes());
            put(&mut m, e + 12, name.as_bytes());
            put(&mut m, e + 284, &v.to_le_bytes());
        }
        assert_eq!(hwinfo(&m).and_then(celsius), Some(58));
        put(&mut m, 0, b"DEAD");
        assert_eq!(hwinfo(&m), None);
    }

    #[test]
    fn core_temps_hottest_core() {
        let mut m = vec![0u8; 2700];
        put(&mut m, 1024, &90u32.to_le_bytes());
        put(&mut m, 1536, &2u32.to_le_bytes());
        put(&mut m, 1540, &1u32.to_le_bytes());
        put(&mut m, 1544, &50.0f32.to_le_bytes());
        put(&mut m, 1548, &54.0f32.to_le_bytes());
        assert_eq!(core_temp(&m), Some(54.0));
        m[2685] = 1; // set to show the distance to the CPU's limit
        assert_eq!(core_temp(&m), Some(40.0));
        m[2685] = 0;
        m[2684] = 1;
        put(&mut m, 1548, &122.0f32.to_le_bytes());
        assert_eq!(core_temp(&m), Some(50.0));
    }

    /// The whole way through Windows' shared memory, with a stand-in for Afterburner.
    #[test]
    fn reads_a_running_programs_memory() {
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        let m = mahm();
        let name = format!("QwkTrayTest{}", std::process::id());
        unsafe {
            let map = CreateFileMappingW(INVALID_HANDLE_VALUE, std::ptr::null(), PAGE_READWRITE, 0, m.len() as u32, wide(&name).as_ptr());
            let view = MapViewOfFile(map, FILE_MAP_WRITE, 0, 0, 0);
            std::ptr::copy_nonoverlapping(m.as_ptr(), view.Value as *mut u8, m.len());
            assert_eq!(shared(&name).as_deref().and_then(afterburner).and_then(celsius), Some(62));
            UnmapViewOfFile(view);
            CloseHandle(map);
        }
        assert!(shared(&name).is_none(), "gone once the program closes");
    }
}
