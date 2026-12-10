use crate::dto::{
    client_label, client_lineage, client_name, client_vendor, effective_client_id,
    BlockProductionStats, ClientDiversityStats, ClientLineageStats, ClusterStats, CommissionRecord,
    DCConcentrationStats, FeatureSetStats, RugInfo, RuggerRecord, ScoringRunRecord, SlotTimeStats,
    UptimeRecord, ValidatorAggregatedFlat, ValidatorEpochStats, ValidatorRecord,
    ValidatorScoreRecord, ValidatorScoreV2Record, ValidatorWarning, ValidatorsAggregated,
    VersionRecord,
};
use crate::incidents::{
    CommissionRaise, DowntimeInterval, EpochBlockProduction, EpochSandwiches, ValidatorIncidents,
    COMMISSION_SPIKE_THRESHOLD_PERCENTAGE,
};
use crate::validators_jito::get_last_jito_info;
use crate::vote_performance::load_vote_performance;
use collect::common::{with_bigquery_timeout, BIGQUERY_READ_TIMEOUT};
use collect::take_rates::query_validator_rewards;
use collect::validators_slot_times::SOURCE_EXTERNAL;
use collect::vat::{
    vat_admissions, vat_runway_epochs, VatCandidate, VatMinimumBalance, VatRejection,
};
use google_cloud_bigquery::client::{Client as BqClient, ClientConfig as BqClientConfig};
use google_cloud_bigquery::http::job::query::QueryRequest;
use google_cloud_bigquery::query::row::Row;
use jiff::Timestamp;
use rust_decimal::prelude::*;
use std::sync::Arc;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ops::RangeInclusive,
    time::Duration,
};
use tokio::join;
use tokio::sync::Semaphore;
use tokio_postgres::{types::ToSql, Client, GenericClient};

/// Default number of recent epochs the API loads/serves (validators, uptimes, events, ...).
pub const DEFAULT_CACHE_EPOCHS: u64 = 90;

pub const EPOCH_CLOSE_LOCK: i32 = 0x6570_636c;
pub const EPOCH_CLOSE_LOCK_TIMEOUT: &str = "10min";

// A session lock: the server frees it when the connection ends, so a crashed holder blocks nothing.
pub async fn lock_epoch_close(client: &Client, epoch: u64, timeout: &str) -> anyhow::Result<()> {
    client
        .batch_execute(&format!(
            "SET lock_timeout = '{timeout}'; SELECT pg_advisory_lock({EPOCH_CLOSE_LOCK}, {}); RESET lock_timeout",
            i32::try_from(epoch)?
        ))
        .await?;
    Ok(())
}

pub async fn unlock_epoch_close(client: &Client, epoch: u64) -> anyhow::Result<()> {
    client
        .batch_execute(&format!(
            "SELECT pg_advisory_unlock({EPOCH_CLOSE_LOCK}, {})",
            i32::try_from(epoch)?
        ))
        .await?;
    Ok(())
}

/// Agave's year: the same one every `slots_per_year` row annualises to, so nominal and measured stay comparable.
const SECONDS_IN_YEAR: f64 = 31556925.9936;
pub use collect::slot_params::SLOTS_IN_EPOCH;
const SCORING_SCRAPER_WORKERS: usize = 10;
/// Timeout for outbound HTTP calls to sibling services (scoring, validator-bonds). Without it a
/// hung upstream would stall the whole cache-warmer loop, freezing every cache type's refresh.
const HTTP_TIMEOUT_S: u64 = 60;

pub struct InsertQueryCombiner<'a> {
    pub insertions: u64,
    statement: String,
    params: Vec<&'a (dyn ToSql + Sync)>,
}

pub fn to_fixed(a: f64, decimals: i32) -> u64 {
    (a * 10f64.powi(decimals)).round() as u64
}

// Guarding the scaled value, not the input: the multiplication is what overflows, and the u64 cast then saturates to either end and reads as a genuine rank.
pub fn to_fixed_for_sort(a: f64) -> Option<u64> {
    let scaled = (a * 10f64.powi(4)).round();
    (scaled >= 0.0 && scaled < u64::MAX as f64).then_some(scaled as u64)
}

pub fn parse_snapshot_created_at(text: &str) -> Result<Timestamp, jiff::Error> {
    match text.strip_suffix(" UTC") {
        Some(civil) => jiff::tz::TimeZone::UTC.to_timestamp(civil.parse()?),
        None => text.parse(),
    }
}

impl<'a> InsertQueryCombiner<'a> {
    pub fn new(table_name: String, columns: String) -> Self {
        Self {
            insertions: 0,
            statement: format!("INSERT INTO {table_name} ({columns}) VALUES").to_string(),
            params: vec![],
        }
    }

    pub fn add(&mut self, values: &mut Vec<&'a (dyn ToSql + Sync)>) {
        let separator = if self.insertions == 0 { " " } else { "," };
        let mut query_end = "(".to_string();
        for i in 0..values.len() {
            if i > 0 {
                query_end.push(',');
            }
            query_end.push_str(&format!("${}", i + 1 + self.params.len()));
        }
        query_end.push(')');

        self.params.append(values);
        self.statement.push_str(&format!("{separator}{query_end}"));
        self.insertions += 1;
    }

    pub async fn execute(&self, client: &mut Client) -> anyhow::Result<Option<u64>> {
        self.execute_in(&*client).await
    }

    pub async fn execute_in(&self, client: &impl GenericClient) -> anyhow::Result<Option<u64>> {
        if self.insertions == 0 {
            return Ok(None);
        }

        // println!("{}", self.statement);
        // println!("{:?}", self.params);

        Ok(Some(client.execute(&self.statement, &self.params).await?))
    }
}

pub struct UpdateQueryCombiner<'a> {
    pub updates: u64,
    statement: String,
    values_names: String,
    where_condition: String,
    params: Vec<&'a (dyn ToSql + Sync)>,
}

impl<'a> UpdateQueryCombiner<'a> {
    pub fn new(
        table_name: String,
        updates: String,
        values_names: String,
        where_condition: String,
    ) -> Self {
        Self {
            updates: 0,
            statement: format!("UPDATE {table_name} SET {updates} FROM (VALUES").to_string(),
            values_names,
            where_condition,
            params: vec![],
        }
    }

    pub fn add(&mut self, values: &mut Vec<&'a (dyn ToSql + Sync)>, types: HashMap<usize, String>) {
        let separator = if self.updates == 0 { " " } else { "," };
        let mut query_end = "(".to_string();
        for i in 0..values.len() {
            if i > 0 {
                query_end.push(',');
            }
            query_end.push_str(&format!("${}", i + 1 + self.params.len()));
            if let Some(t) = types.get(&i) {
                query_end.push_str(&format!("::{t}"));
            };
        }
        query_end.push(')');

        self.params.append(values);
        self.statement.push_str(&format!("{separator}{query_end}"));
        self.updates += 1;
    }

    pub async fn execute(&mut self, client: &mut Client) -> anyhow::Result<Option<u64>> {
        if self.updates == 0 {
            return Ok(None);
        }

        self.statement.push_str(&format!(
            ") AS {} WHERE {}",
            self.values_names, self.where_condition
        ));

        // println!("{}", self.statement);
        // println!("{:?}", self.params);

        Ok(Some(client.execute(&self.statement, &self.params).await?))
    }
}

#[derive(Debug)]
struct InflationApyCalculator {
    supply: u64,
    duration: u64,
    inflation: f64,
    slots_per_year: f64,
    // None in an Alpenglow epoch after the migration epoch
    total_weighted_credits: Option<u128>,
}
impl InflationApyCalculator {
    fn estimate_yields(&self, credits: u64, commission: u8) -> (f64, f64) {
        let total_weighted_credits = self.total_weighted_credits.unwrap_or(0);
        if total_weighted_credits == 0 || self.duration == 0 {
            return (0.0, 0.0);
        }

        let staker_share = staker_share(commission);

        // Nominal, not measured: it converts annual issuance into what the protocol mints per epoch.
        let nominal_epochs_per_year = self.slots_per_year / SLOTS_IN_EPOCH as f64;

        let cluster_rewards_per_year = self.supply as f64 * self.inflation;
        let cluster_rewards_per_nominal_epoch = cluster_rewards_per_year / nominal_epochs_per_year;

        let stake_fraction_per_epoch =
            staker_share * cluster_rewards_per_nominal_epoch * credits as f64
                / total_weighted_credits as f64;

        self.annualize(stake_fraction_per_epoch)
    }

    // `vote_reward_lamports` is the inflation reward of the whole `epoch_stake`, before commission.
    fn yields_from_vote_reward(
        &self,
        vote_reward_lamports: u64,
        epoch_stake: u64,
        commission: u8,
    ) -> (f64, f64) {
        if epoch_stake == 0 || self.duration == 0 {
            return (0.0, 0.0);
        }

        let stake_fraction_per_epoch =
            staker_share(commission) * vote_reward_lamports as f64 / epoch_stake as f64;

        self.annualize(stake_fraction_per_epoch)
    }

    fn annualize(&self, stake_fraction_per_epoch: f64) -> (f64, f64) {
        let actual_epochs_per_year = SECONDS_IN_YEAR / self.duration as f64;
        let apr = stake_fraction_per_epoch * actual_epochs_per_year;
        let apy = (1.0 + stake_fraction_per_epoch).powf(actual_epochs_per_year) - 1.0;

        (apr, apy)
    }
}

fn staker_share(commission: u8) -> f64 {
    1.0 - commission.clamp(0, 100) as f64 / 100.0
}
impl TryFrom<&tokio_postgres::Row> for InflationApyCalculator {
    type Error = anyhow::Error;

    fn try_from(row: &tokio_postgres::Row) -> anyhow::Result<Self> {
        Ok(Self {
            supply: row.try_get::<_, Decimal>("supply")?.try_into()?,
            duration: row.try_get::<_, i32>("duration")?.try_into()?,
            inflation: row.try_get("inflation")?,
            slots_per_year: row.try_get("slots_per_year")?,
            total_weighted_credits: row
                .try_get::<_, Option<String>>("total_weighted_credits")?
                .map(|total| total.parse())
                .transpose()?,
        })
    }
}
async fn get_apy_calculators(
    psql_client: &Client,
) -> anyhow::Result<HashMap<u64, InflationApyCalculator>> {
    let apy_info_rows = psql_client
        .query(
            "SELECT
                    epochs.epoch,
                    (EXTRACT('epoch' FROM end_at) - EXTRACT('epoch' FROM start_at))::INTEGER AS duration,
                    supply,
                    inflation,
                    slots_per_year,
                    -- NULL once an epoch has vote rewards: its tower credits cover only part of the epoch, so the credit-based APY comes out too high
                    CASE WHEN bool_or(validators.vote_reward_lamports IS NOT NULL) THEN NULL
                        ELSE ROUND(SUM(validators.credits * validators.activated_stake))::TEXT
                    END total_weighted_credits
                FROM
                epochs
                INNER JOIN validators ON epochs.epoch = validators.epoch
                GROUP BY epochs.epoch",
            &[],
        )
        .await?;

    let mut result: HashMap<_, _> = Default::default();
    for row in apy_info_rows {
        let epoch: u64 = row.get::<_, Decimal>("epoch").try_into()?;
        match InflationApyCalculator::try_from(&row) {
            Ok(calculator) => {
                result.insert(epoch, calculator);
            }
            Err(err) => log::warn!("Skipping APY calculator for epoch {epoch}: {err:#}"),
        }
    }

    Ok(result)
}

/// How far back to accept a validator's latest Jito commissions. Wide enough to survive an epoch
/// with no distribution account written, short enough that a long-departed validator reads as absent.
const DEFAULT_JITO_COMMISSION_EPOCHS: u64 = 10;

/// Every raise over the bar per vote account. Reads one epoch further back than the window: a raise
/// in its first epoch needs the rate it moved from, and `commissions` carries a row per vote account
/// per epoch even where nothing changed. A validator that never raised is left out, so the caller
/// does not mint a cache entry for every vote account the table ever saw.
async fn load_commission_raises(
    psql_client: &Client,
    from_epoch: u64,
    last_epoch: u64,
) -> anyhow::Result<HashMap<String, Vec<CommissionRaise>>> {
    let rows = psql_client
        .query(
            "
            SELECT
                vote_account,
                epoch,
                epoch_slot,
                commission,
                created_at
            FROM commissions
            WHERE epoch >= $1::NUMERIC
              AND epoch <= $2::NUMERIC
            ORDER BY vote_account, epoch ASC, epoch_slot ASC, created_at ASC",
            &[
                &Decimal::from(from_epoch.saturating_sub(1)),
                &Decimal::from(last_epoch),
            ],
        )
        .await?;

    // Count commission raise incidents from SQL response
    let mut raises: HashMap<String, Vec<CommissionRaise>> = Default::default();
    let mut previous: Option<(String, u8)> = None;
    // Vote account, epoch and index of the raise whose peak later rows of the same epoch still lift.
    let mut peak: Option<(String, u64, usize)> = None;
    for row in rows {
        let vote_account: String = row.get("vote_account");
        let commission: u8 = row.get::<_, i32>("commission").try_into()?;
        let epoch: u64 = row.get::<_, Decimal>("epoch").try_into()?;

        // The epoch under the window is read for its rate alone: a raise there sits before it.
        let crossed = previous.as_ref().is_some_and(|(before_account, before)| {
            *before_account == vote_account
                && *before < COMMISSION_SPIKE_THRESHOLD_PERCENTAGE
                && commission >= COMMISSION_SPIKE_THRESHOLD_PERCENTAGE
                && epoch >= from_epoch
        });

        if crossed {
            let commission_before = previous.as_ref().map_or(0, |(_, before)| *before);
            let raised = raises.entry(vote_account.clone()).or_default();
            raised.push(CommissionRaise {
                epoch,
                epoch_slot: row.get::<_, Decimal>("epoch_slot").try_into()?,
                changed_at: row.get("created_at"),
                commission_before,
                commission_after: commission,
            });
            peak = Some((vote_account.clone(), epoch, raised.len() - 1));
        } else if commission < COMMISSION_SPIKE_THRESHOLD_PERCENTAGE {
            peak = None;
        } else if let Some((peak_account, peak_epoch, index)) = &peak {
            if *peak_account == vote_account && *peak_epoch == epoch {
                if let Some(raise) = raises.get_mut(peak_account).and_then(|r| r.get_mut(*index)) {
                    raise.commission_after = raise.commission_after.max(commission);
                }
            } else {
                peak = None;
            }
        }

        previous = Some((vote_account, commission));
    }

    Ok(raises)
}

/// Keyed by vote account. An epoch with no `epochs` row is the one still running: it has no start
/// or end to report, so it stays out.
async fn load_validator_sandwiches(
    psql_client: &Client,
    from_epoch: u64,
    last_epoch: u64,
) -> anyhow::Result<HashMap<String, Vec<EpochSandwiches>>> {
    let rows = psql_client
        .query(
            "
            SELECT
                validators_sandwiches.vote_account,
                validators_sandwiches.epoch,
                blocks_produced,
                blocks_with_sandwiches,
                sandwich_rate_30d,
                sandwich_rate_60d,
                epochs.start_at,
                epochs.end_at
            FROM validators_sandwiches
            INNER JOIN epochs ON epochs.epoch = validators_sandwiches.epoch
            WHERE validators_sandwiches.epoch >= $1::NUMERIC
              AND validators_sandwiches.epoch <= $2::NUMERIC
            ORDER BY validators_sandwiches.epoch ASC",
            &[&Decimal::from(from_epoch), &Decimal::from(last_epoch)],
        )
        .await?;

    let mut loaded: Vec<(String, EpochSandwiches)> = Vec::with_capacity(rows.len());
    for row in rows {
        loaded.push((
            row.get("vote_account"),
            EpochSandwiches {
                epoch: row.get::<_, Decimal>("epoch").try_into()?,
                epoch_start_at: row.get("start_at"),
                epoch_end_at: row.get("end_at"),
                blocks_produced: row.get::<_, Decimal>("blocks_produced").try_into()?,
                blocks_with_sandwiches: row
                    .get::<_, Decimal>("blocks_with_sandwiches")
                    .try_into()?,
                sandwich_rate_30d: row.get("sandwich_rate_30d"),
                sandwich_rate_60d: row.get("sandwich_rate_60d"),
                cluster_median_rate: 0.0,
                cluster_pooled_rate: 0.0,
            },
        ));
    }

    let populations =
        crate::incidents::cluster_sandwich_populations(loaded.iter().map(|(_, epoch)| epoch));
    let mut sandwiches: HashMap<String, Vec<EpochSandwiches>> = Default::default();
    for (vote_account, mut epoch) in loaded {
        if let Some(population) = populations.get(&epoch.epoch) {
            epoch.cluster_median_rate = population.median_rate;
            epoch.cluster_pooled_rate = population.pooled_rate;
        }
        sandwiches.entry(vote_account).or_default().push(epoch);
    }

    Ok(sandwiches)
}

