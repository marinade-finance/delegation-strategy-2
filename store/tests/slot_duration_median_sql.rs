mod common;

use common::{migrated_client, skip_without_database, store_snapshot, validator_snapshot};
use rust_decimal::Decimal;
use store::dto::ValidatorRecord;
use store::utils::{load_validators, ValidatorOverlays};
use tokio_postgres::Client;

const EPOCH: u64 = 1043;
const VOTE_ACCOUNT: &str = "KmCRTozzcAXvFEH2xakNMV7GeWyftyVFKS32XGV4spW";

async fn seed(client: &mut Client, schema: &str, epoch: u64) {
    let snapshot = validator_snapshot(epoch, "identitySlotTime", VOTE_ACCOUNT);
    store_snapshot(client, schema, &snapshot).await;
}

async fn insert_slot_time(client: &Client, epoch: u64, source: &str, median_ms: f64) {
    client
        .execute(
            "INSERT INTO validators_slot_times (
                epoch, vote_account, source, slot_duration_median_ms, ibrl_score, created_at, updated_at
            ) VALUES ($1, $2, $3, $4, NULL, NOW(), NOW())",
            &[&Decimal::from(epoch), &VOTE_ACCOUNT, &source, &median_ms],
        )
        .await
        .unwrap();
}

async fn slot_times(client: &Client) -> Vec<(u64, Option<f64>)> {
    client
        .execute(
            "INSERT INTO cluster_info (epoch_slot, epoch, transaction_count, created_at)
             VALUES (0, $1, 0, NOW()) ON CONFLICT DO NOTHING",
            &[&Decimal::from(EPOCH)],
        )
        .await
        .unwrap();
    let unreachable_scoring_url = "http://127.0.0.1:1".to_string();
    let record: ValidatorRecord = load_validators(
        client,
        unreachable_scoring_url,
        3,
        3,
        &ValidatorOverlays::default(),
        &Default::default(),
    )
    .await
    .unwrap()
    .remove(VOTE_ACCOUNT)
    .expect("the validator must load");
    record
        .epoch_stats
        .iter()
        .map(|stats| (stats.epoch, stats.slot_duration_median_ms))
        .collect()
}

#[tokio::test]
async fn epoch_stats_carry_the_slot_time_of_their_own_epoch() {
    let schema = "ds_test_slot_duration_own_epoch";
    if skip_without_database(schema) {
        return;
    }
    let mut client = migrated_client(schema).await.unwrap();

    seed(&mut client, schema, EPOCH - 1).await;
    seed(&mut client, schema, EPOCH).await;
    insert_slot_time(&client, EPOCH - 1, "external", 210.0).await;
    insert_slot_time(&client, EPOCH, "external", 240.0).await;

    assert_eq!(
        slot_times(&client).await,
        vec![(EPOCH, Some(240.0)), (EPOCH - 1, Some(210.0))]
    );
}

#[tokio::test]
async fn an_epoch_without_a_slot_time_row_is_null() {
    let schema = "ds_test_slot_duration_missing";
    if skip_without_database(schema) {
        return;
    }
    let mut client = migrated_client(schema).await.unwrap();

    seed(&mut client, schema, EPOCH - 1).await;
    seed(&mut client, schema, EPOCH).await;
    insert_slot_time(&client, EPOCH - 1, "external", 210.0).await;

    assert_eq!(
        slot_times(&client).await,
        vec![(EPOCH, None), (EPOCH - 1, Some(210.0))]
    );
}

#[tokio::test]
async fn only_the_external_source_is_served() {
    let schema = "ds_test_slot_duration_source";
    if skip_without_database(schema) {
        return;
    }
    let mut client = migrated_client(schema).await.unwrap();

    seed(&mut client, schema, EPOCH).await;
    insert_slot_time(&client, EPOCH, "inhouse", 900.0).await;
    assert_eq!(slot_times(&client).await, vec![(EPOCH, None)]);

    insert_slot_time(&client, EPOCH, "external", 240.0).await;
    assert_eq!(slot_times(&client).await, vec![(EPOCH, Some(240.0))]);
}
