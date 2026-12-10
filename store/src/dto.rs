use collect::solana_service::{resolve_client_id, ClientId};
use collect::validators::{ValidatorDataCenter, ValidatorSnapshot};
use collect::validators_block_rewards::ValidatorBlockRewards;
use collect::validators_jito::{
    MevTipDistributionValidatorSnapshot, PriorityFeeDistributionValidatorSnapshot,
};
use collect::validators_performance::ValidatorPerformance;
use jiff::Timestamp;
use rust_decimal::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// `commission_effective` came from the epoch's reward row, the rate the runtime applied.
pub const COMMISSION_EFFECTIVE_SOURCE_REWARD_ROW: &str = "reward_row";
/// `commission_effective` came from vote state sampled at the close of E-2, the state agave's `epoch_stakes(E)` applies, since SIMD-0232 removed the rate from reward rows; a change after E-2's last hourly sample is missed.
pub const COMMISSION_EFFECTIVE_SOURCE_VOTE_STATE: &str = "vote_state";

/// Served instead of null so every consumer has a client name to render.
pub const UNKNOWN_CLIENT_NAME: &str = "Unknown";

// Re-resolved because the stored id is registry-only: without this a client-ids.csv row added later reclassifies nothing already collected.
pub fn effective_client_id(client_id: Option<u16>, client_id_raw: Option<&str>) -> Option<u16> {
    client_id.or_else(|| resolve_client_id(client_id_raw).number())
}

// Gated on both halves of the registry — the CSV names and the vendored groupings — so an id in one but not the other cannot read as half-classified.
fn classified(client_id: Option<u16>) -> Option<ClientId> {
    let client = ClientId::Registered(client_id?);
    (client.name().is_some() && client.label(None).is_some()).then_some(client)
}

pub fn client_name(client_id: Option<u16>) -> String {
    classified(client_id)
        .and_then(|client| client.name())
        .unwrap_or(UNKNOWN_CLIENT_NAME)
        .to_string()
}

pub fn client_label(client_id: Option<u16>, version: Option<&str>) -> String {
    classified(client_id)
        .and_then(|client| client.label(version))
        .unwrap_or_else(|| UNKNOWN_CLIENT_NAME.to_string())
}

pub fn client_vendor(client_id: Option<u16>) -> Option<String> {
    classified(client_id).and_then(|client| client.vendor().map(str::to_string))
}

pub fn client_lineage(client_id: Option<u16>, version: Option<&str>) -> Option<String> {
    classified(client_id).and_then(|client| client.lineage(version).map(str::to_string))
}

/// Whether the registry places the client, so its vendor, lineage and block engine are known.
pub fn client_is_classified(client_id: Option<u16>) -> bool {
    classified(client_id).is_some()
}

/// The block engine the client runs. `None` for a client running on its own, and for an id the
/// registry does not know.
pub fn client_engine(client_id: Option<u16>) -> Option<String> {
    classified(client_id).and_then(|client| client.engine().map(str::to_string))
}

pub struct ValidatorJitoMEVInfo {
    pub vote_account: String,
    pub mev_commission: i32,
    pub epoch: Decimal,
    pub total_epoch_rewards: Option<Decimal>,
    pub claimed_epoch_rewards: Option<Decimal>,
    pub total_epoch_claimants: Option<i32>,
    pub epoch_active_claimants: Option<i32>,
}

impl ValidatorJitoMEVInfo {
    pub fn from_snapshot(v: &MevTipDistributionValidatorSnapshot) -> Self {
        Self {
            vote_account: v.vote_account.clone(),
            mev_commission: v.mev_commission as i32,
            epoch: v.epoch.into(),
            total_epoch_rewards: v.total_epoch_rewards.map(Into::into),
            claimed_epoch_rewards: v.claimed_epoch_rewards.map(Into::into),
            total_epoch_claimants: v.total_epoch_claimants.map(|v| v as i32),
            epoch_active_claimants: v.epoch_active_claimants.map(|v| v as i32),
        }
    }
}

pub struct ValidatorJitoPriorityFeeInfo {
    pub vote_account: String,
    pub priority_commission: i32,
    pub total_lamports_transferred: Decimal,
    pub epoch: Decimal,
    pub total_epoch_rewards: Option<Decimal>,
    pub claimed_epoch_rewards: Option<Decimal>,
    pub total_epoch_claimants: Option<i32>,
    pub epoch_active_claimants: Option<i32>,
}

impl ValidatorJitoPriorityFeeInfo {
    pub fn from_snapshot(v: &PriorityFeeDistributionValidatorSnapshot) -> Self {
        Self {
            vote_account: v.vote_account.clone(),
            priority_commission: v.priority_commission as i32,
            total_lamports_transferred: v.total_lamports_transferred.into(),
            epoch: v.epoch.into(),
            total_epoch_rewards: v.total_epoch_rewards.map(Into::into),
            claimed_epoch_rewards: v.claimed_epoch_rewards.map(Into::into),
            total_epoch_claimants: v.total_epoch_claimants.map(|v| v as i32),
            epoch_active_claimants: v.epoch_active_claimants.map(|v| v as i32),
        }
    }
}

pub struct ValidatorBlockReward {
    pub epoch: Decimal,
    pub identity_account: String,
    pub vote_account: String,
    pub authorized_voter: String,
    pub amount: Decimal,
}

impl ValidatorBlockReward {
    pub fn from_snapshot(reward: &ValidatorBlockRewards, epoch: u64) -> Self {
        Self {
            epoch: epoch.into(),
            identity_account: reward.identity_account.clone(),
            vote_account: reward.vote_account.clone(),
            authorized_voter: reward.authorized_voter.clone(),
            amount: Decimal::from(reward.amount),
        }
    }
}

pub struct CreditsColumns {
    pub credits: Option<Decimal>,
    pub vote_reward_lamports: Option<Decimal>,
}

impl CreditsColumns {
    pub fn from_performance(p: &ValidatorPerformance) -> Self {
        Self {
            credits: p.credits.map(Decimal::from),
            vote_reward_lamports: p.vote_reward_lamports.map(Decimal::from),
        }
    }
}

pub struct Validator {
    pub identity: String,
    pub vote_account: String,
    pub epoch: Decimal,
    pub info_name: Option<String>,
    pub info_url: Option<String>,
    pub info_keybase: Option<String>,
    pub info_icon_url: Option<String>,
    pub node_ip: Option<String>,
    pub dc_coordinates_lat: Option<f64>,
    pub dc_coordinates_lon: Option<f64>,
    pub dc_continent: Option<String>,
    pub dc_country_iso: Option<String>,
    pub dc_country: Option<String>,
    pub dc_city: Option<String>,
    pub dc_asn: Option<i32>,
    pub dc_aso: Option<String>,
    // Whether the whois lookup answered at all, which no single dc_ column can express: every field of a resolved answer is independently optional.
    pub dc_resolved: bool,
    pub commission_max_observed: Option<i32>,
    pub commission_min_observed: Option<i32>,
    pub commission_advertised: Option<i32>,
    pub commission_effective: Option<i32>,
    pub version: Option<String>,
    pub client_id: Option<i32>,
    pub client_id_raw: Option<String>,
    pub feature_set: Option<i64>,
    pub shred_version: Option<i32>,
    pub gossip_port: Option<i32>,
    pub rpc_public: Option<bool>,
    pub pubsub_public: Option<bool>,
    pub activated_stake: Decimal,
    pub marinade_stake: Decimal,
    pub foundation_stake: Decimal,
    pub marinade_native_stake: Decimal,
    pub institutional_stake: Decimal,
    pub direct_stake: Option<Decimal>,
    pub direct_activating_stake: Option<Decimal>,
    pub direct_deactivating_stake: Option<Decimal>,
    pub self_stake: Decimal,
    pub activating_stake: Option<Decimal>,
    pub deactivating_stake: Option<Decimal>,
    pub superminority: bool,
    pub stake_to_become_superminority: Decimal,
    pub credits: CreditsColumns,
    pub leader_slots: Decimal,
    pub blocks_produced: Decimal,
    pub skip_rate: Option<f64>,
    pub uptime_pct: Option<f64>,
    pub uptime: Option<Decimal>,
    pub downtime: Option<Decimal>,
    pub updated_at: Option<Timestamp>,
    pub inflation_rewards_collector: Option<String>,
    pub block_revenue_collector: Option<String>,
    pub inflation_rewards_commission_bps: Option<i32>,
    pub inflation_rewards_commission_bps_is_v4: Option<bool>,
    pub block_revenue_commission_bps: Option<i32>,
    pub pending_delegator_rewards: Option<Decimal>,
    pub inflation_rewards_collector_owner: Option<String>,
    pub inflation_rewards_collector_lamports: Option<Decimal>,
    pub inflation_rewards_collector_healthy: Option<bool>,
    pub block_revenue_collector_owner: Option<String>,
    pub block_revenue_collector_lamports: Option<Decimal>,
    pub block_revenue_collector_healthy: Option<bool>,
    pub vote_account_lamports: Option<Decimal>,
    pub bls_pubkey: Option<String>,
}

