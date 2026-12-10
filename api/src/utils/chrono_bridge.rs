use chrono::{DateTime, Utc};
use jiff::Timestamp;

pub fn to_jiff(t: DateTime<Utc>) -> Timestamp {
    Timestamp::from_nanosecond(t.timestamp_nanos_opt().unwrap() as i128).unwrap()
}

pub fn to_chrono(t: Timestamp) -> DateTime<Utc> {
    DateTime::from_timestamp_nanos(t.as_nanosecond() as i64)
}