pub async fn load_validator_incidents(
    psql_client: &Client,
    from_epoch: u64,
    last_epoch: u64,
    records: &HashMap<String, ValidatorRecord>,
) -> anyhow::Result<ValidatorIncidents> {
    let rows = psql_client
        .query(
            "
            SELECT
                vote_account,
                uptimes.epoch,
                start_at,
                end_at,
                EXTRACT('epoch' FROM (end_at - start_at))::BIGINT AS downtime_seconds
            FROM uptimes
            WHERE status = 'DOWN'
              AND uptimes.epoch >= $1::NUMERIC
              AND uptimes.epoch <= $2::NUMERIC
            ORDER BY start_at ASC",
            &[&Decimal::from(from_epoch), &Decimal::from(last_epoch)],
        )
        .await?;

    let mut incidents = ValidatorIncidents::default();
    for row in rows {
        let vote_account: String = row.get("vote_account");
        incidents
            .records(&vote_account)
            .downtimes
            .push(DowntimeInterval {
                epoch: row.get::<_, Decimal>("epoch").try_into()?,
                start_at: row.get("start_at"),
                end_at: row.get("end_at"),
                downtime_seconds: row.get::<_, i64>("downtime_seconds").try_into()?,
            });
    }

    for (vote_account, raises) in
        load_commission_raises(psql_client, from_epoch, last_epoch).await?
    {
        incidents.records(&vote_account).commission_raises = raises;
    }

    for (vote_account, epochs) in
        load_validator_sandwiches(psql_client, from_epoch, last_epoch).await?
    {
        incidents.records(&vote_account).sandwiches = epochs;
    }

    // Read off the same epoch stats the incidents are handed back for, so the cluster figure and
    // the validator it judges come from one snapshot.
    let cluster_skip_rates = crate::incidents::cluster_skip_rates(records.values());
    let newer_stake_shares = crate::incidents::newer_stake_shares(records.values());

    for (vote_account, record) in records {
        // Same window the query above read.
        for stats in record
            .epoch_stats
            .iter()
            .filter(|stats| (from_epoch..=last_epoch).contains(&stats.epoch))
        {
            // No cluster figure, no bar to measure against, so the epoch stays unrecorded.
            let Some(production) = cluster_skip_rates
                .get(&stats.epoch)
                .and_then(|cluster_skip_rate| EpochBlockProduction::new(stats, *cluster_skip_rate))
            else {
                continue;
            };
            incidents
                .records(vote_account)
                .block_production
                .push(production);
        }

        let late_patch = crate::incidents::running_late_client_version_incidents(
            crate::incidents::epochs_running_late_client_version(record, &newer_stake_shares),
            from_epoch..=last_epoch,
        );
        if !late_patch.is_empty() {
            incidents.records(vote_account).running_late_client_versions = late_patch;
        }
    }

    Ok(incidents)
}

pub async fn load_uptimes(
    psql_client: &Client,
    epochs: u64,
) -> anyhow::Result<HashMap<String, Vec<UptimeRecord>>> {
    let rows = psql_client
        .query(
            "
            WITH cluster AS (
                SELECT MAX(epoch) AS last_epoch
                FROM cluster_info
            )
            SELECT
                vote_account,
                status,
                uptimes.epoch,
                epochs.start_at AS epoch_start,
                epochs.end_at AS epoch_end,
                uptimes.start_at,
                uptimes.end_at
            FROM uptimes
            LEFT JOIN epochs ON uptimes.epoch = epochs.epoch
            CROSS JOIN cluster
            WHERE uptimes.epoch > cluster.last_epoch - $1::NUMERIC",
            &[&Decimal::from(epochs)],
        )
        .await?;

    let mut records: HashMap<_, Vec<_>> = Default::default();
    for row in rows {
        let vote_account: String = row.get("vote_account");
        let uptimes = records
            .entry(vote_account.clone())
            .or_insert(Default::default());
        let epoch_start_at: Option<Timestamp> = row.get::<_, Option<Timestamp>>("epoch_start");
        let epoch_end_at: Option<Timestamp> = row.get::<_, Option<Timestamp>>("epoch_end");
        uptimes.push(UptimeRecord {
            epoch: row.get::<_, Decimal>("epoch").try_into()?,
            epoch_end_at: epoch_end_at.unwrap_or(Timestamp::now()),
            epoch_start_at: epoch_start_at.unwrap_or(Timestamp::now()),
            status: row.get("status"),
            start_at: row.get("start_at"),
            end_at: row.get("end_at"),
        })
    }

    Ok(records)
}

pub async fn load_versions(
    psql_client: &Client,
    epochs: u64,
) -> anyhow::Result<HashMap<String, Vec<VersionRecord>>> {
    let rows = psql_client
        .query(
            "
            WITH cluster AS (SELECT MAX(epoch) AS last_epoch FROM cluster_info)
            SELECT
                vote_account, version, client_id, client_id_raw, feature_set, shred_version, epoch, created_at
            FROM versions, cluster WHERE epoch > cluster.last_epoch - $1::NUMERIC",
            &[&Decimal::from(epochs)],
        )
        .await?;

    let mut records: HashMap<_, Vec<_>> = Default::default();
    for row in rows {
        let vote_account: String = row.get("vote_account");
        let client_id_raw: Option<String> = row.get("client_id_raw");
        let client_id = effective_client_id(
            row.get::<_, Option<i32>>("client_id").map(|n| n as u16),
            client_id_raw.as_deref(),
        );
        let version: Option<String> = row.get("version");
        let versions = records
            .entry(vote_account.clone())
            .or_insert(Default::default());
        versions.push(VersionRecord {
            epoch: row.get::<_, Decimal>("epoch").try_into()?,
            client_id,
            client_name: client_name(client_id),
            client_label: client_label(client_id, version.as_deref()),
            client_vendor: client_vendor(client_id),
            client_lineage: client_lineage(client_id, version.as_deref()),
            version,
            client_id_raw,
            feature_set: row.get::<_, Option<i64>>("feature_set").map(|n| n as u32),
            shred_version: row.get::<_, Option<i32>>("shred_version").map(|n| n as u16),
            created_at: row.get("created_at"),
        })
    }

    Ok(records)
}
// From 1030 on commission_effective is close_epoch's vote-state sample at the epoch_stakes vintage.
pub async fn load_ruggers(psql_client: &Client) -> anyhow::Result<HashMap<String, RuggerRecord>> {
    let rows = psql_client
        .query(
            "
            WITH sample_floors AS (
                SELECT vote_account, epoch, MIN(commission) AS commission_min
                FROM commissions
                GROUP BY vote_account, epoch
            ),
            commission_changes AS (
                SELECT
                    validators.vote_account,
                    validators.epoch,
                    commission_effective,
                    commission_min_observed,
                    LAG(commission_effective) OVER(PARTITION BY validators.vote_account ORDER BY validators.epoch) AS prev_commission,
                    LEAD(commission_effective) OVER(PARTITION BY validators.vote_account ORDER BY validators.epoch) AS next_commission,
                    -- Without commission_effective, which at E-2 is itself the lagged rate of E-4
                    CASE WHEN LAG(validators.epoch, 2) OVER(PARTITION BY validators.vote_account ORDER BY validators.epoch) = validators.epoch - 2
                        THEN LAG(LEAST(sample_floors.commission_min, commission_advertised), 2)
                            OVER(PARTITION BY validators.vote_account ORDER BY validators.epoch)
                    END AS vintage_floor
                FROM
                    validators
                    LEFT JOIN sample_floors
                        ON sample_floors.vote_account = validators.vote_account AND sample_floors.epoch = validators.epoch
            ),
            filtered_commissions AS (
                SELECT
                    vote_account,
                    epoch,
                    commission_effective,
                    commission_min_observed
                FROM
                    commission_changes
                WHERE
                    -- Gates all three: a NULL floor in ARRAY_AGG panics the Vec<i32> decode
                    commission_min_observed IS NOT NULL
                    AND (
                        -- The applied rate is epoch_stakes(E), so a cut it still lags must not read as a rug
                        (commission_effective > commission_min_observed AND commission_effective > COALESCE(vintage_floor, -1)
                            AND commission_effective > 10 AND commission_min_observed <= 10)
                        OR
                        (prev_commission > 10 AND commission_effective <= 10 AND next_commission > 10)
                        OR
                        (prev_commission <= 10 AND commission_effective > 10 AND next_commission <= 10)
                    )
            )
            SELECT
                vote_account,
                COUNT(*) AS events_count,
                ARRAY_AGG(epoch ORDER BY epoch) AS epochs,
                ARRAY_AGG(commission_effective ORDER BY epoch) AS commission_observed_values,
                ARRAY_AGG(commission_min_observed ORDER BY epoch) AS commission_min_observed_values
            FROM
                filtered_commissions
            GROUP BY
                vote_account
            HAVING
                COUNT(*) > 1
            ORDER BY
                events_count DESC;
            ",
            &[],
        )
        .await?;

    let mut records: HashMap<String, RuggerRecord> = Default::default();
    for row in rows {
        let vote_account: String = row.get("vote_account");
        let occurrences: u64 = row.get::<_, i64>("events_count").try_into()?;
        let epochs: Vec<u64> = row
            .get::<_, Vec<Decimal>>("epochs")
            .into_iter()
            .map(|val| val.to_u64().unwrap_or_default())
            .collect();
        let observed_commissions: Vec<u64> = row
            .get::<_, Vec<i32>>("commission_observed_values")
            .into_iter()
            .map(|val| val as u64)
            .collect();
        let min_commissions: Vec<u64> = row
            .get::<_, Vec<i32>>("commission_min_observed_values")
            .into_iter()
            .map(|val| val as u64)
            .collect();

        records.insert(
            vote_account,
            RuggerRecord {
                epochs,
                occurrences,
                observed_commissions,
                min_commissions,
                created_at: Timestamp::now(),
            },
        );
    }
    Ok(records)
}

pub async fn load_commissions(
    psql_client: &Client,
    epochs: u64,
) -> anyhow::Result<HashMap<String, Vec<CommissionRecord>>> {
    let rows = psql_client
        .query(
            "
            WITH cluster AS (SELECT MAX(epoch) AS last_epoch FROM cluster_info)
            SELECT
                vote_account, commission, commissions.epoch, epochs.start_at AS epoch_start,
				epochs.end_at AS epoch_end,
				epoch_slot, created_at
            FROM commissions
            LEFT JOIN epochs ON commissions.epoch = epochs.epoch
            CROSS JOIN cluster
            WHERE commissions.epoch > cluster.last_epoch - $1::NUMERIC
            ",
            &[&Decimal::from(epochs)],
        )
        .await?;

    let mut records: HashMap<_, Vec<_>> = Default::default();
    for row in rows {
        let vote_account: String = row.get("vote_account");
        let commissions = records
            .entry(vote_account.clone())
            .or_insert(Default::default());
        let epoch_start_at: Option<Timestamp> = row.get::<_, Option<Timestamp>>("epoch_start");
        let epoch_end_at: Option<Timestamp> = row.get::<_, Option<Timestamp>>("epoch_end");
        commissions.push(CommissionRecord {
            epoch: row.get::<_, Decimal>("epoch").try_into()?,
            epoch_end_at: epoch_end_at.unwrap_or(Timestamp::now()),
            epoch_start_at: epoch_start_at.unwrap_or(Timestamp::now()),
            epoch_slot: row.get::<_, Decimal>("epoch_slot").try_into()?,
            commission: row.get::<_, i32>("commission").try_into()?,
            created_at: row.get("created_at"),
        })
    }

    Ok(records)
}

pub async fn update_with_warnings(
    validators: &mut HashMap<String, ValidatorRecord>,
    epochs_range: RangeInclusive<u64>,
) -> anyhow::Result<()> {
    log::info!("Updating validator records with warnings");

    for validator in validators.values_mut() {
        if validator.superminority {
            validator.warnings.push(ValidatorWarning::Superminority);
        }
        if validator.avg_uptime_pct.unwrap_or(0.0) < 0.9 {
            validator.warnings.push(ValidatorWarning::LowUptime);
        }
        // SIMD-0232 nulled commission_effective; folding that into 0 read as a free validator.
        let max_known_commission = validator
            .epoch_stats
            .iter()
            .filter(|stat| epochs_range.contains(&stat.epoch))
            .filter_map(|epoch_stats: &ValidatorEpochStats| {
                worst_known_commission(
                    epoch_stats.commission_max_observed.map(i32::from),
                    epoch_stats.commission_advertised.map(i32::from),
                )
            })
            .max();
        if max_known_commission.is_some_and(|commission| commission > 10) {
            validator.warnings.push(ValidatorWarning::HighCommission);
        }
    }

    Ok(())
}

fn average(numbers: &[f64]) -> Option<f64> {
    if numbers.is_empty() {
        return None;
    }
    let sum = numbers.iter().filter(|n| !n.is_nan()).sum::<f64>();
    let count = numbers.iter().filter(|n| !n.is_nan()).count() as f64;
    Some(sum / count)
}

pub fn update_validators_with_avgs(
    validators: &mut HashMap<String, ValidatorRecord>,
    epochs_range: RangeInclusive<u64>,
) {
    for record in validators.values_mut() {
        record.avg_apy = average(
            &record
                .epoch_stats
                .iter()
                .filter(|stat| epochs_range.contains(&stat.epoch))
                .flat_map(|epoch| epoch.apy)
                .collect::<Vec<f64>>(),
        );
        record.avg_uptime_pct = average(
            &record
                .epoch_stats
                .iter()
                .filter(|stat| epochs_range.contains(&stat.epoch))
                .flat_map(|epoch| epoch.uptime_pct)
                .collect::<Vec<f64>>(),
        );
    }
}

// Validators without a value stay unranked; ranking them as 0 would contradict the list sort.
pub fn update_validators_ranks<T>(
    validators: &mut HashMap<String, ValidatorRecord>,
    field_extractor: fn(&ValidatorEpochStats) -> Option<T>,
    rank_updater: fn(&mut ValidatorEpochStats, usize) -> (),
) where
    T: Ord,
{
    let mut stats_by_epoch: HashMap<u64, Vec<(String, T)>> = Default::default();
    for (vote_account, record) in validators.iter() {
        for validator_epoch_stats in record.epoch_stats.iter() {
            if let Some(value) = field_extractor(validator_epoch_stats) {
                stats_by_epoch
                    .entry(validator_epoch_stats.epoch)
                    .or_default()
                    .push((vote_account.clone(), value));
            }
        }
    }

    for (epoch, stats) in stats_by_epoch.iter_mut() {
        stats.sort_by(|(_, stat_a), (_, stat_b)| stat_a.cmp(stat_b));
        let mut previous_value: Option<&T> = None;
        let mut same_ranks: usize = 0;
        for (index, (vote_account, stat)) in stats.iter().enumerate() {
            if let Some(some_previous_value) = previous_value {
                if some_previous_value == stat {
                    same_ranks += 1;
                } else {
                    same_ranks = 0;
                }
            }
            previous_value = Some(stat);

            let validator_epoch_stats = validators
                .get_mut(vote_account)
                .unwrap()
                .epoch_stats
                .iter_mut()
                .find(|a| a.epoch == *epoch)
                .unwrap();
            rank_updater(validator_epoch_stats, stats.len() - index + same_ranks);
        }
    }
}

const GOOGLE_BQ_PROJECT_ID: &str = "data-store-406413";
const GOOGLE_BQ_DATASET: &str = "mainnet_beta_stakes";
const STAKES_TABLE: &str = "stakes";

/// Latest epoch present in BigQuery; the gate for refreshing BigQuery-sourced caches.
pub async fn load_last_bigquery_epoch() -> anyhow::Result<Option<u64>> {
    with_bigquery_timeout(
        "last epoch",
        BIGQUERY_READ_TIMEOUT,
        read_last_bigquery_epoch(),
    )
    .await
}

async fn read_last_bigquery_epoch() -> anyhow::Result<Option<u64>> {
    let (config, _) = BqClientConfig::new_with_auth().await?;
    let bq_client = BqClient::new(config).await?;
    let ds = format!("{GOOGLE_BQ_PROJECT_ID}.{GOOGLE_BQ_DATASET}");
    scalar_u64(
        &bq_client,
        format!("SELECT CAST(MAX(epoch) AS STRING) FROM `{ds}.epochs`"),
    )
    .await
}

/// Latest-epoch unique delegator (distinct `withdraw_authority`) count per validator, from BigQuery.
pub async fn load_latest_unique_delegators() -> anyhow::Result<HashMap<String, u64>> {
    with_bigquery_timeout(
        "unique delegators",
        BIGQUERY_READ_TIMEOUT,
        read_latest_unique_delegators(),
    )
    .await
}

async fn read_latest_unique_delegators() -> anyhow::Result<HashMap<String, u64>> {
    let (config, _) = BqClientConfig::new_with_auth().await?;
    let bq_client = BqClient::new(config).await?;

    let project_table = format!("{GOOGLE_BQ_PROJECT_ID}.{GOOGLE_BQ_DATASET}.{STAKES_TABLE}");

    // Resolve the latest epoch as a literal first so the main query prunes to a single partition.
    let max_epoch = match scalar_u64(
        &bq_client,
        format!("SELECT CAST(MAX(epoch) AS STRING) FROM `{project_table}`"),
    )
    .await?
    {
        Some(epoch) => epoch,
        None => return Ok(Default::default()),
    };

    let query = format!(
        "SELECT vote_account, \
                CAST(COUNT(DISTINCT withdraw_authority) AS INT64) AS unique_delegators \
         FROM `{project_table}` \
         WHERE active > 0 AND vote_account IS NOT NULL AND epoch = {max_epoch} \
         GROUP BY vote_account"
    );

    let request = QueryRequest {
        query,
        use_legacy_sql: false,
        ..Default::default()
    };

    let mut iter = bq_client
        .query::<Row>(GOOGLE_BQ_PROJECT_ID, request)
        .await?;

    let mut records: HashMap<String, u64> = Default::default();
    while let Some(row) = iter.next().await? {
        let vote_account = row.column::<String>(0)?;
        let unique_delegators_str = row.column::<String>(1)?;
        records.insert(vote_account, unique_delegators_str.parse()?);
    }

    Ok(records)
}

/// Rolling window (days) for the take-rate average. Mirrors apy-api's `DEFAULT_ROLLING_APY_WINDOW`.
const TAKE_RATE_WINDOW_DAYS: u64 = 30;

async fn scalar_u64(bq_client: &BqClient, query: String) -> anyhow::Result<Option<u64>> {
    let request = QueryRequest {
        query,
        use_legacy_sql: false,
        ..Default::default()
    };
    let mut iter = bq_client
        .query::<Row>(GOOGLE_BQ_PROJECT_ID, request)
        .await?;
    match iter.next().await? {
        Some(row) => Ok(row
            .column::<Option<String>>(0)?
            .map(|s| s.parse())
            .transpose()?),
        None => Ok(None),
    }
}