impl Validator {
    pub fn new_from_snapshot(v: &ValidatorSnapshot, epoch: u64) -> Self {
        let ValidatorDataCenter {
            coordinates,
            continent,
            country_iso,
            country,
            city,
            asn,
            aso,
        } = v.data_center.clone().unwrap_or_default();

        Self {
            identity: v.identity.clone(),
            vote_account: v.vote_account.clone(),
            epoch: epoch.into(),
            info_name: v.info_name.clone(),
            info_url: v.info_url.clone(),
            info_keybase: v.info_keybase.clone(),
            info_icon_url: v.info_icon_url.clone(),

            node_ip: v.node_ip.clone(),
            dc_coordinates_lon: coordinates.map(|(lon, _)| lon),
            dc_coordinates_lat: coordinates.map(|(_, lat)| lat),
            dc_continent: continent,
            dc_country_iso: country_iso,
            dc_country: country,
            dc_city: city,
            dc_asn: asn.map(|asn| asn as i32),
            dc_aso: aso,
            dc_resolved: v.data_center.is_some(),

            commission_max_observed: None,
            commission_min_observed: None,
            commission_advertised: Some(v.performance.commission as i32),
            commission_effective: None,
            inflation_rewards_collector: v.inflation_rewards_collector.clone(),
            block_revenue_collector: v.block_revenue_collector.clone(),
            inflation_rewards_commission_bps: v.inflation_rewards_commission_bps.map(i32::from),
            inflation_rewards_commission_bps_is_v4: v.inflation_rewards_commission_bps_is_v4,
            block_revenue_commission_bps: v.block_revenue_commission_bps.map(i32::from),
            pending_delegator_rewards: v.pending_delegator_rewards.map(Decimal::from),
            inflation_rewards_collector_owner: v.inflation_rewards_collector_owner.clone(),
            inflation_rewards_collector_lamports: v
                .inflation_rewards_collector_lamports
                .map(Decimal::from),
            inflation_rewards_collector_healthy: v.inflation_rewards_collector_healthy,
            block_revenue_collector_owner: v.block_revenue_collector_owner.clone(),
            block_revenue_collector_lamports: v.block_revenue_collector_lamports.map(Decimal::from),
            block_revenue_collector_healthy: v.block_revenue_collector_healthy,
            vote_account_lamports: v.vote_account_lamports.map(Decimal::from),
            bls_pubkey: v.bls_pubkey.clone(),
            version: v.performance.version.clone(),
            client_id: v.performance.client_id.map(|id| id as i32),
            client_id_raw: v.performance.client_id_raw.clone(),
            feature_set: v.performance.feature_set.map(|f| f as i64),
            shred_version: v.performance.shred_version.map(|s| s as i32),
            gossip_port: v.gossip_port.map(|p| p as i32),
            rpc_public: v.rpc_public,
            pubsub_public: v.pubsub_public,
            activated_stake: v.activated_stake.into(),
            marinade_stake: v.marinade_stake.into(),
            foundation_stake: v.foundation_stake.into(),
            marinade_native_stake: v.marinade_native_stake.into(),
            institutional_stake: v.institutional_stake.into(),
            direct_stake: v.direct_stake.map(Decimal::from),
            direct_activating_stake: v.direct_activating_stake.map(Decimal::from),
            direct_deactivating_stake: v.direct_deactivating_stake.map(Decimal::from),
            self_stake: v.self_stake.into(),
            activating_stake: v.activating_stake.map(Decimal::from),
            deactivating_stake: v.deactivating_stake.map(Decimal::from),
            superminority: v.superminority,
            stake_to_become_superminority: v.stake_to_become_superminority.into(),
            credits: CreditsColumns::from_performance(&v.performance),
            leader_slots: v.performance.leader_slots.into(),
            blocks_produced: v.performance.blocks_produced.into(),
            skip_rate: v.performance.skip_rate,
            uptime_pct: None,
            uptime: None,
            downtime: None,

            updated_at: None,
        }
    }
}

#[derive(Deserialize, Serialize, Debug, Clone, utoipa::ToSchema, Default)]
pub struct ValidatorEpochStats {
    pub epoch: u64,
    #[serde(serialize_with = "marinade_utils::timefmt::serialize_opt_utc")]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub epoch_start_at: Option<Timestamp>,
    #[serde(serialize_with = "marinade_utils::timefmt::serialize_opt_utc")]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub epoch_end_at: Option<Timestamp>,
    /// The epoch's ceiling and floor across every commission sample and the applied rate. Both fold in `commission_effective`, which is a whole-percent projection rounded up from basis points, so either bound can read up to 1pp above the rate actually charged.
    pub commission_max_observed: Option<u8>,
    pub commission_min_observed: Option<u8>,
    pub commission_advertised: Option<u8>,
    pub commission_effective: Option<u8>,
    /// Where `commission_effective` came from: `reward_row` is the rate the runtime told us it applied, `vote_state` is the vote state sampled at the close of epoch E-2, falling back to E-1 and then E as agave does, which is the state the runtime applied to this epoch and what remains since SIMD-0232 removed the rate from the reward rows. Null for an epoch closed before this was recorded, and for a validator with neither source.
    pub commission_effective_source: Option<String>,
    /// Inflation commission in basis points as the vote state carried it. Authoritative where the whole-percent fields are a `div_ceil` projection of it. Set on every vote state version: agave synthesizes `commission * 100` on a pre-v4 account, so this is the rate it applies either way — read `inflation_rewards_commission_bps_is_v4` to tell a rate the validator set in basis points from that projection.
    pub inflation_rewards_commission_bps: Option<i32>,
    /// Whether `inflation_rewards_commission_bps` came from a v4 vote state, where a validator can set a fraction of a percent, rather than being agave's `commission * 100` projection of a whole-percent rate. Null where nothing was sampled.
    pub inflation_rewards_commission_bps_is_v4: Option<bool>,
    /// SIMD-0232 account this validator's inflation commission is paid into. Null on a pre-v4 vote state, where agave has no collector to read and credits the vote account itself — null is not "the vote account", it is "no collector recorded". Sampled from live vote state, so it predicts this epoch's payout, which lands in the first block of the next epoch.
    pub inflation_rewards_collector: Option<String>,
    /// Whether `inflation_rewards_collector` points somewhere other than the vote account, so a consumer need not diff pubkeys. Null on a pre-v4 vote state. Unlike the block-revenue side this does mean a deliberate redirect: a vote account's own address never changes, and the only way to move this collector is the `UpdateCommissionCollector` instruction.
    pub inflation_rewards_collector_redirected: Option<bool>,
    /// How many vote accounts in this epoch name the same `inflation_rewards_collector`, this one included. More than one means the runtime merges their commissions into a single reward row and the per-validator split is not recoverable from the ledger. **Not a relationship between those validators**: SIMD-0232 asks a collector for no signature of its own, so anyone can point a throwaway vote account at somebody else's collector. Never key an identity or an operator grouping on a collector.
    pub inflation_rewards_collector_shared_count: Option<i64>,
    /// Whether `inflation_rewards_collector` passes agave's payout check: a system-owned account other than the incinerator. False means the inflation commission is burned instead of paid. Read before the payout, so it is a prediction. Null on a pre-v4 state, on a collector that is the vote account, and on a missing account, which agave creates only when the payout alone covers rent.
    pub inflation_rewards_collector_healthy: Option<bool>,
    /// SIMD-0232 account this validator's block revenue is paid into. Null on a pre-v4 vote state, where agave credits the leader identity instead. Read from the vote state that built the leader schedule, so a sample taken now predicts the *next* epoch's block revenue, not this one's.
    pub block_revenue_collector: Option<String>,
    /// Whether `block_revenue_collector` still points at the current identity, which is its default. Null on a pre-v4 vote state. False does **not** imply a deliberate redirect: agave stopped re-syncing this field to the identity once SIMD-0232 activated, so changing identity leaves it on the old one.
    pub block_revenue_collector_is_identity: Option<bool>,
    /// How many vote accounts in this epoch name the same `block_revenue_collector`, this one included. Carries the same no-consent caveat as `inflation_rewards_collector_shared_count`, but not its attribution loss: block revenue is deposited per block rather than merged into one epoch reward row.
    pub block_revenue_collector_shared_count: Option<i64>,
    /// The same check as `inflation_rewards_collector_healthy`, for `block_revenue_collector`. False means the block revenue deposited there is burned.
    pub block_revenue_collector_healthy: Option<bool>,
    /// Block-revenue commission in basis points. Inert until SIMD-0123 activates, and 10000 by default on a vote state migrated to v4, which reads as "the validator keeps all of it" rather than as an inflation rate. Null on a pre-v4 vote state.
    pub block_revenue_commission_bps: Option<i32>,
    /// Inflation rewards accrued to this vote account and not yet distributed to its delegators. Null on a pre-v4 vote state.
    pub pending_delegator_rewards: Option<Decimal>,
    /// Balance of the vote account in lamports, from the last snapshot of the epoch. Null on rows stored before DS2 collected it.
    pub vote_account_lamports: Option<Decimal>,
    /// SIMD-0357 forecast for the inflation rewards of the epoch, once Alpenglow is active: the agave VAT filter applied to the last stored rows of the epoch, against `vat_minimum_balances` at the top level of `/validators`. A forecast from the last snapshot, not the verdict of the chain, which is `vat_admitted`. Null when `vote_account_lamports` or the minimum is null.
    pub vat_eligible: Option<bool>,
    /// SIMD-0357 verdict of the chain for the inflation rewards of the epoch: true when the vote account paid the VAT debit in the first block of the next epoch, false when it paid none and has `activated_stake` in the next epoch, the stake agave admits on. Null for a vote account that paid no VAT and has no stake or no stored row in the next epoch yet, and until DS2 has stored the verdict.
    pub vat_admitted: Option<bool>,
    /// Base58 compressed BLS key of the vote account. Null in epochs before Alpenglow.
    pub bls_pubkey: Option<String>,
    /// The first SIMD-0357 check that fails: `no_bls_key`, `no_stake`, `low_balance` or `below_cutoff` (outside the top 2000 by stake, ties at the cut-off included). Null when admitted or when `vat_eligible` is null.
    pub vat_rejection_reason: Option<String>,
    /// Whole epochs of VAT the vote account pays before its balance falls below rent: `(vote_account_lamports - pending_delegator_rewards - rent) / VAT`, at the VAT of the next epoch. A vote account at 0% commission or with an external inflation collector gets no lamports under Alpenglow, so this counts down by 1 each epoch. Null when the `cluster_info` of the epoch has no VAT.
    pub vat_runway_epochs: Option<Decimal>,
    pub version: Option<String>,
    pub mev_commission_bps: Option<i32>,
    pub priority_commission_bps: Option<i32>,
    pub dc_asn: Option<i32>,
    pub dc_aso: Option<String>,
    pub dc_city: Option<String>,
    pub dc_country: Option<String>,
    /// Numeric Solana Foundation client id decoded from `client_id_raw`; null when the answering RPC rendered a name absent from our registry. `client_vendor` and `client_lineage` are derived from it, but stay null for an id the registry does not know.
    pub client_id: Option<u16>,
    /// Client name to display, never null: the Solana Foundation registry name of `client_id`, e.g. `Rakurai` or `Agave Bam`, and `Unknown` for a client the registry does not know. See `client_id_raw` for what the node actually reported.
    pub client_name: String,
    /// Client label to display, never null: the lineage, plus the vendor's modification of it when there is one, e.g. `Agave + JitoBAM` or `Frankendancer`. `Unknown` for a client the registry does not know.
    pub client_label: String,
    /// Who ships the binary, derived from `client_id`, collapsing a vendor's per-lineage ids (`HarmonicAgave` + `HarmonicFiredancer` -> `harmonic`).
    pub client_vendor: Option<String>,
    /// Which upstream codebase `client_id` is built from: `agave`, `firedancer`, `frankendancer`, `mithril` or `sig`.
    pub client_lineage: Option<String>,
    /// Literal `getClusterNodes.clientId`, rendered by the answering RPC's own table so the same node may report `Rakurai` or `Unknown(8)`; use `client_id` instead.
    pub client_id_raw: Option<String>,
    pub feature_set: Option<u32>,
    pub shred_version: Option<u16>,
    pub gossip_port: Option<u16>,
    pub rpc_public: Option<bool>,
    pub pubsub_public: Option<bool>,
    pub activated_stake: Decimal,
    pub marinade_stake: Decimal,
    pub foundation_stake: Decimal,
    pub marinade_native_stake: Decimal,
    pub institutional_stake: Decimal,
    pub direct_stake: Option<Decimal>,
    pub direct_activating_stake: Option<Decimal>,
    pub direct_deactivating_stake: Option<Decimal>,
    pub self_stake: Decimal,
    pub superminority: bool,
    pub stake_to_become_superminority: Decimal,
    /// Tower vote credits. Null in an Alpenglow epoch after the migration epoch, and when the collector found no credits.
    pub credits: Option<u64>,
    /// Null before Alpenglow.
    pub vote_reward_lamports: Option<u64>,
    /// Alpenglow reward-committee stake: prior epoch's `activated_stake`. Null if none or no data.
    pub epoch_stake: Option<Decimal>,
    pub leader_slots: u64,
    pub blocks_produced: u64,
    pub skip_rate: Option<f64>,
    /// Median slot duration of the validator in the epoch, in ms, from Trillium. Null when Trillium has no row for it.
    pub slot_duration_median_ms: Option<f64>,
    pub uptime_pct: Option<f64>,
    pub uptime: Option<u64>,
    pub downtime: Option<u64>,
    pub apr: Option<f64>,
    pub apy: Option<f64>,
    pub score: Option<f64>,
    pub rank_score: Option<usize>,
    pub rank_activated_stake: Option<usize>,
    pub rank_apy: Option<usize>,
}

