//! The languages a browser asks for, from `Accept-Language` (RFC 9110 §12.5.4).
//!
//! The service feeds [`preferences`] to `i18n::negotiate`, which picks the first one the product
//! has and falls back to `en`: ADR 0015's "the shell detects the locale", with the server page as
//! the shell. The header is the caller's to write, so reading it is bounded: at most
//! [`MAX_BYTES`] bytes and [`MAX_ENTRIES`] entries, whatever it says.

/// How much of the header is read.
pub const MAX_BYTES: usize = 256;

/// How many comma-separated entries are read.
pub const MAX_ENTRIES: usize = 10;

/// The language ranges in `accept_language`, most preferred first.
///
/// Sorted by `q` (a missing `q` is 1), keeping the header's order among equals. An entry with
/// `q=0` ("not this one") is dropped, as is one whose range or `q` is malformed; the rest still
/// count. `*` is kept, as written: `i18n::negotiate` finds no locale called `*` and moves on.
/// Past [`MAX_BYTES`] the header is cut at the last whole entry before the limit, so a range is
/// never read half.
#[must_use]
pub fn preferences(accept_language: &str) -> Vec<&str> {
    let read = if accept_language.len() > MAX_BYTES {
        let mut cut = MAX_BYTES;
        while !accept_language.is_char_boundary(cut) {
            cut -= 1;
        }
        let head = &accept_language[..cut];
        // The entry the limit cut through is not read at all.
        head.rfind(',').map_or("", |comma| &head[..comma])
    } else {
        accept_language
    };
    let mut ranked: Vec<(u16, &str)> = read
        .split(',')
        .take(MAX_ENTRIES)
        .filter_map(entry)
        .filter(|(q, _)| *q > 0)
        .collect();
    // Stable, so equal weights keep the order the browser sent them in.
    ranked.sort_by_key(|(weight, _)| std::cmp::Reverse(*weight));
    ranked.into_iter().map(|(_, range)| range).collect()
}

/// One entry: its weight in thousandths, and its range. `None` if either is malformed.
fn entry(text: &str) -> Option<(u16, &str)> {
    let mut parts = text.split(';');
    let range = parts.next()?.trim();
    if !is_range(range) {
        return None;
    }
    let mut weight = 1000;
    for parameter in parts {
        let (name, value) = parameter.split_once('=')?;
        if name.trim().eq_ignore_ascii_case("q") {
            weight = quality(value.trim())?;
        } else {
            return None;
        }
    }
    Some((weight, range))
}

/// `*`, or 1–8 letters followed by any number of `-` and 1–8 letters or digits.
fn is_range(range: &str) -> bool {
    if range == "*" {
        return true;
    }
    let mut subtags = range.split('-');
    let primary = subtags.next().unwrap_or_default();
    (1..=8).contains(&primary.len())
        && primary.bytes().all(|b| b.is_ascii_alphabetic())
        && subtags.all(|tag| {
            (1..=8).contains(&tag.len()) && tag.bytes().all(|b| b.is_ascii_alphanumeric())
        })
}

/// RFC 9110's `qvalue`: `0` or `1`, optionally followed by `.` and up to three digits, at most
/// 1. In thousandths.
fn quality(text: &str) -> Option<u16> {
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    if fraction.len() > 3 || !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let thousandths = format!("{fraction:0<3}").parse::<u16>().ok()?;
    match whole {
        "0" => Some(thousandths),
        "1" if thousandths == 0 => Some(1000),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sorted_by_weight() {
        assert_eq!(preferences("hr-HR;q=0.9, en;q=0.8"), ["hr-HR", "en"]);
        assert_eq!(preferences("en;q=0.8, hr-HR;q=0.9"), ["hr-HR", "en"]);
        assert_eq!(
            preferences("de, en;q=0.5, hr"),
            ["de", "hr", "en"],
            "no q is 1, ties keep order"
        );
        assert_eq!(
            preferences("fr-CH, fr;q=0.9, en;q=0.8, de;q=0.7, *;q=0.5"),
            ["fr-CH", "fr", "en", "de", "*"]
        );
        assert_eq!(
            preferences("EN;Q=1.000"),
            ["EN"],
            "q's name is case-insensitive"
        );
        assert_eq!(preferences("zh-Hant-TW;q=0.001"), ["zh-Hant-TW"]);
    }

    #[test]
    fn q_zero_is_dropped() {
        assert_eq!(preferences("hr;q=0, en"), ["en"]);
        assert_eq!(preferences("hr;q=0.000"), Vec::<&str>::new());
    }

    #[test]
    fn empty_is_empty() {
        assert_eq!(preferences(""), Vec::<&str>::new());
        assert_eq!(preferences("  "), Vec::<&str>::new());
        assert_eq!(preferences(",,,"), Vec::<&str>::new());
    }

    #[test]
    fn malformed_entries_are_dropped_and_the_rest_kept() {
        for garbage in [
            "en;q=2",
            "en;q=1.5",
            "en;q=0.1234",
            "en;q=",
            "en;q=abc",
            "en;q=-1",
            "en;level=1",
            "en;q",
            "e n",
            "en_US",
            "toolongprimary",
            "en-toolongsubtag",
            "en-",
            "-en",
            "<script>",
            "1en",
        ] {
            assert_eq!(preferences(&format!("{garbage}, hr")), ["hr"], "{garbage}");
        }
    }

    #[test]
    fn at_most_ten_entries_are_read() {
        let eleven = "a, b, c, d, e, f, g, h, i, j, hr";
        assert_eq!(
            preferences(eleven),
            ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j"]
        );
        let many = "x;q=0.1, ".repeat(1000) + "hr";
        assert!(
            !preferences(&many).contains(&"hr"),
            "the header is cut at 256 bytes, before hr"
        );
    }

    #[test]
    fn at_most_256_bytes_are_read_and_no_range_is_read_half() {
        // A 245-byte range, then one the limit cuts through: read whole, `hr-abcdef` would be a
        // range nobody sent.
        let long = format!("de{}", "-abcdefgh".repeat(27));
        let header = format!("{long}, hr-abcdefgh-ab");
        assert!(header.len() > MAX_BYTES && long.len() + 2 < MAX_BYTES);
        assert_eq!(preferences(&header), [long.as_str()]);
        // Under the limit, both are read.
        let header = format!("{}, hr-ab", &long[..200]);
        assert_eq!(preferences(&header), [&long[..200], "hr-ab"]);
        // Multibyte text at the limit does not panic.
        let wide = "ž".repeat(200);
        assert_eq!(preferences(&wide), Vec::<&str>::new());
        let wide = format!("hr, {}", "ž".repeat(200));
        assert_eq!(preferences(&wide), ["hr"]);
    }
}
