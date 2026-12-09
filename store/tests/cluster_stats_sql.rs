mod common;

use chrono::{DateTime, Utc};
use common::{migrated_client, skip_without_database};
use rust_decimal::Decimal;
use store::dto::SlotTimeStats;
use store::utils::{
    load_client_diversity_stats, load_client_lineage_stats, load_dc_concentration_stats,
    load_slot_time_stats, load_validators_aggregated_flat,
};
use tokio_postgres::Client;

const LAST_EPOCH: u64 = 1000;
const EPOCHS: u64 = 7;
const GAP_EPOCH: u64 = 997;

async fn insert_validator(
    client: &Client,
    vote_account: &str,
    epoch: u64,
    activated_stake: u64,
    credits: u64,
    client_id: Option<i32>,
) {
    insert_validator_raw(
        client,
        vote_account,
        epoch,
        activated_stake,
        credits,
        client_id,
        None,
    )
    .await;
}

async fn insert_validator_raw(
    client: &Client,
    vote_account: &str,
    epoch: u64,
    activated_stake: u64,
    credits: u64,
    client_id: Option<i32>,
    client_id_raw: Option<&str>,
) {
    client
        .execute(
            "INSERT INTO validators (
                identity, vote_account, epoch, activated_stake, marinade_stake,
                marinade_native_stake, superminority, stake_to_become_superminority, credits,
                leader_slots, blocks_produced, skip_rate, client_id, client_id_raw, updated_at
            ) VALUES ($1, $2, $3, $4, 0, 0, false, 0, $5, 100, 100, 0, $6, $7, NOW())",
            &[
                &format!("identity-{vote_account}"),
                &vote_account,
                &Decimal::from(epoch),
                &Decimal::from(activated_stake),
                &Decimal::from(credits),
                &client_id,
                &client_id_raw,
            ],
        )
        .await
        .unwrap();
}

async fn insert_version(
    client: &Client,
    vote_account: &str,
    epoch: u64,
    created_at: &str,
    version: Option<&str>,
    client_id: Option<i32>,
) {
    insert_version_raw(
        client,
        vote_account,
        epoch,
        created_at,
        version,
        client_id,
        None,
    )
    .await;
}