#[derive(Deserialize, Serialize, Debug, Clone, utoipa::ToSchema, Default)]
pub struct ValidatorRecord {
    pub identity: String,
    pub vote_account: String,
    pub start_epoch: u64,
    #[serde(serialize_with = "marinade_utils::timefmt::serialize_opt_utc")]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub start_date: Option<Timestamp>,
    pub info_name: Option<String>,
    pub info_url: Option<String>,
    pub info_keybase: Option<String>,
    pub info_icon_url: Option<String>,
    pub node_ip: Option<String>,
    pub dc_coordinates_lat: Option<f64>,
    pub dc_coordinates_lon: Option<f64>,
    pub dc_continent: Option<String>,
    pub dc_country_iso: Option<String>,
    pub dc_country: Option<String>,
    pub dc_city: Option<String>,
    pub dc_full_city: Option<String>,
    pub dc_asn: Option<i32>,
    pub dc_aso: Option<String>,
    pub dcc_full_city: Option<f64>,
    pub dcc_asn: Option<f64>,
    pub dcc_aso: Option<f64>,
    pub dcc_country: Option<f64>,
    pub commission_max_observed: Option<i32>,
    pub commission_min_observed: Option<i32>,
    pub commission_advertised: Option<i32>,
    pub commission_effective: Option<i32>,
    /// See `ValidatorEpochStats::commission_effective_source`. Projected from the newest closed epoch, alongside `commission_effective` itself.
    pub commission_effective_source: Option<String>,
    /// Basis points behind `commission_effective`, from the same closed epoch; null where that epoch's rate came from a reward row or predates bps sampling.
    pub commission_effective_bps: Option<i32>,
    /// See `ValidatorEpochStats::inflation_rewards_commission_bps`. Read from the newest epoch sampled, which is the open one, as is every vote-state field below it. It therefore does not pair with `commission_effective` above, which is a closed epoch's rate: a validator that moved its commission this epoch reads two different rates here.
    pub inflation_rewards_commission_bps: Option<i32>,
    /// See `ValidatorEpochStats::inflation_rewards_commission_bps_is_v4`.
    pub inflation_rewards_commission_bps_is_v4: Option<bool>,
    /// See `ValidatorEpochStats::inflation_rewards_collector`.
    pub inflation_rewards_collector: Option<String>,
    /// See `ValidatorEpochStats::inflation_rewards_collector_redirected`.
    pub inflation_rewards_collector_redirected: Option<bool>,
    /// See `ValidatorEpochStats::inflation_rewards_collector_shared_count`.
    pub inflation_rewards_collector_shared_count: Option<i64>,
    /// See `ValidatorEpochStats::inflation_rewards_collector_healthy`.
    pub inflation_rewards_collector_healthy: Option<bool>,
    /// See `ValidatorEpochStats::block_revenue_collector`.
    pub block_revenue_collector: Option<String>,
    /// See `ValidatorEpochStats::block_revenue_collector_is_identity`.
    pub block_revenue_collector_is_identity: Option<bool>,
    /// See `ValidatorEpochStats::block_revenue_collector_shared_count`.
    pub block_revenue_collector_shared_count: Option<i64>,
    /// See `ValidatorEpochStats::block_revenue_collector_healthy`.
    pub block_revenue_collector_healthy: Option<bool>,
    /// See `ValidatorEpochStats::block_revenue_commission_bps`.
    pub block_revenue_commission_bps: Option<i32>,
    /// See `ValidatorEpochStats::pending_delegator_rewards`.
    pub pending_delegator_rewards: Option<Decimal>,
    /// See `ValidatorEpochStats::vote_account_lamports`.
    pub vote_account_lamports: Option<Decimal>,
    /// See `ValidatorEpochStats::vat_eligible`.
    pub vat_eligible: Option<bool>,
    /// See `ValidatorEpochStats::bls_pubkey`.
    pub bls_pubkey: Option<String>,
    /// See `ValidatorEpochStats::vat_rejection_reason`.
    pub vat_rejection_reason: Option<String>,
    /// See `ValidatorEpochStats::vat_runway_epochs`.
    pub vat_runway_epochs: Option<Decimal>,
    pub commission_aggregated: Option<i32>,
    pub rugged_commission_occurrences: u64,
    pub rugged_commission: bool,
    pub rugged_commission_info: Vec<RugInfo>,
    pub version: Option<String>,
    /// Numeric Solana Foundation client id decoded from `client_id_raw`; null when the answering RPC rendered a name absent from our registry. `client_vendor` and `client_lineage` are derived from it, but stay null for an id the registry does not know.
    pub client_id: Option<u16>,
    /// Client name to display, never null: the Solana Foundation registry name of `client_id`, e.g. `Rakurai` or `Agave Bam`, and `Unknown` for a client the registry does not know. See `client_id_raw` for what the node actually reported.
    pub client_name: String,
    /// Client label to display, never null: the lineage, plus the vendor's modification of it when there is one, e.g. `Agave + JitoBAM` or `Frankendancer`. `Unknown` for a client the registry does not know.
    pub client_label: String,
    /// Who ships the binary, derived from `client_id`, collapsing a vendor's per-lineage ids (`HarmonicAgave` + `HarmonicFiredancer` -> `harmonic`).
    pub client_vendor: Option<String>,
    /// Which upstream codebase `client_id` is built from: `agave`, `firedancer`, `frankendancer`, `mithril` or `sig`.
    pub client_lineage: Option<String>,
    /// Literal `getClusterNodes.clientId`, rendered by the answering RPC's own table so the same node may report `Rakurai` or `Unknown(8)`; use `client_id` instead.
    pub client_id_raw: Option<String>,
    pub feature_set: Option<u32>,
    pub shred_version: Option<u16>,
    pub gossip_port: Option<u16>,
    pub rpc_public: Option<bool>,
    pub pubsub_public: Option<bool>,
    pub activated_stake: Decimal,
    pub marinade_stake: Decimal,
    pub foundation_stake: Decimal,
    pub marinade_native_stake: Decimal,
    pub institutional_stake: Decimal,
    pub direct_stake: Option<Decimal>,
    pub direct_activating_stake: Option<Decimal>,
    pub direct_deactivating_stake: Option<Decimal>,
    pub self_stake: Decimal,
    pub activating_stake: Option<Decimal>,
    pub deactivating_stake: Option<Decimal>,
    pub superminority: bool,
    /// Tower vote credits. Null in an Alpenglow epoch after the migration epoch, and when the collector found no credits.
    pub credits: Option<u64>,
    /// Null before Alpenglow.
    pub vote_reward_lamports: Option<u64>,
    /// Votes relative to the cluster, 1 = on par. Tower credits over the stake-weighted mean, or under Alpenglow `(reward/w) / (Σreward/Σw)` with `w = stake/S + leader_slots/N`, where `stake` is the `activated_stake` of the previous epoch. Null in the migration epoch and without data.
    pub vote_performance: Option<f64>,
    pub score: Option<f64>,
    pub warnings: Vec<ValidatorWarning>,
    pub epoch_stats: Vec<ValidatorEpochStats>,
    pub epochs_count: u64,
    pub has_last_epoch_stats: bool,
    pub avg_uptime_pct: Option<f64>,
    pub avg_apy: Option<f64>,
    pub unique_delegators: Option<u64>,
    pub avg_take_rate: Option<f64>,
    /// What the validator's current fee settings imply it keeps, as a fraction: its inflation, MEV and block-reward commissions weighted by the cluster reward mix. Forward-looking where `avg_take_rate` measures realized rewards, so two validators on the same fee settings read the same here regardless of size or block-production luck. Taking no commission anywhere floors it at the cluster block share, not at 0, because block rewards go wholly to the producer unless it also shares them through Jito's PriorityFeeDistribution. The inflation commission is the worse of `commission_max_observed` and `commission_advertised`, so a validator that only advertises a low rate early in the epoch reads at the rate it actually charges. Null for a validator whose commission is unknown on both.
    pub expected_take_rate: Option<f64>,
    /// Latest point of the apy-api 14-day rolling staker APY, a fraction like `avg_apy` but MEV-inclusive where `avg_apy` is inflation-only. Null for a validator apy-api has no rewards data for.
    pub net_apy: Option<f64>,
    pub incidents: Vec<IncidentRecord>,
    /// Node operator from the operators CSV; null for a vote account the file does not list.
    #[serde(default)]
    pub operator: Option<String>,
    /// Stake gained since the epoch the group rows measure their own 7-day delta against, so the two
    /// reconcile. Null when history does not reach back that far.
    #[serde(default)]
    pub stake_delta_7d: Option<Decimal>,
    #[serde(default)]
    pub stake_delta_30d: Option<Decimal>,
    #[serde(default)]
    pub verified: bool,
    /// As listed by the validator-bonds `/validators/protected` endpoint, which owns the rule.
    #[serde(default)]
    pub protected: bool,
}