/// Cluster-wide split of the window's rewards across the three components, as fractions of the
/// total pot. Each counts both sides, so a validator choosing to share its block rewards moves
/// lamports between the sides without moving the weight every validator's take rate is scaled by.
#[derive(Default, Clone, Copy, Debug, PartialEq)]
pub struct RewardMixShares {
    pub inflation: f64,
    pub mev: f64,
    pub block: f64,
}

#[derive(Default, Clone, Debug)]
pub struct TakeRates {
    pub measured: HashMap<String, f64>,
    pub shares: Option<RewardMixShares>,
}

/// Per-validator take rate over the last `TAKE_RATE_WINDOW_DAYS`, collapsed from the per-epoch rows
/// `query_validator_rewards` returns, plus the cluster reward mix those same rows sum to. Windowed by
/// `epochs.epoch_end_time` (same as apy-api).
pub async fn load_take_rates() -> anyhow::Result<TakeRates> {
    with_bigquery_timeout("take rates", BIGQUERY_READ_TIMEOUT, read_take_rates()).await
}

async fn read_take_rates() -> anyhow::Result<TakeRates> {
    let (config, _) = BqClientConfig::new_with_auth().await?;
    let bq_client = BqClient::new(config).await?;

    let ds = format!("{GOOGLE_BQ_PROJECT_ID}.{GOOGLE_BQ_DATASET}");

    let min_epoch = match scalar_u64(
        &bq_client,
        format!(
            "SELECT CAST(MIN(epoch) AS STRING) FROM `{ds}.epochs` \
             WHERE epoch_end_time >= TIMESTAMP_SUB( \
                 (SELECT MAX(epoch_end_time) FROM `{ds}.epochs`), INTERVAL {TAKE_RATE_WINDOW_DAYS} DAY)"
        ),
    )
    .await?
    {
        Some(min_epoch) => min_epoch,
        None => return Ok(Default::default()),
    };

    let rows = query_validator_rewards(&bq_client, min_epoch).await?;

    // Lamports summed over every validator and epoch in the window; u128 so the cluster-wide
    // accumulation is not what overflows.
    let mut per_validator: HashMap<String, (u128, u128)> = Default::default();
    let mut cluster_inflation: u128 = 0;
    let mut cluster_mev: u128 = 0;
    let mut cluster_block: u128 = 0;

    for row in &rows {
        let (validator_rewards, total_rewards) =
            per_validator.entry(row.vote_account.clone()).or_default();
        *validator_rewards += u128::from(row.validator_rewards);
        *total_rewards += u128::from(row.total_rewards);
        cluster_inflation += u128::from(row.inflation_rewards);
        cluster_mev += u128::from(row.mev_rewards);
        cluster_block += u128::from(row.block_rewards);
    }

    // Ratio of sums, not a mean of the per-epoch rates: a big epoch has to weigh more than a small one.
    let measured = per_validator
        .into_iter()
        .filter(|(_, (_, total_rewards))| *total_rewards > 0)
        .map(|(vote_account, (validator_rewards, total_rewards))| {
            (
                vote_account,
                validator_rewards as f64 / total_rewards as f64,
            )
        })
        .collect();

    let cluster_total = cluster_inflation + cluster_mev + cluster_block;
    let shares = (cluster_total > 0).then(|| RewardMixShares {
        inflation: cluster_inflation as f64 / cluster_total as f64,
        mev: cluster_mev as f64 / cluster_total as f64,
        block: cluster_block as f64 / cluster_total as f64,
    });

    Ok(TakeRates { measured, shares })
}

/// What the validator's own fee settings imply it keeps, weighted by the cluster reward mix.
/// Renormalized over the components it actually earns: a validator not running Jito receives no MEV
/// at all, so crediting it a 0% MEV commission would dilute the rate it takes on what it does earn.
/// None when the inflation commission is unknown, or when the mix carries no inflation to weight it by.
/// Inflation is the one component no validator can opt out of.
pub fn expected_take_rate(
    shares: RewardMixShares,
    inflation_commission_pct: Option<i32>,
    mev_commission_bps: Option<i32>,
    priority_commission_bps: Option<i32>,
) -> Option<f64> {
    // An in-progress epoch has paid no inflation or MEV yet, leaving a mix of pure block rewards.
    if shares.inflation <= 0.0 {
        return None;
    }

    let mut weighted = (f64::from(inflation_commission_pct?) / 100.0) * shares.inflation;
    let mut weight = shares.inflation;

    if let Some(bps) = mev_commission_bps {
        weighted += (f64::from(bps) / 10_000.0) * shares.mev;
        weight += shares.mev;
    }
    // Block rewards are always earned, and absent a Jito PriorityFeeDistribution account none of them
    // are shared: SIMD-0096 pays every priority fee to the block producer.
    weighted += priority_commission_bps.map_or(1.0, |bps| f64::from(bps) / 10_000.0) * shares.block;
    weight += shares.block;

    Some(weighted / weight)
}

/// The higher of the last closed epoch's observed ceiling and what is advertised now: a validator moving its commission inside an epoch advertises the low end, so a rise counts at once while a cut waits for the epoch to close.
pub fn worst_known_commission(
    commission_max_observed: Option<i32>,
    commission_advertised: Option<i32>,
) -> Option<i32> {
    commission_max_observed.max(commission_advertised)
}

#[derive(serde::Deserialize)]
struct VerifiedValidatorsResponse {
    verified_validators: Vec<String>,
}

#[derive(serde::Deserialize)]
struct ProtectedValidatorsResponse {
    protected_validators: Vec<String>,
}

pub async fn load_verified_validators(base: &str) -> anyhow::Result<HashSet<String>> {
    load_validator_flag(base, "verified", |resp: VerifiedValidatorsResponse| {
        resp.verified_validators
    })
    .await
}

pub async fn load_protected_validators(base: &str) -> anyhow::Result<HashSet<String>> {
    load_validator_flag(base, "protected", |resp: ProtectedValidatorsResponse| {
        resp.protected_validators
    })
    .await
}

#[derive(serde::Deserialize)]
struct LatestValidatorApyRecord {
    apy: f64,
}

// `what` names the upstream in the status error; it is the only part of this that differs per caller.
async fn fetch_json<T: serde::de::DeserializeOwned>(url: &str, what: &str) -> anyhow::Result<T> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(HTTP_TIMEOUT_S))
        .build()?;
    let resp = client.get(url).send().await?;
    anyhow::ensure!(
        resp.status().is_success(),
        "{what} returned {}",
        resp.status()
    );
    Ok(resp.json::<T>().await?)
}

// `base` is the apy-api base URL; the rolling window is fixed by that endpoint, so it is deliberately not a parameter here.
pub async fn load_validator_net_apy(base: &str) -> anyhow::Result<HashMap<String, f64>> {
    let url = format!(
        "{}/v1/rolling-apy/validator/latest/all",
        base.trim_end_matches('/')
    );
    Ok(fetch_json::<HashMap<String, LatestValidatorApyRecord>>(
        &url,
        "latest validator net APY endpoint",
    )
    .await?
    .into_iter()
    .map(|(vote_account, record)| (vote_account, record.apy))
    .collect())
}

// The window `latest/all` applies, so history and `/providers` share one method.
const NET_APY_WINDOW_S: u64 = 14 * 24 * 3600;
// apy-api's MAX_BATCH_VALIDATORS.
const NET_APY_BATCH_SIZE: usize = 150;

#[derive(serde::Deserialize)]
struct RollingApySeries {
    times: Vec<i64>,
    values: Vec<f64>,
}

pub async fn load_validator_net_apy_history(
    base: &str,
    vote_accounts: &[String],
    from_unix: i64,
) -> anyhow::Result<HashMap<String, Vec<(i64, f64)>>> {
    let mut series: HashMap<String, Vec<(i64, f64)>> = HashMap::new();
    for chunk in vote_accounts.chunks(NET_APY_BATCH_SIZE) {
        let url = format!(
            "{}/v1/rolling-apy/validator/batch?validators={}&window={NET_APY_WINDOW_S}&from={from_unix}",
            base.trim_end_matches('/'),
            chunk.join(",")
        );
        let answer = fetch_json::<HashMap<String, RollingApySeries>>(
            &url,
            "validator net APY history endpoint",
        )
        .await?;
        series.extend(
            answer
                .into_iter()
                .filter(|(_, points)| !points.times.is_empty())
                .map(|(vote_account, points)| {
                    (
                        vote_account,
                        points.times.into_iter().zip(points.values).collect(),
                    )
                }),
        );
    }

    anyhow::ensure!(
        !series.is_empty(),
        "apy-api has no net APY history for any of {} validators",
        vote_accounts.len()
    );
    Ok(series)
}

pub async fn load_last_closed_epoch(
    psql_client: &Client,
) -> anyhow::Result<Option<(u64, Timestamp)>> {
    let row = psql_client
        .query_opt(
            "SELECT epoch, end_at FROM epochs ORDER BY epoch DESC LIMIT 1",
            &[],
        )
        .await?;
    row.map(|row| {
        Ok((
            row.get::<_, Decimal>("epoch").try_into()?,
            row.get("end_at"),
        ))
    })
    .transpose()
}

// Not read off the validators cache, so the history loads on a cold start before that step has run.
pub async fn load_net_apy_history_scope(
    psql_client: &Client,
    epochs: u64,
) -> anyhow::Result<(Vec<String>, Option<Timestamp>)> {
    let epochs = Decimal::from(epochs);
    let vote_accounts = psql_client
        .query(
            "SELECT DISTINCT vote_account FROM validators
             WHERE epoch > (SELECT MAX(epoch) FROM cluster_info) - $1::NUMERIC
             ORDER BY vote_account",
            &[&epochs],
        )
        .await?
        .iter()
        .map(|row| row.get("vote_account"))
        .collect();
    let first_start_at = psql_client
        .query_one(
            "SELECT MIN(start_at) AS start_at FROM epochs
             WHERE epoch > (SELECT MAX(epoch) FROM cluster_info) - $1::NUMERIC",
            &[&epochs],
        )
        .await?
        .get("start_at");
    Ok((vote_accounts, first_start_at))
}

// `base` is the validator-bonds API base URL; `/v1/validators/{flag}` is appended here.
async fn load_validator_flag<T, F>(
    base: &str,
    flag: &str,
    vote_accounts: F,
) -> anyhow::Result<HashSet<String>>
where
    T: serde::de::DeserializeOwned,
    F: FnOnce(T) -> Vec<String>,
{
    let url = format!("{}/v1/validators/{flag}", base.trim_end_matches('/'));
    let resp = fetch_json::<T>(&url, &format!("{flag} endpoint")).await?;
    Ok(vote_accounts(resp).into_iter().collect())
}

