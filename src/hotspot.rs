//! GPU hotspot temperature from NVIDIA's driver: the hottest sensor on the GPU die (the "GPU Max"
//! thermal channel NVAPI reports), read live whether Qwen runs or not. `nvapi64.dll` is loaded only
//! while the GPU hotspot module is on; nothing is loaded when it is off or on another card.

use std::ffi::c_void;

#[cfg(windows)]
use windows_sys::Win32::Foundation::{FreeLibrary, HMODULE};
#[cfg(windows)]
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

#[cfg(windows)]
use crate::win::wide;

#[cfg(unix)]
use crate::linux::dl::{FreeLibrary, GetProcAddress, HMODULE, LoadLibrary};

const NVAPI_INITIALIZE: u32 = 0x0150_e828;
const NVAPI_UNLOAD: u32 = 0xd22b_dd7e;
const NVAPI_ENUM_PHYSICAL_GPUS: u32 = 0xe5ac_921f;
const NVAPI_GPU_THERM_CHANNEL_GET_INFO: u32 = 0x0bc8_163d;
const NVAPI_GPU_THERM_CHANNEL_GET_STATUS: u32 = 0x65fe_3aad;

/// thermal channel type 1: the hotspot (hottest point on the die); 0 is the core sensor, 3 memory
const CHANNEL_TYPE_HOTSPOT: u32 = 1;
const DEFAULT_SCALING: i32 = 256;

type QueryInterface = unsafe extern "C" fn(u32) -> *const c_void;
type Initialize = unsafe extern "C" fn() -> i32;
type Unload = unsafe extern "C" fn() -> i32;
type EnumPhysicalGpus = unsafe extern "C" fn(*mut *mut c_void, *mut u32) -> i32;
type GetChannelInfo = unsafe extern "C" fn(*mut c_void, *mut ChannelInfo) -> i32;
type GetChannelStatus = unsafe extern "C" fn(*mut c_void, *mut Thermals) -> i32;