impl ValidatorRecord {
    pub fn vote_reward_per_stake(&self) -> Option<Decimal> {
        let lamports = self.vote_reward_lamports?;
        // The first entry is the epoch of `vote_reward_lamports`
        let epoch_stake = self.epoch_stats.first()?.epoch_stake?;
        (!epoch_stake.is_zero()).then(|| Decimal::from(lamports) / epoch_stake)
    }
}

#[derive(Deserialize, Serialize, Debug, Clone, utoipa::ToSchema)]
pub struct UptimeRecord {
    pub epoch: u64,
    #[serde(serialize_with = "marinade_utils::timefmt::serialize_utc")]
    #[schema(value_type = String, format = DateTime)]
    pub epoch_start_at: Timestamp,
    #[serde(serialize_with = "marinade_utils::timefmt::serialize_utc")]
    #[schema(value_type = String, format = DateTime)]
    pub epoch_end_at: Timestamp,
    pub status: String,
    #[serde(serialize_with = "marinade_utils::timefmt::serialize_utc")]
    #[schema(value_type = String, format = DateTime)]
    pub start_at: Timestamp,
    #[serde(serialize_with = "marinade_utils::timefmt::serialize_utc")]
    #[schema(value_type = String, format = DateTime)]
    pub end_at: Timestamp,
}

/// One incident on a validator. `incident_type` says which kind, and which fields are present.
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, utoipa::ToSchema)]
#[serde(tag = "incident_type")]
pub enum IncidentRecord {
    /// One DOWN interval from the uptimes table.
    Downtime {
        epoch: u64,
        #[serde(serialize_with = "marinade_utils::timefmt::serialize_utc")]
        #[schema(value_type = String, format = DateTime)]
        start_at: Timestamp,
        #[serde(serialize_with = "marinade_utils::timefmt::serialize_utc")]
        #[schema(value_type = String, format = DateTime)]
        end_at: Timestamp,
        downtime_seconds: u64,
        /// The epoch's block production, whenever there was any to measure. Breach or not: this
        /// record exists because the validator went down, and these are the numbers alongside it.
        #[serde(default)]
        block_production: Option<BlockProductionDetail>,
    },
    /// A closed epoch the validator was up for but produced too few of its leader slots in.
    BlockProduction {
        epoch: u64,
        #[serde(serialize_with = "marinade_utils::timefmt::serialize_utc")]
        #[schema(value_type = String, format = DateTime)]
        epoch_start_at: Timestamp,
        #[serde(serialize_with = "marinade_utils::timefmt::serialize_utc")]
        #[schema(value_type = String, format = DateTime)]
        epoch_end_at: Timestamp,
        block_production: BlockProductionDetail,
    },
    /// An epoch the validator raised its inflation commission in, to
    /// [`crate::incidents::COMMISSION_SPIKE_THRESHOLD_PERCENTAGE`] or above.
    /// Excludes MEV and block-revenue commissions.
    CommissionSpike {
        epoch: u64,
        commission_before: u8,
        /// 90 or above.
        commission_after: u8,
        /// When the raised rate was first sampled.
        #[serde(serialize_with = "marinade_utils::timefmt::serialize_utc")]
        #[schema(value_type = String, format = DateTime)]
        changed_at: Timestamp,
        epoch_slot: u64,
    },
    /// A run of epochs with a 30-day sandwich rate far above the cluster median. The numbers
    /// below come from `peak_epoch`.
    Sandwich {
        first_epoch: u64,
        last_epoch: u64,
        #[serde(serialize_with = "marinade_utils::timefmt::serialize_utc")]
        #[schema(value_type = String, format = DateTime)]
        epoch_start_at: Timestamp,
        #[serde(serialize_with = "marinade_utils::timefmt::serialize_utc")]
        #[schema(value_type = String, format = DateTime)]
        epoch_end_at: Timestamp,
        peak_epoch: u64,
        /// Blocks over the 30-day window the rate is measured on, not over the epoch.
        blocks_produced: u64,
        blocks_with_sandwiches: u64,
        /// Percent, one decimal.
        sandwich_rate_30d: f64,
        /// Null before epoch 820: upstream published only the 30d rate then.
        sandwich_rate_60d: Option<f64>,
        /// Percent.
        cluster_median_rate: f64,
        /// The bar `sandwich_rate_30d` had to clear, in percent.
        threshold: f64,
    },
    /// Measured against adoption in the same lineage, not the floors `/releases` publishes.
    RunningLateClientVersion {
        epoch: u64,
        #[serde(serialize_with = "marinade_utils::timefmt::serialize_utc")]
        #[schema(value_type = String, format = DateTime)]
        epoch_start_at: Timestamp,
        #[serde(serialize_with = "marinade_utils::timefmt::serialize_utc")]
        #[schema(value_type = String, format = DateTime)]
        epoch_end_at: Timestamp,
        version: String,
        /// `agave`, `frankendancer`, `firedancer`, `mithril` or `sig`.
        client_lineage: String,
        /// Share of the lineage's stake on a strictly newer version, as a fraction.
        newer_stake_share: f64,
        /// Every version above this one, newest first. The shares sum to `newer_stake_share`.
        newer_version_stake_shares: Vec<VersionStakeShare>,
    },
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, utoipa::ToSchema)]
pub struct VersionStakeShare {
    pub version: String,
    /// Share of the lineage's stake in that epoch, as a fraction.
    pub share: f64,
}

/// What a validator produced of its leader slots in one epoch, and the bar it was held to.
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, utoipa::ToSchema)]
pub struct BlockProductionDetail {
    pub leader_slots: u64,
    pub blocks_produced: u64,
    pub missed_slots: u64,
    /// `missed_slots / leader_slots`, as a fraction.
    pub skip_rate: f64,
    /// The epoch's cluster-wide skip rate, over the validators that were evaluable that epoch.
    pub cluster_skip_rate: f64,
    /// The bar `skip_rate` had to clear that epoch, as a fraction.
    pub threshold: f64,
    /// Whether these numbers count as an incident.
    /// Affected by query params `min_incident_missed_slots` and `min_incident_leader_slots`.
    pub counts_as_incident: bool,
}

impl IncidentRecord {
    /// The epoch the incident starts in.
    pub fn epoch(&self) -> u64 {
        match self {
            Self::Downtime { epoch, .. }
            | Self::BlockProduction { epoch, .. }
            | Self::CommissionSpike { epoch, .. }
            | Self::RunningLateClientVersion { epoch, .. } => *epoch,
            Self::Sandwich { first_epoch, .. } => *first_epoch,
        }
    }

    /// When the incident started, for ordering: a downtime interval when it went down, a block
    /// production or sandwich epoch when the epoch began, a commission spike when the raise was
    /// sampled.
    pub fn started_at(&self) -> Timestamp {
        match self {
            Self::Downtime { start_at, .. } => *start_at,
            Self::BlockProduction { epoch_start_at, .. } => *epoch_start_at,
            Self::CommissionSpike { changed_at, .. } => *changed_at,
            Self::RunningLateClientVersion { epoch_start_at, .. } => *epoch_start_at,
            Self::Sandwich { epoch_start_at, .. } => *epoch_start_at,
        }
    }
}

#[derive(Deserialize, Serialize, Debug, Clone, utoipa::ToSchema)]
pub struct JitoMevRecord {
    pub epoch: Decimal,
    pub vote_account: String,
    pub mev_commission_bps: i32,
}

#[derive(Deserialize, Serialize, Debug, Clone, utoipa::ToSchema)]
pub struct JitoPriorityFeeRecord {
    pub epoch: Decimal,
    pub priority_commission_bps: i32,
    pub vote_account: String,
    pub total_lamports_transferred: u64,
}

#[derive(Deserialize, Serialize, Debug, Clone, utoipa::ToSchema)]
pub struct JitoRecord {
    pub epoch: Decimal,
    pub vote_account: String,
    pub mev_commission_bps: Option<i32>,
    pub priority_commission_bps: Option<i32>,
    pub priority_total_lamports_transferred: Option<u64>,
}

#[derive(Deserialize, Serialize, Debug, Clone, utoipa::ToSchema)]
pub struct ValidatorBlockRewardsRecord {
    pub epoch: u64,
    pub identity_account: String,
    pub vote_account: String,
    pub authorized_voter: String,
    pub amount: Decimal,
}

#[derive(Deserialize, Serialize, Debug, Clone, utoipa::ToSchema)]
pub struct VersionRecord {
    pub epoch: u64,
    pub version: Option<String>,
    /// Numeric Solana Foundation client id decoded from `client_id_raw`; null when the answering RPC rendered a name absent from our registry. `client_vendor` and `client_lineage` are derived from it, but stay null for an id the registry does not know.
    pub client_id: Option<u16>,
    /// Client name to display, never null: the Solana Foundation registry name of `client_id`, e.g. `Rakurai` or `Agave Bam`, and `Unknown` for a client the registry does not know. See `client_id_raw` for what the node actually reported.
    pub client_name: String,
    /// Client label to display, never null: the lineage, plus the vendor's modification of it when there is one, e.g. `Agave + JitoBAM` or `Frankendancer`. `Unknown` for a client the registry does not know.
    pub client_label: String,
    /// Who ships the binary, derived from `client_id`, collapsing a vendor's per-lineage ids (`HarmonicAgave` + `HarmonicFiredancer` -> `harmonic`).
    pub client_vendor: Option<String>,
    /// Which upstream codebase `client_id` is built from: `agave`, `firedancer`, `frankendancer`, `mithril` or `sig`.
    pub client_lineage: Option<String>,
    /// Literal `getClusterNodes.clientId`, rendered by the answering RPC's own table so the same node may report `Rakurai` or `Unknown(8)`; use `client_id` instead.
    pub client_id_raw: Option<String>,
    pub feature_set: Option<u32>,
    pub shred_version: Option<u16>,
    #[serde(serialize_with = "marinade_utils::timefmt::serialize_utc")]
    #[schema(value_type = String, format = DateTime)]
    pub created_at: Timestamp,
}

