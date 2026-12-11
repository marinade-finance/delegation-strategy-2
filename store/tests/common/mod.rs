// Each tests/*.rs is its own crate and pulls in this whole module, so helpers only some of them need read as dead there.
#![allow(dead_code)]

use clap::Parser;
use collect::slot_params::baseline_slots_per_year;
use collect::validators::{Snapshot, ValidatorSnapshot};
use collect::validators_performance::{
    ClusterInflation, ValidatorPerformance, ValidatorRewards, ValidatorsPerformanceSnapshot,
};
use rust_decimal::Decimal;
use std::collections::HashMap;
use store::close_epoch::{close_epoch, CloseEpochParams};
use store::validators::{store_validators, StoreValidatorsParams};
use tokio_postgres::{Client, NoTls};

pub const POSTGRES_URL_ENV: &str = "DS_TEST_POSTGRES_URL";

pub async fn empty_client(schema: &str) -> Option<Client> {
    let url = std::env::var(POSTGRES_URL_ENV).ok()?;

    let (client, connection) = tokio_postgres::connect(&url, NoTls).await.unwrap();
    tokio::spawn(async move {
        if let Err(err) = connection.await {
            panic!("postgres connection error: {err}");
        }
    });

    client
        .batch_execute(&format!(
            "DROP SCHEMA IF EXISTS {schema} CASCADE;
             CREATE SCHEMA {schema};
             SET search_path TO {schema}"
        ))
        .await
        .unwrap();

    Some(client)
}

pub async fn migrated_client(schema: &str) -> Option<Client> {
    let mut client = empty_client(schema).await?;
    store::migrations::migrate(&mut client).await.unwrap();
    Some(client)
}

pub fn skip_without_database(schema: &str) -> bool {
    if std::env::var(POSTGRES_URL_ENV).is_ok() {
        return false;
    }
    eprintln!("skipping {schema}: {POSTGRES_URL_ENV} is not set");
    true
}

pub async fn stored_expected_take_rate(
    client: &Client,
    vote_account: &str,
    epoch: u64,
) -> Option<f64> {
    client
        .query_one(
            "SELECT expected_take_rate FROM validators_rewards WHERE vote_account = $1 AND epoch = $2",
            &[&vote_account, &Decimal::from(epoch)],
        )
        .await
        .unwrap()
        .get(0)
}

pub async fn current_epoch(client: &Client, epoch: u64) {
    client
        .execute(
            "INSERT INTO cluster_info (epoch_slot, epoch, transaction_count, created_at)
             VALUES (0, $1, 0, now())",
            &[&Decimal::from(epoch)],
        )
        .await
        .unwrap();
}

pub async fn insert_slot_time(
    client: &Client,
    epoch: u64,
    vote_account: &str,
    source: &str,
    median_ms: f64,
) {
    client
        .execute(
            "INSERT INTO validators_slot_times (
                epoch, vote_account, source, slot_duration_median_ms, ibrl_score, created_at, updated_at
            ) VALUES ($1, $2, $3, $4, NULL, NOW(), NOW())",
            &[&Decimal::from(epoch), &vote_account, &source, &median_ms],
        )
        .await
        .unwrap();
}

/// A blacklist row; an `auction` row comes from auction 1085, run `1085.40290`.
pub async fn insert_blacklist_row(
    client: &Client,
    vote_account: &str,
    source: &str,
    code: &str,
    removed_epoch: Option<u64>,
) {
    let auction = (source == "auction").then(|| Decimal::from(1085));
    client
        .execute(
            "INSERT INTO blacklist (vote_account, source, code, auction_epoch, run_id, removed_epoch,
                created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, now(), now())",
            &[
                &vote_account,
                &source,
                &code,
                &auction,
                &auction.map(|_| "1085.40290"),
                &removed_epoch.map(Decimal::from),
            ],
        )
        .await
        .unwrap();
}

pub fn owned_rows(expected: &[(&str, &str, &str)]) -> Vec<(String, String, String)> {
    expected
        .iter()
        .map(|(a, b, c)| (a.to_string(), b.to_string(), c.to_string()))
        .collect()
}

pub fn write_yaml(name: &str, contents: &str) -> String {
    let path = std::env::temp_dir().join(format!("ds-test-{name}.yaml"));
    std::fs::write(&path, contents).unwrap();
    path.to_str().unwrap().to_string()
}