/// NVAPI's version fields carry the struct's size in the low 16 bits and the interface version above it.
fn version<T>(v: u32) -> u32 {
    std::mem::size_of::<T>() as u32 | (v << 16)
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Channel {
    class: u32,
    channel_type: u32,
    rel_loc: u32,
    target_gpu: u32,
    scaling: i32,
    offset_sw: i32,
    min_temp: i32,
    max_temp: i32,
    is_temp_sim_supported: u8,
    flags: u8,
    offset_hw: i32,
    rsvd: [u8; 28],
    data: [u8; 16],
}

#[repr(C)]
struct ChannelInfo {
    version: u32,
    mask: i32,
    rsvd: [u8; 32],
    channels: [Channel; 32],
    primary_channel_idx: [u8; 5],
}

impl Default for ChannelInfo {
    fn default() -> Self {
        Self {
            version: version::<Self>(2),
            mask: 0,
            rsvd: [0; 32],
            channels: [Channel::default(); 32],
            primary_channel_idx: [u8::MAX; 5],
        }
    }
}

#[repr(C)]
struct Thermals {
    version: u32,
    mask: i32,
    rsvd: [u8; 32],
    temps: [i32; 32],
}

/// The hotspot channel's index: NVAPI's primary channel for type 1, as the driver lists it; if the
/// driver doesn't name it, the first channel of that type.
fn hotspot_channel(info: &ChannelInfo) -> Option<usize> {
    let mask = info.mask as u32;
    if let Some(&i) = info.primary_channel_idx.get(CHANNEL_TYPE_HOTSPOT as usize) {
        let i = usize::from(i);
        if i < info.channels.len() && mask & (1 << i) != 0 {
            return Some(i);
        }
    }
    (0..info.channels.len()).find(|&i| mask & (1 << i) != 0 && info.channels[i].channel_type == CHANNEL_TYPE_HOTSPOT)
}

/// A raw channel reading, scaled to whole °C, when it is a plausible temperature.
fn celsius(raw: i32, scaling: i32) -> Option<u32> {
    let scale = if scaling > 0 { scaling } else { DEFAULT_SCALING } as f64;
    let t = raw as f64 / scale;
    (t.is_finite() && t > 0.0 && t < 150.0).then(|| t.round() as u32)
}

fn proc<F: Copy>(query: QueryInterface, id: u32) -> Option<F> {
    let p = unsafe { query(id) };
    if p.is_null() {
        return None;
    }
    debug_assert_eq!(std::mem::size_of::<F>(), std::mem::size_of::<*const c_void>());
    Some(unsafe { std::mem::transmute_copy(&p) })
}

/// One open NVAPI session and the GPU thermal channel to read. Dropping it unloads NVAPI.
pub struct Hotspot {
    lib: HMODULE,
    unload: Option<Unload>,
    handle: *mut c_void,
    status: GetChannelStatus,
    channel: usize,
    mask: i32,
    scaling: i32,
}

impl Hotspot {
    pub fn open() -> Option<Hotspot> {
        unsafe { Self::open_inner() }
    }

    unsafe fn open_inner() -> Option<Hotspot> {
        #[cfg(windows)]
        let lib = unsafe { LoadLibraryW(wide("nvapi64.dll").as_ptr()) };
        #[cfg(unix)]
        let lib = unsafe { LoadLibrary("libnvidia-api.so.1") };
        if lib.is_null() {
            return None;
        }
        let Some(query_addr) = (unsafe { GetProcAddress(lib, b"nvapi_QueryInterface\0".as_ptr()) }) else {
            unsafe { FreeLibrary(lib) };
            return None;
        };
        let query: QueryInterface = unsafe { std::mem::transmute(query_addr) };
        let Some(initialize) = proc::<Initialize>(query, NVAPI_INITIALIZE) else {
            unsafe { FreeLibrary(lib) };
            return None;
        };
        let unload = proc::<Unload>(query, NVAPI_UNLOAD);
        let Some(enumerate) = proc::<EnumPhysicalGpus>(query, NVAPI_ENUM_PHYSICAL_GPUS) else {
            unsafe { FreeLibrary(lib) };
            return None;
        };
        let Some(get_info) = proc::<GetChannelInfo>(query, NVAPI_GPU_THERM_CHANNEL_GET_INFO) else {
            unsafe { FreeLibrary(lib) };
            return None;
        };
        let Some(get_status) = proc::<GetChannelStatus>(query, NVAPI_GPU_THERM_CHANNEL_GET_STATUS) else {
            unsafe { FreeLibrary(lib) };
            return None;
        };
        if unsafe { initialize() } != 0 {
            unsafe { FreeLibrary(lib) };
            return None;
        }
        let mut handles = [std::ptr::null_mut::<c_void>(); 64];
        let mut count = 0u32;
        if unsafe { enumerate(handles.as_mut_ptr(), &mut count) } != 0 {
            if let Some(f) = unload {
                unsafe { f() };
            }
            unsafe { FreeLibrary(lib) };
            return None;
        }
        for &handle in handles.iter().take(count.min(handles.len() as u32) as usize) {
            let mut info = ChannelInfo::default();
            if unsafe { get_info(handle, &mut info) } != 0 {
                continue;
            }
            let Some(channel) = hotspot_channel(&info) else { continue };
            let scaling = info.channels[channel].scaling;
            return Some(Hotspot {
                lib,
                unload,
                handle,
                status: get_status,
                channel,
                mask: info.mask,
                scaling: if scaling > 0 { scaling } else { DEFAULT_SCALING },
            });
        }
        if let Some(f) = unload {
            unsafe { f() };
        }
        unsafe { FreeLibrary(lib) };
        None
    }

    /// The hotspot now, rounded to whole degrees Celsius.
    pub fn read(&self) -> Option<u32> {
        let mut thermals = Thermals { version: version::<Thermals>(2), mask: self.mask, rsvd: [0; 32], temps: [0; 32] };
        if unsafe { (self.status)(self.handle, &mut thermals) } != 0 {
            return None;
        }
        celsius(*thermals.temps.get(self.channel)?, self.scaling)
    }
}

impl Drop for Hotspot {
    fn drop(&mut self) {
        if let Some(unload) = self.unload {
            unsafe { unload() };
        }
        unsafe { FreeLibrary(self.lib) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_the_primary_hotspot_channel_and_scales_it() {
        let mut info = ChannelInfo { mask: 0x1ff, primary_channel_idx: [0, 1, 255, 255, 255], ..Default::default() };
        info.channels[0].channel_type = 0;
        info.channels[1].channel_type = 1;
        info.channels[1].scaling = 256;
        assert_eq!(hotspot_channel(&info), Some(1));
        // no primary named (or outside the mask): the first channel of type 1
        info.primary_channel_idx[1] = 255;
        assert_eq!(hotspot_channel(&info), Some(1));
        info.channels[1].channel_type = 255;
        assert_eq!(hotspot_channel(&info), None);
        assert_eq!(celsius(13_600, 256), Some(53));
        assert_eq!(celsius(0, 256), None);
        assert_eq!(celsius(-5, 256), None);
        assert_eq!(celsius(100_000, 256), None);
    }

    #[test]
    fn reads_hotspot_from_this_nvidia_gpu_when_present() {
        let Some(h) = Hotspot::open() else { return };
        let t = h.read().expect("NVAPI hotspot temperature");
        assert!(t > 0 && t < 120, "{t}");
        drop(h);
        // turning the module off frees NVAPI; turning it on opens it again
        let again = Hotspot::open().expect("reopen NVAPI");
        assert!(again.read().is_some());
    }
}