/// Per-record values the SQL query does not provide: the BigQuery-derived pair from the epoch cache, the apy-api net APY, and the validator-bonds flags the caller resolved.
#[derive(Default)]
pub struct ValidatorOverlays {
    pub unique_delegators: HashMap<String, u64>,
    pub take_rates: TakeRates,
    pub net_apy: HashMap<String, f64>,
    pub verified: HashSet<String>,
    pub protected: HashSet<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EpochVatMinimum {
    /// Rent plus VAT, in lamports.
    pub balance: Decimal,
    /// Null on `cluster_info` rows stored before migration 0041.
    pub vat_lamports_per_epoch: Option<Decimal>,
}

/// The newest `cluster_info` VAT minimum of each of the last `epochs` epochs.
pub async fn load_vat_minimum_balances(
    psql_client: &Client,
    epochs: u64,
) -> anyhow::Result<BTreeMap<u64, EpochVatMinimum>> {
    query_vat_minimum_balances(
        psql_client,
        "epoch > (SELECT MAX(epoch) FROM cluster_info) - $1::NUMERIC",
        Decimal::from(epochs),
    )
    .await
}

/// The newest `cluster_info` VAT minimum of `epoch`, whatever its age.
pub async fn load_epoch_vat_minimum_balance(
    psql_client: &Client,
    epoch: u64,
) -> anyhow::Result<BTreeMap<u64, EpochVatMinimum>> {
    query_vat_minimum_balances(psql_client, "epoch = $1::NUMERIC", Decimal::from(epoch)).await
}

async fn query_vat_minimum_balances(
    psql_client: &Client,
    epoch_filter: &str,
    epoch_param: Decimal,
) -> anyhow::Result<BTreeMap<u64, EpochVatMinimum>> {
    let rows = psql_client
        .query(
            &format!(
                "SELECT DISTINCT ON (epoch) epoch, vat_minimum_balance, vat_lamports_per_epoch
            FROM cluster_info
            WHERE {epoch_filter}
                AND vat_minimum_balance IS NOT NULL
            ORDER BY epoch, created_at DESC"
            ),
            &[&epoch_param],
        )
        .await?;
    rows.iter()
        .map(|row| {
            Ok((
                row.get::<_, Decimal>("epoch").try_into()?,
                EpochVatMinimum {
                    balance: row.get("vat_minimum_balance"),
                    vat_lamports_per_epoch: row.get("vat_lamports_per_epoch"),
                },
            ))
        })
        .collect()
}

// Rows of the epoch running when 0041 was applied, and older ones, may lack the key.
pub(crate) const BLS_PUBKEY_COLLECTED_SQL: &str = "COALESCE(validators.epoch > (SELECT COALESCE((SELECT MAX(epoch) FROM cluster_info WHERE created_at <= applied_at), -1) FROM migrations WHERE name = '0041-validators-vat-admission.sql'), FALSE) AS bls_pubkey_collected";

/// The agave VAT filter by `(epoch, vote_account)`; a row with no decodable balance is absent.
pub fn vat_forecasts(
    rows: &[tokio_postgres::Row],
    vat_minimum_balances: &BTreeMap<u64, EpochVatMinimum>,
) -> HashMap<(u64, String), Option<VatRejection>> {
    let mut candidates: HashMap<u64, HashMap<String, VatCandidate>> = HashMap::new();
    for row in rows {
        let Some(lamports) = row.get::<_, Option<Decimal>>("vote_account_lamports") else {
            continue;
        };
        let bls_pubkey_collected: bool = row.get("bls_pubkey_collected");
        // An unknown vote-state version leaves this NULL and decodes no key.
        if bls_pubkey_collected
            && row
                .get::<_, Option<bool>>("inflation_rewards_commission_bps_is_v4")
                .is_none()
        {
            continue;
        }
        let lamports_or_zero = |column: &str| -> u64 {
            row.get::<_, Option<Decimal>>(column)
                .map_or(0, |lamports| lamports.try_into().unwrap())
        };
        candidates
            .entry(row.get::<_, Decimal>("epoch").try_into().unwrap())
            .or_default()
            .insert(
                row.get("vote_account"),
                VatCandidate {
                    // A row stored before the key was collected skips the BLS check.
                    has_bls_pubkey: row.get::<_, Option<String>>("bls_pubkey").is_some()
                        || !bls_pubkey_collected,
                    // agave ranks by the stake effective after the boundary. Warmup limits are not applied.
                    stake: (lamports_or_zero("activated_stake")
                        + lamports_or_zero("activating_stake"))
                    .saturating_sub(lamports_or_zero("deactivating_stake")),
                    lamports: lamports.try_into().unwrap(),
                    pending_delegator_rewards: lamports_or_zero("pending_delegator_rewards"),
                },
            );
    }
    candidates
        .into_iter()
        .filter_map(|(epoch, candidates)| {
            let minimum = vat_minimum_balances.get(&epoch)?;
            Some(
                vat_admissions(&candidates, minimum.balance.try_into().unwrap())
                    .into_iter()
                    .map(move |(vote_account, verdict)| ((epoch, vote_account), verdict)),
            )
        })
        .flatten()
        .collect()
}

pub async fn load_validators(
    psql_client: &Client,
    scoring_url: String,
    display_epochs: u64,
    computing_epochs: u64,
    overlays: &ValidatorOverlays,
    vat_minimum_balances: &BTreeMap<u64, EpochVatMinimum>,
) -> anyhow::Result<HashMap<String, ValidatorRecord>> {
    let last_epoch = match get_last_epoch(psql_client).await? {
        Some(last_epoch) => last_epoch,
        _ => return Ok(Default::default()),
    };
    let ruggers = load_ruggers(psql_client).await?;
    let apy_calculators = get_apy_calculators(psql_client).await?;
    let concentrations = load_dc_concentration_stats(psql_client, 1)
        .await?
        .first()
        .cloned();

    log::info!("Querying validators...");
    let rows = psql_client
        .query(
            &format!(
                "
            WITH
                validators_aggregated AS (SELECT vote_account, MIN(epoch) first_epoch FROM validators GROUP BY vote_account),
                cluster AS (SELECT MAX(epoch) AS last_epoch FROM cluster_info),
                epochs_dates AS (SELECT vote_account, first_epoch AS starting_epoch, start_at FROM validators_aggregated AS s JOIN epochs ON s.first_epoch = epochs.epoch)
            SELECT
                validators.identity,
                validators.vote_account,
                validators.epoch,
                epochs.start_at AS epoch_start,
				epochs.end_at AS epoch_end,
                COALESCE(epochs_dates.starting_epoch, 0) AS starting_epoch,
                epochs_dates.start_at AS starting_epoch_date,
                info_name,
                info_url,
                info_keybase,
                info_icon_url,
                node_ip,
                dc_coordinates_lat,
                dc_coordinates_lon,
                dc_continent,
                dc_country_iso,
                dc_country,
                dc_city,
                dc_asn,
                dc_aso,
                CONCAT(dc_continent, '/', dc_country, '/', dc_city) dc_full_city,

                commission_max_observed,
                commission_min_observed,
                commission_advertised,
                commission_effective,
                commission_effective_source,
                commission_effective_bps,
                inflation_rewards_commission_bps,
                inflation_rewards_commission_bps_is_v4,
                inflation_rewards_collector,
                block_revenue_collector,
                block_revenue_commission_bps,
                pending_delegator_rewards,
                vote_account_lamports,
                bls_pubkey,
                vat_admitted,
                {BLS_PUBKEY_COLLECTED_SQL},
                inflation_rewards_collector_healthy,
                block_revenue_collector_healthy,
                -- Only UpdateCommissionCollector moves this, so a mismatch is a deliberate redirect
                CASE WHEN inflation_rewards_collector IS NOT NULL
                     THEN inflation_rewards_collector <> validators.vote_account END AS inflation_rewards_collector_redirected,
                -- Against the identity, its default: SIMD-0232 stopped agave re-syncing the two
                CASE WHEN block_revenue_collector IS NOT NULL
                     THEN block_revenue_collector = validators.identity END AS block_revenue_collector_is_identity,
                -- Partitioning on a null collector would pool every pre-v4 validator into one count
                CASE WHEN inflation_rewards_collector IS NOT NULL
                     THEN COUNT(*) OVER (PARTITION BY validators.epoch, inflation_rewards_collector) END AS inflation_rewards_collector_shared_count,
                CASE WHEN block_revenue_collector IS NOT NULL
                     THEN COUNT(*) OVER (PARTITION BY validators.epoch, block_revenue_collector) END AS block_revenue_collector_shared_count,
                version,
                mev.mev_commission AS mev_commission_bps,
                jpf.validator_commission AS priority_commission_bps,
                client_id,
                client_id_raw,
                feature_set,
                shred_version,
                gossip_port,
                rpc_public,
                pubsub_public,
                activated_stake,
                marinade_stake,
                foundation_stake,
                marinade_native_stake,
                institutional_stake,
                direct_stake,
                direct_activating_stake,
                direct_deactivating_stake,
                self_stake,
                activating_stake,
                deactivating_stake,
                superminority,
                stake_to_become_superminority,
                credits,
                vote_reward_lamports,
                -- agave freezes epoch_stakes(E) at the start of E-1, before paying that epoch's rewards
                NULLIF(previous.previous_activated_stake, 0) AS epoch_stake,
                leader_slots,
                blocks_produced,
                skip_rate,
                slot_times.slot_duration_median_ms,
                uptime_pct,
                uptime,
                downtime,

                validators_aggregated.first_epoch AS first_epoch
            FROM validators
                LEFT JOIN cluster ON 1 = 1
                LEFT JOIN validators_aggregated ON validators_aggregated.vote_account = validators.vote_account
                LEFT JOIN epochs_dates ON validators.vote_account = epochs_dates.vote_account
                LEFT JOIN epochs ON epochs.epoch = validators.epoch
                LEFT JOIN (
                    SELECT DISTINCT ON (vote_account, epoch) vote_account, epoch, mev_commission
                    FROM mev ORDER BY vote_account, epoch, created_at DESC
                ) mev ON mev.vote_account = validators.vote_account AND mev.epoch = validators.epoch
                LEFT JOIN (
                    SELECT DISTINCT ON (vote_account, epoch) vote_account, epoch, validator_commission
                    FROM jito_priority_fee ORDER BY vote_account, epoch, created_at DESC
                ) jpf ON jpf.vote_account = validators.vote_account AND jpf.epoch = validators.epoch
                LEFT JOIN (
                    SELECT vote_account, epoch, activated_stake AS previous_activated_stake FROM validators
                ) previous ON previous.vote_account = validators.vote_account AND previous.epoch = validators.epoch - 1
                LEFT JOIN (
                    SELECT vote_account, epoch, slot_duration_median_ms
                    FROM validators_slot_times WHERE source = $2
                ) slot_times ON slot_times.vote_account = validators.vote_account AND slot_times.epoch = validators.epoch
            WHERE validators.epoch > cluster.last_epoch - $1::NUMERIC
            ORDER BY epoch DESC"
            ),
            &[&Decimal::from(display_epochs), &SOURCE_EXTERNAL],
        )
        .await?;
    let row_epochs = rows
        .iter()
        .map(|row| -> u64 { row.get::<_, Decimal>("epoch").try_into().unwrap() });
    // The rows can hold an epoch newer than last_epoch when the collector writes in between
    let first_epoch = row_epochs.clone().min().unwrap_or(last_epoch);
    let max_epoch = row_epochs.max().unwrap_or(last_epoch);
    let vote_performance = load_vote_performance(psql_client, first_epoch, max_epoch).await?;
    let vat_minimum_balances = vat_minimum_balances.clone();

    let mut records: HashMap<_, _> = tokio::task::spawn_blocking(move || {
        log::info!("Aggregating validator records...");
        let mut records: HashMap<_, _> = Default::default();
        let mut seeding_epochs: HashMap<String, u64> = Default::default();
        let mut projected_node_metadata: HashSet<String> = Default::default();
        let vat_verdicts = vat_forecasts(&rows, &vat_minimum_balances);
        for row in rows {
            let vote_account: String = row.get("vote_account");
            let epoch: u64 = row.get::<_, Decimal>("epoch").try_into().unwrap();
            let epoch_vote_performance = vote_performance
                .get(&(epoch, vote_account.clone()))
                .copied();
            let vote_account_lamports: Option<Decimal> = row.get("vote_account_lamports");
            let bls_pubkey: Option<String> = row.get("bls_pubkey");
            let vat_verdict = vat_verdicts.get(&(epoch, vote_account.clone())).copied();
            let vat_eligible = vat_verdict.map(|verdict| verdict.is_none());
            let vat_rejection_reason = vat_verdict
                .flatten()
                .map(|reason| reason.as_str().to_string());
            let vat_runway_epochs = vat_minimum_balances.get(&epoch).and_then(|minimum| {
                let vat: u64 = minimum.vat_lamports_per_epoch?.try_into().unwrap();
                let balance: u64 = minimum.balance.try_into().unwrap();
                vat_runway_epochs(
                    vote_account_lamports?.try_into().unwrap(),
                    row.get::<_, Option<Decimal>>("pending_delegator_rewards")
                        .map_or(0, |pending| pending.try_into().unwrap()),
                    &VatMinimumBalance {
                        rent: balance.saturating_sub(vat),
                        vat,
                    },
                )
                .map(Decimal::from)
            });
            let starting_epoch_date: Option<Timestamp> =
                row.get::<_, Option<Timestamp>>("starting_epoch_date");
            let mut epoch_start_at: Option<Timestamp> =
                row.get::<_, Option<Timestamp>>("epoch_start");
            let epoch_end_at: Option<Timestamp> = row.get::<_, Option<Timestamp>>("epoch_end");
            let first_epoch: u64 = row.get::<_, Decimal>("first_epoch").try_into().unwrap();
            let starting_epoch: u64 = row.get::<_, Decimal>("starting_epoch").try_into().unwrap();

            let vote_reward_lamports: Option<u64> = row
                .get::<_, Option<Decimal>>("vote_reward_lamports")
                .map(|lamports| lamports.try_into().unwrap());
            let tower_credits: Option<u64> = row
                .get::<_, Option<Decimal>>("credits")
                .map(|credits| credits.try_into().unwrap());
            let commission_effective: u8 = row
                .get::<_, Option<i32>>("commission_effective")
                .map(|n| n.try_into().unwrap())
                .unwrap_or(100);
            let epoch_stake: Option<Decimal> = row.get("epoch_stake");
            let yields = apy_calculators.get(&epoch).and_then(|c| {
                // In the migration epoch this leaves out the reward of the tower credits
                match (vote_reward_lamports, tower_credits) {
                    (Some(lamports), _) => epoch_stake.map(|epoch_stake| {
                        c.yields_from_vote_reward(
                            lamports,
                            epoch_stake.try_into().unwrap(),
                            commission_effective,
                        )
                    }),
                    (None, Some(credits)) => c
                        .total_weighted_credits
                        .map(|_| c.estimate_yields(credits, commission_effective)),
                    (None, None) => None,
                }
            });
            let (apr, apy) = yields.unzip();

            let dc_full_city = row
                .get::<_, Option<String>>("dc_full_city")
                .unwrap_or("Unknown".into());
            let dc_asn = row
                .get::<_, Option<i32>>("dc_asn")
                .map(|dc_asn| dc_asn.to_string())
                .unwrap_or("Unknown".into());
            let dc_aso = row
                .get::<_, Option<String>>("dc_aso")
                .unwrap_or("Unknown".into());
            let dc_country = row
                .get::<_, Option<String>>("dc_country")
                .unwrap_or("Unknown".into());

            let dcc_full_city = concentrations
                .as_ref()
                .and_then(|c| c.dc_concentration_by_city.get(&dc_full_city).cloned());
            let dcc_asn = concentrations
                .as_ref()
                .and_then(|c| c.dc_concentration_by_asn.get(&dc_asn).cloned());
            let dcc_aso = concentrations
                .as_ref()
                .and_then(|c| c.dc_concentration_by_aso.get(&dc_aso).cloned());
            let dcc_country = concentrations
                .as_ref()
                .and_then(|c| c.dc_concentration_by_country.get(&dc_country).cloned());

            let version: Option<String> = row.get("version");
            let stored_client_id = row.get::<_, Option<i32>>("client_id").map(|n| n as u16);
            let client_id_raw: Option<String> = row.get("client_id_raw");
            let client_id = effective_client_id(stored_client_id, client_id_raw.as_deref());
            let feature_set = row.get::<_, Option<i64>>("feature_set").map(|n| n as u32);
            let shred_version = row.get::<_, Option<i32>>("shred_version").map(|n| n as u16);
            let rpc_public: Option<bool> = row.get("rpc_public");
            let pubsub_public: Option<bool> = row.get("pubsub_public");
            let gossip_port = row.get::<_, Option<i32>>("gossip_port").map(|n| n as u16);

            let record = records
                .entry(vote_account.clone())
                .or_insert_with(|| ValidatorRecord {
                    identity: row.get("identity"),
                    start_epoch: starting_epoch,
                    start_date: starting_epoch_date,
                    vote_account: vote_account.clone(),
                    info_name: row.get("info_name"),
                    info_url: row.get("info_url"),
                    info_keybase: row.get("info_keybase"),
                    info_icon_url: row.get("info_icon_url"),
                    node_ip: row.get("node_ip"),
                    dc_coordinates_lat: row.get("dc_coordinates_lat"),
                    dc_coordinates_lon: row.get("dc_coordinates_lon"),
                    dc_continent: row.get("dc_continent"),
                    dc_country_iso: row.get("dc_country_iso"),
                    dc_country: row.get("dc_country"),
                    dc_city: row.get("dc_city"),
                    dc_full_city: row.get("dc_full_city"),
                    dc_asn: row.get("dc_asn"),
                    dc_aso: row.get("dc_aso"),
                    dcc_full_city,
                    dcc_asn,
                    dcc_aso,
                    dcc_country,
                    commission_max_observed: row.get::<_, Option<i32>>("commission_max_observed"),
                    commission_min_observed: row.get::<_, Option<i32>>("commission_min_observed"),
                    commission_advertised: row.get::<_, Option<i32>>("commission_advertised"),
                    commission_effective: row.get::<_, Option<i32>>("commission_effective"),
                    commission_effective_source: row
                        .get::<_, Option<String>>("commission_effective_source"),
                    commission_effective_bps: row.get::<_, Option<i32>>("commission_effective_bps"),
                    inflation_rewards_commission_bps: row
                        .get::<_, Option<i32>>("inflation_rewards_commission_bps"),
                    inflation_rewards_commission_bps_is_v4: row
                        .get::<_, Option<bool>>("inflation_rewards_commission_bps_is_v4"),
                    inflation_rewards_collector: row
                        .get::<_, Option<String>>("inflation_rewards_collector"),
                    inflation_rewards_collector_redirected: row
                        .get::<_, Option<bool>>("inflation_rewards_collector_redirected"),
                    inflation_rewards_collector_shared_count: row
                        .get::<_, Option<i64>>("inflation_rewards_collector_shared_count"),
                    inflation_rewards_collector_healthy: row
                        .get::<_, Option<bool>>("inflation_rewards_collector_healthy"),
                    block_revenue_collector: row
                        .get::<_, Option<String>>("block_revenue_collector"),
                    block_revenue_collector_is_identity: row
                        .get::<_, Option<bool>>("block_revenue_collector_is_identity"),
                    block_revenue_collector_shared_count: row
                        .get::<_, Option<i64>>("block_revenue_collector_shared_count"),
                    block_revenue_collector_healthy: row
                        .get::<_, Option<bool>>("block_revenue_collector_healthy"),
                    block_revenue_commission_bps: row
                        .get::<_, Option<i32>>("block_revenue_commission_bps"),
                    pending_delegator_rewards: row
                        .get::<_, Option<Decimal>>("pending_delegator_rewards"),
                    vote_account_lamports,
                    vat_eligible,
                    bls_pubkey: bls_pubkey.clone(),
                    vat_rejection_reason: vat_rejection_reason.clone(),
                    vat_runway_epochs,
                    commission_aggregated: None,
                    version: version.clone(),
                    client_id,
                    client_name: client_name(client_id),
                    client_label: client_label(client_id, version.as_deref()),
                    client_vendor: client_vendor(client_id),
                    client_lineage: client_lineage(client_id, version.as_deref()),
                    client_id_raw: client_id_raw.clone(),
                    feature_set,
                    shred_version,
                    gossip_port,
                    rpc_public,
                    pubsub_public,
                    activated_stake: row.get::<_, Decimal>("activated_stake"),
                    marinade_stake: row.get::<_, Decimal>("marinade_stake"),
                    foundation_stake: row.get::<_, Decimal>("foundation_stake"),
                    self_stake: row.get::<_, Decimal>("self_stake"),
                    marinade_native_stake: row.get::<_, Decimal>("marinade_native_stake"),
                    institutional_stake: row.get::<_, Decimal>("institutional_stake"),
                    activating_stake: row.get::<_, Option<Decimal>>("activating_stake"),
                    deactivating_stake: row.get::<_, Option<Decimal>>("deactivating_stake"),
                    direct_stake: row.get::<_, Option<Decimal>>("direct_stake"),
                    direct_activating_stake: row
                        .get::<_, Option<Decimal>>("direct_activating_stake"),
                    direct_deactivating_stake: row
                        .get::<_, Option<Decimal>>("direct_deactivating_stake"),
                    superminority: row.get("superminority"),
                    credits: tower_credits,
                    vote_reward_lamports,
                    vote_performance: epoch_vote_performance,
                    score: None,

                    epoch_stats: Vec::with_capacity(display_epochs as usize),

                    warnings: Default::default(),

                    epochs_count: epoch - first_epoch + 1,

                    avg_uptime_pct: None,
                    avg_apy: None,
                    unique_delegators: None,
                    avg_take_rate: None,
                    expected_take_rate: None,
                    net_apy: None,
                    incidents: Vec::new(),
                    operator: None,
                    stake_delta_7d: None,
                    stake_delta_30d: None,
                    verified: false,
                    protected: false,
                    has_last_epoch_stats: false,
                    rugged_commission: false,
                    rugged_commission_info: Vec::new(),
                    rugged_commission_occurrences: 0,
                });

            // Rows are newest-first, so project all node metadata from the first usable row.
            let has_node_metadata = rpc_public.is_some()
                || pubsub_public.is_some()
                || gossip_port.is_some()
                || version.is_some()
                || stored_client_id.is_some()
                || client_id_raw.is_some()
                || feature_set.is_some()
                || shred_version.is_some();
            if has_node_metadata
                && row.get::<_, &str>("identity") == record.identity
                && !projected_node_metadata.contains(&vote_account)
            {
                record.version = version.clone();
                record.client_id = client_id;
                record.client_name = client_name(client_id);
                record.client_label = client_label(client_id, version.as_deref());
                record.client_vendor = client_vendor(client_id);
                record.client_lineage = client_lineage(client_id, version.as_deref());
                record.client_id_raw = client_id_raw.clone();
                record.feature_set = feature_set;
                record.shred_version = shred_version;
                record.gossip_port = gossip_port;
                record.rpc_public = rpc_public;
                record.pubsub_public = pubsub_public;
                projected_node_metadata.insert(vote_account.clone());
            }

            let seeding_epoch = *seeding_epochs.entry(vote_account.clone()).or_insert(epoch);
            // Gating all three on max_observed keeps them from one row; stopping one epoch below the record's own is what makes that row the newest closed epoch rather than whichever older row still happens to have the column. commission_advertised deliberately stays on the open epoch that seeded the record.
            if record.commission_max_observed.is_none() && epoch + 1 >= seeding_epoch {
                record.commission_max_observed =
                    row.get::<_, Option<i32>>("commission_max_observed");
                record.commission_min_observed =
                    row.get::<_, Option<i32>>("commission_min_observed");
                record.commission_effective = row.get::<_, Option<i32>>("commission_effective");
                record.commission_effective_source =
                    row.get::<_, Option<String>>("commission_effective_source");
                record.commission_effective_bps =
                    row.get::<_, Option<i32>>("commission_effective_bps");
            }

            let rug_info = ruggers.get(&vote_account);
            if let Some(rugger_info) = rug_info {
                record.rugged_commission = true;
                record.rugged_commission_occurrences = rugger_info.occurrences;
                record.rugged_commission_info = rugger_info
                    .epochs
                    .iter()
                    .enumerate()
                    .map(|(index, &epoch)| RugInfo {
                        epoch,
                        after: rugger_info.observed_commissions[index],
                        before: rugger_info.min_commissions[index],
                    })
                    .collect()
            }
            if last_epoch == epoch {
                record.has_last_epoch_stats = true;
            }
            if epoch_start_at.is_none() {
                epoch_start_at = Some(Timestamp::now());
            }
            record.epoch_stats.push(ValidatorEpochStats {
                epoch,
                epoch_start_at,
                epoch_end_at,
                commission_max_observed: row
                    .get::<_, Option<i32>>("commission_max_observed")
                    .map(|n| n.try_into().unwrap()),
                commission_min_observed: row
                    .get::<_, Option<i32>>("commission_min_observed")
                    .map(|n| n.try_into().unwrap()),
                commission_advertised: row
                    .get::<_, Option<i32>>("commission_advertised")
                    .map(|n| n.try_into().unwrap()),
                commission_effective: row
                    .get::<_, Option<i32>>("commission_effective")
                    .map(|n| n.try_into().unwrap()),
                commission_effective_source: row
                    .get::<_, Option<String>>("commission_effective_source"),
                inflation_rewards_commission_bps: row
                    .get::<_, Option<i32>>("inflation_rewards_commission_bps"),
                inflation_rewards_commission_bps_is_v4: row
                    .get::<_, Option<bool>>("inflation_rewards_commission_bps_is_v4"),
                inflation_rewards_collector: row
                    .get::<_, Option<String>>("inflation_rewards_collector"),
                inflation_rewards_collector_redirected: row
                    .get::<_, Option<bool>>("inflation_rewards_collector_redirected"),
                inflation_rewards_collector_shared_count: row
                    .get::<_, Option<i64>>("inflation_rewards_collector_shared_count"),
                inflation_rewards_collector_healthy: row
                    .get::<_, Option<bool>>("inflation_rewards_collector_healthy"),
                block_revenue_collector: row.get::<_, Option<String>>("block_revenue_collector"),
                block_revenue_collector_is_identity: row
                    .get::<_, Option<bool>>("block_revenue_collector_is_identity"),
                block_revenue_collector_shared_count: row
                    .get::<_, Option<i64>>("block_revenue_collector_shared_count"),
                block_revenue_collector_healthy: row
                    .get::<_, Option<bool>>("block_revenue_collector_healthy"),
                block_revenue_commission_bps: row
                    .get::<_, Option<i32>>("block_revenue_commission_bps"),
                pending_delegator_rewards: row
                    .get::<_, Option<Decimal>>("pending_delegator_rewards"),
                vote_account_lamports,
                vat_eligible,
                vat_admitted: row.get::<_, Option<bool>>("vat_admitted"),
                bls_pubkey,
                vat_rejection_reason,
                vat_runway_epochs,
                mev_commission_bps: row.get::<_, Option<i32>>("mev_commission_bps"),
                priority_commission_bps: row.get::<_, Option<i32>>("priority_commission_bps"),
                dc_asn: row.get::<_, Option<i32>>("dc_asn"),
                dc_aso: row.get::<_, Option<String>>("dc_aso"),
                dc_city: row.get::<_, Option<String>>("dc_city"),
                dc_country: row.get::<_, Option<String>>("dc_country"),
                client_id,
                client_name: client_name(client_id),
                client_label: client_label(client_id, version.as_deref()),
                client_vendor: client_vendor(client_id),
                client_lineage: client_lineage(client_id, version.as_deref()),
                version,
                client_id_raw,
                feature_set,
                shred_version,
                gossip_port,
                rpc_public,
                pubsub_public,
                activated_stake: row.get::<_, Decimal>("activated_stake"),
                marinade_stake: row.get::<_, Decimal>("marinade_stake"),
                foundation_stake: row.get::<_, Decimal>("foundation_stake"),
                self_stake: row.get::<_, Decimal>("self_stake"),
                marinade_native_stake: row.get::<_, Decimal>("marinade_native_stake"),
                institutional_stake: row.get::<_, Decimal>("institutional_stake"),
                direct_stake: row.get::<_, Option<Decimal>>("direct_stake"),
                direct_activating_stake: row.get::<_, Option<Decimal>>("direct_activating_stake"),
                direct_deactivating_stake: row
                    .get::<_, Option<Decimal>>("direct_deactivating_stake"),
                superminority: row.get("superminority"),
                stake_to_become_superminority: row
                    .get::<_, Decimal>("stake_to_become_superminority"),
                credits: tower_credits,
                vote_reward_lamports,
                epoch_stake: row.get("epoch_stake"),
                leader_slots: row.get::<_, Decimal>("leader_slots").try_into().unwrap(),
                blocks_produced: row.get::<_, Decimal>("blocks_produced").try_into().unwrap(),
                skip_rate: row.get("skip_rate"),
                slot_duration_median_ms: row.get("slot_duration_median_ms"),
                uptime_pct: row.get("uptime_pct"),
                uptime: row
                    .get::<_, Option<Decimal>>("uptime")
                    .map(|n| n.try_into().unwrap()),
                downtime: row
                    .get::<_, Option<Decimal>>("downtime")
                    .map(|n| n.try_into().unwrap()),
                apr,
                apy,
                score: None,
                rank_apy: None,
                rank_score: None,
                rank_activated_stake: None,
            });
        }

        records
    })
    .await?;

    let last_epoch = get_last_epoch(psql_client).await?.unwrap_or(0);
    let mut first_epoch = last_epoch - display_epochs.min(last_epoch) + 1;
    let mut epochs_range = first_epoch..=last_epoch;

    log::info!("Updating with scores...");
    update_validators_with_scores(scoring_url, &mut records, epochs_range.clone()).await?;

    first_epoch = last_epoch - computing_epochs.min(last_epoch) + 1;
    epochs_range = first_epoch..=last_epoch;

    log::info!("Updating averages...");
    update_validators_with_avgs(&mut records, epochs_range.clone());
    log::info!("Updating ranks...");
    update_validators_ranks(
        &mut records,
        |a: &ValidatorEpochStats| Some(a.activated_stake),
        |a: &mut ValidatorEpochStats, rank: usize| a.rank_activated_stake = Some(rank),
    );
    update_validators_ranks(
        &mut records,
        |a: &ValidatorEpochStats| a.score.and_then(Decimal::from_f64_retain),
        |a: &mut ValidatorEpochStats, rank: usize| a.rank_score = Some(rank),
    );
    update_validators_ranks(
        &mut records,
        |a: &ValidatorEpochStats| {
            a.apy
                .filter(|apy| *apy >= 0.0)
                .and_then(Decimal::from_f64_retain)
        },
        |a: &mut ValidatorEpochStats, rank: usize| a.rank_apy = Some(rank),
    );
    update_with_warnings(&mut records, epochs_range.clone()).await?;

    log::info!("Updating unique delegators...");
    for (vote_account, record) in records.iter_mut() {
        record.unique_delegators = overlays.unique_delegators.get(vote_account).copied();
    }

    log::info!("Updating operators...");
    crate::operators::stamp_operators(records.values_mut());

    log::info!("Updating stake deltas...");
    crate::stake_deltas::stamp_stake_deltas(records.values_mut());

    log::info!("Updating validator-bonds flags...");
    for (vote_account, record) in records.iter_mut() {
        record.verified = overlays.verified.contains(vote_account);
        record.protected = overlays.protected.contains(vote_account);
    }

    log::info!("Updating take rates...");
    let mut mev_commissions: HashMap<String, i32> = Default::default();
    let mut priority_commissions: HashMap<String, i32> = Default::default();
    // get_last_jito_info keys on (vote_account, epoch): the two distribution accounts resolve their last epoch separately, splitting one validator across two records.
    for jito in get_last_jito_info(psql_client, DEFAULT_JITO_COMMISSION_EPOCHS).await? {
        if let Some(bps) = jito.mev_commission_bps {
            mev_commissions.insert(jito.vote_account.clone(), bps);
        }
        if let Some(bps) = jito.priority_commission_bps {
            priority_commissions.insert(jito.vote_account, bps);
        }
    }
    for (vote_account, record) in records.iter_mut() {
        record.avg_take_rate = overlays.take_rates.measured.get(vote_account).copied();
        record.expected_take_rate = overlays.take_rates.shares.and_then(|shares| {
            expected_take_rate(
                shares,
                worst_known_commission(
                    record.commission_max_observed,
                    record.commission_advertised,
                ),
                mev_commissions.get(vote_account).copied(),
                priority_commissions.get(vote_account).copied(),
            )
        });
    }

    log::info!("Updating net APY...");
    for (vote_account, record) in records.iter_mut() {
        record.net_apy = overlays.net_apy.get(vote_account).copied();
    }

    log::info!("Records prepared...");
    Ok(records)
}

pub async fn update_validators_with_scores(
    scoring_url: String,
    validators: &mut HashMap<String, ValidatorRecord>,
    epochs_range: RangeInclusive<u64>,
) -> anyhow::Result<()> {
    log::info!("Updating validator score with epochs range: {epochs_range:?}");
    let scores_per_epoch = load_scores_in_epochs(&scoring_url, epochs_range).await?;

    let latest_epoch_with_score = match scores_per_epoch.keys().max() {
        Some(epoch) => epoch,
        _ => return Ok(()),
    };

    let latest_scores = scores_per_epoch.get(latest_epoch_with_score).unwrap();

    for validator in validators.values_mut() {
        for epoch_record in validator.epoch_stats.iter_mut() {
            if let Some(scores) = scores_per_epoch.get(&epoch_record.epoch) {
                epoch_record.score = scores.get(&validator.vote_account).cloned();
            }
        }

        validator.score = latest_scores.get(&validator.vote_account).cloned();
    }

    Ok(())
}

pub async fn load_scores_in_epochs(
    scoring_url: &String,
    epochs: RangeInclusive<u64>,
) -> anyhow::Result<HashMap<u64, HashMap<String, f64>>> {
    log::info!("Loading scores for epochs: {epochs:?}");

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(u64, HashMap<String, f64>)>();

    let handle = tokio::spawn(async move {
        let mut result: HashMap<u64, HashMap<String, f64>> = Default::default();
        while let Some((epoch, epoch_scores)) = rx.recv().await {
            result.insert(epoch, epoch_scores);
        }
        result
    });

    let permits = Arc::new(Semaphore::new(SCORING_SCRAPER_WORKERS));
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(HTTP_TIMEOUT_S))
        .build()?;
    for epoch in epochs {
        let url = format!("{scoring_url}/api/v1/scores/breakdowns?epoch={epoch}");
        let tx = tx.clone();
        let client = client.clone();
        let permit = permits.clone().acquire_owned().await?;
        tokio::spawn(async move {
            log::info!("Fetching scores from {url}...");
            match client.get(&url).send().await {
                Ok(resp) if resp.status().is_success() => {
                    if let Ok(scores) = resp.json::<Vec<ValidatorScoreV2Record>>().await {
                        let mut epoch_scores: HashMap<String, f64> = Default::default();
                        for score in scores {
                            epoch_scores.insert(score.vote_account.clone(), score.score);
                        }
                        tx.send((epoch, epoch_scores)).unwrap();
                    }
                }
                Ok(resp) => {
                    log::error!(
                        "Failed to load scores for epoch {}: {}",
                        epoch,
                        resp.status()
                    );
                }
                Err(e) => {
                    log::error!("Error fetching scores for epoch {epoch}: {e}");
                }
            }
            drop(permit);
        });
    }