pub fn validator_performance() -> ValidatorPerformance {
    ValidatorPerformance {
        commission: 7,
        version: Some("2.0.0".into()),
        client_id: None,
        client_id_raw: None,
        feature_set: None,
        shred_version: None,
        credits: Some(10),
        vote_reward_lamports: None,
        last_vote: Some(1),
        credits_total: Some(10),
        leader_slots: 100,
        blocks_produced: 100,
        skip_rate: Some(0f64),
        delinquent: false,
    }
}

// One validator carrying only what the columns under test are read against; every caller overrides the field its own assertions turn on.
pub fn validator_snapshot(epoch: u64, identity: &str, vote_account: &str) -> Snapshot {
    Snapshot {
        epoch,
        created_at: "2026-07-31T00:00:00Z".into(),
        validators: vec![ValidatorSnapshot {
            identity: identity.into(),
            vote_account: vote_account.into(),
            node_ip: None,
            gossip_port: None,
            rpc_public: None,
            pubsub_public: None,
            info_name: None,
            info_url: None,
            info_details: None,
            info_keybase: None,
            info_icon_url: None,
            data_center: None,
            activated_stake: 100,
            foundation_stake: 0,
            self_stake: 0,
            marinade_stake: 0,
            marinade_native_stake: 0,
            institutional_stake: 0,
            activating_stake: None,
            deactivating_stake: None,
            direct_stake: None,
            direct_activating_stake: None,
            direct_deactivating_stake: None,
            superminority: false,
            stake_to_become_superminority: 0,
            performance: validator_performance(),
            inflation_rewards_collector: None,
            block_revenue_collector: None,
            inflation_rewards_commission_bps: None,
            inflation_rewards_commission_bps_is_v4: None,
            block_revenue_commission_bps: None,
            pending_delegator_rewards: None,
            inflation_rewards_collector_owner: None,
            inflation_rewards_collector_lamports: None,
            inflation_rewards_collector_healthy: None,
            block_revenue_collector_owner: None,
            block_revenue_collector_lamports: None,
            block_revenue_collector_healthy: None,
            vote_account_lamports: None,
            bls_pubkey: None,
        }],
    }
}

pub async fn store_snapshot(client: &mut Client, name: &str, snapshot: &Snapshot) {
    let path = write_yaml(name, &serde_yaml::to_string(snapshot).unwrap());
    store_validators(
        StoreValidatorsParams::parse_from(["store", "--snapshot-file", &path]),
        client,
    )
    .await
    .unwrap();
    std::fs::remove_file(path).unwrap();
}

pub fn performance_snapshot(
    epoch: u64,
    validators: HashMap<String, ValidatorPerformance>,
    rewards: HashMap<String, ValidatorRewards>,
) -> ValidatorsPerformanceSnapshot {
    ValidatorsPerformanceSnapshot {
        epoch,
        epoch_slot: 432_000,
        transaction_count: 0,
        created_at: "2026-09-16T23:00:00Z".into(),
        slots_per_year: baseline_slots_per_year(),
        cluster_inflation: Some(ClusterInflation {
            sol_total_supply: 0,
            inflation: 0f64,
            inflation_taper: 0f64,
        }),
        vat_minimum_balance: None,
        vat_lamports_per_epoch: None,
        vat_debited_bigquery: None,
        validators,
        nodes: Default::default(),
        rewards: Some(rewards),
    }
}

pub async fn run_close_epoch(
    client: &mut Client,
    name: &str,
    snapshot: &ValidatorsPerformanceSnapshot,
) {
    client
        .execute(
            "INSERT INTO cluster_info (epoch_slot, epoch, transaction_count, created_at)
             VALUES (0, $1, 0, NOW()), (432000, $1, 0, NOW())",
            &[&Decimal::from(snapshot.epoch)],
        )
        .await
        .unwrap();
    let path = write_yaml(name, &serde_yaml::to_string(snapshot).unwrap());
    close_epoch(
        CloseEpochParams::parse_from(["store", "--snapshot-file", &path]),
        client,
    )
    .await
    .unwrap();
    std::fs::remove_file(path).unwrap();
}
