use crate::context::WrappedContext;
use crate::metrics;
use chrono::{DateTime, Utc};
use log::{error, info, warn};
use rust_decimal::Decimal;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use store::dto::{
    ClientLevel, ClientRelease, ClusterStats, CommissionRecord, GroupHistory, ScoringRunRecord,
    SlotTimeStats, UptimeRecord, ValidatorGroupTree, ValidatorProviderGroups, ValidatorRecord,
    ValidatorScoreRecord, VersionRecord,
};
use store::groups::{group_history, net_apy_at, ClientReleases, ValidatorGroupings};
use store::incidents::{IncidentFilters, ValidatorIncidents, DEFAULT_INCIDENT_TYPES};
use tokio::time::{sleep, timeout, Duration, Instant};

use store::utils::{TakeRates, ValidatorOverlays};

pub(crate) use store::utils::DEFAULT_CACHE_EPOCHS;
pub(crate) const DEFAULT_COMPUTING_EPOCHS: u64 = 20;
const CACHE_WARMUP_TIME_S: u64 = 10 * 60;
const CACHE_RETRY_TIME_S: u64 = 30;
// A step still running two refresh windows in is wedged, not slow; no probe can see that on its own.
const WARM_STEP_TIMEOUT_S: u64 = 2 * CACHE_WARMUP_TIME_S;
const WARM_STEPS: usize = 9;

type CachedValidators = HashMap<String, ValidatorRecord>;
/// Raw incident material the served `incidents` arrays are projected from, per vote account.
type CachedValidatorIncidents = ValidatorIncidents;
/// Client and provider aggregates, derived from the validators they are published with.
type CachedValidatorGroups = ValidatorGroupings;
type CachedCommissions = HashMap<String, Vec<CommissionRecord>>;
type CachedVersions = HashMap<String, Vec<VersionRecord>>;
type CachedUptimes = HashMap<String, Vec<UptimeRecord>>;
type CachedClusterStats = Option<ClusterStats>;
type CachedEpochTakeRates = HashMap<(String, u64), store::take_rates::EpochTakeRates>;

#[derive(Default, Clone)]
pub struct CachedSingleRunScores {
    pub scoring_run: Option<ScoringRunRecord>,
    pub scores: HashMap<String, ValidatorScoreRecord>,
}

#[derive(Default, Clone)]
pub struct CachedMultiRunScores {
    pub scoring_runs: Option<Vec<ScoringRunRecord>>,
    pub scores: HashMap<Decimal, Vec<ValidatorScoreRecord>>,
}

/// One validator-bonds flag list, how many refreshes in a row fell back to it, and when upstream last answered.
#[derive(Default, Clone)]
pub struct CachedFlag {
    pub vote_accounts: HashSet<String>,
    pub consecutive_fallbacks: u32,
    pub last_success: Option<SystemTime>,
}

#[derive(Default, Clone)]
pub struct CachedBondFlags {
    pub verified: CachedFlag,
    pub protected: CachedFlag,
}

/// Latest net APY per vote account as apy-api served it, and when it last answered.
#[derive(Default, Clone)]
pub struct CachedNetApy {
    pub values: HashMap<String, f64>,
    pub last_success: Option<SystemTime>,
}

// apy-api's rolling net APY series per vote account, fetched once per closed epoch.
#[derive(Default, Clone)]
pub struct CachedNetApyHistory {
    pub closed_epoch: Option<u64>,
    pub series: HashMap<String, Vec<(i64, f64)>>,
    pub last_success: Option<SystemTime>,
}

#[derive(Default)]
pub struct Cache {
    pub bond_flags: CachedBondFlags,
    pub net_apy: CachedNetApy,
    pub net_apy_history: CachedNetApyHistory,
    pub history_net_apy_updated_at: Option<SystemTime>,
    pub epoch_take_rates: CachedEpochTakeRates,
    pub validators: CachedValidators,
    /// `cluster_info` VAT minimum by epoch, for the epochs of `validators`.
    pub vat_minimum_balances: BTreeMap<u64, store::utils::EpochVatMinimum>,
    pub validator_incidents: CachedValidatorIncidents,
    pub validator_groups: CachedValidatorGroups,
    pub commissions: CachedCommissions,
    pub versions: CachedVersions,
    pub uptimes: CachedUptimes,
    pub cluster_stats: CachedClusterStats,
    pub validators_single_run_scores: CachedSingleRunScores,
    pub validators_multi_run_scores: CachedMultiRunScores,
    pub per_epoch: Option<PerEpochCache>,
}

// Readiness lives outside the context lock so the probe cannot queue behind a cache writer.
#[derive(Clone, Default)]
pub struct ReadyFlag(Arc<AtomicBool>);

impl ReadyFlag {
    pub fn is_ready(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }

