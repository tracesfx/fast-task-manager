//! Human-readable formatting helpers for the UI, plus sort keys that are
//! quantized to the displayed precision. Sorting on the displayed value means
//! two rows that *look* equal never swap places because of invisible noise.

const KIB: f64 = 1024.0;
const MIB: f64 = 1024.0 * 1024.0;

pub fn bytes(b: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = b as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{b} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// Process memory, always in MB (like Task Manager) so columns line up.
pub fn mem(b: u64) -> String {
    format!("{:.1} MB", b as f64 / MIB)
}

pub fn rate(bytes_per_sec: u64) -> String {
    let b = bytes_per_sec as f64;
    if bytes_per_sec == 0 {
        "0".to_owned()
    } else if b < MIB {
        format!("{:.1} KB/s", b / KIB)
    } else {
        format!("{:.1} MB/s", b / MIB)
    }
}

pub fn cpu(percent: f32) -> String {
    format!("{percent:.1}")
}

/// Formats a span of seconds as `[Nd ]HH:MM:SS`.
pub fn elapsed(secs: u64) -> String {
    let days = secs / 86_400;
    let h = (secs % 86_400) / 3_600;
    let m = (secs % 3_600) / 60;
    let s = secs % 60;
    if days > 0 {
        format!("{days}d {h:02}:{m:02}:{s:02}")
    } else {
        format!("{h:02}:{m:02}:{s:02}")
    }
}

pub fn cpu_key(percent: f32) -> i64 {
    (percent as f64 * 10.0).round() as i64
}

pub fn mem_key(b: u64) -> u64 {
    (b as f64 / MIB * 10.0).round() as u64
}

pub fn rate_key(bytes_per_sec: u64) -> (u8, u64) {
    let b = bytes_per_sec as f64;
    if bytes_per_sec == 0 {
        (0, 0)
    } else if b < MIB {
        (1, (b / KIB * 10.0).round() as u64)
    } else {
        (2, (b / MIB * 10.0).round() as u64)
    }
}

/// A count with thousands separators: `1,234,567`.
pub fn count(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// A network rate in bits per second: `0 Kbps`, `8.4 Kbps`, `12.3 Mbps`.
pub fn bits(bps: f64) -> String {
    if bps >= 1e9 {
        format!("{:.1} Gbps", bps / 1e9)
    } else if bps >= 1e6 {
        format!("{:.1} Mbps", bps / 1e6)
    } else {
        format!("{:.1} Kbps", bps / 1e3)
    }
}

/// Sort key matching `bits`: (unit tier, tenths of that unit).
pub fn bits_key(bps: f64) -> (u8, u64) {
    if bps >= 1e9 {
        (2, (bps / 1e8).round() as u64)
    } else if bps >= 1e6 {
        (1, (bps / 1e5).round() as u64)
    } else {
        (0, (bps / 1e2).round() as u64)
    }
}

/// A transfer rate in bytes per second, always with a unit: `0 KB/s`.
pub fn byte_rate(bps: f64) -> String {
    if bps >= MIB * 1024.0 {
        format!("{:.1} GB/s", bps / (MIB * 1024.0))
    } else if bps >= MIB {
        format!("{:.1} MB/s", bps / MIB)
    } else {
        format!("{:.0} KB/s", bps / KIB)
    }
}

/// Up time as Task Manager shows it: `D:HH:MM:SS`.
pub fn uptime(secs: u64) -> String {
    format!(
        "{}:{:02}:{:02}:{:02}",
        secs / 86_400,
        (secs % 86_400) / 3_600,
        (secs % 3_600) / 60,
        secs % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rates_and_uptime() {
        assert_eq!(bits(0.0), "0.0 Kbps");
        assert_eq!(bits(8_400.0), "8.4 Kbps");
        assert_eq!(bits(12_300_000.0), "12.3 Mbps");
        assert_eq!(bits(2.5e9), "2.5 Gbps");
        assert!(bits_key(1.1e6) > bits_key(999_000.0));
        assert_eq!(bits_key(8_400.0), bits_key(8_420.0));
        assert_eq!(byte_rate(0.0), "0 KB/s");
        assert_eq!(byte_rate(3.0 * MIB), "3.0 MB/s");
        assert_eq!(uptime(90_061), "1:01:01:01");
    }

    #[test]
    fn counts_have_separators() {
        assert_eq!(count(0), "0");
        assert_eq!(count(999), "999");
        assert_eq!(count(1000), "1,000");
        assert_eq!(count(1234567), "1,234,567");
    }
}
