use crate::common::*;
use crate::marinade_service::*;
use crate::solana_service::solana_client_with_timeout;
use crate::solana_service::*;
use crate::validators_performance::{validators_performance, ValidatorPerformance};
use crate::whois_service::*;
use clap::Parser;
use jiff::Timestamp;
use log::{info, warn};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use solana_clock::Epoch;
use std::collections::HashMap;
use std::time::Duration;

#[derive(Debug, Parser)]
pub struct ValidatorsParams {
    #[arg(long = "whois", help = "Base URL for whois API.")]
    whois: Option<String>,

    #[arg(
        long = "whois-bearer-token",
        help = "Bearer token to be used to fetch data from whois API"
    )]
    whois_bearer_token: Option<BearerToken>,

    #[arg(
        long = "bonds-url",
        default_value = "https://validator-bonds-api.marinade.finance/bonds/bidding"
    )]
    pub bonds_url: String,

    #[arg(
        long = "allow-zero-funded-bonds",
        help = "When set (or ALLOW_ZERO_FUNDED_BONDS=true), if all bonds have funded_amount == 0, log a warning instead of failing."
    )]
    pub allow_zero_funded_bonds: bool,

    #[arg(
        long = "allow-skipped-stake-pages",
        help = "When set, a stake account page still too large for one RPC response at the finest split is left out of the totals with a warning instead of failing."
    )]
    pub allow_skipped_stake_pages: bool,

    #[arg(
        long = "rpc-attempts",
        help = "How many times to retry the operation.",
        default_value = "10"
    )]
    rpc_attempts: usize,

    #[arg(
        long = "rpc-timeout",
        help = "How long to wait for RPC response (seconds).",
        default_value = "300"
    )]
    rpc_timeout: u64,

    #[arg(long = "epoch", help = "Which epoch to use for epoch-based metrics.")]
    epoch: Option<Epoch>,

    #[arg(
        long = "finalize-epoch-rpc-fallback",
        env = "FINALIZE_EPOCH_RPC_FALLBACK",
        value_name = "SLOTS",
        help = "Use the RPC leader schedule for a closed epoch when BigQuery still has none this many slots into the next epoch. 0 falls back at once."
    )]
    finalize_epoch_rpc_fallback: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct ValidatorInfo {
    pub name: Option<String>,
    pub url: Option<String>,
    pub details: Option<String>,
    pub keybase: Option<String>,
    pub icon_url: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ValidatorBond {
    pub pubkey: String,
    pub vote_account: String,
    pub authority: String,
    pub cpmpe: Decimal,
    pub max_stake_wanted: Decimal,
    #[serde(serialize_with = "marinade_utils::timefmt::serialize_utc")]
    pub updated_at: Timestamp,
    pub epoch: u64,
    pub funded_amount: Decimal,
    pub effective_amount: Decimal,
    pub remaining_witdraw_request_amount: Decimal,
    pub remainining_settlement_claim_amount: Decimal,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct BondsResponse {
    pub bonds: Vec<ValidatorBond>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct ValidatorDataCenter {
    pub coordinates: Option<(f64, f64)>, // lon, lat
    pub continent: Option<String>,
    pub country_iso: Option<String>,
    pub country: Option<String>,
    pub city: Option<String>,
    pub asn: Option<u32>,
    pub aso: Option<String>,
}

impl ValidatorDataCenter {
    fn new(ip_info: IpInfo) -> ValidatorDataCenter {
        ValidatorDataCenter {
            coordinates: ip_info.coordinates.map(|c| (c.lon, c.lat)),
            continent: ip_info.continent,
            country_iso: ip_info.country_iso,
            country: ip_info.country,
            city: ip_info.city,
            asn: ip_info.asn,
            aso: ip_info.aso,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ValidatorSnapshot {
    pub identity: String,
    pub vote_account: String,
    pub node_ip: Option<String>,
    #[serde(default)]
    pub gossip_port: Option<u16>,
    #[serde(default)]
    pub rpc_public: Option<bool>,
    #[serde(default)]
    pub pubsub_public: Option<bool>,
    pub info_name: Option<String>,
    pub info_url: Option<String>,
    pub info_details: Option<String>,
    pub info_keybase: Option<String>,
    pub info_icon_url: Option<String>,
    pub data_center: Option<ValidatorDataCenter>,
    pub activated_stake: u64,
    pub foundation_stake: u64,
    pub self_stake: u64,
    pub marinade_stake: u64,
    pub marinade_native_stake: u64,
    pub institutional_stake: u64,
    // Absent in a snapshot an older binary wrote.
    #[serde(default)]
    pub activating_stake: Option<u64>,
    #[serde(default)]
    pub deactivating_stake: Option<u64>,
    #[serde(default)]
    pub direct_stake: Option<u64>,
    #[serde(default)]
    pub direct_activating_stake: Option<u64>,
    #[serde(default)]
    pub direct_deactivating_stake: Option<u64>,
    pub superminority: bool,
    pub stake_to_become_superminority: u64,
    pub performance: ValidatorPerformance,
    // Absent both in a pre-deploy snapshot and per validator on a pre-v4 state; store reads both.
    #[serde(default)]
    pub inflation_rewards_collector: Option<String>,
    #[serde(default)]
    pub block_revenue_collector: Option<String>,
    #[serde(default)]
    pub inflation_rewards_commission_bps: Option<u16>,
    #[serde(default)]
    pub inflation_rewards_commission_bps_is_v4: Option<bool>,
    #[serde(default)]
    pub block_revenue_commission_bps: Option<u16>,
    #[serde(default)]
    pub pending_delegator_rewards: Option<u64>,
    #[serde(default)]
    pub inflation_rewards_collector_owner: Option<String>,
    #[serde(default)]
    pub inflation_rewards_collector_lamports: Option<u64>,
    #[serde(default)]
    pub inflation_rewards_collector_healthy: Option<bool>,
    #[serde(default)]
    pub block_revenue_collector_owner: Option<String>,
    #[serde(default)]
    pub block_revenue_collector_lamports: Option<u64>,
    #[serde(default)]
    pub block_revenue_collector_healthy: Option<bool>,
    #[serde(default)]
    pub vote_account_lamports: Option<u64>,
    /// Base58 of the compressed key, as solana-snapshot-parser writes it.
    #[serde(default)]
    pub bls_pubkey: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Snapshot {
    pub epoch: Epoch,
    pub created_at: String,
    pub validators: Vec<ValidatorSnapshot>,
}

pub fn collect_validators_info(
    common_params: CommonParams,
    validator_params: ValidatorsParams,
) -> anyhow::Result<()> {
    info!("Collecting snaphost of validators: {:?}", validator_params);
    let client = solana_client_with_timeout(
        common_params.rpc_url()?,
        Duration::from_secs(validator_params.rpc_timeout),
        common_params.commitment,
    );

    let created_at = Timestamp::now();
    let current_epoch_info = client.get_epoch_info()?;
    info!("Current epoch: {current_epoch_info:?}");

    let epoch = validator_params.epoch.unwrap_or(current_epoch_info.epoch);
    info!("Looking at epoch: {epoch}");

    let mut validators: Vec<ValidatorSnapshot> = vec![];

    let vote_accounts = client.get_vote_accounts()?;
    info!(
        "Total vote accounts found: {}",
        vote_accounts.current.len() + vote_accounts.delinquent.len()
    );
    info!(
        "Delinquent vote accounts found: {}",
        vote_accounts.delinquent.len()
    );

    let (total_activated_live_stake, total_activated_delinquent_stake) =
        get_total_activated_stake(&vote_accounts);
    info!(
        "Total activated stake: {}",
        total_activated_live_stake + total_activated_delinquent_stake
    );
    info!("Delinquent activated stake: {total_activated_delinquent_stake}");
    let stake_history = get_stake_history(&client)?;
    let minimum_superminority_stake = get_minimum_superminority_stake(&vote_accounts);
    let marinade_stake = get_marinade_stakes(&client, epoch, &stake_history)?;
    let foundation_stake = get_foundation_stakes(&client, epoch, &stake_history)?;
    let institutional_stake = get_institutional_stakes(&client, epoch, &stake_history)?;
    let direct_stake = get_direct_stakes(&client, epoch, &stake_history)?;
    let marinade_native_stake = get_marinade_native_stakes(&client, epoch, &stake_history)?;
    let allow_zero_funded_bonds = validator_params.allow_zero_funded_bonds
        || std::env::var("ALLOW_ZERO_FUNDED_BONDS")
            .ok()
            .and_then(|v| v.parse::<bool>().ok())
            .unwrap_or(false);
    // One vote-program scan feeds both the withdraw authorities and the vote state below.
    let vote_account_states = get_vote_account_states(&client)?;
    let collector_health = get_collector_health(&client, &vote_account_states)?;
    let stake_account_totals = get_stake_account_totals(
        &client,
        epoch,
        &stake_history,
        &validator_params.bonds_url,
        allow_zero_funded_bonds,
        validator_params.rpc_attempts,
        Duration::from_secs(validator_params.rpc_timeout),
        validator_params.allow_skipped_stake_pages,
        &vote_account_states,
    )?;
    let validators_info = get_validators_info(&client, validator_params.rpc_attempts)?;
    let node_info = get_cluster_nodes_info(&client)?;

    info!(
        "Self stake: {}",
        stake_account_totals
            .values()
            .map(|t| t.self_stake)
            .sum::<u64>()
    );
    info!(
        "Pending stake: {} activating, {} deactivating",
        stake_account_totals
            .values()
            .map(|t| t.activating)
            .sum::<u64>(),
        stake_account_totals
            .values()
            .map(|t| t.deactivating)
            .sum::<u64>()
    );
    info!(
        "Foundation stake: {}",
        foundation_stake.values().sum::<u64>()
    );
    info!(
        "Direct stake: {} effective, {} activating, {} deactivating over {} validators",
        direct_stake.values().map(|s| s.effective).sum::<u64>(),
        direct_stake.values().map(|s| s.activating).sum::<u64>(),
        direct_stake.values().map(|s| s.deactivating).sum::<u64>(),
        direct_stake.len()
    );
    if direct_stake.is_empty() {
        warn!("Direct stake scan found nothing, every validator stores 0 direct stake");
    }

    let data_centers = match validator_params.whois {
        Some(whois) => {
            let node_ips: HashMap<String, String> = node_info
                .iter()
                .filter_map(|(identity, n)| n.ip.clone().map(|ip| (identity.clone(), ip)))
                .collect();
            get_data_centers(
                WhoisClient::new(whois, validator_params.whois_bearer_token)?,
                node_ips,
            )?
        }
        _ => Default::default(),
    };

    let performance = validators_performance(
        &client,
        epoch,
        current_epoch_info.epoch,
        &vote_accounts,
        validator_params.rpc_attempts,
        &node_info,
        validator_params.finalize_epoch_rpc_fallback,
    )?;

    let rpc_epoch = client.get_epoch_info()?.epoch;
    if rpc_epoch != epoch {
        anyhow::bail!(
            "Snapshot is labelled epoch {epoch} but the RPC was at epoch {rpc_epoch} after reading the accounts, their state may belong to either epoch"
        );
    }

    for vote_account in vote_accounts
        .current
        .iter()
        .chain(vote_accounts.delinquent.iter())
    {
        let vote_pubkey = vote_account.vote_pubkey.clone();
        let identity = vote_account.node_pubkey.clone();

        let ValidatorInfo {
            name,
            url,
            keybase,
            details,
            icon_url,
        } = validators_info
            .get(&identity)
            .cloned()
            .unwrap_or_else(Default::default);

        let node = node_info.get(&identity);
        // An account the scan could not parse leaves the v4 fields null, never a made-up default.
        let vote_state = vote_account_states.get(&vote_pubkey);
        let stake_totals = stake_account_totals
            .get(&vote_pubkey)
            .copied()
            .unwrap_or_default();
        let direct = direct_stake.get(&vote_pubkey).copied().unwrap_or_default();
        let (inflation_health, block_revenue_health) =
            collector_health_of(&vote_pubkey, vote_state, &collector_health);

        validators.push(ValidatorSnapshot {
            vote_account: vote_pubkey.clone(),
            identity: identity.clone(),
            node_ip: data_centers
                .get(&identity)
                .map(|(ip, _)| ip.clone())
                .or_else(|| node.and_then(|n| n.ip.clone())),
            gossip_port: node.and_then(|n| n.gossip_port),
            rpc_public: node.map(|n| n.rpc_public),
            pubsub_public: node.map(|n| n.pubsub_public),
            data_center: data_centers
                .get(&identity)
                .map(|(_ip, data_center)| ValidatorDataCenter::new(data_center.clone())),

            info_url: url,
            info_name: name,
            info_keybase: keybase,
            info_details: details,
            info_icon_url: icon_url,

            activated_stake: vote_account.activated_stake,
            marinade_stake: *marinade_stake.get(&vote_pubkey).unwrap_or(&0),
            foundation_stake: *foundation_stake.get(&vote_pubkey).unwrap_or(&0),
            self_stake: stake_totals.self_stake,
            marinade_native_stake: *marinade_native_stake.get(&vote_pubkey).unwrap_or(&0),
            institutional_stake: *institutional_stake.get(&vote_pubkey).unwrap_or(&0),
            activating_stake: Some(stake_totals.activating),
            deactivating_stake: Some(stake_totals.deactivating),
            direct_stake: Some(direct.effective),
            direct_activating_stake: Some(direct.activating),
            direct_deactivating_stake: Some(direct.deactivating),
            superminority: minimum_superminority_stake <= vote_account.activated_stake,
            stake_to_become_superminority: minimum_superminority_stake
                .saturating_sub(vote_account.activated_stake),

            performance: performance.get(&vote_pubkey).unwrap().clone(),

            inflation_rewards_collector: vote_state
                .and_then(|state| state.inflation_rewards_collector)
                .map(|collector| collector.to_string()),
            block_revenue_collector: vote_state
                .and_then(|state| state.block_revenue_collector)
                .map(|collector| collector.to_string()),
            inflation_rewards_commission_bps: vote_state
                .and_then(|state| state.inflation_rewards_commission_bps),
            inflation_rewards_commission_bps_is_v4: vote_state
                .and_then(|state| state.inflation_rewards_commission_bps_is_v4),
            block_revenue_commission_bps: vote_state
                .and_then(|state| state.block_revenue_commission_bps),
            pending_delegator_rewards: vote_state.and_then(|state| state.pending_delegator_rewards),
            inflation_rewards_collector_owner: inflation_health
                .and_then(|h| h.owner)
                .map(|owner| owner.to_string()),
            inflation_rewards_collector_lamports: inflation_health.map(|h| h.lamports),
            inflation_rewards_collector_healthy: inflation_health.and_then(|h| h.healthy),
            block_revenue_collector_owner: block_revenue_health
                .and_then(|h| h.owner)
                .map(|owner| owner.to_string()),
            block_revenue_collector_lamports: block_revenue_health.map(|h| h.lamports),
            block_revenue_collector_healthy: block_revenue_health.and_then(|h| h.healthy),
            vote_account_lamports: vote_state.and_then(|state| state.lamports),
            bls_pubkey: vote_state
                .and_then(|state| state.bls_pubkey)
                .map(|key| bs58::encode(key).into_string()),
        });
    }

    serde_yaml::to_writer(
        std::io::stdout(),
        &Snapshot {
            epoch,
            created_at: crate::timefmt::display_utc(created_at),
            validators,
        },
    )?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(secs: i64, nanos: u32) -> Timestamp {
        Timestamp::from_nanosecond(secs as i128 * 1_000_000_000 + nanos as i128).unwrap()
    }

    fn bond_json(updated_at: &str) -> String {
        format!(
            r#"{{"pubkey":"p","vote_account":"v","authority":"a","cpmpe":0.0,"max_stake_wanted":0.0,"epoch":1092,"funded_amount":0.0,"effective_amount":0.0,"remaining_witdraw_request_amount":0.0,"remainining_settlement_claim_amount":0.0,"updated_at":"{updated_at}","bond_type":"bidding"}}"#
        )
    }

    #[test]
    fn validator_bond_json_keeps_timestamp_text() {
        let mut bond: ValidatorBond =
            serde_json::from_str(&bond_json("2026-01-02T03:04:05Z")).unwrap();
        bond.updated_at = ts(1_785_456_000, 120_000_000);
        let value = serde_json::to_value(&bond).unwrap();
        assert_eq!(value["updated_at"], "2026-07-31T00:00:00.120Z");
    }

    #[test]
    fn bond_updated_at_decodes() {
        let cases = [
            ("2026-11-20T15:30:27.458452Z", 1_795_188_627, 458_452_000),
            ("2026-01-02T03:04:05Z", 1_767_323_045, 0),
            ("2026-01-02T03:04:05.123456Z", 1_767_323_045, 123_456_000),
        ];
        for (text, secs, nanos) in cases {
            let bond: ValidatorBond = serde_json::from_str(&bond_json(text)).unwrap();
            assert_eq!(bond.updated_at, ts(secs, nanos), "{text}");
        }
    }
}