    fn mark_ready(&self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// BigQuery-sourced validator data, cached and refreshed only when a new epoch lands in BigQuery.
#[derive(Default, Clone)]
pub struct PerEpochCache {
    pub epoch: u64,
    pub unique_delegators: HashMap<String, u64>,
    pub take_rates: TakeRates,
}

impl PerEpochCache {
    /// `Some(refreshed)` when BigQuery's latest epoch advanced past `cached`; `None` on a cache hit or failure.
    pub async fn load(cached: &Option<PerEpochCache>) -> Option<PerEpochCache> {
        let last_epoch = match store::utils::load_last_bigquery_epoch().await {
            Ok(Some(epoch)) => epoch,
            Ok(None) => return None,
            Err(err) => {
                error!("Failed to read last BigQuery epoch: {err}");
                return None;
            }
        };

        if cached.as_ref().map(|c| c.epoch) == Some(last_epoch) {
            return None;
        }

        info!(
            "BigQuery epoch changed ({:?} -> {last_epoch}), refreshing",
            cached.as_ref().map(|c| c.epoch)
        );
        let (delegators, take_rates) = tokio::join!(
            store::utils::load_latest_unique_delegators(),
            store::utils::load_take_rates()
        );
        match (delegators, take_rates) {
            (Ok(unique_delegators), Ok(take_rates)) => Some(PerEpochCache {
                epoch: last_epoch,
                unique_delegators,
                take_rates,
            }),
            (delegators, take_rates) => {
                if let Err(err) = delegators {
                    error!("Failed to load unique delegators from BigQuery: {err}");
                }
                if let Err(err) = take_rates {
                    error!("Failed to load take rates from BigQuery: {err}");
                }
                None
            }
        }
    }
}

impl Cache {
    pub fn new() -> Self {
        Self {
            ..Default::default()
        }
    }

    pub fn get_validators(&self) -> CachedValidators {
        self.validators.clone()
    }

    pub fn get_validator_incidents(&self) -> CachedValidatorIncidents {
        self.validator_incidents.clone()
    }

    pub fn get_client_groups(&self) -> ValidatorGroupTree {
        self.validator_groups.clients.clone()
    }

    pub fn get_provider_groups(&self) -> ValidatorProviderGroups {
        self.validator_groups.providers.clone()
    }

    pub fn get_provider_history(&self, name: &str) -> Option<GroupHistory> {
        group_history(&self.validator_groups.history.providers, name).cloned()
    }

    pub fn get_provider_history_by_asn(&self, asn: i32) -> Option<GroupHistory> {
        self.validator_groups
            .history
            .provider_asns
            .get(&asn)
            .cloned()
    }

    pub fn get_client_history(&self, key: &str, level: ClientLevel) -> Option<GroupHistory> {
        let history = &self.validator_groups.history;
        let groups = match level {
            ClientLevel::Lineage => &history.client_lineages,
            ClientLevel::Label => &history.client_labels,
        };
        group_history(groups, key).cloned()
    }

    pub fn net_apy_history_updated_at(&self) -> Option<SystemTime> {
        self.history_net_apy_updated_at
    }

    // The older of the two flags, since a consumer has to assume the worse freshness of the pair.
    pub fn bond_flags_updated_at(&self) -> Option<SystemTime> {
        let verified = self.bond_flags.verified.last_success?;
        let protected = self.bond_flags.protected.last_success?;
        Some(verified.min(protected))
    }

    pub fn net_apy_updated_at(&self) -> Option<SystemTime> {
        self.net_apy.last_success
    }

    pub fn get_commissions(&self, vote_account: &String) -> Option<Vec<CommissionRecord>> {
        self.commissions.get(vote_account).cloned()
    }

    pub fn get_all_commissions(&self) -> CachedCommissions {
        self.commissions.clone()
    }

    pub fn get_versions(&self, vote_account: &String) -> Option<Vec<VersionRecord>> {
        self.versions.get(vote_account).cloned()
    }

    pub fn get_uptimes(&self, vote_account: &String) -> Option<Vec<UptimeRecord>> {
        self.uptimes.get(vote_account).cloned()
    }

    pub fn get_validators_multi_run_scores(&self) -> CachedMultiRunScores {
        self.validators_multi_run_scores.clone()
    }

    pub fn get_validators_single_run_scores(&self) -> CachedSingleRunScores {
        self.validators_single_run_scores.clone()
    }

    pub fn get_cluster_stats(&self, epochs: usize) -> CachedClusterStats {
        self.cluster_stats
            .as_ref()
            .map(|cluster_stats| ClusterStats {
                block_production_stats: cluster_stats
                    .block_production_stats
                    .iter()
                    .take(epochs)
                    .cloned()
                    .collect(),
                dc_concentration_stats: cluster_stats
                    .dc_concentration_stats
                    .iter()
                    .take(epochs)
                    .cloned()
                    .collect(),
                client_diversity_stats: cluster_stats
                    .client_diversity_stats
                    .iter()
                    .take(epochs)
                    .cloned()
                    .collect(),
                client_lineage_stats: cluster_stats
                    .client_lineage_stats
                    .iter()
                    .take(epochs)
                    .cloned()
                    .collect(),
                feature_set_stats: cluster_stats
                    .feature_set_stats
                    .iter()
                    .take(epochs)
                    .cloned()
                    .collect(),
                slot_time_stats: slot_time_window(
                    &cluster_stats.slot_time_stats,
                    cluster_stats
                        .dc_concentration_stats
                        .first()
                        .map(|stats| stats.epoch),
                    epochs,
                ),
            })
    }
}

// Cut by epoch, not count: the list skips epochs without data, so take(epochs) would widen it.
fn slot_time_window(
    stats: &[SlotTimeStats],
    last_epoch: Option<u64>,
    epochs: usize,
) -> Vec<SlotTimeStats> {
    let Some(last_epoch) = last_epoch else {
        return Vec::new();
    };
    stats
        .iter()
        .filter(|stats| stats.epoch <= last_epoch && last_epoch - stats.epoch < epochs as u64)
        .cloned()
        .collect()
}

/// Bounded so a permanently broken bonds API surfaces as an outage instead of flags frozen forever.
const MAX_FLAG_FALLBACK_CYCLES: u32 = 6;

fn resolve_flag(
    flag: &str,
    fetched: anyhow::Result<HashSet<String>>,
    last: CachedFlag,
) -> CachedFlag {
    // An empty list is more often an upstream fault than the truth, so it is believed only once it
    // survives the same bound a failure gets.
    let err = match fetched {
        Ok(vote_accounts) if !vote_accounts.is_empty() => {
            return CachedFlag {
                vote_accounts,
                consecutive_fallbacks: 0,
                last_success: Some(SystemTime::now()),
            }
        }
        Ok(_) => None,
        Err(err) => Some(err),
    };

    let consecutive_fallbacks = last.consecutive_fallbacks + 1;
    if last.vote_accounts.is_empty() || consecutive_fallbacks >= MAX_FLAG_FALLBACK_CYCLES {
        return match err {
            None => CachedFlag {
                vote_accounts: HashSet::new(),
                consecutive_fallbacks: 0,
                last_success: Some(SystemTime::now()),
            },
            Some(err) => {
                error!("Failed to load {flag} validators, reporting the flags as unknown: {err}");
                // Erroring instead would strand the validators load, which readiness gates on.
                CachedFlag::default()
            }
        };
    }

    match &err {
        None => error!(
            "The {flag} endpoint lists nobody, holding the last known list until it repeats ({consecutive_fallbacks}/{MAX_FLAG_FALLBACK_CYCLES})"
        ),
        Some(err) => error!(
            "Failed to load {flag} validators, reusing the last known list ({consecutive_fallbacks}/{MAX_FLAG_FALLBACK_CYCLES}): {err}"
        ),
    }
    CachedFlag {
        consecutive_fallbacks,
        ..last
    }
}

/// Bounded by age, not by a fallback count like the flags: this moves once per epoch, so reuse stays accurate until three days clear a real epoch.
const MAX_NET_APY_REUSE: Duration = Duration::from_secs(3 * 24 * 3600);

/// A broken apy-api must not stop the validators cache refreshing, so it degrades to reusing and then to serving nothing.
fn resolve_net_apy(
    fetched: anyhow::Result<HashMap<String, f64>>,
    last: CachedNetApy,
) -> CachedNetApy {
    let reason = match fetched {
        Ok(values) if !values.is_empty() => {
            return CachedNetApy {
                values,
                last_success: Some(SystemTime::now()),
            }
        }
        Ok(_) => "apy-api lists no validator net APY".to_string(),
        Err(err) => format!("Failed to load validator net APY: {err}"),
    };

    if last
        .last_success
        .is_some_and(|at| at.elapsed().is_ok_and(|age| age > MAX_NET_APY_REUSE))
    {
        error!("{reason}; the last known values outlived the epoch they describe, serving none");
        return CachedNetApy::default();
    }

    error!("{reason}; reusing the last known values");
    last
}

fn net_apy_history_epoch_to_fetch(
    cached_epoch: Option<u64>,
    closed_epoch: Option<(u64, DateTime<Utc>)>,
) -> Option<(u64, DateTime<Utc>)> {
    closed_epoch.filter(|(epoch, _)| Some(*epoch) != cached_epoch)
}

// Until the closed epoch's end has a point the cached epoch stays behind, so the next refresh retries.
fn resolve_net_apy_history(
    cached_epoch: Option<u64>,
    (closed_epoch, end_at): (u64, DateTime<Utc>),
    fetched: anyhow::Result<HashMap<String, Vec<(i64, f64)>>>,
) -> Option<CachedNetApyHistory> {
    match fetched {
        Ok(series) => {
            let covered = series
                .values()
                .any(|series| net_apy_at(series, end_at.timestamp()).is_some());
            if !covered {
                warn!("apy-api has no net APY at the end of epoch {closed_epoch} yet");
            }
            Some(CachedNetApyHistory {
                closed_epoch: if covered {
                    Some(closed_epoch)
                } else {
                    cached_epoch
                },
                series,
                last_success: Some(SystemTime::now()),
            })
        }
        Err(err) => {
            error!("Failed to load validator net APY history, keeping the last snapshot: {err}");
            None
        }
    }
}

pub async fn warm_validators_cache(context: &WrappedContext) -> anyhow::Result<()> {
    info!("Loading validators from DB");
    let warmup_timer = Instant::now();

    let cached = context.read().await.cache.per_epoch.clone();

    let refreshed = PerEpochCache::load(&cached).await;
    // BigQuery enrichment is best effort: a BQ outage nulls take rates rather than blocking deploys.
    let (unique_delegators, take_rates) = refreshed
        .as_ref()
        .or(cached.as_ref())
        .map(|c| (c.unique_delegators.clone(), c.take_rates.clone()))
        .unwrap_or_default();

    // Scoped so the guard is released before the awaits below, not held to the end of the call.
    let (
        scoring_url,
        bonds_url,
        apy_url,
        last_flags,
        last_net_apy,
        epoch_take_rates,
        net_apy_history,
        history_net_apy_updated_at,
    ) = {
        let ctx = context.read().await;
        (
            ctx.scoring_url.clone(),
            ctx.validator_bonds_api_url.clone(),
            ctx.apy_api_url.clone(),
            ctx.cache.bond_flags.clone(),
            ctx.cache.net_apy.clone(),
            ctx.cache.epoch_take_rates.clone(),
            ctx.cache.net_apy_history.series.clone(),
            ctx.cache.net_apy_history.last_success,
        )
    };

    let (verified, protected, net_apy) = tokio::join!(
        store::utils::load_verified_validators(&bonds_url),
        store::utils::load_protected_validators(&bonds_url),
        store::utils::load_validator_net_apy(&apy_url),
    );

    let bond_flags = CachedBondFlags {
        verified: resolve_flag("verified", verified, last_flags.verified),
        protected: resolve_flag("protected", protected, last_flags.protected),
    };
    let net_apy = resolve_net_apy(net_apy, last_net_apy);

    let overlays = ValidatorOverlays {
        unique_delegators,
        take_rates,
        net_apy: net_apy.values.clone(),
        verified: bond_flags.verified.vote_accounts.clone(),
        protected: bond_flags.protected.vote_accounts.clone(),
    };

    let vat_minimum_balances = store::utils::load_vat_minimum_balances(
        &context.read().await.psql_client,
        DEFAULT_CACHE_EPOCHS,
    )
    .await?;
    let mut validators = store::utils::load_validators(
        &context.read().await.psql_client,
        scoring_url,
        DEFAULT_CACHE_EPOCHS,
        DEFAULT_COMPUTING_EPOCHS,
        &overlays,
        &vat_minimum_balances,
    )
    .await?;

    // The DB, not the cache, tells a fresh environment from lost data: a cold cache is empty either way.
    if validators.is_empty() {
        let has_rows = store::utils::has_validators(&context.read().await.psql_client).await?;
        anyhow::ensure!(
            !has_rows,
            "validators table has rows but none loaded, keeping the cache untouched"
        );
        warn!("No validators in DB, caching an empty set");
    }

    // The window ends at the newest epoch the validator records report, which is the same epoch the
    // API measures its incident window back from. `cluster_info` can be an epoch ahead or behind it.
    let last_epoch = store::utils::last_reported_epoch(validators.values()).unwrap_or(0);
    let validator_incidents = store::utils::load_validator_incidents(
        &context.read().await.psql_client,
        (last_epoch + 1).saturating_sub(DEFAULT_CACHE_EPOCHS),
        last_epoch,
        &validators,
    )
    .await?;

    let releases = {
        let psql_client = &context.read().await.psql_client;
        let mut latest = ClientReleases::default();
        for release in store::releases::load_releases(psql_client, None, None).await? {
            latest
                .entry(release.client_lineage.to_lowercase())
                .or_insert(ClientRelease {
                    version: release.client_version,
                    released_at: release.released_at,
                    url: release.release_url,
                });
        }
        latest
    };

    // Off the executor thread: walks every cached epoch of every validator.
    let (validators, validator_incidents, validator_groups) =
        tokio::task::spawn_blocking(move || {
            // Initialize incidents with default filters that query params in `/validators` can override
            let filters = IncidentFilters {
                types: Some(DEFAULT_INCIDENT_TYPES.to_vec()),
                ..IncidentFilters::default()
            };
            for (vote_account, record) in validators.iter_mut() {
                record.incidents =
                    validator_incidents.into_response_incidents(vote_account, &filters);
            }
            let mut validator_groups = store::groups::aggregate_all(&validators, &releases);
            validator_groups.history =
                store::groups::aggregate_history(&validators, &epoch_take_rates, &net_apy_history);
            (validators, validator_incidents, validator_groups)
        })
        .await?;

    let vat_verdict_mismatch =
        store::utils::load_vat_verdict_mismatch(&context.read().await.psql_client).await?;
    let validators_len = validators.len();
    {
        // Flags and net APY publish with the records they stamped, so their timestamps cannot outrun them.
        // The group aggregates go with them for the same reason: read from a later refresh they would
        // describe an epoch the validators no longer do.
        let mut ctx = context.write().await;
        if let Some(refreshed) = refreshed {
            ctx.cache.per_epoch = Some(refreshed);
        }
        ctx.cache.bond_flags = bond_flags;
        ctx.cache.net_apy = net_apy;
        ctx.cache.validators = validators;
        ctx.cache.vat_minimum_balances = vat_minimum_balances;
        ctx.cache.validator_incidents = validator_incidents;
        ctx.cache.validator_groups = validator_groups;
        ctx.cache.history_net_apy_updated_at = history_net_apy_updated_at;
        // Inside the commit: a failed warm must not leave the gauge describing unserved records.
        record_inflation_commission_sources(ctx.cache.validators.values());
        record_unhealthy_collectors(ctx.cache.validators.values());
        let (vat_verdict_epoch, current_epoch) = vat_verdict_epochs(ctx.cache.validators.values());
        metrics::VAT_VERDICT_LATEST_EPOCH.set(vat_verdict_epoch);
        metrics::CURRENT_EPOCH.set(current_epoch);
        metrics::VAT_VERDICT_MISMATCH.set(vat_verdict_mismatch);
    }

    info!(
        "Loaded {validators_len} validators to cache in {} ms",
        warmup_timer.elapsed().as_millis()
    );

    Ok(())
}
pub async fn warm_commissions_cache(context: &WrappedContext) -> anyhow::Result<()> {
    info!("Loading commissions from DB");
    let warmup_timer = Instant::now();
    let commissions =
        store::utils::load_commissions(&context.read().await.psql_client, DEFAULT_CACHE_EPOCHS)
            .await?;

    let commissions_len = commissions.len();
    context.write().await.cache.commissions = commissions;
    info!(
        "Loaded {commissions_len} commissions to cache in {} ms",
        warmup_timer.elapsed().as_millis()
    );

    Ok(())
}
pub async fn warm_versions_cache(context: &WrappedContext) -> anyhow::Result<()> {
    info!("Loading versions from DB");
    let warmup_timer = Instant::now();
    let versions =
        store::utils::load_versions(&context.read().await.psql_client, DEFAULT_CACHE_EPOCHS)
            .await?;

    let versions_len = versions.len();
    context.write().await.cache.versions = versions;
    info!(
        "Loaded {versions_len} versions to cache in {} ms",
        warmup_timer.elapsed().as_millis()
    );

    Ok(())
}
pub async fn warm_uptimes_cache(context: &WrappedContext) -> anyhow::Result<()> {
    info!("Loading uptimes from DB");
    let warmup_timer = Instant::now();
    let uptimes =
        store::utils::load_uptimes(&context.read().await.psql_client, DEFAULT_CACHE_EPOCHS).await?;

    let uptimes_len = uptimes.len();
    context.write().await.cache.uptimes = uptimes;
    info!(
        "Loaded {uptimes_len} uptimes to cache in {} ms",
        warmup_timer.elapsed().as_millis()
    );

    Ok(())
}
pub async fn warm_cluster_stats_cache(context: &WrappedContext) -> anyhow::Result<()> {
    info!("Loading cluster_stats from DB");
    let warmup_timer = Instant::now();
    let cluster_stats =
        store::utils::load_cluster_stats(&context.read().await.psql_client, DEFAULT_CACHE_EPOCHS)
            .await?;

    context.write().await.cache.cluster_stats = Some(cluster_stats);
    info!(
        "Loaded cluster_stats to cache in {} ms",
        warmup_timer.elapsed().as_millis()
    );

    Ok(())
}
pub async fn warm_epoch_take_rates_cache(context: &WrappedContext) -> anyhow::Result<()> {
    info!("Loading epoch take rates from DB");
    let warmup_timer = Instant::now();
    let epoch_take_rates = store::take_rates::load_epoch_take_rates(
        &context.read().await.psql_client,
        DEFAULT_CACHE_EPOCHS,
    )
    .await?;

    let take_rates_len = epoch_take_rates.len();
    context.write().await.cache.epoch_take_rates = epoch_take_rates;
    info!(
        "Loaded {take_rates_len} epoch take rates to cache in {} ms",
        warmup_timer.elapsed().as_millis()
    );

    Ok(())
}
pub async fn warm_net_apy_history_cache(context: &WrappedContext) -> anyhow::Result<()> {
    let warmup_timer = Instant::now();
    let closed_epoch =
        store::utils::load_last_closed_epoch(&context.read().await.psql_client).await?;
    let (apy_url, cached_epoch) = {
        let ctx = context.read().await;
        (
            ctx.apy_api_url.clone(),
            ctx.cache.net_apy_history.closed_epoch,
        )
    };
    let Some(closed) = net_apy_history_epoch_to_fetch(cached_epoch, closed_epoch) else {
        info!("Closed epoch unchanged, keeping the cached net APY history");
        return Ok(());
    };

    info!(
        "Loading net APY history from apy-api for closed epoch {}",
        closed.0
    );
    let (vote_accounts, first_start_at) = store::utils::load_net_apy_history_scope(
        &context.read().await.psql_client,
        DEFAULT_CACHE_EPOCHS,
    )
    .await?;
    let fetched = match first_start_at {
        Some(first_start_at) => {
            store::utils::load_validator_net_apy_history(
                &apy_url,
                &vote_accounts,
                first_start_at.timestamp(),
            )
            .await
        }
        None => Err(anyhow::anyhow!("no epoch of the cached window has started")),
    };

    if let Some(history) = resolve_net_apy_history(cached_epoch, closed, fetched) {
        let series_len = history.series.len();
        context.write().await.cache.net_apy_history = history;
        info!(
            "Loaded net APY history of {series_len} validators to cache in {} ms",
            warmup_timer.elapsed().as_millis()
        );
    }

    Ok(())
}
pub async fn warm_scores_cache(context: &WrappedContext) -> anyhow::Result<()> {
    info!("Loading scores from DB");
    let warmup_timer = Instant::now();

    let last_scoring_run =
        store::utils::load_last_scoring_run(&context.read().await.psql_client).await?;
    let scoring_run_id = last_scoring_run.as_ref().map(|run| run.scoring_run_id);
    let cached_scoring_run_id = context
        .read()
        .await
        .cache
        .validators_single_run_scores
        .scoring_run
        .as_ref()
        .map(|run| run.scoring_run_id);

    // The id is a max over the whole table, so a run backfilling an older epoch bumps it too.
    if scoring_run_id.is_some() && scoring_run_id == cached_scoring_run_id {
        info!("Scoring run unchanged, keeping the cached scores");
        return Ok(());
    }

    let scores = match &last_scoring_run {
        Some(scoring_run) => {
            store::utils::load_scores(
                &context.read().await.psql_client,
                scoring_run.scoring_run_id,
            )
            .await?
        }
        None => Default::default(),
    };
    let multi_run_scores =
        store::scoring::load_all_scores(&context.read().await.psql_client).await?;

    let multi_run_scoring_runs =
        store::scoring::load_scoring_runs(&context.read().await.psql_client).await?;

    let scores_len = scores.len();
    let multi_run_scores_len: usize = multi_run_scores.values().map(|v| v.len()).sum();

    // One guard for both: the step is cancellable at every await, and a torn publish would mix two runs.
    {
        let mut ctx = context.write().await;
        ctx.cache.validators_single_run_scores = CachedSingleRunScores {
            scoring_run: last_scoring_run,
            scores,
        };
        ctx.cache.validators_multi_run_scores = CachedMultiRunScores {
            scoring_runs: Some(multi_run_scoring_runs),
            scores: multi_run_scores,
        };
    }
    info!(
        "Loaded {} single run scores to cache in {} ms",
        scores_len,
        warmup_timer.elapsed().as_millis()
    );
    info!(
        "Loaded {} multiple run scores to cache in {} ms",
        multi_run_scores_len,
        warmup_timer.elapsed().as_millis()
    );

    Ok(())
}

// Refreshed with the caches so a stalled auction import can page.
pub async fn refresh_blacklist_status(context: &WrappedContext) -> anyhow::Result<()> {
    let context = context.read().await;
    let lag = store::blacklist::db::import_lag_epochs(&context.psql_client).await?;
    metrics::BLACKLIST_IMPORT_LAG_EPOCHS.set(lag.try_into()?);
    Ok(())
}

type WarmFuture<'a> = Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'a>>;
type WarmStep = (&'static str, fn(&WrappedContext) -> WarmFuture<'_>);

fn warm_steps() -> [WarmStep; WARM_STEPS] {
    [
        ("scores", |c| Box::pin(warm_scores_cache(c))),
        ("versions", |c| Box::pin(warm_versions_cache(c))),
        ("commissions", |c| Box::pin(warm_commissions_cache(c))),
        ("uptimes", |c| Box::pin(warm_uptimes_cache(c))),
        ("cluster_stats", |c| Box::pin(warm_cluster_stats_cache(c))),
        ("epoch_take_rates", |c| {
            Box::pin(warm_epoch_take_rates_cache(c))
        }),
        ("net_apy_history", |c| {
            Box::pin(warm_net_apy_history_cache(c))
        }),
        ("validators", |c| Box::pin(warm_validators_cache(c))),
        ("blacklist_status", |c| {
            Box::pin(refresh_blacklist_status(c))
        }),
    ]
}

fn cold_start_complete(pending: &[bool]) -> bool {
    pending.iter().all(|step| !step)
}

fn next_retry_s(current: u64) -> u64 {
    current.saturating_mul(2).min(CACHE_WARMUP_TIME_S)
}

fn seconds_until_next_window() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    CACHE_WARMUP_TIME_S - now.as_secs() % CACHE_WARMUP_TIME_S
}

/// Neither an epoch-close source nor an advertised rate: nothing left to read.
const COMMISSION_SOURCE_NONE: &str = "none";
/// No epoch-close source yet, but the open epoch's snapshot carries a rate.
const COMMISSION_SOURCE_ADVERTISED: &str = "advertised";
/// A `commission_effective_source` this build does not know, folded in rather than labelled with itself.
const COMMISSION_SOURCE_UNKNOWN: &str = "unknown";

/// The label set is closed so that every series can be reset on every refresh; a free-text column value would otherwise mint a series nothing ever zeroes again.
const COMMISSION_SOURCES: [&str; 5] = [
    store::dto::COMMISSION_EFFECTIVE_SOURCE_REWARD_ROW,
    store::dto::COMMISSION_EFFECTIVE_SOURCE_VOTE_STATE,
    COMMISSION_SOURCE_ADVERTISED,
    COMMISSION_SOURCE_NONE,
    COMMISSION_SOURCE_UNKNOWN,
];

fn commission_source_label(source: Option<&str>, has_advertised: bool) -> &'static str {
    match source {
        Some(source) => COMMISSION_SOURCES
            .into_iter()
            .find(|known| *known == source)
            .unwrap_or(COMMISSION_SOURCE_UNKNOWN),
        None if has_advertised => COMMISSION_SOURCE_ADVERTISED,
        None => COMMISSION_SOURCE_NONE,
    }
}