    drop(tx);

    let (result,) = join!(handle);
    Ok(result?)
}

pub async fn load_last_scoring_run(
    psql_client: &Client,
) -> anyhow::Result<Option<ScoringRunRecord>> {
    log::info!("Querying scoring run...");
    let result = psql_client
        .query_opt(
            "
            SELECT
                scoring_run_id::numeric,
                created_at,
                epoch,
                components,
                component_weights,
                ui_id
            FROM scoring_runs
            WHERE scoring_run_id IN (SELECT MAX(scoring_run_id) FROM scoring_runs)",
            &[],
        )
        .await?;

    let scoring_run = match result {
        Some(scoring_run) => scoring_run,
        _ => {
            log::warn!("No scoring run was found!");
            return Ok(None);
        }
    };

    Ok(Some(ScoringRunRecord {
        scoring_run_id: scoring_run.get("scoring_run_id"),
        created_at: scoring_run.get("created_at"),
        epoch: scoring_run.get("epoch"),
        components: scoring_run.get("components"),
        component_weights: scoring_run.get("component_weights"),
        ui_id: scoring_run.get("ui_id"),
    }))
}

pub async fn load_scores(
    psql_client: &Client,
    scoring_run_id: Decimal,
) -> anyhow::Result<HashMap<String, ValidatorScoreRecord>> {
    log::info!("Querying scores...");
    let rows = psql_client
        .query(
            "
            SELECT vote_account,
                score,
                rank,
                vemnde_votes,
                msol_votes,
                ui_hints,
                component_scores,
                component_ranks,
                component_values,
                eligible_stake_algo,
                eligible_stake_vemnde,
                eligible_stake_msol,
                target_stake_algo,
                target_stake_vemnde,
                target_stake_msol,
                scores.scoring_run_id,
                scoring_runs.created_at AS created_at
            FROM scores
            LEFT JOIN scoring_runs ON scoring_runs.scoring_run_id = scores.scoring_run_id
            WHERE scores.scoring_run_id::numeric = $1 ORDER BY rank",
            &[&scoring_run_id],
        )
        .await?;

    let records: HashMap<_, _> = {
        log::info!("Aggregating scores records...");
        let mut records: HashMap<_, _> = Default::default();
        for row in rows {
            let vote_account: String = row.get("vote_account");

            records
                .entry(vote_account.clone())
                .or_insert_with(|| ValidatorScoreRecord {
                    vote_account: vote_account.clone(),
                    score: row.get("score"),
                    rank: row.get("rank"),
                    vemnde_votes: row.get::<_, Decimal>("vemnde_votes").try_into().unwrap(),
                    msol_votes: row.get::<_, Decimal>("msol_votes").try_into().unwrap(),
                    ui_hints: row.get("ui_hints"),
                    component_scores: row.get("component_scores"),
                    component_ranks: row.get("component_ranks"),
                    component_values: row.get("component_values"),
                    eligible_stake_algo: row.get("eligible_stake_algo"),
                    eligible_stake_vemnde: row.get("eligible_stake_vemnde"),
                    eligible_stake_msol: row.get("eligible_stake_msol"),
                    target_stake_algo: row
                        .get::<_, Decimal>("target_stake_algo")
                        .try_into()
                        .unwrap(),
                    target_stake_vemnde: row
                        .get::<_, Decimal>("target_stake_vemnde")
                        .try_into()
                        .unwrap(),
                    target_stake_msol: row
                        .get::<_, Decimal>("target_stake_msol")
                        .try_into()
                        .unwrap(),
                    scoring_run_id: row.get("scoring_run_id"),
                    created_at: row.get::<_, Timestamp>("created_at"),
                });
        }

        records
    };
    log::info!("Records prepared...");
    Ok(records)
}

/// Whether the table holds any row at all, regardless of epoch — `load_validators` filters by the latest `cluster_info` epoch and cannot answer this.
pub async fn has_validators(psql_client: &Client) -> anyhow::Result<bool> {
    let row = psql_client
        .query_one("SELECT EXISTS(SELECT 1 FROM validators) AS has_rows", &[])
        .await?;

    Ok(row.get("has_rows"))
}

/// Mismatched vote accounts of the newest cross-checked epoch; 0 before any check.
pub async fn load_vat_verdict_mismatch(psql_client: &Client) -> anyhow::Result<i64> {
    let row = psql_client
        .query_opt(
            "SELECT mismatched FROM vat_verdict_checks ORDER BY epoch DESC LIMIT 1",
            &[],
        )
        .await?;

    Ok(row.map_or(0, |row| i64::from(row.get::<_, i32>("mismatched"))))
}

pub async fn get_last_epoch(psql_client: &Client) -> anyhow::Result<Option<u64>> {
    let row = psql_client
        .query_opt(
            "SELECT COALESCE(MAX(epoch), 0) AS last_epoch FROM validators",
            &[],
        )
        .await?;

    Ok(row.map(|row| {
        row.get::<_, Decimal>("last_epoch")
            .try_into()
            .unwrap_or_default()
    }))
}

pub async fn load_dc_concentration_stats(
    psql_client: &Client,
    epochs: u64,
) -> anyhow::Result<Vec<DCConcentrationStats>> {
    let last_epoch = match get_last_epoch(psql_client).await? {
        Some(last_epoch) => last_epoch,
        _ => return Ok(Default::default()),
    };
    let first_epoch = last_epoch - epochs.min(last_epoch) + 1;

    let mut stats: Vec<_> = Default::default();

    let map_stake_to_concentration =
        |stake: &HashMap<String, u64>, total_stake: u64| -> HashMap<_, _> {
            stake
                .iter()
                .map(|(key, stake)| (key.clone(), *stake as f64 / total_stake as f64))
                .collect()
        };

    for epoch in (first_epoch..=last_epoch).rev() {
        let mut dc_stake_by_aso: HashMap<_, _> = Default::default();
        let mut dc_stake_by_asn: HashMap<_, _> = Default::default();
        let mut dc_stake_by_city: HashMap<_, _> = Default::default();
        let mut dc_stake_by_country: HashMap<_, _> = Default::default();
        let mut total_active_stake = 0;

        let rows = psql_client
            .query(
                "SELECT
                    activated_stake,
                    dc_aso,
                    dc_asn,
                    dc_country,
                    CONCAT(dc_continent, '/', dc_country, '/', dc_city) dc_full_city
                FROM validators WHERE epoch = $1",
                &[&Decimal::from(epoch)],
            )
            .await?;

        for row in rows.iter() {
            let activated_stake: u64 = row.get::<_, Decimal>("activated_stake").try_into()?;
            let dc_aso = row
                .get::<_, Option<String>>("dc_aso")
                .unwrap_or("Unknown".to_string());
            let dc_asn: String = row
                .get::<_, Option<i32>>("dc_asn")
                .map_or("Unknown".to_string(), |dc_asn| dc_asn.to_string());
            let dc_city: String = row
                .get::<_, Option<String>>("dc_full_city")
                .unwrap_or("Unknown".to_string());
            let dc_country: String = row
                .get::<_, Option<String>>("dc_country")
                .unwrap_or("Unknown".to_string());

            total_active_stake += activated_stake;
            *(dc_stake_by_aso.entry(dc_aso).or_insert(Default::default())) += activated_stake;
            *(dc_stake_by_asn.entry(dc_asn).or_insert(Default::default())) += activated_stake;
            *(dc_stake_by_city
                .entry(dc_city)
                .or_insert(Default::default())) += activated_stake;
            *(dc_stake_by_country
                .entry(dc_country)
                .or_insert(Default::default())) += activated_stake;
        }

        stats.push(DCConcentrationStats {
            epoch,
            total_activated_stake: total_active_stake,
            dc_concentration_by_aso: map_stake_to_concentration(
                &dc_stake_by_aso,
                total_active_stake,
            ),
            dc_concentration_by_asn: map_stake_to_concentration(
                &dc_stake_by_asn,
                total_active_stake,
            ),
            dc_stake_by_asn,
            dc_stake_by_aso,
            dc_concentration_by_city: map_stake_to_concentration(
                &dc_stake_by_city,
                total_active_stake,
            ),
            dc_stake_by_city,
            dc_concentration_by_country: map_stake_to_concentration(
                &dc_stake_by_country,
                total_active_stake,
            ),
            dc_stake_by_country,
        })
    }

    Ok(stats)
}

