use jiff::Timestamp;

pub fn display_utc(ts: Timestamp) -> String {
    let format = match precision(ts) {
        0 => "%Y-%m-%d %H:%M:%S UTC",
        3 => "%Y-%m-%d %H:%M:%S%.3f UTC",
        6 => "%Y-%m-%d %H:%M:%S%.6f UTC",
        _ => "%Y-%m-%d %H:%M:%S%.9f UTC",
    };
    ts.strftime(format).to_string()
}

fn precision(ts: Timestamp) -> usize {
    let nanos = ts.subsec_nanosecond().unsigned_abs();
    if nanos == 0 {
        0
    } else if nanos.is_multiple_of(1_000_000) {
        3
    } else if nanos.is_multiple_of(1_000) {
        6
    } else {
        9
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(secs: i64, nanos: u32) -> Timestamp {
        Timestamp::from_nanosecond(secs as i128 * 1_000_000_000 + nanos as i128).unwrap()
    }

    #[test]
    fn display_utc_keeps_the_display_text() {
        let cases = [
            (1_785_456_000, 0, "2026-07-31 00:00:00 UTC"),
            (1_785_456_000, 1, "2026-07-31 00:00:00.000000001 UTC"),
            (1_785_456_000, 100_000_000, "2026-07-31 00:00:00.100 UTC"),
            (1_785_456_000, 120_000_000, "2026-07-31 00:00:00.120 UTC"),
            (1_785_456_000, 123_000_000, "2026-07-31 00:00:00.123 UTC"),
            (1_785_456_000, 123_400_000, "2026-07-31 00:00:00.123400 UTC"),
            (1_785_456_000, 123_456_000, "2026-07-31 00:00:00.123456 UTC"),
            (
                1_785_456_000,
                123_456_700,
                "2026-07-31 00:00:00.123456700 UTC",
            ),
            (
                1_785_456_000,
                123_456_789,
                "2026-07-31 00:00:00.123456789 UTC",
            ),
            (0, 0, "1970-01-01 00:00:00 UTC"),
            (-1, 500_000_000, "1969-12-31 23:59:59.500 UTC"),
            (-62_167_219_200, 0, "0000-01-01 00:00:00 UTC"),
            (
                253_402_207_200,
                999_999_999,
                "9999-12-30 22:00:00.999999999 UTC",
            ),
        ];
        for (secs, nanos, expected) in cases {
            assert_eq!(display_utc(ts(secs, nanos)), expected, "{secs} {nanos}");
        }
    }
}