#[derive(Deserialize, Serialize, Debug, Clone, utoipa::ToSchema)]
pub struct ReleaseRecord {
    /// `agave`, `frankendancer`, `firedancer` or `sig`.
    pub client_lineage: String,
    /// As the client reports it in gossip, e.g. `4.2.2` or `0.1106.40201`.
    pub client_version: String,
    /// Epoch the release was published in, resolved from `released_at` against the epochs we hold.
    pub available_epoch: Option<u64>,
    #[serde(serialize_with = "marinade_utils::timefmt::serialize_opt_utc")]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub released_at: Option<Timestamp>,
    pub release_url: Option<String>,
    #[serde(serialize_with = "marinade_utils::timefmt::serialize_utc")]
    #[schema(value_type = String, format = DateTime)]
    pub updated_at: Timestamp,
}

/// A version the Solana Foundation Delegation Program required, and the epoch it started requiring it.
#[derive(Deserialize, Serialize, Debug, Clone, utoipa::ToSchema)]
pub struct SfdpFloor {
    pub client_lineage: String,
    pub client_version: String,
    pub effective_epoch: u64,
}

/// A version the cluster's feature gates required, and the epoch it started requiring it.
#[derive(Deserialize, Serialize, Debug, Clone, utoipa::ToSchema)]
pub struct FeatureGateFloor {
    pub client_lineage: String,
    pub client_version: String,
    pub effective_epoch: u64,
}

#[derive(Deserialize, Serialize, Debug, Clone, utoipa::ToSchema)]
pub struct SettlementRecord {
    /// Raw upstream JSON tagged enum, e.g. `"Bidding"` or `{"ProtectedEvent":{...}}`.
    pub reason: String,
    /// Raw upstream JSON, e.g. `{"funder":"ValidatorBond"}`.
    pub meta: String,
    /// Settlement amount in lamports.
    pub amount: Decimal,
}

#[derive(Deserialize, Serialize, Debug, Clone, utoipa::ToSchema)]
pub struct PerformanceRecord {
    pub blocks_produced: u64,
    pub leader_slots: u64,
    pub skip_rate: Option<f64>,
    /// Tower vote credits. Null in an Alpenglow epoch after the migration epoch.
    pub credits: Option<u64>,
}

#[derive(Deserialize, Serialize, Debug, Clone, utoipa::ToSchema)]
pub struct EventEpochRecord {
    pub epoch: u64,
    #[serde(serialize_with = "marinade_utils::timefmt::serialize_opt_utc")]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub epoch_end_at: Option<Timestamp>,
    pub performance: Option<PerformanceRecord>,
    pub uptime_pct: Option<f64>,
    pub downtime: Option<u64>,
    pub settlements: Vec<SettlementRecord>,
}

#[derive(Deserialize, Serialize, Debug, Clone, utoipa::ToSchema)]
pub struct CommissionRecord {
    pub epoch: u64,
    #[serde(serialize_with = "marinade_utils::timefmt::serialize_utc")]
    #[schema(value_type = String, format = DateTime)]
    pub epoch_start_at: Timestamp,
    #[serde(serialize_with = "marinade_utils::timefmt::serialize_utc")]
    #[schema(value_type = String, format = DateTime)]
    pub epoch_end_at: Timestamp,
    pub epoch_slot: u64,
    pub commission: u8,
    #[serde(serialize_with = "marinade_utils::timefmt::serialize_utc")]
    #[schema(value_type = String, format = DateTime)]
    pub created_at: Timestamp,
}

#[derive(Deserialize, Serialize, Debug, Clone, utoipa::ToSchema)]
pub struct TakeRateRecord {
    pub epoch: u64,
    #[serde(serialize_with = "marinade_utils::timefmt::serialize_opt_utc")]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub epoch_start_at: Option<Timestamp>,
    #[serde(serialize_with = "marinade_utils::timefmt::serialize_opt_utc")]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub epoch_end_at: Option<Timestamp>,
    pub realized_take_rate: f64,
    /// Take rate implied by the epoch's commissions, weighted by the epoch's reward mix.
    pub expected_take_rate: Option<f64>,
    #[serde(serialize_with = "marinade_utils::timefmt::serialize_utc")]
    #[schema(value_type = String, format = DateTime)]
    pub created_at: Timestamp,
}

#[derive(Deserialize, Serialize, Debug, Clone, utoipa::ToSchema)]
pub struct RuggerRecord {
    pub epochs: Vec<u64>,
    pub occurrences: u64,
    pub observed_commissions: Vec<u64>,
    pub min_commissions: Vec<u64>,
    #[serde(serialize_with = "marinade_utils::timefmt::serialize_utc")]
    #[schema(value_type = String, format = DateTime)]
    pub created_at: Timestamp,
}

#[derive(Deserialize, Serialize, Debug, Clone, utoipa::ToSchema)]
pub struct RugInfo {
    pub epoch: u64,
    pub after: u64,
    pub before: u64,
}

#[derive(Deserialize, Serialize, Debug, Clone, utoipa::ToSchema)]
pub enum ValidatorWarning {
    HighCommission,
    Superminority,
    LowUptime,
}

#[derive(Deserialize, Serialize, Debug, Clone, utoipa::ToSchema)]
pub struct DCConcentrationStats {
    pub epoch: u64,
    pub total_activated_stake: u64,
    pub dc_concentration_by_aso: HashMap<String, f64>,
    pub dc_stake_by_aso: HashMap<String, u64>,
    pub dc_concentration_by_asn: HashMap<String, f64>,
    pub dc_stake_by_asn: HashMap<String, u64>,
    pub dc_concentration_by_city: HashMap<String, f64>,
    pub dc_stake_by_city: HashMap<String, u64>,
    pub dc_concentration_by_country: HashMap<String, f64>,
    pub dc_stake_by_country: HashMap<String, u64>,
}

#[derive(Deserialize, Serialize, Debug, Clone, utoipa::ToSchema)]
pub struct BlockProductionStats {
    pub epoch: u64,
    pub blocks_produced: u64,
    pub leader_slots: u64,
    pub avg_skip_rate: f64,
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, utoipa::ToSchema)]
pub struct SlotTimeStats {
    pub epoch: u64,
    /// Stake-weighted network median of the validators' median slot durations in the epoch, in ms, from Trillium.
    pub slot_duration_median_ms: f64,
}

#[derive(Deserialize, Serialize, Debug, Clone, utoipa::ToSchema)]
pub struct ClientDiversityStats {
    pub epoch: u64,
    pub total_activated_stake: u64,
    pub client_stake: HashMap<String, u64>,
    pub client_share: HashMap<String, f64>,
    pub client_validator_count: HashMap<String, u64>,
}

#[derive(Deserialize, Serialize, Debug, Clone, utoipa::ToSchema)]
pub struct ClientLineageStats {
    pub epoch: u64,
    pub total_activated_stake: u64,
    pub lineage_stake: HashMap<String, u64>,
    pub lineage_share: HashMap<String, f64>,
    pub lineage_validator_count: HashMap<String, u64>,
}

#[derive(Deserialize, Serialize, Debug, Clone, utoipa::ToSchema)]
pub struct FeatureSetStats {
    pub epoch: u64,
    pub total_activated_stake: u64,
    pub feature_set_stake: HashMap<String, u64>,
    pub feature_set_share: HashMap<String, f64>,
    pub feature_set_validator_count: HashMap<String, u64>,
}

/// Validator stats on the level of a datacenter location.
#[derive(Deserialize, Serialize, Debug, Clone, Default, PartialEq, utoipa::ToSchema)]
pub struct GroupLocation {
    pub country: String,
    pub city: Option<String>,
    pub validator_count: u64,
    pub total_stake: Decimal,
}
/// The newest release of a client lineage.
#[derive(Deserialize, Serialize, Debug, Clone, Default, PartialEq, utoipa::ToSchema)]
pub struct ClientRelease {
    pub version: String,
    #[serde(serialize_with = "marinade_utils::timefmt::serialize_opt_utc")]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub released_at: Option<Timestamp>,
    pub url: Option<String>,
}

/// Group can be a hosting provider, validator client or node operator
#[derive(Deserialize, Serialize, Debug, Clone, Default, PartialEq, utoipa::ToSchema)]
pub struct ValidatorGroupRecord {
    /// Name of the group or `Unknown`
    pub key: String,
    pub validator_count: u64,
    pub total_stake: Decimal,
    pub stake_share: f64,
    pub stake_delta_7d: Option<Decimal>,
    pub stake_delta_30d: Option<Decimal>,
    pub activating_stake: Option<Decimal>,
    pub deactivating_stake: Option<Decimal>,
    pub net_apy: Option<f64>,
    pub take_rate: Option<f64>,
    pub credits: Option<f64>,
    /// Stake-weighted mean of the members' `vote_reward_lamports` over the `activated_stake` of the previous epoch. Null before Alpenglow.
    pub vote_reward_per_stake: Option<f64>,
    /// Stake-weighted mean of the members' `vote_performance`.
    #[serde(skip_serializing)]
    pub vote_performance: Option<f64>,
    pub marinade_score: Option<f64>,
    pub apy: Option<f64>,
    pub commission: Option<f64>,
    pub uptime_pct: Option<f64>,
    pub expected_take_rate: Option<f64>,
    pub delegation_relationship_count: Option<u64>,
    pub incidents: GroupIncidents,
}

/// The columns every group row carries, whatever the grouping.
pub trait GroupRow {
    fn row(&self) -> &ValidatorGroupRecord;
}

impl GroupRow for ValidatorGroupRecord {
    fn row(&self) -> &ValidatorGroupRecord {
        self
    }
}

#[derive(Deserialize, Serialize, Debug, Clone, Default, PartialEq, utoipa::ToSchema)]
pub struct GroupShare {
    pub key: String,
    pub validator_count: u64,
    pub total_stake: Decimal,
    pub stake_share: f64,
}

