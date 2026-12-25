use std::fmt::Write;

pub fn hex(b: &[u8]) -> String {
    b.iter().fold(String::with_capacity(b.len() * 2), |mut s, x| {
        let _ = write!(s, "{x:02x}");
        s
    })
}

pub fn human_size(n: u64) -> String {
    const U: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", U[i])
    }
}

pub fn human_time(secs: u64) -> String {
    match secs {
        0..=59 => crate::trf!("{} s", secs),
        60..=3599 => crate::trf!("{} min {} s", secs / 60, format!("{:02}", secs % 60)),
        _ => crate::trf!("{} h {} min", secs / 3600, format!("{:02}", secs % 3600 / 60)),
    }
}

/// Days since 1970-01-01 for a proleptic Gregorian date (Howard Hinnant's algorithm).
pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    era * 146097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719468
}

pub fn unix_time(y: i64, mo: i64, d: i64, h: i64, mi: i64, s: i64) -> Option<i64> {
    let ok = (1970..=2200).contains(&y)
        && (1..=12).contains(&mo)
        && (1..=31).contains(&d)
        && (0..24).contains(&h)
        && (0..60).contains(&mi)
        && (0..=60).contains(&s);
    ok.then(|| days_from_civil(y, mo, d) * 86400 + h * 3600 + mi * 60 + s)
}

/// (year, month, day, hour, minute, second) in UTC.
pub fn civil(t: i64) -> (i64, i64, i64, i64, i64, i64) {
    let z = t.div_euclid(86400) + 719468;
    let s = t.rem_euclid(86400);
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, doy - (153 * mp + 2) / 5 + 1, s / 3600, s % 3600 / 60, s % 60)
}

pub fn format_time(t: i64) -> String {
    let (y, m, d, h, mi, _) = civil(t);
    format!("{y:04}-{m:02}-{d:02} {h:02}:{mi:02}")
}

/// Windows FILETIME to Unix seconds, if plausible.
pub fn filetime(t: u64) -> Option<i64> {
    let s = (t / 10_000_000) as i64 - 11_644_473_600;
    (s > 0 && s < 7_258_118_400).then_some(s)
}

pub fn le16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
pub fn le32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
pub fn le64(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}
pub fn be16(b: &[u8], o: usize) -> u16 {
    u16::from_be_bytes([b[o], b[o + 1]])
}
pub fn be64(b: &[u8], o: usize) -> u64 {
    u64::from_be_bytes(b[o..o + 8].try_into().unwrap())
}
pub fn be32(b: &[u8], o: usize) -> u32 {
    u32::from_be_bytes(b[o..o + 4].try_into().unwrap())
}

/// Makes a single path component safe on Linux, Windows and FAT targets.
pub fn safe_component(s: &str) -> String {
    let mut out: String = s
        .chars()
        .map(|c| if c.is_control() || "/\\:*?\"<>|".contains(c) { '_' } else { c })
        .collect();
    while out.len() > 200 {
        // Keep the extension when shortening.
        let ext = out.rfind('.').filter(|&i| out.len() - i <= 12).map(|i| out[i..].to_string());
        let mut cut = 190 - ext.as_ref().map_or(0, |e| e.len());
        while !out.is_char_boundary(cut) {
            cut -= 1;
        }
        out.truncate(cut);
        out.push_str(&ext.unwrap_or_default());
    }
    let t = out.trim().trim_end_matches('.');
    if t.is_empty() {
        "_".into()
    } else {
        t.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_round_trip() {
        for t in [0, 951_782_400, 1_709_210_096, 4_102_444_799] {
            let (y, m, d, h, mi, s) = civil(t);
            assert_eq!(unix_time(y, m, d, h, mi, s), Some(t));
        }
        assert_eq!(format_time(951_782_400), "2000-02-29 00:00");
    }

    #[test]
    fn components_cannot_escape() {
        assert_eq!(safe_component(".."), "_");
        assert_eq!(safe_component("../../etc/passwd"), ".._.._etc_passwd");
        assert_eq!(safe_component("a\0b"), "a_b");
        let long = safe_component(&("é".repeat(300) + ".jpg"));
        assert!(long.len() <= 200 && long.ends_with(".jpg"));
    }
}
