pub fn format_bytes(bytes: u64) -> String {
    let (scale, unit) = byte_scale(bytes);
    format!("{} {unit}", byte_value(bytes, scale))
}

/// Formats both sides of a progress pair, sharing the unit when the smaller
/// value would still be visible at that scale.
pub fn format_byte_totals(done: u64, total: u64) -> (String, String) {
    let (scale, unit) = byte_scale(total);
    let amount = if done != 0 && done < scale / 20 {
        format_bytes(done)
    } else {
        byte_value(done, scale)
    };
    (amount, format!("{} {unit}", byte_value(total, scale)))
}

fn byte_scale(bytes: u64) -> (u64, &'static str) {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut scale = 1;
    let mut unit = 0usize;
    while bytes / scale >= 1024 && unit < UNITS.len() - 1 {
        scale *= 1024;
        unit += 1;
    }
    (scale, UNITS[unit])
}

fn byte_value(bytes: u64, scale: u64) -> String {
    if scale == 1 {
        bytes.to_string()
    } else {
        format!("{:.1}", bytes as f64 / scale as f64)
    }
}
