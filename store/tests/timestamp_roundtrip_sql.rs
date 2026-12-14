mod common;

use common::{migrated_client, skip_without_database};
use jiff::Timestamp;

fn parts(t: Timestamp) -> (i64, u32) {
    let n = t.as_nanosecond();
    (
        n.div_euclid(1_000_000_000) as i64,
        n.rem_euclid(1_000_000_000) as u32,
    )
}

#[test]
fn timestamptz_encoding_truncates_toward_the_postgres_epoch() {
    use bytes::BytesMut;
    use tokio_postgres::types::{ToSql, Type};
    let cases: [(i64, i32, i64); 4] = [
        (1_767_323_045, 999_999_999, 820_638_245_999_999),
        (1_767_323_045, 500, 820_638_245_000_000),
        (946_684_799, 999_999_900, 0),
        (946_684_799, 123_456_789, -876_543),
    ];
    for (secs, nanos, micros_since_2000) in cases {
        let mut buf = BytesMut::new();
        Timestamp::new(secs, nanos)
            .unwrap()
            .to_sql(&Type::TIMESTAMPTZ, &mut buf)
            .unwrap();
        assert_eq!(
            buf.as_ref(),
            micros_since_2000.to_be_bytes(),
            "{secs} {nanos}"
        );
    }
}

#[tokio::test]
async fn timestamptz_round_trip_truncates_below_microseconds() {
    let schema = "ds_test_store_timestamp_roundtrip";
    if skip_without_database(schema) {
        return;
    }
    let client = migrated_client(schema).await.unwrap();

    let cases = [
        ((1_785_456_000, 0), (1_785_456_000, 0)),
        ((1_785_456_000, 123_456_000), (1_785_456_000, 123_456_000)),
        ((1_785_456_000, 123_456_789), (1_785_456_000, 123_456_000)),
        ((1_785_456_000, 999_999_999), (1_785_456_000, 999_999_000)),
        ((1_785_456_000, 500), (1_785_456_000, 0)),
        ((946_684_799, 999_999_500), (946_684_800, 0)),
        ((486_432_000, 123_456_100), (486_432_000, 123_457_000)),
        ((-1, 500_000_000), (-1, 500_000_000)),
    ];
    for ((secs, nanos), expected) in cases {
        let row = client
            .query_one(
                "SELECT $1::TIMESTAMPTZ",
                &[&Timestamp::new(secs, nanos).unwrap()],
            )
            .await
            .unwrap();
        let read: Timestamp = row.get(0);
        assert_eq!(parts(read), expected, "{secs} {nanos}");
    }

    client
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

#[tokio::test]
async fn timestamptz_array_and_null_round_trip() {
    let schema = "ds_test_store_timestamp_array_roundtrip";
    if skip_without_database(schema) {
        return;
    }
    let client = migrated_client(schema).await.unwrap();

    let first = Timestamp::new(1_785_456_000, 123_456_000).unwrap();
    let second = Timestamp::new(-1, 500_000_000).unwrap();
    let read = |row: tokio_postgres::Row| -> Vec<Option<(i64, u32)>> {
        row.get::<_, Vec<Option<Timestamp>>>(0)
            .into_iter()
            .map(|t| t.map(parts))
            .collect()
    };
    let both = vec![Some(parts(first)), Some(parts(second))];

    let owned: Vec<Timestamp> = vec![first, second];
    let row = client
        .query_one("SELECT $1::TIMESTAMPTZ[]", &[&owned])
        .await
        .unwrap();
    assert_eq!(read(row), both);

    let borrowed: Vec<&Timestamp> = vec![&first, &second];
    let row = client
        .query_one("SELECT $1::TIMESTAMPTZ[]", &[&borrowed])
        .await
        .unwrap();
    assert_eq!(read(row), both);

    let optional: Vec<Option<&Timestamp>> = vec![Some(&first), None, Some(&second)];
    let row = client
        .query_one("SELECT $1::TIMESTAMPTZ[]", &[&optional])
        .await
        .unwrap();
    assert_eq!(
        read(row),
        vec![Some(parts(first)), None, Some(parts(second))]
    );

    client
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}