// Every series is set on every refresh, so an alert reads a resolved fleet as 0, not as gone.
fn record_inflation_commission_sources<'a>(
    validators: impl Iterator<Item = &'a store::dto::ValidatorRecord>,
) {
    let mut counts: HashMap<&str, i64> = COMMISSION_SOURCES
        .into_iter()
        .map(|source| (source, 0))
        .collect();
    for record in validators {
        let label = commission_source_label(
            record.commission_effective_source.as_deref(),
            record.commission_advertised.is_some(),
        );
        *counts.entry(label).or_insert(0) += 1;
    }
    for (source, count) in counts {
        metrics::VALIDATOR_INFLATION_COMMISSION_SOURCE
            .with_label_values(&[source])
            .set(count);
    }
}

const COLLECTOR_KIND_INFLATION_REWARDS: &str = "inflation_rewards";
const COLLECTOR_KIND_BLOCK_REVENUE: &str = "block_revenue";

// A validator gone from the newest epoch keeps its last flag, which no later check can clear.
fn record_unhealthy_collectors<'a>(
    validators: impl Iterator<Item = &'a store::dto::ValidatorRecord>,
) {
    let (mut inflation_rewards, mut block_revenue) = (0, 0);
    for record in validators.filter(|record| record.has_last_epoch_stats) {
        if record.inflation_rewards_collector_healthy == Some(false) {
            inflation_rewards += 1;
        }
        if record.block_revenue_collector_healthy == Some(false) {
            block_revenue += 1;
        }
    }
    for (kind, count) in [
        (COLLECTOR_KIND_INFLATION_REWARDS, inflation_rewards),
        (COLLECTOR_KIND_BLOCK_REVENUE, block_revenue),
    ] {
        metrics::VALIDATOR_UNHEALTHY_COLLECTOR
            .with_label_values(&[kind])
            .set(count);
    }
}