pub async fn load_block_production_stats(
    psql_client: &Client,
    epochs: u64,
) -> anyhow::Result<Vec<BlockProductionStats>> {
    let last_epoch = match get_last_epoch(psql_client).await? {
        Some(last_epoch) => last_epoch,
        _ => return Ok(Default::default()),
    };
    let first_epoch = last_epoch - epochs.min(last_epoch) + 1;

    let mut stats: Vec<_> = Default::default();

    let rows = psql_client
            .query(
                "SELECT
	                epoch,
                    COALESCE(SUM(blocks_produced), 0) blocks_produced,
                    COALESCE(SUM(leader_slots), 0) leader_slots,
                    COALESCE(1 - COALESCE(SUM(blocks_produced), 0) / NULLIF(SUM(leader_slots), 0), 1)::DOUBLE PRECISION avg_skip_rate
                FROM validators
                WHERE epoch >= $1
                GROUP BY epoch ORDER BY epoch DESC",
                &[&Decimal::from(first_epoch)],
            )
            .await?;

    for row in rows {
        stats.push(BlockProductionStats {
            epoch: row.get::<_, Decimal>("epoch").try_into()?,
            blocks_produced: row.get::<_, Decimal>("blocks_produced").try_into()?,
            leader_slots: row.get::<_, Decimal>("leader_slots").try_into()?,
            avg_skip_rate: row.get("avg_skip_rate"),
        })
    }

    Ok(stats)
}

// Mirrors the ds-sam slow-slot blacklist median; change both together.
pub fn stake_weighted_median(values: &[(f64, u64)]) -> Option<f64> {
    let mut staked: Vec<_> = values.iter().filter(|(_, stake)| *stake > 0).collect();
    staked.sort_by(|(a, _), (b, _)| a.total_cmp(b));
    let total: u128 = staked.iter().map(|(_, stake)| u128::from(*stake)).sum();
    if total == 0 {
        return None;
    }
    let mut cumulative: u128 = 0;
    for (value, stake) in staked {
        cumulative += u128::from(*stake);
        if 2 * cumulative >= total {
            return Some(*value);
        }
    }
    None
}

pub async fn load_slot_time_stats(
    psql_client: &Client,
    epochs: u64,
) -> anyhow::Result<Vec<SlotTimeStats>> {
    let last_epoch = match get_last_epoch(psql_client).await? {
        Some(last_epoch) => last_epoch,
        _ => return Ok(Default::default()),
    };
    let first_epoch = last_epoch - epochs.min(last_epoch) + 1;

    let rows = psql_client
        .query(
            "SELECT slot_times.epoch, slot_times.slot_duration_median_ms, validators.activated_stake
            FROM validators_slot_times slot_times
            JOIN validators ON validators.epoch = slot_times.epoch
                AND validators.vote_account = slot_times.vote_account
            WHERE slot_times.source = $1 AND slot_times.epoch BETWEEN $2 AND $3",
            &[
                &SOURCE_EXTERNAL,
                &Decimal::from(first_epoch),
                &Decimal::from(last_epoch),
            ],
        )
        .await?;

    let mut by_epoch: BTreeMap<u64, Vec<(f64, u64)>> = Default::default();
    for row in rows {
        by_epoch
            .entry(row.get::<_, Decimal>("epoch").try_into()?)
            .or_default()
            .push((
                row.get("slot_duration_median_ms"),
                row.get::<_, Decimal>("activated_stake").try_into()?,
            ));
    }

    Ok(by_epoch
        .into_iter()
        .rev()
        .filter_map(|(epoch, values)| {
            stake_weighted_median(&values).map(|slot_duration_median_ms| SlotTimeStats {
                epoch,
                slot_duration_median_ms,
            })
        })
        .collect())
}

struct StakeDistribution {
    epoch: u64,
    total_stake: u64,
    stake_by: HashMap<String, u64>,
    share_by: HashMap<String, f64>,
    count_by: HashMap<String, u64>,
}

// column_expr is interpolated into SQL; call only with compile-time literals
async fn load_stake_distribution(
    psql_client: &Client,
    epochs: u64,
    column_expr: &str,
) -> anyhow::Result<Vec<StakeDistribution>> {
    let last_epoch = match get_last_epoch(psql_client).await? {
        Some(last_epoch) => last_epoch,
        _ => return Ok(Default::default()),
    };
    let first_epoch = last_epoch - epochs.min(last_epoch) + 1;

    let rows = psql_client
        .query(
            &format!(
                "SELECT
                    epoch,
                    {column_expr} AS grouping_key,
                    SUM(activated_stake) AS stake,
                    COUNT(*) AS validator_count
                FROM validators WHERE epoch BETWEEN $1 AND $2
                GROUP BY epoch, grouping_key"
            ),
            &[&Decimal::from(first_epoch), &Decimal::from(last_epoch)],
        )
        .await?;

    let mut rows_by_epoch: HashMap<u64, Vec<tokio_postgres::Row>> = Default::default();
    for row in rows {
        rows_by_epoch
            .entry(row.get::<_, Decimal>("epoch").try_into()?)
            .or_default()
            .push(row);
    }

    let mut distributions: Vec<StakeDistribution> = Default::default();

    // Callers pair these per-epoch series with load_dc_concentration_stats, so an epoch with no
    // validator rows must still yield an entry instead of being dropped by the SQL grouping.
    for epoch in (first_epoch..=last_epoch).rev() {
        let mut stake_by: HashMap<String, u64> = Default::default();
        let mut count_by: HashMap<String, u64> = Default::default();
        let mut total_stake: u64 = 0;
        for row in rows_by_epoch.remove(&epoch).unwrap_or_default().iter() {
            let grouping_key: String = row.get("grouping_key");
            let stake: u64 = row.get::<_, Decimal>("stake").try_into()?;
            total_stake += stake;
            stake_by.insert(grouping_key.clone(), stake);
            count_by.insert(
                grouping_key,
                row.get::<_, i64>("validator_count").try_into()?,
            );
        }

        let share_by: HashMap<String, f64> = stake_by
            .iter()
            .map(|(k, v)| {
                (
                    k.clone(),
                    if total_stake > 0 {
                        *v as f64 / total_stake as f64
                    } else {
                        0.0
                    },
                )
            })
            .collect();

        distributions.push(StakeDistribution {
            epoch,
            total_stake,
            stake_by,
            share_by,
            count_by,
        });
    }
    Ok(distributions)
}

// Empty rather than a word, so the sentinel cannot collide with a client name in the registry.
const CLIENT_ID_GROUPING: &str =
    "COALESCE(client_id::TEXT, client_id_raw, '') || '|' || COALESCE(version, '')";
const UNKNOWN_CLIENT_GROUP: &str = "unknown";

// The version rides in the key because id 12's lineage depends on it; a version never holds `|`.
fn grouped_by(key: &str, map: fn(Option<u16>, Option<&str>) -> Option<String>) -> String {
    let (client, version) = key.rsplit_once('|').unwrap_or((key, ""));
    let version = Some(version).filter(|version| !version.is_empty());
    map(
        effective_client_id(client.parse().ok(), Some(client)),
        version,
    )
    .unwrap_or_else(|| UNKNOWN_CLIENT_GROUP.to_string())
}

// SQL groups one row per client id, but several ids share a vendor.
fn fold_distribution(
    distributions: &[StakeDistribution],
    map: fn(Option<u16>, Option<&str>) -> Option<String>,
) -> Vec<StakeDistribution> {
    distributions
        .iter()
        .map(|distribution| {
            let mut stake_by: HashMap<String, u64> = Default::default();
            let mut count_by: HashMap<String, u64> = Default::default();
            for (key, stake) in distribution.stake_by.iter() {
                let folded = grouped_by(key, map);
                *stake_by.entry(folded.clone()).or_default() += stake;
                *count_by.entry(folded).or_default() +=
                    distribution.count_by.get(key).copied().unwrap_or_default();
            }
            let share_by = stake_by
                .iter()
                .map(|(key, stake)| {
                    let share = if distribution.total_stake > 0 {
                        *stake as f64 / distribution.total_stake as f64
                    } else {
                        0.0
                    };
                    (key.clone(), share)
                })
                .collect();
            StakeDistribution {
                epoch: distribution.epoch,
                total_stake: distribution.total_stake,
                stake_by,
                share_by,
                count_by,
            }
        })
        .collect()
}

fn client_diversity_stats(by_client_id: &[StakeDistribution]) -> Vec<ClientDiversityStats> {
    fold_distribution(by_client_id, |client_id, _| client_vendor(client_id))
        .into_iter()
        .map(|distribution| ClientDiversityStats {
            epoch: distribution.epoch,
            total_activated_stake: distribution.total_stake,
            client_stake: distribution.stake_by,
            client_share: distribution.share_by,
            client_validator_count: distribution.count_by,
        })
        .collect()
}

fn client_lineage_stats(by_client_id: &[StakeDistribution]) -> Vec<ClientLineageStats> {
    fold_distribution(by_client_id, client_lineage)
        .into_iter()
        .map(|distribution| ClientLineageStats {
            epoch: distribution.epoch,
            total_activated_stake: distribution.total_stake,
            lineage_stake: distribution.stake_by,
            lineage_share: distribution.share_by,
            lineage_validator_count: distribution.count_by,
        })
        .collect()
}

pub async fn load_client_diversity_stats(
    psql_client: &Client,
    epochs: u64,
) -> anyhow::Result<Vec<ClientDiversityStats>> {
    let by_client_id = load_stake_distribution(psql_client, epochs, CLIENT_ID_GROUPING).await?;
    Ok(client_diversity_stats(&by_client_id))
}

pub async fn load_client_lineage_stats(
    psql_client: &Client,
    epochs: u64,
) -> anyhow::Result<Vec<ClientLineageStats>> {
    let by_client_id = load_stake_distribution(psql_client, epochs, CLIENT_ID_GROUPING).await?;
    Ok(client_lineage_stats(&by_client_id))
}

pub async fn load_feature_set_stats(
    psql_client: &Client,
    epochs: u64,
) -> anyhow::Result<Vec<FeatureSetStats>> {
    Ok(load_stake_distribution(
        psql_client,
        epochs,
        "COALESCE(feature_set::TEXT, 'unknown')",
    )
    .await?
    .into_iter()
    .map(|distribution| FeatureSetStats {
        epoch: distribution.epoch,
        total_activated_stake: distribution.total_stake,
        feature_set_stake: distribution.stake_by,
        feature_set_share: distribution.share_by,
        feature_set_validator_count: distribution.count_by,
    })
    .collect())
}

pub async fn load_cluster_stats(psql_client: &Client, epochs: u64) -> anyhow::Result<ClusterStats> {
    // Vendor and lineage are two folds of one per-client-id distribution, not two queries.
    let by_client_id = load_stake_distribution(psql_client, epochs, CLIENT_ID_GROUPING).await?;
    Ok(ClusterStats {
        block_production_stats: load_block_production_stats(psql_client, epochs).await?,
        dc_concentration_stats: load_dc_concentration_stats(psql_client, epochs).await?,
        client_diversity_stats: client_diversity_stats(&by_client_id),
        client_lineage_stats: client_lineage_stats(&by_client_id),
        feature_set_stats: load_feature_set_stats(psql_client, epochs).await?,
        slot_time_stats: load_slot_time_stats(psql_client, epochs).await?,
    })
}

const MIN_REQUIRED_EPOCHS_IN_THE_PAST: u64 = 1;
const MIN_REQUIRED_EPOCHS_WITH_CREDITS_OR_STAKE: u64 = 1;

/// Whether a validator is one the API should return at all: present in the last two epochs, and voting or
/// holding stake in them.
pub fn is_eligible_validator(validator: &ValidatorRecord, last_epoch: u64) -> bool {
    let min_required_epoch = last_epoch.saturating_sub(MIN_REQUIRED_EPOCHS_IN_THE_PAST);
    let credits_or_stake_from =
        last_epoch.saturating_sub(MIN_REQUIRED_EPOCHS_WITH_CREDITS_OR_STAKE);

    let has_min_epoch_stats = (min_required_epoch..=last_epoch).all(|epoch| {
        validator
            .epoch_stats
            .iter()
            .any(|epoch_stat| epoch_stat.epoch == epoch)
    });
    if !has_min_epoch_stats {
        return false;
    }

    (credits_or_stake_from..=last_epoch).all(|epoch| {
        validator
            .epoch_stats
            .iter()
            .find(|&epoch_stat| epoch_stat.epoch == epoch)
            .is_some_and(|epoch_stat| {
                // `credits` is null after Alpenglow. `uptime_pct` is `None` for the open epoch.
                epoch_stat.activated_stake > Decimal::from(0)
                    || epoch_stat.credits.is_some_and(|credits| credits > 0)
                    || epoch_stat
                        .uptime_pct
                        .is_none_or(|uptime_pct| uptime_pct > 0.0)
            })
    })
}

/// The newest epoch any validator reports, which every eligibility check is relative to.
pub fn last_reported_epoch<'a>(
    validators: impl IntoIterator<Item = &'a ValidatorRecord>,
) -> Option<u64> {
    validators
        .into_iter()
        .flat_map(|validator| &validator.epoch_stats)
        .map(|epoch_stat| epoch_stat.epoch)
        .max()
}

pub fn aggregate_validators(validators: &[ValidatorRecord]) -> Vec<ValidatorsAggregated> {
    let mut epochs: HashSet<_> = Default::default();
    let mut epochs_start_dates: HashMap<u64, Timestamp> = Default::default();
    let mut marinade_scores: HashMap<u64, Vec<f64>> = Default::default();
    let mut apys: HashMap<u64, Vec<f64>> = Default::default();

    for validator in validators.iter() {
        for epoch_stats in validator.epoch_stats.iter() {
            epochs.insert(epoch_stats.epoch);
            epochs_start_dates.insert(
                epoch_stats.epoch,
                epoch_stats.epoch_start_at.unwrap_or(Timestamp::now()),
            );
            if let Some(score) = epoch_stats.score {
                marinade_scores
                    .entry(epoch_stats.epoch)
                    .or_default()
                    .push(score);
            }
            if let Some(apy) = epoch_stats.apy {
                apys.entry(epoch_stats.epoch).or_default().push(apy);
            }
        }
    }

    let mut agg: Vec<_> = epochs
        .into_iter()
        .map(|epoch| ValidatorsAggregated {
            epoch,
            epoch_start_date: epochs_start_dates.get(&epoch).copied(),
            avg_marinade_score: average(marinade_scores.get(&epoch).unwrap_or(&vec![])),
            avg_apy: average(apys.get(&epoch).unwrap_or(&vec![])),
        })
        .collect();

    agg.sort_by_key(|a| std::cmp::Reverse(a.epoch));

    agg
}

