//! Trade dates as brokers and spreadsheets write them. This file uses nothing
//! else from the crate (only `chrono`), so `fuzz/` can compile it on its own
//! with `#[path]`; keep `crate::` paths out of it.

use chrono::NaiveDate;

/// Parse a trade date as brokers export it: `2024-03-15`, `2024-03-15 09:30:00`,
/// `15-03-2024`, `15/03/2024`, `15-Mar-2024` or `2024/03/15`. A numeric
/// `a/b/YYYY` is day-first unless `month_first` (US files), or unless the
/// first number can only be a month.
pub fn parse_trade_date(raw: &str, month_first: bool) -> Option<NaiveDate> {
    let s = raw.trim().trim_matches('"');
    // Drop a time part: "2024-03-15T09:30:00" / "2024-03-15 09:30:00".
    let s = match s.split_once(['T', ' ']) {
        Some((date, time)) if time.contains(':') => date,
        _ => s,
    };
    for fmt in ["%Y-%m-%d", "%Y/%m/%d", "%d-%b-%Y", "%d %b %Y", "%d-%B-%Y"] {
        if let Ok(d) = NaiveDate::parse_from_str(s, fmt) {
            return Some(d);
        }
    }
    // Excel serial dates (e.g. 45366 for 2024-03-15) from .xlsx tradebooks.
    if let Ok(serial) = s.parse::<f64>() {
        let days = serial.floor() as i64;
        if (30_000..=60_000).contains(&days)
            && let Some(epoch) = NaiveDate::from_ymd_opt(1899, 12, 30)
        {
            return epoch.checked_add_signed(chrono::Duration::days(days));
        }
    }
    let parts: Vec<&str> = s.split(['/', '-', '.']).collect();
    if parts.len() != 3 || parts[2].len() != 4 {
        return None;
    }
    let a: u32 = parts[0].parse().ok()?;
    let b: u32 = parts[1].parse().ok()?;
    let y: i32 = parts[2].parse().ok()?;
    let (d, m) = if (month_first && a <= 12) || b > 12 {
        (b, a)
    } else {
        (a, b)
    };
    NaiveDate::from_ymd_opt(y, m, d)
}