/// A hosting provider, as `/providers` serves it.
#[derive(Deserialize, Serialize, Debug, Clone, Default, PartialEq, utoipa::ToSchema)]
pub struct ValidatorProviderGroupRecord {
    #[serde(flatten)]
    pub group: ValidatorGroupRecord,
    /// Stake-sorted. One hosting organisation commonly announces from several.
    pub asns: Vec<i32>,
    /// Stake-sorted
    pub locations: Vec<GroupLocation>,
    /// Stake share per client lineage, biggest first.
    pub client_mix: Vec<GroupShare>,
    pub superminority_count: u64,
}

impl GroupRow for ValidatorProviderGroupRecord {
    fn row(&self) -> &ValidatorGroupRecord {
        &self.group
    }
}

impl std::ops::Deref for ValidatorProviderGroupRecord {
    type Target = ValidatorGroupRecord;

    fn deref(&self) -> &Self::Target {
        &self.group
    }
}

/// A client lineage, as the parent rows of `/clients` serve it.
#[derive(Deserialize, Serialize, Debug, Clone, Default, PartialEq, utoipa::ToSchema)]
pub struct ValidatorClientGroupRecord {
    #[serde(flatten)]
    pub group: ValidatorGroupRecord,
    pub city_count: u64,
    pub country_count: u64,
    /// Stake share per version string as the nodes report it, biggest first. Unbucketed.
    pub version_spread: Vec<GroupShare>,
    /// Block engines paired with this client, from the group's own children.
    pub block_engines: Vec<String>,
    /// The vendor slug of each entry in `block_engines`, in the same order. `query_block_engine`
    /// takes a slug from here.
    pub block_engine_vendors: Vec<String>,
    /// Null when the lineage has published no release we know of.
    pub latest_release: Option<ClientRelease>,
}

impl GroupRow for ValidatorClientGroupRecord {
    fn row(&self) -> &ValidatorGroupRecord {
        &self.group
    }
}

impl std::ops::Deref for ValidatorClientGroupRecord {
    type Target = ValidatorGroupRecord;

    fn deref(&self) -> &Self::Target {
        &self.group
    }
}

/// A client label, as the child rows of `/clients` serve it.
#[derive(Deserialize, Serialize, Debug, Clone, Default, PartialEq, utoipa::ToSchema)]
pub struct ValidatorClientComboRecord {
    #[serde(flatten)]
    pub group: ValidatorGroupRecord,
    pub city_count: u64,
    pub country_count: u64,
    /// Stake share per version string as the nodes report it, biggest first. Unbucketed.
    pub version_spread: Vec<GroupShare>,
}

impl GroupRow for ValidatorClientComboRecord {
    fn row(&self) -> &ValidatorGroupRecord {
        &self.group
    }
}

impl std::ops::Deref for ValidatorClientComboRecord {
    type Target = ValidatorGroupRecord;

    fn deref(&self) -> &Self::Target {
        &self.group
    }
}

/// A group's incidents, as records or as their count. Serializes as a JSON array or a JSON number.
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, utoipa::ToSchema)]
#[serde(untagged)]
pub enum GroupIncidents {
    Records(Vec<GroupIncidentRecord>),
    Count(u64),
}

impl GroupIncidents {
    pub fn empty_records() -> Self {
        Self::Records(Vec::new())
    }

    pub fn empty_count() -> Self {
        Self::Count(0)
    }

    pub fn count(&self) -> u64 {
        match self {
            Self::Records(records) => records.len() as u64,
            Self::Count(count) => *count,
        }
    }

    pub fn add(&mut self, validator: &str, incidents: &[IncidentRecord]) {
        match self {
            Self::Records(records) => records.extend(
                incidents
                    .iter()
                    .map(|incident| GroupIncidentRecord::new(validator, incident)),
            ),
            Self::Count(count) => *count += incidents.len() as u64,
        }
    }

    /// Members arrive in hash order, so ties break on the member to keep pages stable.
    pub fn sort(&mut self) {
        if let Self::Records(records) = self {
            records.sort_by(|a, b| {
                a.incident
                    .started_at()
                    .cmp(&b.incident.started_at())
                    .then_with(|| a.validator.cmp(&b.validator))
            });
        }
    }
}

impl Default for GroupIncidents {
    fn default() -> Self {
        Self::empty_records()
    }
}

/// A member's incident as its group carries it, `incident_type` and all.
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, utoipa::ToSchema)]
pub struct GroupIncidentRecord {
    /// Vote account of the member the incident is on.
    pub validator: String,
    #[serde(flatten)]
    pub incident: IncidentRecord,
}

impl GroupIncidentRecord {
    pub fn new(validator: &str, incident: &IncidentRecord) -> Self {
        Self {
            validator: validator.to_string(),
            incident: incident.clone(),
        }
    }
}

#[derive(Deserialize, Serialize, Debug, Clone, Default, utoipa::ToSchema)]
pub struct ValidatorGroups {
    pub groups: Vec<ValidatorGroupRecord>,
    pub total_activated_stake: Decimal,
    pub current_epoch: Option<u64>,
}

#[derive(Deserialize, Serialize, Debug, Clone, Default, utoipa::ToSchema)]
pub struct ValidatorProviderGroups {
    pub groups: Vec<ValidatorProviderGroupRecord>,
    pub total_activated_stake: Decimal,
    pub current_epoch: Option<u64>,
}

/// One client — `Agave`, `Frankendancer`, `Firedancer` etc. — with the block engines it runs with.
#[derive(Deserialize, Serialize, Debug, Clone, Default, utoipa::ToSchema)]
pub struct ValidatorGroupNode {
    pub group: ValidatorClientGroupRecord,
    pub children: Vec<ValidatorClientComboRecord>,
}

#[derive(Deserialize, Serialize, Debug, Clone, Default, utoipa::ToSchema)]
pub struct ValidatorGroupTree {
    pub nodes: Vec<ValidatorGroupNode>,
    pub total_activated_stake: Decimal,
    pub current_epoch: Option<u64>,
}

