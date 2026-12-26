//! UTC civil time without a date library: the console only needs epoch seconds and ISO strings.

use std::path::Path;

/// The zone this server keeps, by the name browsers and systemd know it by. A schedule that
/// names no zone runs in this one.
pub fn server_zone() -> String {
    zone_in(Path::new("/etc"), Path::new("/usr/share/zoneinfo"))
}

/// systemd reads the name off the link at `localtime`, and takes UTC when there is no such file.
/// Where the file is a copy, `timezone` names it as long as both hold the same rules.
fn zone_in(etc: &Path, zones: &Path) -> String {
    let file = etc.join("localtime");
    let name = match std::fs::read_link(&file) {
        Ok(to) => to
            .to_str()
            .and_then(|to| to.split_once("/zoneinfo/"))
            .map(|(_, name)| name.to_string()),
        Err(_) => std::fs::read_to_string(etc.join("timezone"))
            .ok()
            .map(|name| name.trim().to_string())
            .filter(|name| zone_name(name))
            .filter(|name| {
                std::fs::read(&file)
                    .ok()
                    .is_some_and(|rules| std::fs::read(zones.join(name)).is_ok_and(|z| z == rules))
            }),
    };
    name.filter(|name| zone_name(name))
        .unwrap_or_else(|| "UTC".into())
}

fn zone_name(name: &str) -> bool {
    name.len() <= 100
        && name.split('/').all(|part| {
            part.starts_with(|c: char| c.is_ascii_alphabetic())
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_+-".contains(&b))
        })
}

pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Days since 1970-01-01 for a proleptic Gregorian date (Howard Hinnant's algorithm).
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = m as i64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

pub fn epoch(y: i64, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> Option<i64> {
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || s > 60 {
        return None;
    }
    Some(days_from_civil(y, mo, d) * 86400 + (h * 3600 + mi * 60 + s) as i64)
}

/// `2026-11-15T23:15:00Z`
pub fn iso(t: i64) -> String {
    let (y, m, d) = civil_from_days(t.div_euclid(86400));
    let s = t.rem_euclid(86400);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        s / 3600,
        s % 3600 / 60,
        s % 60
    )
}

/// `20261115-231500`, the stamp shape the VM imager uses for its export folders.
pub fn stamp(t: i64) -> String {
    let (y, m, d) = civil_from_days(t.div_euclid(86400));
    let s = t.rem_euclid(86400);
    format!(
        "{y:04}{m:02}{d:02}-{:02}{:02}{:02}",
        s / 3600,
        s % 3600 / 60,
        s % 60
    )
}

fn digits(s: &str) -> Option<u32> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// `2026-11-15T23:15:00Z`, `2026-11-15T23:15:00.123Z` or `2026-11-15 23:15:00` (UTC).
pub fn parse_iso(s: &str) -> Option<i64> {
    let s = s.trim().trim_end_matches('Z');
    if s.len() < 19 || !s.is_ascii() {
        return None;
    }
    let (date, time) = (&s[..10], &s[11..19]);
    let sep = s.as_bytes()[10];
    if sep != b'T' && sep != b' ' {
        return None;
    }
    let mut dp = date.split('-');
    let mut tp = time.split(':');
    let y = digits(dp.next()?)? as i64;
    let mo = digits(dp.next()?)?;
    let d = digits(dp.next()?)?;
    let h = digits(tp.next()?)?;
    let mi = digits(tp.next()?)?;
    let sec = digits(tp.next()?)?;
    epoch(y, mo, d, h, mi, sec)
}

/// Provider timestamps must carry an explicit offset. Keep existing local
/// report formats separate so a missing zone cannot imply UTC here.
pub fn provider_time(s: &str) -> Option<i64> {
    if !s.is_ascii() || s.len() < 20 {
        return None;
    }
    let local = parse_iso(&s[..19])?;
    if iso(local)[..19] != s[..19] {
        return None;
    }
    let offset = &s[19..];
    let offset = if let Some(fraction) = offset.strip_prefix('.') {
        let n = fraction.bytes().take_while(u8::is_ascii_digit).count();
        if !(1..=9).contains(&n) {
            return None;
        }
        &fraction[n..]
    } else {
        offset
    };
    if offset == "Z" {
        return Some(local);
    }
    if offset.len() != 6 || offset.as_bytes()[3] != b':' {
        return None;
    }
    let hours = digits(&offset[1..3])?;
    let minutes = digits(&offset[4..6])?;
    if hours > 23 || minutes > 59 {
        return None;
    }
    let delta = i64::from(hours * 3600 + minutes * 60);
    match offset.as_bytes()[0] {
        b'+' => local.checked_sub(delta),
        b'-' => local.checked_add(delta),
        _ => None,
    }
}

/// `20261115-110005` to epoch seconds.
pub fn parse_stamp(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() != 15 || !b.is_ascii() || b[8] != b'-' {
        return None;
    }
    let (d, t) = (&s[..8], &s[9..]);
    epoch(
        digits(&d[..4])? as i64,
        digits(&d[4..6])?,
        digits(&d[6..8])?,
        digits(&t[..2])?,
        digits(&t[2..4])?,
        digits(&t[4..6])?,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        let t = parse_stamp("20261115-110005").unwrap();
        assert_eq!(iso(t), "2026-11-15T11:00:05Z");
        assert_eq!(stamp(t), "20261115-110005");
        assert_eq!(parse_iso("2026-11-15T11:00:05Z"), Some(t));
        assert_eq!(parse_iso("2026-11-15T11:00:05.514Z"), Some(t));
        assert_eq!(parse_stamp("2026/07/24 03:45:30"), None);
        assert_eq!(parse_stamp("20261315-110005"), None);
        assert_eq!(iso(0), "1970-01-01T00:00:00Z");
    }

    #[test]
    fn the_servers_zone_is_read_as_systemd_reads_it() {
        let dir = crate::testdir::TempDir::new("zone");
        let (etc, zones) = (dir.join("etc"), dir.join("zones"));
        std::fs::create_dir_all(&etc).unwrap();
        std::fs::create_dir_all(zones.join("Europe")).unwrap();
        std::fs::write(zones.join("Europe/Berlin"), "TZif-berlin").unwrap();
        assert_eq!(zone_in(&etc, &zones), "UTC");
        let link = etc.join("localtime");
        for (to, name) in [
            ("/usr/share/zoneinfo/America/Chicago", "America/Chicago"),
            ("../usr/share/zoneinfo/Etc/UTC", "Etc/UTC"),
            ("/usr/share/zoneinfo/Etc/GMT+5", "Etc/GMT+5"),
            ("/usr/share/zoneinfo/\"><script>", "UTC"),
            ("/usr/share/zoneinfo/../x", "UTC"),
            ("/somewhere/else", "UTC"),
        ] {
            std::os::unix::fs::symlink(to, &link).unwrap();
            assert_eq!(zone_in(&etc, &zones), name, "{to}");
            std::fs::remove_file(&link).unwrap();
        }
        // A copy of the rules has its name in a second file, which may be out of date.
        std::fs::write(&link, "TZif-berlin").unwrap();
        std::fs::write(etc.join("timezone"), "Europe/Berlin\n").unwrap();
        assert_eq!(zone_in(&etc, &zones), "Europe/Berlin");
        std::fs::write(&link, "TZif-other").unwrap();
        assert_eq!(zone_in(&etc, &zones), "UTC");
    }
}