async fn insert_version_raw(
    client: &Client,
    vote_account: &str,
    epoch: u64,
    created_at: &str,
    version: Option<&str>,
    client_id: Option<i32>,
    client_id_raw: Option<&str>,
) {
    client
        .execute(
            "INSERT INTO versions (
                vote_account, epoch, epoch_slot, version, client_id, client_id_raw, created_at
            ) VALUES ($1, $2, 0, $3, $4, $5, $6)",
            &[
                &vote_account,
                &Decimal::from(epoch),
                &version,
                &client_id,
                &client_id_raw,
                &created_at.parse::<DateTime<Utc>>().unwrap(),
            ],
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn stake_distribution_emits_every_requested_epoch_including_gaps() {
    let schema = "ds_test_stake_distribution";
    if skip_without_database(schema) {
        return;
    }
    let client = migrated_client(schema).await.unwrap();

    let first_epoch = LAST_EPOCH - EPOCHS + 1;
    for epoch in first_epoch..=LAST_EPOCH {
        if epoch == GAP_EPOCH {
            continue;
        }
        insert_validator(&client, "voteA", epoch, 100, 10, Some(1)).await;
        insert_validator(&client, "voteB", epoch, 200, 10, Some(1)).await;
        insert_validator(&client, "voteC", epoch, 700, 10, None).await;
    }

    let diversity = load_client_diversity_stats(&client, EPOCHS).await.unwrap();

    let epochs: Vec<u64> = diversity.iter().map(|stats| stats.epoch).collect();
    assert_eq!(
        epochs,
        (first_epoch..=LAST_EPOCH).rev().collect::<Vec<u64>>(),
        "every requested epoch must be emitted exactly once, newest first"
    );

    let gap = diversity
        .iter()
        .find(|stats| stats.epoch == GAP_EPOCH)
        .unwrap();
    assert_eq!(gap.total_activated_stake, 0);
    assert!(gap.client_stake.is_empty());
    assert!(gap.client_share.is_empty());
    assert!(gap.client_validator_count.is_empty());

    let populated = diversity
        .iter()
        .find(|stats| stats.epoch == LAST_EPOCH)
        .unwrap();
    assert_eq!(populated.total_activated_stake, 1000);
    assert_eq!(populated.client_stake.get("jito"), Some(&300));
    assert_eq!(populated.client_stake.get("unknown"), Some(&700));
    assert_eq!(populated.client_validator_count.get("jito"), Some(&2));
    assert_eq!(populated.client_validator_count.get("unknown"), Some(&1));
    assert!((populated.client_share.get("jito").unwrap() - 0.3).abs() < 1e-9);
    assert!((populated.client_share.get("unknown").unwrap() - 0.7).abs() < 1e-9);

    let concentration = load_dc_concentration_stats(&client, EPOCHS).await.unwrap();
    assert_eq!(
        concentration
            .iter()
            .map(|stats| stats.epoch)
            .collect::<Vec<u64>>(),
        epochs,
        "cluster-stats series must cover the same epoch window"
    );

    client
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

// Ids 9, 10 and 11 are the three lineages harmonic ships.
#[tokio::test]
async fn client_diversity_merges_the_ids_a_vendor_ships_across_lineages() {
    let schema = "ds_test_client_diversity_vendor_merge";
    if skip_without_database(schema) {
        return;
    }
    let client = migrated_client(schema).await.unwrap();

    for (vote_account, client_id, stake) in [
        ("voteHarmonicFiredancer", 9, 100),
        ("voteHarmonicAgave", 10, 200),
        ("voteHarmonicFrankendancer", 11, 300),
        ("voteAgave", 3, 400),
    ] {
        insert_validator(
            &client,
            vote_account,
            LAST_EPOCH,
            stake,
            10,
            Some(client_id),
        )
        .await;
    }

    let diversity = load_client_diversity_stats(&client, 1).await.unwrap();
    let stats = diversity
        .iter()
        .find(|stats| stats.epoch == LAST_EPOCH)
        .unwrap();

    assert_eq!(stats.total_activated_stake, 1000);
    assert_eq!(
        stats.client_stake.get("harmonic"),
        Some(&600),
        "all three harmonic ids contribute to one bucket"
    );
    assert_eq!(
        stats.client_validator_count.get("harmonic"),
        Some(&3),
        "the validator count merges alongside the stake"
    );
    assert!((stats.client_share.get("harmonic").unwrap() - 0.6).abs() < 1e-9);
    assert_eq!(stats.client_stake.get("agave"), Some(&400));

    let lineage = load_client_lineage_stats(&client, 1).await.unwrap();
    let stats = lineage
        .iter()
        .find(|stats| stats.epoch == LAST_EPOCH)
        .unwrap();
    assert_eq!(
        stats.lineage_stake.get("agave"),
        Some(&600),
        "id 10 is an agave fork, so it merges with plain agave on the lineage axis"
    );
    assert_eq!(stats.lineage_stake.get("firedancer"), Some(&100));
    assert_eq!(stats.lineage_stake.get("frankendancer"), Some(&300));

    client
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

#[tokio::test]
async fn client_lineage_splits_id_12_by_the_version_it_reports() {
    let schema = "ds_test_client_lineage_id_12_version";
    if skip_without_database(schema) {
        return;
    }
    let client = migrated_client(schema).await.unwrap();

    for (vote_account, client_id, stake, version) in [
        ("voteFrankenBamOld", 12, 100, Some("0.1204.40300")),
        ("voteFireBam", 12, 200, Some("26.9.4")),
        ("voteFireBamNoVersion", 12, 400, None),
        ("voteFrankenBam", 14, 800, Some("0.1300.40300")),
        ("voteFiredancer", 5, 1600, Some("0.1204.40300")),
    ] {
        insert_validator(
            &client,
            vote_account,
            LAST_EPOCH,
            stake,
            10,
            Some(client_id),
        )
        .await;
        client
            .execute(
                "UPDATE validators SET version = $1 WHERE vote_account = $2",
                &[&version, &vote_account],
            )
            .await
            .unwrap();
    }

    let lineage = load_client_lineage_stats(&client, 1).await.unwrap();
    let stats = lineage
        .iter()
        .find(|stats| stats.epoch == LAST_EPOCH)
        .unwrap();
    assert_eq!(stats.total_activated_stake, 3100);
    assert_eq!(
        stats.lineage_stake.get("frankendancer"),
        Some(&900),
        "id 12 on a Frankendancer version joins id 14 on the frankendancer lineage"
    );
    assert_eq!(stats.lineage_validator_count.get("frankendancer"), Some(&2));
    assert_eq!(
        stats.lineage_stake.get("firedancer"),
        Some(&2200),
        "id 12 on a newer or no version is firedancer, and id 5 ignores the version"
    );
    assert_eq!(stats.lineage_validator_count.get("firedancer"), Some(&3));

    let diversity = load_client_diversity_stats(&client, 1).await.unwrap();
    let stats = diversity
        .iter()
        .find(|stats| stats.epoch == LAST_EPOCH)
        .unwrap();
    assert_eq!(
        stats.client_stake.get("bam"),
        Some(&1500),
        "the vendor does not depend on the version"
    );
    assert_eq!(stats.client_validator_count.get("bam"), Some(&4));

    client
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

#[tokio::test]
async fn validators_flat_reads_the_lineage_of_id_12_off_the_same_versions_row() {
    let schema = "ds_test_validators_flat_id_12_version";
    if skip_without_database(schema) {
        return;
    }
    let client = migrated_client(schema).await.unwrap();

    for epoch in (LAST_EPOCH - EPOCHS + 1)..=LAST_EPOCH {
        insert_validator(&client, "voteFrankenBam", epoch, 100, 10, None).await;
        insert_validator(&client, "voteFireBam", epoch, 100, 10, None).await;
    }
    insert_version(
        &client,
        "voteFrankenBam",
        990,
        "2026-01-01T00:00:00Z",
        Some("0.1204.40300"),
        Some(12),
    )
    .await;
    insert_version(
        &client,
        "voteFrankenBam",
        1001,
        "2026-03-01T00:00:00Z",
        Some("26.9.4"),
        Some(12),
    )
    .await;
    insert_version(
        &client,
        "voteFireBam",
        990,
        "2026-01-01T00:00:00Z",
        Some("26.9.4"),
        Some(12),
    )
    .await;

    let validators = load_validators_aggregated_flat(&client, LAST_EPOCH, EPOCHS)
        .await
        .unwrap();
    let lineage = |vote_account: &str| {
        validators
            .iter()
            .find(|validator| validator.vote_account == vote_account)
            .unwrap_or_else(|| panic!("{vote_account} must be in the window"))
            .client_lineage
            .clone()
    };
    assert_eq!(
        lineage("voteFrankenBam"),
        "frankendancer",
        "the version above last_epoch must not reclassify the bounded client row"
    );
    assert_eq!(lineage("voteFireBam"), "firedancer");

    client
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

#[tokio::test]
async fn client_diversity_classifies_a_validator_from_its_raw_rendering_alone() {
    let schema = "ds_test_client_diversity_raw";
    if skip_without_database(schema) {
        return;
    }
    let client = migrated_client(schema).await.unwrap();

    insert_validator_raw(
        &client,
        "voteStored",
        LAST_EPOCH,
        100,
        10,
        Some(1),
        Some("JitoLabs"),
    )
    .await;
    insert_validator_raw(
        &client,
        "voteRawName",
        LAST_EPOCH,
        200,
        10,
        None,
        Some("JitoLabs"),
    )
    .await;
    insert_validator_raw(
        &client,
        "voteRawNumber",
        LAST_EPOCH,
        300,
        10,
        None,
        Some("Unknown(1)"),
    )
    .await;
    insert_validator_raw(
        &client,
        "voteUnregistered",
        LAST_EPOCH,
        400,
        10,
        None,
        Some("Raiku2"),
    )
    .await;
    insert_validator(&client, "voteNoClient", LAST_EPOCH, 500, 10, None).await;

    let diversity = load_client_diversity_stats(&client, 1).await.unwrap();
    let stats = diversity
        .iter()
        .find(|stats| stats.epoch == LAST_EPOCH)
        .unwrap();

    assert_eq!(stats.total_activated_stake, 1500);
    assert_eq!(
        stats.client_stake.get("jito"),
        Some(&600),
        "a stored id and both raw renderings of the same client land in one bucket"
    );
    assert_eq!(stats.client_validator_count.get("jito"), Some(&3));
    assert_eq!(
        stats.client_stake.get("unknown"),
        Some(&900),
        "an unregistered rendering and no client at all both stay unclassified"
    );
    assert_eq!(stats.client_validator_count.get("unknown"), Some(&2));

    client
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

#[tokio::test]
async fn validators_flat_reports_unknown_for_a_client_the_registry_does_not_know() {
    let schema = "ds_test_validators_flat_unknown_client";
    if skip_without_database(schema) {
        return;
    }
    let client = migrated_client(schema).await.unwrap();

    for epoch in (LAST_EPOCH - EPOCHS + 1)..=LAST_EPOCH {
        insert_validator(&client, "voteA", epoch, 100, 10, None).await;
    }
    insert_version_raw(
        &client,
        "voteA",
        900,
        "2026-01-01T00:00:00Z",
        Some("2.0.0"),
        None,
        Some("Raiku2"),
    )
    .await;

    let validators = load_validators_aggregated_flat(&client, LAST_EPOCH, EPOCHS)
        .await
        .unwrap();
    assert_eq!(validators.len(), 1);
    assert_eq!(
        validators[0].client_vendor, "unknown",
        "a rendering the registry cannot resolve must not classify the validator"
    );
    assert_eq!(validators[0].client_lineage, "unknown");

    client
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

#[tokio::test]
async fn validators_flat_classifies_from_the_raw_rendering_when_no_id_was_stored() {
    let schema = "ds_test_validators_flat_raw_client";
    if skip_without_database(schema) {
        return;
    }
    let client = migrated_client(schema).await.unwrap();

    for epoch in (LAST_EPOCH - EPOCHS + 1)..=LAST_EPOCH {
        insert_validator(&client, "voteA", epoch, 100, 10, None).await;
    }
    insert_version_raw(
        &client,
        "voteA",
        900,
        "2026-01-01T00:00:00Z",
        Some("2.0.0"),
        None,
        Some("AgaveBam"),
    )
    .await;

    let validators = load_validators_aggregated_flat(&client, LAST_EPOCH, EPOCHS)
        .await
        .unwrap();
    assert_eq!(validators.len(), 1);
    assert_eq!(validators[0].client_vendor, "bam");
    assert_eq!(validators[0].client_lineage, "agave");

    client
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

// The two aggregates must read the same versions row, or a stale id outranks a newer rendering.
#[tokio::test]
async fn validators_flat_takes_id_and_rendering_from_the_same_versions_row() {
    let schema = "ds_test_validators_flat_same_row";
    if skip_without_database(schema) {
        return;
    }
    let client = migrated_client(schema).await.unwrap();

    for epoch in (LAST_EPOCH - EPOCHS + 1)..=LAST_EPOCH {
        insert_validator(&client, "voteA", epoch, 100, 10, None).await;
    }
    insert_version_raw(
        &client,
        "voteA",
        900,
        "2026-01-01T00:00:00Z",
        Some("2.0.0"),
        Some(5),
        Some("Firedancer"),
    )
    .await;
    insert_version_raw(
        &client,
        "voteA",
        950,
        "2026-02-01T00:00:00Z",
        Some("2.1.0"),
        None,
        Some("Raiku2"),
    )
    .await;

    let validators = load_validators_aggregated_flat(&client, LAST_EPOCH, EPOCHS)
        .await
        .unwrap();
    assert_eq!(validators.len(), 1);
    assert_eq!(
        validators[0].client_vendor, "unknown",
        "the newest row reports an unresolvable client, so the older firedancer id must not win"
    );
    assert_eq!(validators[0].client_lineage, "unknown");

    client
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

#[tokio::test]
async fn validators_flat_client_columns_keep_open_lower_bound_and_bounded_upper_bound() {
    let schema = "ds_test_validators_flat";
    if skip_without_database(schema) {
        return;
    }
    let client = migrated_client(schema).await.unwrap();

    for epoch in (LAST_EPOCH - EPOCHS + 1)..=LAST_EPOCH {
        insert_validator(&client, "voteA", epoch, 100, 10, Some(1)).await;
    }

    insert_version(
        &client,
        "voteA",
        900,
        "2026-01-01T00:00:00Z",
        Some("2.0.0"),
        Some(6),
    )
    .await;
    insert_version(
        &client,
        "voteA",
        999,
        "2026-02-01T00:00:00Z",
        Some("2.1.0"),
        None,
    )
    .await;
    insert_version(
        &client,
        "voteA",
        1001,
        "2026-03-01T00:00:00Z",
        Some("2.2.0"),
        Some(5),
    )
    .await;

    let validators = load_validators_aggregated_flat(&client, LAST_EPOCH, EPOCHS)
        .await
        .unwrap();
    assert_eq!(validators.len(), 1);
    let validator = &validators[0];

    assert_eq!(
        validator.client_vendor, "bam",
        "the only client row sits below the epoch window, so the lower bound must stay open"
    );
    assert_eq!(validator.client_lineage, "agave");
    assert_eq!(
        validator.version, "2.2.0",
        "last_version is deliberately unbounded and still reports data from above last_epoch"
    );

    client
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

#[tokio::test]
async fn validators_flat_reports_the_window_max_inflation_commission_bps() {
    let schema = "ds_test_validators_flat_commission_bps";
    if skip_without_database(schema) {
        return;
    }
    let client = migrated_client(schema).await.unwrap();

    for epoch in (LAST_EPOCH - EPOCHS)..=LAST_EPOCH {
        insert_validator(&client, "voteSampled", epoch, 100, 10, None).await;
        insert_validator(&client, "voteGap", epoch, 100, 10, None).await;
        insert_validator(&client, "voteUnsampled", epoch, 100, 10, None).await;
    }
    client
        .execute(
            "UPDATE validators SET inflation_rewards_commission_bps = CASE
                 WHEN epoch = $1 THEN 900 WHEN epoch = $2 THEN 650 ELSE 500 END
             WHERE vote_account = 'voteSampled'
                OR (vote_account = 'voteGap' AND epoch <> $3)",
            &[
                &Decimal::from(LAST_EPOCH - EPOCHS),
                &Decimal::from(LAST_EPOCH - 1),
                &Decimal::from(LAST_EPOCH),
            ],
        )
        .await
        .unwrap();

    let validators = load_validators_aggregated_flat(&client, LAST_EPOCH, EPOCHS)
        .await
        .unwrap();
    let bps = |vote_account: &str| {
        validators
            .iter()
            .find(|validator| validator.vote_account == vote_account)
            .unwrap_or_else(|| panic!("{vote_account} must be in the window"))
            .max_inflation_rewards_commission_bps
    };
    assert_eq!(
        bps("voteSampled"),
        Some(650),
        "the max stops at the window, so the 900 just below it is left out"
    );
    assert_eq!(
        bps("voteGap"),
        None,
        "an unsampled epoch may hold a higher rate, so a partial max would understate it"
    );
    assert_eq!(
        bps("voteUnsampled"),
        None,
        "no sample in the window is unknown, not zero"
    );

    client
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

#[tokio::test]
async fn validators_flat_survives_zero_epochs() {
    let schema = "ds_test_validators_flat_zero";
    if skip_without_database(schema) {
        return;
    }
    let client = migrated_client(schema).await.unwrap();

    insert_validator(&client, "voteA", LAST_EPOCH, 100, 10, Some(1)).await;

    let validators = load_validators_aggregated_flat(&client, LAST_EPOCH, 0)
        .await
        .unwrap();
    assert!(
        validators.is_empty(),
        "epochs=0 can never satisfy the HAVING clause"
    );

    client
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

async fn set_block_production(
    client: &Client,
    vote_account: &str,
    epoch: u64,
    leader_slots: u64,
    skip_rate: Option<f64>,
) {
    client
        .execute(
            "UPDATE validators SET leader_slots = $3, blocks_produced = 0, skip_rate = $4
             WHERE vote_account = $1 AND epoch = $2",
            &[
                &vote_account,
                &Decimal::from(epoch),
                &Decimal::from(leader_slots),
                &skip_rate,
            ],
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn validators_flat_reads_an_unknown_skip_rate_as_unknown() {
    let schema = "ds_test_validators_flat_unknown_skip";
    if skip_without_database(schema) {
        return;
    }
    let client = migrated_client(schema).await.unwrap();

    let null_epoch = LAST_EPOCH;
    for epoch in (LAST_EPOCH - EPOCHS + 1)..=LAST_EPOCH {
        insert_validator(&client, "graced", epoch, 100, 10, None).await;
        set_block_production(&client, "graced", epoch, 100, Some(0.5)).await;
        insert_validator(&client, "steady", epoch, 100, 10, None).await;
        set_block_production(&client, "steady", epoch, 300, Some(0.2)).await;
        insert_validator(&client, "unknown", epoch, 1000, 10, None).await;
        set_block_production(&client, "unknown", epoch, 0, None).await;
        insert_validator(&client, "partly", epoch, 100, 10, None).await;
        let partly_skip_rate = (epoch != null_epoch).then_some(0.1);
        set_block_production(&client, "partly", epoch, 300, partly_skip_rate).await;
    }

    let validators = load_validators_aggregated_flat(&client, LAST_EPOCH, EPOCHS)
        .await
        .unwrap();
    let flat = |vote_account: &str| {
        validators
            .iter()
            .find(|v| v.vote_account == vote_account)
            .unwrap()
    };
    let close = |actual: f64, expected: f64| (actual - expected).abs() < 1e-9;

    // The cluster rate weighs only the stake with a known skip rate.
    let cluster_with_partly = (0.5 * 100.0 + 0.2 * 100.0 + 0.1 * 100.0) / 300.0;
    let cluster_without_partly = (0.5 * 100.0 + 0.2 * 100.0) / 200.0;
    let graced_expected =
        ((EPOCHS - 1) as f64 * cluster_with_partly + cluster_without_partly) / EPOCHS as f64;

    let partly = flat("partly");
    assert!(close(partly.avg_skip_rate, 0.1), "{}", partly.avg_skip_rate);
    let partly_grace_expected =
        ((EPOCHS - 1) as f64 * 0.1 + cluster_without_partly) / EPOCHS as f64;
    assert!(
        close(partly.avg_grace_skip_rate, partly_grace_expected),
        "{} != {partly_grace_expected}",
        partly.avg_grace_skip_rate
    );
    let graced = flat("graced");
    assert!(
        close(graced.avg_grace_skip_rate, graced_expected),
        "{} != {graced_expected}",
        graced.avg_grace_skip_rate
    );

    let unknown = flat("unknown");
    assert_eq!(unknown.avg_skip_rate, 1.0);
    assert!(
        close(unknown.avg_grace_skip_rate, graced_expected),
        "{} != {graced_expected}",
        unknown.avg_grace_skip_rate
    );

    client
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

async fn insert_slot_time(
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

fn slot_time_stats(stats: &[(u64, f64)]) -> Vec<SlotTimeStats> {
    stats
        .iter()
        .map(|&(epoch, slot_duration_median_ms)| SlotTimeStats {
            epoch,
            slot_duration_median_ms,
        })
        .collect()
}

#[tokio::test]
async fn slot_time_stats_are_the_stake_weighted_median_of_each_epoch() {
    let schema = "ds_test_slot_time_stats_median";
    if skip_without_database(schema) {
        return;
    }
    let client = migrated_client(schema).await.unwrap();

    insert_validator(&client, "voteA", 999, 10, 10, None).await;
    insert_validator(&client, "voteB", 999, 90, 10, None).await;
    insert_validator(&client, "voteA", LAST_EPOCH, 90, 10, None).await;
    insert_validator(&client, "voteB", LAST_EPOCH, 10, 10, None).await;
    insert_slot_time(&client, 999, "voteA", "external", 200.0).await;
    insert_slot_time(&client, 999, "voteB", "external", 300.0).await;
    insert_slot_time(&client, LAST_EPOCH, "voteA", "external", 200.0).await;
    insert_slot_time(&client, LAST_EPOCH, "voteB", "external", 300.0).await;

    assert_eq!(
        load_slot_time_stats(&client, EPOCHS).await.unwrap(),
        slot_time_stats(&[(LAST_EPOCH, 200.0), (999, 300.0)])
    );

    client
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

#[tokio::test]
async fn slot_time_stats_have_no_entry_for_an_epoch_without_slot_times() {
    let schema = "ds_test_slot_time_stats_gap";
    if skip_without_database(schema) {
        return;
    }
    let client = migrated_client(schema).await.unwrap();

    for epoch in [998, 999, LAST_EPOCH] {
        insert_validator(&client, "voteA", epoch, 100, 10, None).await;
    }
    insert_slot_time(&client, 998, "voteA", "external", 210.0).await;
    insert_slot_time(&client, LAST_EPOCH, "voteA", "external", 230.0).await;

    assert_eq!(
        load_slot_time_stats(&client, EPOCHS).await.unwrap(),
        slot_time_stats(&[(LAST_EPOCH, 230.0), (998, 210.0)])
    );

    client
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

#[tokio::test]
async fn slot_time_stats_leave_out_epochs_outside_the_window() {
    let schema = "ds_test_slot_time_stats_window";
    if skip_without_database(schema) {
        return;
    }
    let client = migrated_client(schema).await.unwrap();

    for (epoch, median_ms) in [
        (LAST_EPOCH - EPOCHS, 190.0),
        (999, 220.0),
        (LAST_EPOCH, 230.0),
    ] {
        insert_validator(&client, "voteA", epoch, 100, 10, None).await;
        insert_slot_time(&client, epoch, "voteA", "external", median_ms).await;
    }

    assert_eq!(
        load_slot_time_stats(&client, EPOCHS).await.unwrap(),
        slot_time_stats(&[(LAST_EPOCH, 230.0), (999, 220.0)])
    );
    assert_eq!(
        load_slot_time_stats(&client, 1).await.unwrap(),
        slot_time_stats(&[(LAST_EPOCH, 230.0)])
    );

    client
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

#[tokio::test]
async fn slot_time_stats_count_only_the_external_source() {
    let schema = "ds_test_slot_time_stats_source";
    if skip_without_database(schema) {
        return;
    }
    let client = migrated_client(schema).await.unwrap();

    for epoch in [999, LAST_EPOCH] {
        insert_validator(&client, "voteA", epoch, 50, 10, None).await;
        insert_validator(&client, "voteB", epoch, 50, 10, None).await;
    }
    insert_slot_time(&client, LAST_EPOCH, "voteA", "external", 200.0).await;
    insert_slot_time(&client, LAST_EPOCH, "voteB", "inhouse", 100.0).await;
    insert_slot_time(&client, 999, "voteA", "inhouse", 100.0).await;

    assert_eq!(
        load_slot_time_stats(&client, EPOCHS).await.unwrap(),
        slot_time_stats(&[(LAST_EPOCH, 200.0)])
    );

    client
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

#[tokio::test]
async fn slot_time_stats_give_no_weight_to_rows_without_stake() {
    let schema = "ds_test_slot_time_stats_stake";
    if skip_without_database(schema) {
        return;
    }
    let client = migrated_client(schema).await.unwrap();

    insert_validator(&client, "voteA", LAST_EPOCH, 10, 10, None).await;
    insert_validator(&client, "voteB", LAST_EPOCH, 90, 10, None).await;
    insert_validator(&client, "voteC", LAST_EPOCH, 0, 10, None).await;
    insert_validator(&client, "voteC", 999, 0, 10, None).await;
    insert_slot_time(&client, LAST_EPOCH, "voteA", "external", 200.0).await;
    insert_slot_time(&client, LAST_EPOCH, "voteB", "external", 300.0).await;
    insert_slot_time(&client, LAST_EPOCH, "voteC", "external", 100.0).await;
    insert_slot_time(&client, LAST_EPOCH, "voteD", "external", 100.0).await;
    insert_slot_time(&client, 999, "voteC", "external", 100.0).await;
    insert_slot_time(&client, 999, "voteD", "external", 100.0).await;

    assert_eq!(
        load_slot_time_stats(&client, EPOCHS).await.unwrap(),
        slot_time_stats(&[(LAST_EPOCH, 300.0)])
    );

    client
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

#[tokio::test]
async fn slot_time_stats_are_empty_without_validators() {
    let schema = "ds_test_slot_time_stats_empty";
    if skip_without_database(schema) {
        return;
    }
    let client = migrated_client(schema).await.unwrap();

    assert_eq!(
        load_slot_time_stats(&client, EPOCHS).await.unwrap(),
        Vec::new()
    );

    client
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}
