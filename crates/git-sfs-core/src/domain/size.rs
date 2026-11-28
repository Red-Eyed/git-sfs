//! Human-readable logical byte sizes, without I/O.

/// Formats logical bytes using binary units and one decimal above bytes.
#[must_use]
pub fn humanize_bytes(n: u128) -> String {
    const UNITS: &[&str] = &["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB", "ZiB", "YiB"];
    let mut value = n as f64;
    let mut unit = UNITS[0];
    for candidate in &UNITS[1..] {
        if value < 1024.0 {
            break;
        }
        value /= 1024.0;
        unit = candidate;
    }
    if unit == "B" {
        format!("{n} B")
    } else {
        format!("{value:.1} {unit}")
    }
}

#[cfg(test)]
mod tests {
    use super::humanize_bytes;

    #[test]
    fn formats_binary_boundaries_and_large_totals() {
        for (bytes, expected) in [
            (0, "0 B"),
            (1023, "1023 B"),
            (1024, "1.0 KiB"),
            (1536, "1.5 KiB"),
            (1024 * 1024, "1.0 MiB"),
            (1u128 << 40, "1.0 TiB"),
            (1u128 << 64, "16.0 EiB"),
        ] {
            assert_eq!(humanize_bytes(bytes), expected);
        }
    }
}