#[derive(Deserialize, Serialize, Debug, Clone, Copy, Default, PartialEq, Eq, utoipa::ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum ClientLevel {
    #[default]
    Lineage,
    Label,
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, utoipa::ToSchema)]
pub struct GroupHistoryEpoch {
    pub epoch: u64,
    #[serde(serialize_with = "marinade_utils::timefmt::serialize_opt_utc")]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub epoch_start_at: Option<Timestamp>,
    #[serde(serialize_with = "marinade_utils::timefmt::serialize_opt_utc")]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub epoch_end_at: Option<Timestamp>,
    pub total_stake: Decimal,
    pub stake_share: f64,
    pub validator_count: u64,
    pub net_apy: Option<f64>,
    pub take_rate: Option<f64>,
    pub expected_take_rate: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct GroupHistory {
    pub name: String,
    // Newest cached epoch of the cluster, not of the group, which may have no row in it.
    pub current_epoch: Option<u64>,
    // Newest first.
    pub epochs: Vec<GroupHistoryEpoch>,
}

// Keyed by the case-folded group name.
#[derive(Debug, Clone, Default)]
pub struct GroupHistories {
    pub providers: HashMap<String, GroupHistory>,
    // Keyed by ASN; each epoch is the whole provider group the ASN was in, across renames.
    pub provider_asns: HashMap<i32, GroupHistory>,
    pub client_lineages: HashMap<String, GroupHistory>,
    pub client_labels: HashMap<String, GroupHistory>,
}

#[derive(Deserialize, Serialize, Debug, Clone, utoipa::ToSchema)]
pub struct ClusterStats {
    pub block_production_stats: Vec<BlockProductionStats>,
    pub dc_concentration_stats: Vec<DCConcentrationStats>,
    pub client_diversity_stats: Vec<ClientDiversityStats>,
    pub client_lineage_stats: Vec<ClientLineageStats>,
    pub feature_set_stats: Vec<FeatureSetStats>,
    /// Stake-weighted network median slot duration per epoch, from Trillium. An epoch without slot-time data has no entry.
    pub slot_time_stats: Vec<SlotTimeStats>,
}

#[derive(Deserialize, Serialize, Debug, Clone, utoipa::ToSchema)]
pub struct ValidatorsAggregated {
    pub epoch: u64,
    #[serde(serialize_with = "marinade_utils::timefmt::serialize_opt_utc")]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub epoch_start_date: Option<Timestamp>,
    pub avg_marinade_score: Option<f64>,
    pub avg_apy: Option<f64>,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct ValidatorAggregatedFlat {
    pub vote_account: String,
    pub minimum_stake: f64,
    pub avg_stake: f64,
    pub avg_dc_concentration: f64,
    pub avg_skip_rate: f64,
    pub avg_grace_skip_rate: f64,
    pub max_commission: u8,
    pub avg_adjusted_credits: f64,
    pub dc_aso: String,
    pub marinade_stake: f64,
    pub version: String,
    pub client_vendor: String,
    pub client_lineage: String,
    pub max_inflation_rewards_commission_bps: Option<i32>,
    /// Mean of `vote_performance × (1 - commission)` over the epochs that have a `vote_performance`.
    pub avg_adjusted_vote_performance: Option<f64>,
}

#[derive(Deserialize, Serialize, Debug, Clone, utoipa::ToSchema)]
pub struct ValidatorScoreRecord {
    pub vote_account: String,
    pub score: f64,
    pub rank: i32,
    pub vemnde_votes: u64,
    pub msol_votes: u64,
    pub ui_hints: Vec<String>,
    pub component_scores: Vec<f64>,
    pub component_ranks: Vec<i32>,
    pub component_values: Vec<Option<String>>,
    pub eligible_stake_algo: bool,
    pub eligible_stake_vemnde: bool,
    pub eligible_stake_msol: bool,
    pub target_stake_algo: u64,
    pub target_stake_vemnde: u64,
    pub target_stake_msol: u64,
    pub scoring_run_id: i64,
    #[serde(serialize_with = "marinade_utils::timefmt::serialize_utc")]
    #[schema(value_type = String, format = DateTime)]
    pub created_at: Timestamp,
}

#[derive(Deserialize, Serialize, Debug, Clone, utoipa::ToSchema)]
pub struct ValidatorScoreV2Record {
    pub vote_account: String,
    pub score: f64,
    pub rank: i32,
    pub vemnde_votes: f64,
    pub msol_votes: f64,
    pub ui_hints: Vec<String>,
    pub component_scores: Vec<f64>,
    pub eligible_stake_algo: bool,
    pub eligible_stake_vemnde: bool,
    pub eligible_stake_msol: bool,
    pub target_stake_algo: f64,
    pub target_stake_vemnde: f64,
    pub target_stake_msol: f64,
    pub scoring_run_id: i64,
    #[serde(serialize_with = "marinade_utils::timefmt::serialize_utc")]
    #[schema(value_type = String, format = DateTime)]
    pub created_at: Timestamp,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct ScoringRunRecord {
    pub scoring_run_id: Decimal,
    #[serde(serialize_with = "marinade_utils::timefmt::serialize_utc")]
    pub created_at: Timestamp,
    pub epoch: i32,
    pub components: Vec<String>,
    pub component_weights: Vec<f64>,
    pub ui_id: String,
}

#[derive(Deserialize, Serialize, Debug, Clone, Hash, Eq, PartialEq, utoipa::ToSchema)]
pub enum UnstakeHint {
    HighCommission,
    HighCommissionInPreviousEpoch,
    Blacklist,
    LowCredits,
}

#[derive(Deserialize, Serialize, Debug, Clone, utoipa::ToSchema)]
pub struct UnstakeHintRecord {
    pub vote_account: String,
    pub marinade_stake: f64,
    pub hints: Vec<UnstakeHint>,
}

#[derive(Deserialize, Serialize, Debug, Clone, utoipa::ToSchema)]
pub struct GlobalUnstakeHintRecord {
    pub vote_account: String,
    pub hints: Vec<UnstakeHint>,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct BlacklistRecord {
    pub vote_account: String,
    pub code: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn incident() -> GroupIncidentRecord {
        GroupIncidentRecord {
            validator: "vote".to_string(),
            incident: IncidentRecord::Downtime {
                epoch: 100,
                start_at: "2026-01-01T00:00:00Z".parse().unwrap(),
                end_at: "2026-01-01T00:05:00Z".parse().unwrap(),
                downtime_seconds: 300,
                block_production: None,
            },
        }
    }

    // Consumers switch on the JSON type, so the enum must never leak a variant name or wrapper object.
    #[test]
    fn incidents_serialize_as_an_array_or_a_number() {
        let records = serde_json::to_value(GroupIncidents::Records(vec![incident()])).unwrap();
        assert!(records.is_array());
        assert_eq!(records.as_array().unwrap().len(), 1);
        assert_eq!(records[0]["validator"], "vote");

        assert_eq!(
            serde_json::to_value(GroupIncidents::Records(Vec::new())).unwrap(),
            serde_json::json!([])
        );
        assert_eq!(
            serde_json::to_value(GroupIncidents::Count(7)).unwrap(),
            serde_json::json!(7)
        );
    }

    #[test]
    fn incidents_read_back_into_the_variant_the_json_type_names() {
        for (json, expected) in [
            ("7", GroupIncidents::Count(7)),
            ("[]", GroupIncidents::Records(Vec::new())),
        ] {
            assert_eq!(
                serde_json::from_str::<GroupIncidents>(json).unwrap(),
                expected
            );
        }

        let records: GroupIncidents =
            serde_json::from_value(serde_json::to_value(vec![incident()]).unwrap()).unwrap();
        assert_eq!(records, GroupIncidents::Records(vec![incident()]));
    }

    #[test]
    fn a_commission_spike_serializes_flat_under_its_own_type() {
        let record = IncidentRecord::CommissionSpike {
            epoch: 900,
            commission_before: 5,
            commission_after: 100,
            changed_at: "2026-01-01T06:00:00Z".parse().unwrap(),
            epoch_slot: 1000,
        };

        assert_eq!(
            serde_json::to_value(&record).unwrap(),
            serde_json::json!({
                "epoch": 900,
                "incident_type": "CommissionSpike",
                "commission_before": 5,
                "commission_after": 100,
                "changed_at": "2026-01-01T06:00:00Z",
                "epoch_slot": 1000,
            })
        );
    }

    #[test]
    fn a_sandwich_run_serializes_flat_under_its_own_type() {
        let record = IncidentRecord::Sandwich {
            first_epoch: 887,
            epoch_start_at: "2026-01-01T00:00:00Z".parse().unwrap(),
            epoch_end_at: "2026-01-07T00:00:00Z".parse().unwrap(),
            last_epoch: 889,
            peak_epoch: 888,
            blocks_produced: 8888,
            blocks_with_sandwiches: 3944,
            sandwich_rate_30d: 44.4,
            sandwich_rate_60d: Some(31.1),
            cluster_median_rate: 1.5,
            threshold: 4.5,
        };

        assert_eq!(
            serde_json::to_value(&record).unwrap(),
            serde_json::json!({
                "first_epoch": 887,
                "incident_type": "Sandwich",
                "epoch_start_at": "2026-01-01T00:00:00Z",
                "epoch_end_at": "2026-01-07T00:00:00Z",
                "last_epoch": 889,
                "peak_epoch": 888,
                "blocks_produced": 8888,
                "blocks_with_sandwiches": 3944,
                "sandwich_rate_30d": 44.4,
                "sandwich_rate_60d": 31.1,
                "cluster_median_rate": 1.5,
                "threshold": 4.5,
            })
        );
    }

    #[test]
    fn a_late_client_version_serializes_flat_under_its_own_type() {
        let record = IncidentRecord::RunningLateClientVersion {
            epoch: 1000,
            epoch_start_at: "2026-01-01T00:00:00Z".parse().unwrap(),
            epoch_end_at: "2026-01-03T00:00:00Z".parse().unwrap(),
            version: "4.1.0".to_string(),
            client_lineage: "agave".to_string(),
            newer_stake_share: 0.9,
            newer_version_stake_shares: vec![VersionStakeShare {
                version: "4.2.0".to_string(),
                share: 0.9,
            }],
        };

        assert_eq!(
            serde_json::to_value(&record).unwrap(),
            serde_json::json!({
                "epoch": 1000,
                "incident_type": "RunningLateClientVersion",
                "epoch_start_at": "2026-01-01T00:00:00Z",
                "epoch_end_at": "2026-01-03T00:00:00Z",
                "version": "4.1.0",
                "client_lineage": "agave",
                "newer_stake_share": 0.9,
                "newer_version_stake_shares": [{"version": "4.2.0", "share": 0.9}],
            })
        );
    }

    // The count is the sort key both shapes are ordered on, so the two have to report it alike.
    #[test]
    fn both_shapes_report_the_same_count() {
        assert_eq!(GroupIncidents::Records(vec![incident(); 3]).count(), 3);
        assert_eq!(GroupIncidents::Count(3).count(), 3);
        assert_eq!(GroupIncidents::default().count(), 0);
    }

    /// The split into per-grouping types must not reach the wire: consumers read one flat object.
    #[test]
    fn a_panel_row_serializes_flat() {
        let group = ValidatorGroupRecord {
            key: "Hetzner".to_string(),
            validator_count: 2,
            ..Default::default()
        };

        let provider = serde_json::to_value(ValidatorProviderGroupRecord {
            group: group.clone(),
            superminority_count: 3,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(provider["key"], "Hetzner");
        assert_eq!(provider["validator_count"], 2);
        assert_eq!(provider["superminority_count"], 3);
        assert!(provider.get("group").is_none());

        let client = serde_json::to_value(ValidatorClientGroupRecord {
            group: group.clone(),
            block_engines: vec!["Agave + JitoBAM".to_string()],
            ..Default::default()
        })
        .unwrap();
        assert_eq!(client["key"], "Hetzner");
        assert_eq!(client["block_engines"][0], "Agave + JitoBAM");
        assert!(client.get("group").is_none());
        assert!(
            client.get("asns").is_none(),
            "a client row has no provider columns at all"
        );

        let bare = serde_json::to_value(&group).unwrap();
        let sorted_keys = |value: &serde_json::Value, extra: &[&str]| {
            let mut keys: Vec<_> = value.as_object().unwrap().keys().cloned().collect();
            keys.extend(extra.iter().map(|key| key.to_string()));
            keys.sort();
            keys
        };
        assert_eq!(
            sorted_keys(&client, &[]),
            sorted_keys(
                &bare,
                &[
                    "city_count",
                    "country_count",
                    "version_spread",
                    "block_engines",
                    "block_engine_vendors",
                    "latest_release"
                ]
            )
        );

        let combo_record = ValidatorClientComboRecord {
            group,
            city_count: 4,
            country_count: 3,
            version_spread: vec![GroupShare {
                key: "2.3.9".to_string(),
                validator_count: 2,
                total_stake: Decimal::from(5),
                stake_share: 1.0,
            }],
        };
        let combo = serde_json::to_value(&combo_record).unwrap();
        assert!(combo.get("group").is_none());
        assert_eq!(
            sorted_keys(&combo, &[]),
            sorted_keys(&bare, &["city_count", "country_count", "version_spread"])
        );
        for (key, value) in bare.as_object().unwrap() {
            assert_eq!(&combo[key], value, "{key}");
        }
        assert_eq!(combo["city_count"], 4);
        assert_eq!(combo["country_count"], 3);
        assert_eq!(combo["version_spread"][0]["key"], "2.3.9");

        let node = serde_json::to_value(ValidatorGroupNode {
            group: Default::default(),
            children: vec![combo_record],
        })
        .unwrap();
        assert_eq!(node["children"][0], combo);
    }

    fn ts(secs: i64, nanos: u32) -> Timestamp {
        Timestamp::from_nanosecond(secs as i128 * 1_000_000_000 + nanos as i128).unwrap()
    }

    const TS_120: &str = "2026-07-31T00:00:00.120Z";

    fn t120() -> Timestamp {
        ts(1_785_456_000, 120_000_000)
    }

    fn assert_fields<T: Serialize>(record: &T, fields: &[&str]) {
        let value = serde_json::to_value(record).unwrap();
        for field in fields {
            assert_eq!(value[field], TS_120, "{field}");
        }
    }

    fn assert_null_fields<T: Serialize>(record: &T, fields: &[&str]) {
        let value = serde_json::to_value(record).unwrap();
        for field in fields {
            assert_eq!(value[field], serde_json::Value::Null, "{field}");
        }
    }

    fn version_record(created_at: Timestamp) -> VersionRecord {
        VersionRecord {
            epoch: 1,
            version: None,
            client_id: None,
            client_name: "Unknown".to_string(),
            client_label: "Unknown".to_string(),
            client_vendor: None,
            client_lineage: None,
            client_id_raw: None,
            feature_set: None,
            shred_version: None,
            created_at,
        }
    }

    #[test]
    fn timestamps_serialize_with_padded_fraction_widths() {
        let cases = [
            (1_785_456_000, 0, "2026-07-31T00:00:00Z"),
            (1_785_456_000, 1, "2026-07-31T00:00:00.000000001Z"),
            (1_785_456_000, 100_000_000, "2026-07-31T00:00:00.100Z"),
            (1_785_456_000, 120_000_000, "2026-07-31T00:00:00.120Z"),
            (1_785_456_000, 123_000_000, "2026-07-31T00:00:00.123Z"),
            (1_785_456_000, 123_400_000, "2026-07-31T00:00:00.123400Z"),
            (1_785_456_000, 123_456_000, "2026-07-31T00:00:00.123456Z"),
            (1_785_456_000, 123_456_700, "2026-07-31T00:00:00.123456700Z"),
            (1_785_456_000, 123_456_789, "2026-07-31T00:00:00.123456789Z"),
            (0, 0, "1970-01-01T00:00:00Z"),
            (-1, 500_000_000, "1969-12-31T23:59:59.500Z"),
        ];
        for (secs, nanos, expected) in cases {
            let value = serde_json::to_value(version_record(ts(secs, nanos))).unwrap();
            assert_eq!(value["created_at"], expected, "{secs} {nanos}");
        }
    }

    #[test]
    fn validator_stats_and_record_timestamps_keep_trailing_zeros() {
        let stats = ValidatorEpochStats {
            epoch_start_at: Some(t120()),
            epoch_end_at: Some(t120()),
            ..Default::default()
        };
        assert_fields(&stats, &["epoch_start_at", "epoch_end_at"]);
        assert_null_fields(
            &ValidatorEpochStats::default(),
            &["epoch_start_at", "epoch_end_at"],
        );

        let record = ValidatorRecord {
            start_date: Some(t120()),
            ..Default::default()
        };
        assert_fields(&record, &["start_date"]);
        assert_null_fields(&ValidatorRecord::default(), &["start_date"]);
    }

    #[test]
    fn uptime_and_incident_timestamps_keep_trailing_zeros() {
        let uptime = UptimeRecord {
            epoch: 1,
            epoch_start_at: t120(),
            epoch_end_at: t120(),
            status: "UP".to_string(),
            start_at: t120(),
            end_at: t120(),
        };
        assert_fields(
            &uptime,
            &["epoch_start_at", "epoch_end_at", "start_at", "end_at"],
        );

        let block_production = BlockProductionDetail {
            leader_slots: 1,
            blocks_produced: 1,
            missed_slots: 0,
            skip_rate: 0.0,
            cluster_skip_rate: 0.0,
            threshold: 0.0,
            counts_as_incident: false,
        };
        assert_fields(
            &IncidentRecord::Downtime {
                epoch: 1,
                start_at: t120(),
                end_at: t120(),
                downtime_seconds: 1,
                block_production: None,
            },
            &["start_at", "end_at"],
        );
        assert_fields(
            &IncidentRecord::BlockProduction {
                epoch: 1,
                epoch_start_at: t120(),
                epoch_end_at: t120(),
                block_production,
            },
            &["epoch_start_at", "epoch_end_at"],
        );
        assert_fields(
            &IncidentRecord::CommissionSpike {
                epoch: 1,
                commission_before: 5,
                commission_after: 100,
                changed_at: t120(),
                epoch_slot: 1,
            },
            &["changed_at"],
        );
        assert_fields(
            &IncidentRecord::Sandwich {
                first_epoch: 1,
                last_epoch: 1,
                epoch_start_at: t120(),
                epoch_end_at: t120(),
                peak_epoch: 1,
                blocks_produced: 1,
                blocks_with_sandwiches: 1,
                sandwich_rate_30d: 1.0,
                sandwich_rate_60d: None,
                cluster_median_rate: 1.0,
                threshold: 1.0,
            },
            &["epoch_start_at", "epoch_end_at"],
        );
        assert_fields(
            &IncidentRecord::RunningLateClientVersion {
                epoch: 1,
                epoch_start_at: t120(),
                epoch_end_at: t120(),
                version: "4.1.0".to_string(),
                client_lineage: "agave".to_string(),
                newer_stake_share: 0.0,
                newer_version_stake_shares: Vec::new(),
            },
            &["epoch_start_at", "epoch_end_at"],
        );
    }

    #[test]
    fn version_and_release_timestamps_keep_trailing_zeros() {
        assert_fields(&version_record(t120()), &["created_at"]);

        let release = |released_at| ReleaseRecord {
            client_lineage: "agave".to_string(),
            client_version: "4.2.2".to_string(),
            available_epoch: None,
            released_at,
            release_url: None,
            updated_at: t120(),
        };
        assert_fields(&release(Some(t120())), &["released_at", "updated_at"]);
        assert_null_fields(&release(None), &["released_at"]);

        let client_release = ClientRelease {
            released_at: Some(t120()),
            ..Default::default()
        };
        assert_fields(&client_release, &["released_at"]);
        assert_null_fields(&ClientRelease::default(), &["released_at"]);
    }

    #[test]
    fn epoch_record_timestamps_keep_trailing_zeros() {
        let event = |epoch_end_at| EventEpochRecord {
            epoch: 1,
            epoch_end_at,
            performance: None,
            uptime_pct: None,
            downtime: None,
            settlements: Vec::new(),
        };
        assert_fields(&event(Some(t120())), &["epoch_end_at"]);
        assert_null_fields(&event(None), &["epoch_end_at"]);

        let commission = CommissionRecord {
            epoch: 1,
            epoch_start_at: t120(),
            epoch_end_at: t120(),
            epoch_slot: 1,
            commission: 5,
            created_at: t120(),
        };
        assert_fields(
            &commission,
            &["epoch_start_at", "epoch_end_at", "created_at"],
        );

        let take_rate = |at| TakeRateRecord {
            epoch: 1,
            epoch_start_at: at,
            epoch_end_at: at,
            realized_take_rate: 0.0,
            expected_take_rate: None,
            created_at: t120(),
        };
        assert_fields(
            &take_rate(Some(t120())),
            &["epoch_start_at", "epoch_end_at", "created_at"],
        );
        assert_null_fields(&take_rate(None), &["epoch_start_at", "epoch_end_at"]);

        let rugger = RuggerRecord {
            epochs: Vec::new(),
            occurrences: 0,
            observed_commissions: Vec::new(),
            min_commissions: Vec::new(),
            created_at: t120(),
        };
        assert_fields(&rugger, &["created_at"]);

        let history = |at| GroupHistoryEpoch {
            epoch: 1,
            epoch_start_at: at,
            epoch_end_at: at,
            total_stake: Decimal::ZERO,
            stake_share: 0.0,
            validator_count: 0,
            net_apy: None,
            take_rate: None,
            expected_take_rate: None,
        };
        assert_fields(&history(Some(t120())), &["epoch_start_at", "epoch_end_at"]);
        assert_null_fields(&history(None), &["epoch_start_at", "epoch_end_at"]);

        let aggregated = |epoch_start_date| ValidatorsAggregated {
            epoch: 1,
            epoch_start_date,
            avg_marinade_score: None,
            avg_apy: None,
        };
        assert_fields(&aggregated(Some(t120())), &["epoch_start_date"]);
        assert_null_fields(&aggregated(None), &["epoch_start_date"]);
    }

    #[test]
    fn scoring_timestamps_keep_trailing_zeros() {
        let score = ValidatorScoreRecord {
            vote_account: "vote".to_string(),
            score: 0.0,
            rank: 1,
            vemnde_votes: 0,
            msol_votes: 0,
            ui_hints: Vec::new(),
            component_scores: Vec::new(),
            component_ranks: Vec::new(),
            component_values: Vec::new(),
            eligible_stake_algo: false,
            eligible_stake_vemnde: false,
            eligible_stake_msol: false,
            target_stake_algo: 0,
            target_stake_vemnde: 0,
            target_stake_msol: 0,
            scoring_run_id: 1,
            created_at: t120(),
        };
        assert_fields(&score, &["created_at"]);

        let score_v2 = ValidatorScoreV2Record {
            vote_account: "vote".to_string(),
            score: 0.0,
            rank: 1,
            vemnde_votes: 0.0,
            msol_votes: 0.0,
            ui_hints: Vec::new(),
            component_scores: Vec::new(),
            eligible_stake_algo: false,
            eligible_stake_vemnde: false,
            eligible_stake_msol: false,
            target_stake_algo: 0.0,
            target_stake_vemnde: 0.0,
            target_stake_msol: 0.0,
            scoring_run_id: 1,
            created_at: t120(),
        };
        assert_fields(&score_v2, &["created_at"]);

        let run = ScoringRunRecord {
            scoring_run_id: Decimal::ONE,
            created_at: t120(),
            epoch: 1,
            components: Vec::new(),
            component_weights: Vec::new(),
            ui_id: "1".to_string(),
        };
        assert_fields(&run, &["created_at"]);
    }

    #[test]
    fn score_v2_created_at_decodes() {
        let cases = [
            ("2024-12-05T07:01:30.288Z", 1_733_382_090, 288_000_000),
            ("2026-01-02T03:04:05Z", 1_767_323_045, 0),
            ("2026-01-02T03:04:05.123456Z", 1_767_323_045, 123_456_000),
        ];
        for (text, secs, nanos) in cases {
            let json = serde_json::json!({
                "vote_account": "vote",
                "score": 0.9,
                "rank": 1,
                "vemnde_votes": 0,
                "msol_votes": 0,
                "ui_hints": [],
                "component_scores": [],
                "eligible_stake_algo": true,
                "eligible_stake_vemnde": true,
                "eligible_stake_msol": true,
                "target_stake_algo": 0,
                "target_stake_vemnde": 0,
                "target_stake_msol": 0,
                "scoring_run_id": 293,
                "created_at": text,
            });
            let record: ValidatorScoreV2Record = serde_json::from_value(json).unwrap();
            assert_eq!(record.created_at, ts(secs, nanos), "{text}");
        }
    }
}