pub async fn load_validators_aggregated_flat(
    psql_client: &Client,
    last_epoch: u64,
    epochs: u64,
) -> anyhow::Result<Vec<ValidatorAggregatedFlat>> {
    let epochs = epochs.max(1);
    let first_epoch = last_epoch - u64::min(last_epoch, epochs - 1);
    // last_version is deliberately left unbounded while the client columns are bounded to $2:
    // adding the bound changes what historical scoring runs see, so it needs a ds-sam side check.
    let rows = psql_client
            .query(
                "with
                cluster_stake AS (select epoch, sum(activated_stake) as stake from validators where epoch BETWEEN $1 AND $2 group by epoch),
                cluster_skip_rate AS (select epoch, sum(skip_rate * activated_stake) / sum(activated_stake) filter (where skip_rate is not null) stake_weighted_skip_rate from validators where epoch BETWEEN $1 AND $2 group by epoch),
                dc AS (select validators.epoch, sum(activated_stake) / cluster_stake.stake as dc_concentration, dc_aso from validators LEFT JOIN cluster_stake ON validators.epoch = cluster_stake.epoch where validators.epoch BETWEEN $1 AND $2 group by validators.epoch, dc_aso, cluster_stake.stake),
                agg_versions AS (select vote_account, (array_agg(version order by created_at desc, id desc) filter (where version is not null))[1] as last_version, (array_agg(client_id order by created_at desc, id desc) filter (where (client_id is not null or client_id_raw is not null) and epoch <= $2))[1] as last_client_id, (array_agg(client_id_raw order by created_at desc, id desc) filter (where (client_id is not null or client_id_raw is not null) and epoch <= $2))[1] as last_client_id_raw, (array_agg(version order by created_at desc, id desc) filter (where (client_id is not null or client_id_raw is not null) and epoch <= $2))[1] as last_client_version from versions where vote_account in (select vote_account from validators where epoch BETWEEN $1 AND $2) group by vote_account)
                select
                    validators.vote_account,
                    min(activated_stake / 1e9)::double precision AS minimum_stake,
                    avg(activated_stake / 1e9)::double precision AS avg_stake,
                    coalesce(avg(dc_concentration), 0)::double precision AS avg_dc_concentration,
                    coalesce(avg(skip_rate), 1)::double precision AS avg_skip_rate,
                    coalesce(avg(case when skip_rate is null then cluster_skip_rate.stake_weighted_skip_rate when leader_slots < 200 then least(skip_rate, cluster_skip_rate.stake_weighted_skip_rate) else skip_rate end), 1)::double precision AS avg_grace_skip_rate,
                    max(coalesce(commission_effective, commission_advertised, 100)) AS max_commission,
                    case when bool_and(inflation_rewards_commission_bps is not null) then max(inflation_rewards_commission_bps) end AS max_inflation_rewards_commission_bps,
                    (coalesce(avg(credits * greatest(0, 100 - coalesce(commission_effective, commission_advertised, 100))), 0) / 100)::double precision AS avg_adjusted_credits,
                    array_agg(validators.epoch ORDER BY validators.epoch) AS epochs,
                    array_agg(greatest(0, 100 - coalesce(commission_effective, commission_advertised, 100)) ORDER BY validators.epoch) AS staker_shares_pct,
                    coalesce((array_agg(validators.dc_aso ORDER BY validators.epoch DESC))[1], 'Unknown') dc_aso,
                    coalesce((array_agg((marinade_stake / 1e9)::double precision ORDER BY validators.epoch DESC))[1], 0) AS marinade_stake,
                    coalesce((array_agg(agg_versions.last_version))[1], '0.0.0') AS last_version,
                    (array_agg(agg_versions.last_client_id))[1] AS last_client_id,
                    (array_agg(agg_versions.last_client_id_raw))[1] AS last_client_id_raw,
                    (array_agg(agg_versions.last_client_version))[1] AS last_client_version
                FROM
                    validators
                    LEFT JOIN dc ON dc.dc_aso = validators.dc_aso AND dc.epoch = validators.epoch
                    LEFT JOIN cluster_skip_rate ON cluster_skip_rate.epoch = validators.epoch
                    LEFT JOIN agg_versions ON validators.vote_account = agg_versions.vote_account
                WHERE
                validators.epoch BETWEEN $1 AND $2
                GROUP BY validators.vote_account
                HAVING COUNT(*) = $3 AND COUNT(*) FILTER (WHERE credits > 0 OR vote_reward_lamports > 0) >= 7
                ORDER BY avg_adjusted_credits DESC;
            ",
                &[&Decimal::from(first_epoch), &Decimal::from(last_epoch), &i64::try_from(epochs).unwrap()],
            )
            .await?; // and vote_account not in ('3Z1N2Fkfha4ThNiRwN8RnU6U8dkFJ92DH2TFyLWJf8cj','2Dwg3x37yN4q8SyrrwDaRPGQTp14atcwMPewe3Y8FDoL','GkBrxrDjmx2kfTMUZJgYWAbar9fEpYJW7TgLatrZSjhN','5fdEXhCBKC7FRRsH64asZCSiwgNXRozxmzb1cFzfrtWM','7y4wStv8XxUkuBgwNkidfxdy1V6TMYr4UjaTDwcS3MUr','C33g1CBgcc47XFcrYksA3CEkBKaitKuhs9yD7LLtW98K','964w4qykexipZ7aCur1BEeJtexTMa1ehMUc9tCcxm9J3','Gj63nResvnBrKLw4GyyfWFpTudwQWDe9bExkE9Z1LvB1','9uygnf8zm2A88bS4tjqiYUPKAUuSWkJGeHxKLTndrs6v','A465fkGZut4A7FncUvzbCzGD8QE98yn2Lm8grr93c9dV','13zyX9jfGy1RvM28LcdqfLwR4VSowXx6whAL6AcFERCk','AUgLtpPVz6zL4iVCXZwi3cifLERdvnHsuVhNKzqmW45i','4R2eqfCDqN3UesKPW4kSTZVd55955V4awbof4vBuWibY','97AgcJPr1KGkwhq7tSD2LDMADreeCpGoFcX6hWjEuQpi','dVcK6ZibNvBiiwqxadXEGheznJFsWY9SHiMb8afTQns','C9pfCHG1zx5fTtmbsFwLG6yFoztyUVXoCmirUcCe2dt7','5hVPfoTZcfZTcyondKxjuVczaFap9pBGYBSPKXg9Jrg5','DXv73X82WCjVMsqDszK3z764tTJMU3nPXyCU3UktudBG','FvoZJRfV8LWMbkMeiswKzMHSZ2qvU8KVsEkUaW6MdN8m','6EftrAURp1rwpmy7Jeqem4kwWYeSnKmgYWKbdX5gEBHQ','HCZJjvZbaKaPTE96jz64HnBZTnXHBFv3pugqsBE5Z1D9','9fDyXmKS8Qgf9TNsRoDw8q2FJJL5J8LN7Y52sddigqyi','BHGHrKBJ9z6oE4Rjd7rBTsy9GLiFcTeDbkTkC5YmT5JG','CQCvXh6fDejoKVeMKXWirksnwCnhrLzb6XkyrBoQJzX5','Agsu9fcnH3rKBix59mktDRqJhjR8aStgLDd9njaddcdr','AUYVsW5ZGwPMAiFJUuAYPtCB9Xp5CVA1osJyAasj8CLe','FKCcfoLt2pq7boiNqRGucVq5LE1K5Dt4HALCx2WbEQkv','DHasctf9Gs2hRY2QzSoRiLuJnuEkRcGHSrh2JUxthxwa','467Bg8FwFFq5jqebWPnMQtdDRjpmHUqvCWBW1zYVMzHg','JCHsvHwF6TgeM1fapxgAkhVKDU5QtPox3bfCR5sjWirP','72i2i4D7ehg7k3rKUNZLFiHqvhVFv1UvdCQbiNTFudJa','G4RU9qUt7tG8M8E4L4ZfXtdnwPTcPpaWwLEvSxtdRNHF','JB8zjnRE6FeT8N6Yq2182vj69kKHGdeKJ7kBAhHKuHRq','Amhxcj1nt4BhnmTfy3ncqaoLzVr94QEfGMYY9Lqkg9en','783PrbTTsMojSJWv64ZCFnQ7mYoDj4oqdsAGXf22XVQs','FrWFgD5vfjJkKiCY4WeKBk65X4C7sDhi2X1DVMFCPfJ5','BeNvYv2pd3MRJBBSGiMPSRVYcafKAXocNNp79GoaHfoP','ZBfLjZjz48oS3ArtnjmPn4Fc1bd2VbKeBnxeCSrKE9S','DzhGmMUzpyQ5ruk5rRCfekTZMyvPXBXHtnn6aNnt94x4','8cUmk4UHZXFBXZJBnWnXd48iTSRMYikQ1QYbJddBfAxu','85qJ2DWmav9YgKLLdo6mrVAVLLKRH3fDuWPyiViA362n','5xk3gjstftRwZRqQdme4vTuZonpkgs2wsm734M68Bq1Y','7iC1Uu6QBqNG6oaBimnPgLmtoantH7Nc3RD7SoLHgVET','8sqpHTT3B8kLto6Vb98bNP93MVuRuPKdcUAwZaP6xuYs','4QMtvpJ2cFLWAa363dZsr46aBeDAnEsF66jomv4eVqu4','4rxFGSzXiTXuF9GveXbMr4fJAPPnQVjHmpEZbWV8jz9m','HC1NSDR9cbBeQ8V1XJ62VNceUAbjGdnCcH7f5wVFVZw3','Bm3rPaD62YWXJxvpW5viF9jUVdMmd7Q2HYA6eTbDhxxW','DeNodee9LR1WPokmRqidmAQEq8UbBqNCv6QfFTvU6k69','9xMyJXgxBABzV5bmiCuw4xZ8acao2xgvhC1G1yknW1Zj','9DYSMwSwMbQcckH1Zi7EQ3E6ipJKkChqRVJCQjF5FCWp','DqxQuDD9BZERufL2gTCipHhAqj7Bb2zoAEKfvHuXWNUL','FfE7rncxyYJvsqFu3Kn323sJpjBXkfMNXwd4d8kdURk9','9HvcpT4vGkgDU3TUXuJFtC5DPjMt5jb8MXFFTNTg9Mim','CrZEDyNQfbxakxdFYzMc8dtrYq4XDoRZ51xBa12skDpJ','D7wuZ935mznAM6hRJJQBpWcBWyvVgUK96pPDZT2uZq5g','9c5bpzVRbfsYY2fannb4hyX5CJUPg3BfH2cL6sR7kJM4','CnYYmAhuFcyocBbXxoVzPnu37a5ctpLaSr8ja1NGKNZ7','ESF3vCij1t6K437j7tzDyKspPeuMnYoEtooFN9Suzico','GHRvDXj9BfACkJ9CoLWbpi2UkMVti9DwXJGsaFT9XDcD','5HMtU9ngrq7vhQn4qPxFHzaVJRjbnT2VQxTTPdfwvbUL','3HSgNsx9rQsAFZrL7k2BAUuL8HpCjhgfxXjrPBK9cnjD','5GKFk6ptwtYTUVXZwofK3tgCJXRiQBfY6yS9w8dgZaSS','CZw1sSfjZbCccsk2kTjbFeVSgfzEgV1JxHEsEW69Qce9','6XimUrvgbdoAuavV9WGgSYdYKSw6ghajLGeQgZMG9aZU','13fUogQP3K8jAWgSW5gji5NyqHFprwoW3xVRs9MpLqdp','5KF6gMG6f5GCr4V6BXKzdroHxeXK68oKrLQdiujGsj9m','EAZpeduar1WoSCyR8W4YhurN3FfVmuKwdPx4ruy58VU8','4GhsFrzqekca4FiZQdwqbstzcEXsredqpemF9FdRQBqZ','BCFLyTNSoxQbVrTogK8n7ft1oYAgHYEdzafVfGgqz9WN','DREVB8Ce8nLp9Ha5m66sduRcjJtHeQo8B9BkYxjC4Zx3','A8XYMkTzKNceJT7BKtRwGrg5KGgaXcjyoAYuthrjfKUi','2e6hcXeqPMwskDfQXKuwVuHiFByEwaiG9ohgapNBk6qU','53gnaHMxDzGTZ9A58S4jbc1qzhYT4X51thUD4MdSBiyo','2kQZfvm5tqcBhXnscT3xe5SbCDttkipxgy1wCqhzqL2a','6vJGsbs5jYKEdQGUfMEYN4Nenwscgza1dBXB3WJraFyH','CGWR68eEdSDoj5LUn2MGKBgxRC3By64DCBFHCoHdSV21','DDmp7zGUzKhXsZhnUynohWrrKyWFf9gSJcGacihRRHuU','7yvrrixKhYrxMJHjzsPDz8tSAajLL3oD2arAsgeMdK9N','9DsSqMHnrSXkyHtG8sN4zPhjrsRUgfP9vBQ6hFEpEwM','5HedSkUKfYmusiV7rAppuHbz7fp8JmUoLLJjJqCQLS5j','725My2yzg5ZUpQtpEtivLT7JmRes2gGxF3KeGCbYACDe','9Mi8M1JnRmtcYpB42DxYPVmYy2safgdYFmeHmMgkW8TG','2jevuBmk1TrXA36bRZ4bhdJGPzGqcCDoVzRcyYtxzKHY','CHUF69YeA3gZv484izYuhKk1EjaJYjv1pNoJJ6QeFDQc','8b3JPQtHbw8MBJQNwUDVXC6xfaL26UNx6WA3GShGy5Vw','HHFqy4NJteQJScyoAsjwYjS8wCuV1AjNv4veoeKVACRi','DMYn88X6PkHAc2y5zDWm5jGZ2Tk2CyBUe8K1U2obF8jc','C31ocJKVAi8wxCvyAMjXte2fY9zECV2fKrn786F4WZ4N','6g6jypXGeavZPVkWSu4Ny5bfhTMLFnuSepfGMQkQpWV1','D6AkdRCEAvE8Rjh4AKDSCXZ5BaiKpp79da6XtUJotGq5','3Le35iTn2KXRfomruXiDLcMd4BVLKYVgQ7yssmrFJZXx','9TTpcbiTDUQH9goeRvhAhk4X3ahtZ6XttCjRyH8Pu7MP','7yXM5mUSAtBuh2TcCABvSJa3LouZ8wcLps5zTEMiwxvj','LSV1yYBUsxwY8y7AgL2RcJDVJjnwxfeShxaXm7Edrwr','FQY5UU6THEhRNZRg7YXfYGQhJi45TLXrHg76EsXJmESc','9TUJdBxnHvAapYoq8cVFgh1bMbTh6GYfY4etDqWVKXAT','FSH9xke8FBpx6YxEEzNXVWgjmT3G5SN9HpipmCSVamV','CFtrZKxqGfXSuZrM5G64prTfNM8GqWQFQa3GXq4tdzx2','BifNttkf51HzsPgUf2keDdVBL64YvnAVQGF3fkNDfB56','4e1B3jra6oS7nK5wLn9mPMtX1skUJsEvmhV9MscA6UA4','DZJWKjtj1fCJDWTYL1HvF9rLrxRRKKp6GQgyujEzqc22','3YKcH4c8eoAKkghQeGavg9HZ13fSe77RWM3QoFTCV2Gv','7r4qcfiaWaZ8i9zW2YjqgRLEpGGE7L5hfW8ncpF1HdTs','8aGU18Nxn99AEWEQNrBYy1ZsJBhiHVFrcqYqHQPNhmEv','5TFdzjKE6LnkhQArxWjt26yVCXskPo3fUXE8F351Cfn7','DpodNd2DWRLbNJVuV1R33xW2PkBJyRTFU5aZGmQrVtMi','Dpy1qt9MhoRD5YpmzfM9iBw2LuRvP1nZAa9La77nAHW5','8kcrp8M2c5LGYThHQxVgsp7BGfGjHZ9fLHa6YN3YpFNa','BgjQPDdsHeD9XXs7pYyHsmvKdkLR1A4SBNYs3mLmPUCD','9EzbogBnGi8hVeLXEyFu2xUo6qi5JdEELs4y3cQXQW33','9uASGafRPWpvpfXeuwcA3TzMUuP5BoHfQWtcdGMyYR9x','7aE66BtyfPELpp6hnb6qb3PjQzmzMqXRMKx9EU7tHak6','6JjWRGRM94G2cpnsqDD3KL8p4ravnFSpJP778V6M9LUS','AeHBkLDeWtMHqrM4uwuewwWKtyKd5aBZAygxZJ3MCjRp','6c2FJC1NfzNvivapAzPW8vj9TW63dpHCVh7zzehwnNLH','D7ZCDE1PHe8duMjNpxwHrYbrRzcnsS7p4nD2daLzWwtr','DaNexGpPeQChZTPZAn1BGmd4ASQpHE4hLDv7V4iAe2oA','8HciLEx6hGdb8mxaCx7ExFBxkcgdkpt43FhiJdvPA6XZ','ouLzBTp7vqzT1mhjtg1TpYHwACJpeB5akRC1zDVdg1N','AQB1eoovP55TyjkecjCPTvfXBEzS1JH1sxWguBo1gu9d','J9Go27V87fCdJtjMxmFJu48ctrHzFoe6xQpA6Ecq4Wkw','Fu4wz4US6dV6GzZrv9NnF18KeT47tdbDKRd7pA6DiyS4','CwEsA6kkUZHnuCK2HC1WVpriBpZWFJSKW9xxrdednm6J','5bjKPhoQDcpPVeMhu83SEtXqXA9vw62k7KhL9zpsK31b','2ikGwX24ATJQHPtWpHupEAJvAyp63niaFL5R2sGXwfnd','GAerry2FZncXgLJXohjgGmC3W4JKLDFxwhGz4beTgDeP','8sNLx7RinHfPWeoYE1N4dixtNACvgiUrj9Ty81p7iMhb','9EMmPd6zKqTnpj74rgmkTjkYAsZSZ42jBWcqu6iaoGTR','3v6FfdWMT2bcoQQ9hN4F2syu7qhRHzNuCPPQqV12hsw2','BYNXBFkB89FoRCJ4VxFE9Tfde3anECjZjasTP8qSYQUi','3iD36QhXqWzx5b4HHhkRAyUcbEgCaC42hi1GcBePNsp2','8hpaVczvUK24kogYWxV6s3hajDAbaHb6KGZsVRLDoksi','J61sYWwTT3Kfkjy3gJ1ViRwtfXVp7Bi89DLqvCp5WDgC','A9hwhEeQ7hNm8rPbRX7ZDAZRjTVrUCjgDEDD4Tt8rmT7','9b9F4xYHMenZfbD8pSLm45oJfoFYPQ9RVWPXSEmJQzVn','DawVi7TKkWS81ZKyGTmxLAabL1w5gcw8FhGgbHeGJGnj','5ycsa9WVK6zFcUR13m3yijxbevZehZeCbuSocSawsweW','4qS6unxhpNh6fp2rRU3nnyMZEYyZ4hUbjnP7iEN7Jx1w','BxTUwfMiokzimVDLDupGfVPmWXfLSGVpkGr9TUmetn6b','8J4xNmyAQskmPuyywPf1arig4X8hfza2xKBkKwz8E2gU','6zDrZWRXQ7GWi1W2fBTzSs59PSa2uj2k8w2qkc451rqG','74ibS6YRDBF3jMf3bxiLY1i3ohFhJySQwyeeMWaRsAk2','HTpinijYNYPe2UhfwoX7fHKC9j44QEJoVmStCmfvYZxA','76sb4FZPwewvxtST5tJMp9N43jj4hDC5DQ7bv8kBi1rA','FKyoehgzXD6KVSQoHJuTteXGCrChYe65k98wMckr9MN8','4qSZsB9QjXr97HzhzPd1zuvB8z7tqqDuM1xbxB5PcPFh','1M5USfamd1N4i1z6UZeECrWeu2VfrxjYMBSXThu6TqB','7LCnWqQGpNCiUvBLznYG9Q6Zo7mcLkhAHA7YBjbg8SET','AU4yDLbrnLzcjk2pnxvXwNeKJsj9CiUDRXWQbeSbk6Y9','AeSLUUNmADEM2xzfmWbRhfwomvJW3f3Rd1AdicXf27Gb','4RyNsFHDccFEEnbYJAFt2cNufFduh8Se8eKTqXDVr82h','5enTTfG63W4JUzCpwioeLte7827NrYXUgGr6z7Rm7xf5','8usnMxy6YunbfrjHDHPfRcpLWXigcSvrpVohv3F2v24H','J4ooR8AV8o5Ez2qN8ghQhR7YKhqRY5WEHfE8dTR2Yo6a','HFY5f6PF6cRyVAvVG1xV9X15q87qoZ1o6GDcyBzHSEnX')

    let vote_performance = load_vote_performance(psql_client, first_epoch, last_epoch).await?;

    let mut validators: Vec<ValidatorAggregatedFlat> = Default::default();
    for row in rows.iter() {
        let vote_account: String = row.get("vote_account");
        let epochs: Vec<Decimal> = row.get("epochs");
        let staker_shares_pct: Vec<i32> = row.get("staker_shares_pct");
        let adjusted_vote_performance: Vec<f64> = epochs
            .iter()
            .zip(staker_shares_pct)
            .filter_map(|(epoch, staker_share_pct)| {
                let epoch: u64 = epoch.to_u64()?;
                vote_performance
                    .get(&(epoch, vote_account.clone()))
                    .map(|ratio| ratio * staker_share_pct as f64 / 100.0)
            })
            .collect();
        let avg_adjusted_vote_performance = (!adjusted_vote_performance.is_empty()).then(|| {
            adjusted_vote_performance.iter().sum::<f64>() / adjusted_vote_performance.len() as f64
        });
        // The shared filter plus the id tiebreaker make the client columns read off one versions row.
        let last_client_id_raw: Option<String> = row.get("last_client_id_raw");
        let last_client_id = effective_client_id(
            row.get::<_, Option<i32>>("last_client_id")
                .map(|n| n as u16),
            last_client_id_raw.as_deref(),
        );
        let last_client_version: Option<String> = row.get("last_client_version");
        validators.push(ValidatorAggregatedFlat {
            vote_account,
            minimum_stake: row.get("minimum_stake"),
            avg_stake: row.get("avg_stake"),
            avg_dc_concentration: row.get("avg_dc_concentration"),
            avg_skip_rate: row.get("avg_skip_rate"),
            avg_grace_skip_rate: row.get("avg_grace_skip_rate"),
            max_commission: row.get::<_, i32>("max_commission").try_into()?,
            avg_adjusted_credits: row.get("avg_adjusted_credits"),
            dc_aso: row.get("dc_aso"),
            marinade_stake: row.get("marinade_stake"),
            version: row.get("last_version"),
            client_vendor: client_vendor(last_client_id)
                .unwrap_or_else(|| UNKNOWN_CLIENT_GROUP.to_string()),
            client_lineage: client_lineage(last_client_id, last_client_version.as_deref())
                .unwrap_or_else(|| UNKNOWN_CLIENT_GROUP.to_string()),
            max_inflation_rewards_commission_bps: row.get("max_inflation_rewards_commission_bps"),
            avg_adjusted_vote_performance,
        });
    }

    Ok(validators)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(secs: i64, nanos: u32) -> Timestamp {
        Timestamp::from_nanosecond(secs as i128 * 1_000_000_000 + nanos as i128).unwrap()
    }

    #[test]
    fn snapshot_created_at_parses_every_producer_shape() {
        let cases = [
            ("2026-07-31 00:00:00 UTC", 1_785_456_000, 0),
            ("2026-07-31 00:00:00.120 UTC", 1_785_456_000, 120_000_000),
            ("2026-07-31 00:00:00.123456 UTC", 1_785_456_000, 123_456_000),
            (
                "2026-07-31 00:00:00.123456789 UTC",
                1_785_456_000,
                123_456_789,
            ),
            ("2026-07-31T00:00:00+00:00", 1_785_456_000, 0),
            ("2026-07-31T00:00:00.120+00:00", 1_785_456_000, 120_000_000),
            (
                "2026-07-31T00:00:00.123456+00:00",
                1_785_456_000,
                123_456_000,
            ),
            (
                "2026-07-31T00:00:00.123456789+00:00",
                1_785_456_000,
                123_456_789,
            ),
            ("2026-07-31T00:00:00Z", 1_785_456_000, 0),
            ("0000-01-01 00:00:00 UTC", -62_167_219_200, 0),
            (
                "9999-12-30 22:00:00.999999999 UTC",
                253_402_207_200,
                999_999_999,
            ),
        ];
        for (text, secs, nanos) in cases {
            assert_eq!(
                parse_snapshot_created_at(text).unwrap(),
                ts(secs, nanos),
                "{text}"
            );
        }
    }

    #[test]
    fn snapshot_created_at_rejects_non_timestamps() {
        for text in ["", "garbage", "2026-07-31"] {
            assert!(parse_snapshot_created_at(text).is_err(), "{text}");
        }
    }

    #[test]
    fn stake_weighted_median_follows_the_stake() {
        assert_eq!(
            stake_weighted_median(&[(200.0, 90), (300.0, 10)]),
            Some(200.0)
        );
        assert_eq!(
            stake_weighted_median(&[(200.0, 10), (300.0, 90)]),
            Some(300.0)
        );
    }

    #[test]
    fn stake_weighted_median_is_none_without_stake() {
        assert_eq!(stake_weighted_median(&[(200.0, 0)]), None);
        assert_eq!(stake_weighted_median(&[]), None);
    }

    #[test]
    fn stake_weighted_median_takes_the_lower_value_on_an_even_split() {
        assert_eq!(
            stake_weighted_median(&[(200.0, 50), (300.0, 50)]),
            Some(200.0)
        );
        assert_eq!(
            stake_weighted_median(&[(300.0, 50), (200.0, 50)]),
            Some(200.0)
        );
    }

    #[test]
    fn stake_weighted_median_ignores_zero_stake() {
        assert_eq!(
            stake_weighted_median(&[(100.0, 0), (200.0, 10), (300.0, 90)]),
            Some(300.0)
        );
    }

    #[test]
    fn stake_weighted_median_does_not_overflow() {
        assert_eq!(
            stake_weighted_median(&[(200.0, u64::MAX), (300.0, u64::MAX)]),
            Some(200.0)
        );
    }

    #[test]
    fn snapshot_created_at_exotic_inputs() {
        let cases = [
            ("2024-01-01T00:00Z", Some((1_704_067_200, 0))),
            ("20240101T000000Z", Some((1_704_067_200, 0))),
            ("2024-01-01T00:00:00+02", Some((1_704_060_000, 0))),
            ("2024-01-01T00:00:00+02:00:00", Some((1_704_060_000, 0))),
            ("2024-01-01T00:00:00+25:00", Some((1_703_977_200, 0))),
            ("2024-01-01T00:00:00,5Z", Some((1_704_067_200, 500_000_000))),
            ("2024-01-01T00:00:00+00:00[UTC]", Some((1_704_067_200, 0))),
            ("2024-01-01T23:59:60Z", Some((1_704_153_599, 0))),
            ("2024-01-01T00:00:00 UTC", Some((1_704_067_200, 0))),
            ("2024-01-01T00:00:00.1234567891Z", None),
            ("2024-01-01T00:00:00UTC", None),
            ("2024-01-01T00:00:00 Z", None),
            ("2024-01-01T00:00:00 +00:00", None),
            ("2024-1-01T00:00:00Z", None),
            (" 2024-01-01T00:00:00Z", None),
            ("+2024-01-01T00:00:00Z", None),
            ("2024-01-01  00:00:00Z", None),
            ("2024-01-01T00:00:00\u{2212}02:00", None),
        ];
        for (text, expected) in cases {
            assert_eq!(
                parse_snapshot_created_at(text).ok(),
                expected.map(|(secs, nanos)| ts(secs, nanos)),
                "{text}"
            );
        }
    }

    #[test]
    fn to_fixed_for_sort_scales_usable_values() {
        assert_eq!(to_fixed_for_sort(0.0), Some(0));
        assert_eq!(to_fixed_for_sort(0.05), Some(500));
        assert_eq!(to_fixed_for_sort(1.0), Some(10_000));
    }

    #[test]
    fn to_fixed_for_sort_rejects_values_that_would_saturate_to_zero() {
        assert_eq!(to_fixed_for_sort(-0.01), None);
        assert_eq!(to_fixed_for_sort(f64::NAN), None);
        assert_eq!(to_fixed_for_sort(f64::NEG_INFINITY), None);
    }

    #[test]
    fn to_fixed_for_sort_rejects_values_that_would_saturate_to_max() {
        assert_eq!(to_fixed_for_sort(f64::INFINITY), None);
        assert_eq!(to_fixed_for_sort(f64::MAX), None);
        assert_eq!(to_fixed_for_sort(1e30), None);
    }

    const BASELINE_SLOTS_PER_YEAR: f64 = 78_892_314.984;
    const SLOTS_PER_YEAR_350MS: f64 = 90_162_645.696;

    const CREDITS: u64 = 400_000;

    /// Mainnet-scale: 600M SOL supply, ~400k credits per validator, ~400M SOL staked cluster-wide.
    fn calculator(slots_per_year: f64) -> InflationApyCalculator {
        InflationApyCalculator {
            supply: 600_000_000_000_000_000,
            duration: 182_400,
            inflation: 0.043,
            slots_per_year,
            total_weighted_credits: Some(160_000_000_000_000_000_000_000),
        }
    }

    // testnet 54Rwic4DqGK5NL48HyP65TCKLn6YDN5zaERSJFVQSQJB, epoch 1047, 2% commission
    #[test]
    fn alpenglow_yields_come_from_the_vote_reward() {
        let alpenglow = InflationApyCalculator {
            total_weighted_credits: None,
            ..calculator(BASELINE_SLOTS_PER_YEAR)
        };
        let (apr, apy) =
            alpenglow.yields_from_vote_reward(3_728_113_744_092, 3_343_226_367_743_619, 2);

        let rate_per_epoch = 0.98 * 3_728_113_744_092.0 / 3_343_226_367_743_619.0;
        let epochs_per_year = SECONDS_IN_YEAR / alpenglow.duration as f64;
        assert_close(apr, rate_per_epoch * epochs_per_year);
        assert_close(1.0 + apy, (1.0 + rate_per_epoch).powf(epochs_per_year));
        assert_eq!(alpenglow.estimate_yields(CREDITS, 2), (0.0, 0.0));
    }

    /// Relative, because these quantities span 1e-2 to 1e15 and a fixed epsilon fits neither end.
    fn assert_close(left: f64, right: f64) {
        assert!(
            (left - right).abs() / right.abs() < 1e-12,
            "{left} != {right}"
        );
    }

    fn rate_per_epoch(calculator: &InflationApyCalculator) -> f64 {
        let (apr, _) = calculator.estimate_yields(CREDITS, 5);
        apr / (SECONDS_IN_YEAR / calculator.duration as f64)
    }

    #[test]
    fn per_epoch_issuance_tracks_the_protocol_slot_time() {
        let baseline = calculator(BASELINE_SLOTS_PER_YEAR);
        let stage_1 = calculator(SLOTS_PER_YEAR_350MS);
        let (_, apy_baseline) = baseline.estimate_yields(CREDITS, 5);
        let (_, apy_350) = stage_1.estimate_yields(CREDITS, 5);

        // Guards the fixture: an implausible one overflows to inf, where every ratio below matches.
        assert!((0.03..0.12).contains(&apy_baseline), "{apy_baseline}");

        // Shorter slots mint proportionally less per epoch, so the rate scales by exactly 350/400.
        assert_close(
            rate_per_epoch(&stage_1) / rate_per_epoch(&baseline),
            350.0 / 400.0,
        );

        let epochs_per_year = SECONDS_IN_YEAR / stage_1.duration as f64;
        assert_close(
            1.0 + apy_350,
            (1.0 + rate_per_epoch(&stage_1)).powf(epochs_per_year),
        );
        assert!(apy_350 < apy_baseline);
    }

    #[test]
    fn measured_epoch_length_does_not_move_per_epoch_issuance() {
        let short = InflationApyCalculator {
            duration: 151_200,
            ..calculator(BASELINE_SLOTS_PER_YEAR)
        };
        let long = InflationApyCalculator {
            duration: 182_400,
            ..calculator(BASELINE_SLOTS_PER_YEAR)
        };

        // Only the compounding exponent may depend on the measured epoch, never the minted amount.
        assert_close(rate_per_epoch(&short), rate_per_epoch(&long));
    }

    // Roughly mainnet's mix at epoch 1015, so the numbers below read against something real.
    const MIX: RewardMixShares = RewardMixShares {
        inflation: 0.90,
        mev: 0.044,
        block: 0.056,
    };

    fn approx(actual: Option<f64>, expected: f64) {
        let actual = actual.expect("expected a rate");
        assert!(
            (actual - expected).abs() < 1e-12,
            "expected {expected}, got {actual}"
        );
    }

    #[test]
    fn expected_take_rate_floors_at_the_block_share_for_a_zero_fee_validator() {
        // HelixNode's shape: 0% inflation, 0% MEV, no priority-fee account. It measures ~5.6%.
        approx(expected_take_rate(MIX, Some(0), Some(0), None), MIX.block);
    }

    #[test]
    fn expected_take_rate_reaches_one_when_every_component_is_fully_taken() {
        approx(
            expected_take_rate(MIX, Some(100), Some(10_000), Some(10_000)),
            1.0,
        );
    }

    #[test]
    fn expected_take_rate_weights_each_commission_by_its_component() {
        approx(
            expected_take_rate(MIX, Some(5), Some(1_000), None),
            0.05 * MIX.inflation + 0.1 * MIX.mev + MIX.block,
        );
    }

    #[test]
    fn expected_take_rate_drops_below_the_floor_when_block_rewards_are_shared() {
        // The two validators on Jito's PriorityFeeDistribution at 0 bps keep none of their priority fees.
        approx(expected_take_rate(MIX, Some(0), Some(0), Some(0)), 0.0);
    }

    #[test]
    fn expected_take_rate_renormalizes_when_the_validator_earns_no_mev() {
        // Without Jito there is no MEV to take a cut of, so the MEV weight must leave the denominator
        // rather than count as a 0% commission and dilute the rate.
        let no_jito = expected_take_rate(MIX, Some(10), None, None);
        approx(
            no_jito,
            (0.1 * MIX.inflation + MIX.block) / (MIX.inflation + MIX.block),
        );

        let diluted = 0.1 * MIX.inflation + MIX.block;
        assert!(
            no_jito.unwrap() > diluted,
            "renormalizing must read higher than crediting a 0% MEV commission"
        );
    }

    #[test]
    fn expected_take_rate_is_unknown_without_an_inflation_commission() {
        // Inflation rewards are earned by every validator, so a missing commission cannot renormalize away the way a missing MEV one does.
        assert_eq!(expected_take_rate(MIX, None, Some(0), Some(0)), None);
    }

    #[test]
    fn expected_take_rate_needs_at_least_one_component_to_weigh() {
        let empty = RewardMixShares {
            inflation: 0.0,
            mev: 0.0,
            block: 0.0,
        };
        assert_eq!(expected_take_rate(empty, Some(5), Some(1_000), None), None);
    }

    #[test]
    fn expected_take_rate_is_unknown_for_a_mix_that_has_paid_only_block_rewards() {
        // The in-progress epoch's shape: inflation and MEV pay at the boundary, block rewards accrue.
        let accruing = RewardMixShares {
            inflation: 0.0,
            mev: 0.0,
            block: 1.0,
        };
        assert_eq!(
            expected_take_rate(accruing, Some(5), None, None),
            None,
            "weighting a 5% validator by a pure block mix would read it at 100%"
        );
    }

    #[test]
    fn worst_known_commission_prefers_an_observed_ceiling_over_a_lower_advertised_rate() {
        // Majestysol's shape: advertises 0 early in the epoch, observed at 100 when rewards are paid.
        assert_eq!(worst_known_commission(Some(100), Some(0)), Some(100));
    }

    #[test]
    fn worst_known_commission_takes_a_rise_without_waiting_for_the_epoch_to_close() {
        assert_eq!(worst_known_commission(Some(5), Some(10)), Some(10));
    }

    #[test]
    fn worst_known_commission_accepts_either_side_alone() {
        assert_eq!(worst_known_commission(None, Some(5)), Some(5));
        assert_eq!(worst_known_commission(Some(7), None), Some(7));
    }

    #[test]
    fn worst_known_commission_is_unknown_only_when_neither_side_is_known() {
        assert_eq!(worst_known_commission(None, None), None);
    }

    #[test]
    fn expected_take_rate_does_not_read_at_the_floor_for_a_commission_gamer() {
        let gamer = worst_known_commission(Some(100), Some(0));
        let genuinely_free = worst_known_commission(Some(0), Some(0));
        approx(
            expected_take_rate(MIX, gamer, Some(0), None),
            MIX.inflation + MIX.block,
        );
        approx(
            expected_take_rate(MIX, genuinely_free, Some(0), None),
            MIX.block,
        );
        assert_ne!(
            expected_take_rate(MIX, gamer, Some(0), None),
            expected_take_rate(MIX, genuinely_free, Some(0), None),
            "trusting the advertised rate is what used to tie these two together"
        );
    }
}