/// (newest epoch with a chain VAT verdict, newest epoch), each 0 when the cache holds none.
fn vat_verdict_epochs<'a>(
    validators: impl Iterator<Item = &'a store::dto::ValidatorRecord>,
) -> (i64, i64) {
    let (mut verdict_epoch, mut current_epoch) = (0, 0);
    for stats in validators.flat_map(|record| record.epoch_stats.iter()) {
        let epoch = stats.epoch as i64;
        current_epoch = current_epoch.max(epoch);
        if stats.vat_admitted.is_some() {
            verdict_epoch = verdict_epoch.max(epoch);
        }
    }
    (verdict_epoch, current_epoch)
}

// Zero, not absent: an unregistered series makes a cache that never loaded invisible to a staleness alert.
fn init_success_metrics(steps: &[WarmStep]) {
    for (name, _) in steps {
        metrics::CACHE_LAST_SUCCESS_SECONDS
            .with_label_values(&[name])
            .set(0);
    }
    metrics::VAT_VERDICT_MISMATCH.set(0);
    metrics::VAT_VERDICT_LATEST_EPOCH.set(0);
    metrics::CURRENT_EPOCH.set(0);
}

fn record_success(name: &str) {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    metrics::CACHE_LAST_SUCCESS_SECONDS
        .with_label_values(&[name])
        .set(now.as_secs() as i64);
}

