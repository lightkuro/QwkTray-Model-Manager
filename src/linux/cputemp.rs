//! CPU temperature. The kernel has the processor's own sensor, for every program to read: nothing to install.

/// Whole °C, and the sensor it's from.
pub fn read() -> Option<(u32, &'static str)> {
    let (t, name) = crate::linux::sys::cpu_temperature()?;
    (t > 1.0 && t < 130.0).then(|| (t.round() as u32, name))
}
