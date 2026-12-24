//! Plain-text formats the screens share: TipGG money, file sizes, dates and the stream clock.

/// Groups `digits` in threes with `separator`: `50000` → `50.000`.
fn group(digits: &str, separator: char) -> String {
    let mut out = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(separator);
        }
        out.push(digit);
    }
    out
}

/// TipGG money (`amount` in minor units) the way the artboards write it, in either UI language:
/// home-country grouping with the symbol attached ("Rp50.000", "RM10.00", "₱100", "50.000₫", "฿10.00", "R$10,00", "¥100",
/// "₩100", "NT$100", "$10.00").
/// shortcut: other currencies print as `10.00 EUR` (the web build used `Intl`); add their symbols
/// when TipGG sells in them.
pub fn format_money(amount: i64, currency: &str) -> String {
    let sign = if amount < 0 { "-" } else { "" };
    let abs = amount.unsigned_abs();
    let (symbol, thousands, point, decimals, strip_zero) = match currency {
        "IDR" => ("Rp", '.', ',', 0, false),
        "MYR" => ("RM", ',', '.', 2, false),
        "PHP" => ("₱", ',', '.', 2, true),
        "VND" => ("₫", '.', ',', 0, false),
        "THB" => ("฿", ',', '.', 2, false),
        "BRL" => ("R$", '.', ',', 2, false),
        "JPY" => ("¥", ',', '.', 0, false),
        "KRW" => ("₩", ',', '.', 0, false),
        "TWD" => ("NT$", ',', '.', 2, true),
        "HKD" => ("HK$", ',', '.', 2, false),
        // Not a bare ¥, which is the yen here.
        "CNY" => ("CN¥", ',', '.', 2, false),
        "USD" => ("$", ',', '.', 2, false),
        _ => ("", ',', '.', 2, false),
    };
    let scale = 10_u64.pow(decimals);
    let (whole, cents) = (abs / scale, abs % scale);
    let mut number = group(&whole.to_string(), thousands);
    if decimals > 0 && !(strip_zero && cents == 0) {
        number.push(point);
        number.push_str(&format!("{cents:0width$}", width = decimals as usize));
    }
    if symbol.is_empty() {
        format!("{sign}{number} {currency}")
    } else if currency == "VND" {
        format!("{sign}{number}{symbol}")
    } else {
        format!("{sign}{symbol}{number}")
    }
}

/// "11.8 GB". Binary units, one decimal from MB up.
pub fn format_bytes(bytes: i64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes.max(0) as f64;
    let mut unit = 0;
    while value >= 1024. && unit < UNITS.len() - 1 {
        value /= 1024.;
        unit += 1;
    }
    if unit < 2 {
        format!("{} {}", value.round(), UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// The file extension in capitals ("MKV"), or `None` when the path has none.
pub fn extension_of(path: &str) -> Option<String> {
    let (_, extension) = path.rsplit_once('.')?;
    let fits =
        (1..=5).contains(&extension.len()) && extension.chars().all(|c| c.is_ascii_alphanumeric());
    fits.then(|| extension.to_ascii_uppercase())
}

/// A Unix time in milliseconds as "2026-12-11 14:03", in the computer's time zone.
pub fn format_date(millis: i64) -> String {
    local(millis).map_or_else(String::new, |at| at.strftime("%Y-%m-%d %H:%M").to_string())
}

/// The time of day of a Unix time in milliseconds, "14:03", in the computer's time zone.
pub fn format_time(millis: i64) -> String {
    local(millis).map_or_else(String::new, |at| at.strftime("%H:%M").to_string())
}

fn local(millis: i64) -> Option<jiff::ZonedDateTime> {
    let at = jiff::Timestamp::from_millisecond(millis).ok()?;
    Some(at.to_zoned_datetime(jiff::tz::TimeZone::system()))
}

/// An RFC 3339 time ("2026-12-11T14:40:00.250Z", "…+07:00") as Unix milliseconds; `None` when it
/// is not one. Tip times come from TipGG, so nothing here trusts the shape.
pub fn parse_rfc3339_millis(text: &str) -> Option<i64> {
    text.parse::<jiff::Timestamp>()
        .ok()
        .map(jiff::Timestamp::as_millisecond)
}

/// 3725 → "01:02:05".
pub fn format_clock(seconds: u64) -> String {
    format!(
        "{:02}:{:02}:{:02}",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn money_is_written_the_way_the_artboards_write_it() {
        assert_eq!(format_money(50_000, "IDR"), "Rp50.000");
        assert_eq!(format_money(1_000, "MYR"), "RM10.00");
        assert_eq!(format_money(10_000, "PHP"), "₱100");
        assert_eq!(format_money(1_050, "PHP"), "₱10.50");
        assert_eq!(format_money(50_000, "VND"), "50.000₫");
        assert_eq!(format_money(1_000, "THB"), "฿10.00");
        assert_eq!(format_money(123_450, "BRL"), "R$1.234,50");
        assert_eq!(format_money(1_000, "JPY"), "¥1,000");
        assert_eq!(format_money(1_000, "KRW"), "₩1,000");
        assert_eq!(format_money(10_000, "TWD"), "NT$100");
        assert_eq!(format_money(1_000, "HKD"), "HK$10.00");
        assert_eq!(format_money(1_000, "CNY"), "CN¥10.00");
        assert_eq!(format_money(1_000, "USD"), "$10.00");
        assert_eq!(format_money(1_234_500, "USD"), "$12,345.00");
        assert_eq!(format_money(500, "EUR"), "5.00 EUR");
    }

    #[test]
    fn sizes_dates_and_clocks() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(5 * 1024 * 1024), "5.0 MB");
        assert_eq!(extension_of("/a/b/clip.mkv").as_deref(), Some("MKV"));
        assert_eq!(extension_of("/a/b/clip"), None);
        // In the machine's own time zone.
        let at = jiff::Timestamp::from_millisecond(1_797_000_000_000)
            .unwrap()
            .to_zoned_datetime(jiff::tz::TimeZone::system());
        assert_eq!(
            format_date(1_797_000_000_000),
            at.strftime("%Y-%m-%d %H:%M").to_string()
        );
        assert_eq!(
            format_time(1_797_000_000_000),
            at.strftime("%H:%M").to_string()
        );
        assert_eq!(format_clock(3725), "01:02:05");
        assert_eq!(parse_rfc3339_millis("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_rfc3339_millis("2026-12-11T14:40:00.250Z"),
            Some(1_797_000_000_250)
        );
        assert_eq!(
            parse_rfc3339_millis("2026-12-11T21:40:00+07:00"),
            Some(1_797_000_000_000)
        );
        assert_eq!(parse_rfc3339_millis("yesterday"), None);
    }
}