async fn warm_pending(context: &WrappedContext, steps: &[WarmStep], pending: &mut [bool]) {
    for (index, (name, warm)) in steps.iter().enumerate() {
        if !pending[index] {
            continue;
        }
        match timeout(Duration::from_secs(WARM_STEP_TIMEOUT_S), warm(context)).await {
            Ok(Ok(())) => {
                pending[index] = false;
                record_success(name);
            }
            Ok(Err(err)) => error!("Failed to update the {name}: {err:?}"),
            Err(_) => error!("Gave up on the {name} after {WARM_STEP_TIMEOUT_S} s"),
        }
    }
}

pub fn spawn_cache_warmer(context: WrappedContext, ready: ReadyFlag) {
    tokio::spawn(async move {
        let warmer = tokio::spawn(async move {
            let steps = warm_steps();
            init_success_metrics(&steps);
            let mut pending = [true; WARM_STEPS];
            let mut retry_s = CACHE_RETRY_TIME_S;

            loop {
                info!("Warming up the cache");
                warm_pending(&context, &steps, &mut pending).await;

                // Fast retry only while cold and only for missing steps: a warm pod must not amplify load.
                if !ready.is_ready() {
                    if cold_start_complete(&pending) {
                        info!("Cache is warm, reporting ready");
                        ready.mark_ready();
                    } else {
                        info!("Cache warmup incomplete, retrying in {retry_s} s");
                        sleep(Duration::from_secs(retry_s)).await;
                        retry_s = next_retry_s(retry_s);
                        continue;
                    }
                }

                pending = [true; WARM_STEPS];
                sleep(Duration::from_secs(seconds_until_next_window())).await;
            }
        });

        // Neither probe can observe a stopped warmer, so only process death sheds the frozen cache.
        if let Err(err) = warmer.await {
            error!("Cache warmer stopped unexpectedly: {err}");
            std::process::exit(1);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flag(vote_accounts: &[&str], consecutive_fallbacks: u32) -> CachedFlag {
        CachedFlag {
            vote_accounts: vote_accounts.iter().map(|v| v.to_string()).collect(),
            consecutive_fallbacks,
            last_success: None,
        }
    }

    #[test]
    fn slot_time_stats_follow_the_epoch_window_of_the_other_series() {
        let stats: Vec<_> = [1108, 1107, 1105]
            .map(|epoch| SlotTimeStats {
                epoch,
                slot_duration_median_ms: 200.0,
            })
            .to_vec();
        let window = |last_epoch, epochs| -> Vec<u64> {
            slot_time_window(&stats, last_epoch, epochs)
                .iter()
                .map(|stats| stats.epoch)
                .collect()
        };

        assert_eq!(window(Some(1109), 0), Vec::<u64>::new());
        assert_eq!(window(Some(1109), 1), Vec::<u64>::new());
        assert_eq!(window(Some(1109), 2), vec![1108]);
        assert_eq!(window(Some(1109), 3), vec![1108, 1107]);
        assert_eq!(window(Some(1109), 5), vec![1108, 1107, 1105]);
        assert_eq!(window(Some(1109), usize::MAX), vec![1108, 1107, 1105]);
        assert_eq!(window(Some(1107), 1), vec![1107]);
        assert_eq!(window(Some(1107), 3), vec![1107, 1105]);
        assert_eq!(window(None, 5), Vec::<u64>::new());
    }

    #[test]
    fn a_successful_answer_stamps_the_fetch_time() {
        let resolved = resolve_flag(
            "protected",
            Ok(HashSet::from(["voteTwo".to_string()])),
            flag(&["voteOne"], 2),
        );

        assert_eq!(
            resolved.vote_accounts,
            HashSet::from(["voteTwo".to_string()])
        );
        assert_eq!(resolved.consecutive_fallbacks, 0);
        assert!(
            resolved.last_success.is_some(),
            "consumers read this to tell a reused list from a fresh one"
        );
    }

    #[test]
    fn an_empty_answer_holds_the_last_known_list_until_it_repeats() {
        let resolved = resolve_flag("protected", Ok(HashSet::new()), flag(&["voteOne"], 1));

        assert_eq!(
            resolved.vote_accounts,
            flag(&["voteOne"], 0).vote_accounts,
            "one empty answer is more likely an upstream fault than the truth"
        );
        assert_eq!(resolved.consecutive_fallbacks, 2);
    }

    #[test]
    fn an_empty_answer_that_survives_the_bound_becomes_the_answer() {
        let resolved = resolve_flag(
            "protected",
            Ok(HashSet::new()),
            flag(&["voteOne"], MAX_FLAG_FALLBACK_CYCLES - 1),
        );

        assert!(
            resolved.vote_accounts.is_empty(),
            "upstream saying nobody is protected has to reach the records eventually"
        );
        assert_eq!(resolved.consecutive_fallbacks, 0);
        assert!(resolved.last_success.is_some());
    }

    #[test]
    fn an_empty_answer_on_a_cold_start_is_taken_at_face_value() {
        let resolved = resolve_flag("protected", Ok(HashSet::new()), CachedFlag::default());

        assert!(
            resolved.vote_accounts.is_empty(),
            "there is no list to protect, and refusing would strand every cached endpoint"
        );
        assert!(resolved.last_success.is_some());
    }

    #[test]
    fn a_fetch_failure_reuses_the_last_known_list_and_keeps_its_fetch_time() {
        let fetched_at = SystemTime::now();
        let resolved = resolve_flag(
            "protected",
            Err(anyhow::anyhow!("bonds api down")),
            CachedFlag {
                last_success: Some(fetched_at),
                ..flag(&["voteOne"], 1)
            },
        );

        assert_eq!(resolved.vote_accounts, flag(&["voteOne"], 0).vote_accounts);
        assert_eq!(resolved.consecutive_fallbacks, 2);
        assert_eq!(
            resolved.last_success,
            Some(fetched_at),
            "a reused list has to keep reporting when upstream last answered"
        );
    }

    #[test]
    fn a_fetch_failure_with_nothing_to_reuse_reports_unknown() {
        let resolved = resolve_flag(
            "protected",
            Err(anyhow::anyhow!("bonds api down")),
            CachedFlag::default(),
        );

        assert!(resolved.vote_accounts.is_empty());
        assert!(
            resolved.last_success.is_none(),
            "a cold process has no list to fall back to, and must not claim upstream answered"
        );
    }

    #[test]
    fn the_fallback_is_bounded() {
        let resolved = resolve_flag(
            "protected",
            Err(anyhow::anyhow!("bonds api down")),
            flag(&["voteOne"], MAX_FLAG_FALLBACK_CYCLES - 1),
        );

        assert!(
            resolved.vote_accounts.is_empty(),
            "a permanently broken upstream has to surface instead of freezing the list"
        );
        assert!(
            resolved.last_success.is_none(),
            "dropping the list without dropping its fetch time would read as a fresh empty list"
        );
    }

    fn net_apy(values: &[(&str, f64)], fetched_at: Option<SystemTime>) -> CachedNetApy {
        CachedNetApy {
            values: values
                .iter()
                .map(|(vote_account, apy)| (vote_account.to_string(), *apy))
                .collect(),
            last_success: fetched_at,
        }
    }

    #[test]
    fn a_successful_net_apy_answer_replaces_the_values_and_stamps_the_fetch_time() {
        let resolved = resolve_net_apy(
            Ok(HashMap::from([("voteTwo".to_string(), 0.09)])),
            net_apy(&[("voteOne", 0.07)], Some(SystemTime::now())),
        );

        assert_eq!(
            resolved.values,
            HashMap::from([("voteTwo".to_string(), 0.09)])
        );
        assert!(
            resolved.last_success.is_some(),
            "consumers read this to tell a reused map from a fresh one"
        );
    }

    #[test]
    fn an_empty_net_apy_answer_reuses_the_last_known_values() {
        let fetched_at = SystemTime::now();
        let resolved = resolve_net_apy(
            Ok(HashMap::new()),
            net_apy(&[("voteOne", 0.07)], Some(fetched_at)),
        );

        assert_eq!(
            resolved.values,
            HashMap::from([("voteOne".to_string(), 0.07)]),
            "apy-api knowing nobody is more likely an upstream fault than the truth"
        );
        assert_eq!(
            resolved.last_success,
            Some(fetched_at),
            "a reused map has to keep reporting when upstream last answered"
        );
    }

    #[test]
    fn a_net_apy_fetch_failure_reuses_the_last_known_values_and_keeps_its_fetch_time() {
        let fetched_at = SystemTime::now();
        let resolved = resolve_net_apy(
            Err(anyhow::anyhow!("apy api down")),
            net_apy(&[("voteOne", 0.07)], Some(fetched_at)),
        );

        assert_eq!(
            resolved.values,
            HashMap::from([("voteOne".to_string(), 0.07)])
        );
        assert_eq!(resolved.last_success, Some(fetched_at));
    }

    #[test]
    fn a_net_apy_fetch_failure_on_a_cold_start_serves_no_values_instead_of_failing() {
        let resolved = resolve_net_apy(
            Err(anyhow::anyhow!("apy api down")),
            CachedNetApy::default(),
        );

        assert!(resolved.values.is_empty());
        assert_eq!(
            resolved.last_success, None,
            "a cold process must report null rather than a fetch time it never had"
        );
    }

    #[test]
    fn net_apy_values_that_outlived_the_reuse_bound_are_dropped() {
        let resolved = resolve_net_apy(
            Err(anyhow::anyhow!("apy api down")),
            net_apy(
                &[("voteOne", 0.07)],
                Some(SystemTime::now() - MAX_NET_APY_REUSE - Duration::from_secs(60)),
            ),
        );

        assert!(
            resolved.values.is_empty(),
            "a permanently broken apy-api has to stop looking like current data"
        );
        assert_eq!(
            resolved.last_success, None,
            "with nothing served there is no fetch time to report"
        );
    }

    #[test]
    fn net_apy_values_inside_the_reuse_bound_survive_the_outage() {
        let fetched_at = SystemTime::now() - MAX_NET_APY_REUSE + Duration::from_secs(60);
        let resolved = resolve_net_apy(
            Err(anyhow::anyhow!("apy api down")),
            net_apy(&[("voteOne", 0.07)], Some(fetched_at)),
        );

        assert_eq!(
            resolved.values,
            HashMap::from([("voteOne".to_string(), 0.07)]),
            "the rolling APY still describes the epoch it was computed for"
        );
        assert_eq!(resolved.last_success, Some(fetched_at));
    }

    fn closed(epoch: u64) -> (u64, DateTime<Utc>) {
        (epoch, DateTime::from_timestamp(1_000_000, 0).unwrap())
    }

    #[test]
    fn net_apy_history_is_fetched_only_when_a_new_epoch_closes() {
        assert_eq!(
            net_apy_history_epoch_to_fetch(Some(900), Some(closed(900))),
            None
        );
        assert_eq!(
            net_apy_history_epoch_to_fetch(Some(900), Some(closed(901))),
            Some(closed(901))
        );
        assert_eq!(
            net_apy_history_epoch_to_fetch(None, Some(closed(901))),
            Some(closed(901)),
            "a cold process fetches the history it never had"
        );
        assert_eq!(
            net_apy_history_epoch_to_fetch(None, None),
            None,
            "with no closed epoch there is no window to ask for"
        );
    }

    #[test]
    fn a_net_apy_history_answer_replaces_the_snapshot_for_its_epoch() {
        let series = HashMap::from([
            ("voteOne".to_string(), vec![(1_000_030, 0.07)]),
            ("voteTwo".to_string(), vec![(800_000, 0.06)]),
        ]);
        let resolved = resolve_net_apy_history(Some(900), closed(901), Ok(series.clone())).unwrap();

        assert_eq!(resolved.closed_epoch, Some(901));
        assert_eq!(resolved.series, series);
        assert!(resolved.last_success.is_some());
    }

    #[test]
    fn a_net_apy_history_without_the_closed_epoch_end_is_fetched_again() {
        let series = HashMap::from([("voteOne".to_string(), vec![(800_000, 0.07)])]);
        let resolved = resolve_net_apy_history(Some(900), closed(901), Ok(series.clone())).unwrap();

        assert_eq!(
            resolved.closed_epoch,
            Some(900),
            "apy-api lags the epoch close, so the epoch stays behind until its end has a point"
        );
        assert_eq!(
            resolved.series, series,
            "the newer points of older epochs are kept"
        );
        assert_eq!(
            net_apy_history_epoch_to_fetch(resolved.closed_epoch, Some(closed(901))),
            Some(closed(901))
        );
    }

    #[test]
    fn a_net_apy_history_failure_keeps_the_last_snapshot() {
        assert!(
            resolve_net_apy_history(Some(900), closed(901), Err(anyhow::anyhow!("apy api down")))
                .is_none(),
            "the cached epoch must stay behind, so the next refresh retries"
        );
    }

    #[test]
    fn cold_start_is_complete_only_when_no_step_is_pending() {
        assert!(cold_start_complete(&[false; WARM_STEPS]));
        assert!(!cold_start_complete(&[true; WARM_STEPS]));
        for index in 0..WARM_STEPS {
            let mut pending = [false; WARM_STEPS];
            pending[index] = true;
            assert!(
                !cold_start_complete(&pending),
                "step {index} pending must not be complete"
            );
        }
    }

    #[test]
    fn retry_backoff_doubles_and_caps_at_the_refresh_interval() {
        assert_eq!(next_retry_s(CACHE_RETRY_TIME_S), 60);
        assert_eq!(next_retry_s(60), 120);
        assert_eq!(next_retry_s(480), CACHE_WARMUP_TIME_S);
        assert_eq!(next_retry_s(CACHE_WARMUP_TIME_S), CACHE_WARMUP_TIME_S);
        assert_eq!(next_retry_s(u64::MAX), CACHE_WARMUP_TIME_S);
    }

    #[test]
    fn every_warm_step_is_named_and_distinct() {
        let names: Vec<_> = warm_steps().iter().map(|(name, _)| *name).collect();
        assert_eq!(names.len(), WARM_STEPS);
        for name in &names {
            assert!(!name.is_empty());
        }
        let mut unique = names.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(
            unique.len(),
            names.len(),
            "duplicate step name in {names:?}"
        );
        for name in &names {
            assert!(
                !name.contains(char::is_whitespace),
                "step name {name:?} is a Prometheus label value, so a selector has to be able to quote it"
            );
        }
    }

    #[test]
    fn every_cache_reports_a_last_success_before_any_step_runs() {
        let steps = warm_steps();
        init_success_metrics(&steps);

        for (name, _) in &steps {
            assert_eq!(
                metrics::CACHE_LAST_SUCCESS_SECONDS
                    .get_metric_with_label_values(&[name])
                    .unwrap()
                    .get(),
                0,
                "a cache that never loaded has to be stale to an alert, not missing from it"
            );
        }
    }

    #[test]
    fn ready_flag_latches_and_is_shared_between_clones() {
        let ready = ReadyFlag::default();
        let clone = ready.clone();
        assert!(!ready.is_ready());
        assert!(!clone.is_ready());

        clone.mark_ready();
        assert!(ready.is_ready());
        assert!(clone.is_ready());
    }

    #[test]
    fn refresh_window_is_within_the_refresh_interval() {
        let seconds = seconds_until_next_window();
        assert!(seconds > 0 && seconds <= CACHE_WARMUP_TIME_S, "{seconds}");
    }
}

#[cfg(test)]
mod commission_source_metric_tests {
    use super::*;

    #[test]
    fn an_epoch_close_source_is_reported_as_itself() {
        assert_eq!(
            commission_source_label(
                Some(store::dto::COMMISSION_EFFECTIVE_SOURCE_VOTE_STATE),
                true
            ),
            store::dto::COMMISSION_EFFECTIVE_SOURCE_VOTE_STATE
        );
        assert_eq!(
            commission_source_label(
                Some(store::dto::COMMISSION_EFFECTIVE_SOURCE_REWARD_ROW),
                true
            ),
            store::dto::COMMISSION_EFFECTIVE_SOURCE_REWARD_ROW
        );
    }

    // The fleet-wide state through epoch 1031: no close source, every consumer on the fallback.
    #[test]
    fn a_validator_on_the_advertised_fallback_is_told_apart_from_one_with_nothing() {
        assert_eq!(
            commission_source_label(None, true),
            COMMISSION_SOURCE_ADVERTISED
        );
        assert_eq!(commission_source_label(None, false), COMMISSION_SOURCE_NONE);
    }

    // Only COMMISSION_SOURCES is reset, so a series minted off an unknown source would never clear.
    #[test]
    fn an_unrecognised_source_folds_into_one_that_gets_reset() {
        assert_eq!(
            commission_source_label(Some("backfilled_by_hand"), true),
            COMMISSION_SOURCE_UNKNOWN
        );
        assert!(COMMISSION_SOURCES.contains(&COMMISSION_SOURCE_UNKNOWN));
    }

    #[test]
    fn every_series_reports_a_zero_rather_than_disappearing() {
        record_inflation_commission_sources(std::iter::empty());
        for source in COMMISSION_SOURCES {
            assert_eq!(
                metrics::VALIDATOR_INFLATION_COMMISSION_SOURCE
                    .get_metric_with_label_values(&[source])
                    .unwrap()
                    .get(),
                0,
                "{source} has to be alertable before it ever has a validator in it"
            );
        }
    }
}

#[cfg(test)]
mod unhealthy_collector_metric_tests {
    use super::*;
    use store::dto::ValidatorRecord;

    fn record(inflation: Option<bool>, block: Option<bool>, current: bool) -> ValidatorRecord {
        ValidatorRecord {
            inflation_rewards_collector_healthy: inflation,
            block_revenue_collector_healthy: block,
            has_last_epoch_stats: current,
            ..Default::default()
        }
    }

    fn gauge(kind: &str) -> i64 {
        metrics::VALIDATOR_UNHEALTHY_COLLECTOR
            .get_metric_with_label_values(&[kind])
            .unwrap()
            .get()
    }

    #[test]
    fn counts_only_current_validators_flagged_unhealthy_and_resets_each_refresh() {
        let validators = [
            record(Some(false), Some(false), true),
            record(Some(false), Some(true), true),
            record(None, None, true),
            record(Some(false), Some(false), false),
        ];
        record_unhealthy_collectors(validators.iter());
        assert_eq!(gauge(COLLECTOR_KIND_INFLATION_REWARDS), 2);
        assert_eq!(
            gauge(COLLECTOR_KIND_BLOCK_REVENUE),
            1,
            "an unchecked collector and a validator gone from the newest epoch do not count"
        );

        record_unhealthy_collectors(std::iter::empty());
        assert_eq!(gauge(COLLECTOR_KIND_INFLATION_REWARDS), 0);
        assert_eq!(
            gauge(COLLECTOR_KIND_BLOCK_REVENUE),
            0,
            "a resolved fleet reads 0, so the alert clears"
        );
    }
}

#[cfg(test)]
mod vat_verdict_metric_tests {
    use super::*;
    use store::dto::{ValidatorEpochStats, ValidatorRecord};

    fn record(stats: &[(u64, Option<bool>)]) -> ValidatorRecord {
        ValidatorRecord {
            epoch_stats: stats
                .iter()
                .map(|(epoch, vat_admitted)| ValidatorEpochStats {
                    epoch: *epoch,
                    vat_admitted: *vat_admitted,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn an_empty_cache_reads_zero() {
        assert_eq!(vat_verdict_epochs(std::iter::empty()), (0, 0));
    }

    #[test]
    fn the_verdict_of_the_last_boundary_trails_the_running_epoch_by_one() {
        let validators = [
            record(&[(12, None), (11, Some(true)), (10, Some(false))]),
            record(&[(12, None), (11, None)]),
        ];
        assert_eq!(vat_verdict_epochs(validators.iter()), (11, 12));
    }

    #[test]
    fn a_missing_verdict_leaves_the_older_epoch() {
        let validators = [record(&[(12, None), (11, None), (10, Some(true))])];
        assert_eq!(vat_verdict_epochs(validators.iter()), (10, 12));
    }
}
