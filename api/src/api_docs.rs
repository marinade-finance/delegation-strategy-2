use crate::handlers::{
    blacklist, blacklist_csv, client_history, cluster_stats, commissions, config, docs, events,
    global_unstake_hints, glossary, health, jito, jito_mev, list_clients, list_providers,
    list_validators, provider_history, readiness, releases, reports_commission_changes,
    reports_staking, rewards, take_rates, unstake_hints, uptimes, validator_score_breakdown,
    validator_score_breakdowns, validator_scores, validators_block_rewards, validators_flat,
    validators_quality, versions, workflow_metrics_upload,
};
use utoipa::OpenApi;

#[derive(OpenApi)]
#[openapi(
    info(
        title = "Marinade's Delegation Strategy API",
        description = "This API serves data about validators and their performance.",
        license(
            name = "Apache License, Version 2.0",
            url = "https://www.apache.org/licenses/LICENSE-2.0"
        )
    ),
    components(
        schemas(store::blacklist::db::Blacklist),
        schemas(store::blacklist::db::BlacklistExempt),
        schemas(store::blacklist::db::BlacklistRow),
        schemas(validators_quality::ResponseValidatorsQuality),
        schemas(store::validator_quality::ValidatorQualityRecord),
        schemas(cluster_stats::ResponseClusterStats),
        schemas(commissions::ResponseCommissions),
        schemas(take_rates::ResponseTakeRates),
        schemas(config::ConfigStakes),
        schemas(config::ResponseConfig),
        schemas(config::StakeDelegationAuthorityRecord),
        schemas(global_unstake_hints::ResponseGlobalUnstakeHints),
        schemas(list_clients::ResponseClients),
        schemas(list_providers::ResponseProviders),
        schemas(crate::utils::group_history::ResponseGroupHistory),
        schemas(store::dto::GroupHistoryEpoch),
        schemas(store::dto::ClientLevel),
        schemas(releases::ResponseReleases),
        schemas(crate::utils::order::OrderDirection),
        schemas(crate::utils::order::OrderField),
        schemas(list_validators::ResponseValidators),
        schemas(reports_commission_changes::CommissionChange),
        schemas(reports_commission_changes::ResponseCommissionChanges),
        schemas(reports_staking::ResponseReportStaking),
        schemas(reports_staking::Stake),
        schemas(rewards::ResponseRewards),
        schemas(store::dto::BlockProductionStats),
        schemas(store::dto::ClientDiversityStats),
        schemas(store::dto::ClientLineageStats),
        schemas(store::dto::ClusterStats),
        schemas(store::dto::CommissionRecord),
        schemas(store::dto::TakeRateRecord),
        schemas(store::dto::DCConcentrationStats),
        schemas(store::dto::FeatureSetStats),
        schemas(store::dto::SlotTimeStats),
        schemas(store::dto::GlobalUnstakeHintRecord),
        schemas(store::dto::UnstakeHintRecord),
        schemas(store::dto::UnstakeHint),
        schemas(store::dto::UptimeRecord),
        schemas(store::dto::IncidentRecord),
        schemas(store::dto::BlockProductionDetail),
        schemas(store::dto::VersionStakeShare),
        schemas(store::dto::GroupIncidentRecord),
        schemas(store::dto::GroupIncidents),
        schemas(store::dto::EventEpochRecord),
        schemas(store::dto::SettlementRecord),
        schemas(store::dto::PerformanceRecord),
        schemas(store::dto::ValidatorEpochStats),
        schemas(store::dto::ClientRelease),
        schemas(store::dto::GroupLocation),
        schemas(store::dto::GroupShare),
        schemas(store::dto::ValidatorGroupNode),
        schemas(store::dto::ValidatorGroupRecord),
        schemas(store::dto::ValidatorProviderGroupRecord),
        schemas(store::dto::ValidatorClientGroupRecord),
        schemas(store::dto::ValidatorClientComboRecord),
        schemas(store::dto::ValidatorRecord),
        schemas(store::dto::ValidatorsAggregated),
        schemas(store::dto::ValidatorScoreRecord),
        schemas(store::dto::ValidatorWarning),
        schemas(store::dto::RuggerRecord),
        schemas(store::dto::RugInfo),
        schemas(store::dto::VersionRecord),
        schemas(store::dto::ReleaseRecord),
        schemas(store::dto::SfdpFloor),
        schemas(store::dto::FeatureGateFloor),
        schemas(store::dto::JitoMevRecord),
        schemas(store::dto::JitoRecord),
        schemas(store::dto::ValidatorBlockRewardsRecord),
        schemas(unstake_hints::ResponseUnstakeHints),
        schemas(uptimes::ResponseUptimes),
        schemas(events::ResponseEvents),
        schemas(validator_score_breakdown::ResponseScoreBreakdown),
        schemas(validator_score_breakdown::ScoreBreakdown),
        schemas(validator_score_breakdowns::ResponseScoreBreakdowns),
        schemas(validator_scores::ResponseScores),
        schemas(versions::ResponseVersions),
        schemas(workflow_metrics_upload::ResponseAdminWorkflowMetrics),
        schemas(jito_mev::ResponseJitoMev),
        schemas(jito::ResponseJito),
        schemas(validators_block_rewards::ResponseValidatorsBlockRewards),
    ),
    paths(
        cluster_stats::handler,
        list_clients::handler,
        list_providers::handler,
        provider_history::handler,
        client_history::handler,
        releases::handler,
        commissions::handler,
        take_rates::handler,
        config::handler,
        docs::handler,
        glossary::handler,
        health::handler,
        list_validators::handler,
        readiness::handler,
        reports_commission_changes::handler,
        reports_staking::handler,
        rewards::handler,
        unstake_hints::handler,
        global_unstake_hints::handler,
        blacklist::handler,
        blacklist_csv::handler,
        uptimes::handler,
        events::handler,
        validator_score_breakdown::handler,
        validator_score_breakdowns::handler,
        validator_scores::handler,
        validators_flat::handler,
        validators_quality::handler,
        versions::handler,
        workflow_metrics_upload::handler,
        jito_mev::handler,
        jito::handler,
        validators_block_rewards::handler,
    )
)]
pub struct ApiDoc;

#[cfg(test)]
mod tests {
    use super::ApiDoc;
    use utoipa::openapi::path::ParameterIn;
    use utoipa::OpenApi;

    #[test]
    fn openapi_document_is_unchanged() {
        let actual = serde_json::to_string_pretty(&ApiDoc::openapi()).unwrap();
        assert_eq!(actual, include_str!("fixtures/openapi.json").trim_end());
    }

    /// A `utoipa::path` without a leading slash still routes correctly but
    /// produces a spec that strict OpenAPI validators reject, which breaks
    /// client generators consuming /docs.json.
    #[test]
    fn every_documented_path_starts_with_a_slash() {
        let unslashed: Vec<_> = ApiDoc::openapi()
            .paths
            .paths
            .keys()
            .filter(|path| !path.starts_with('/'))
            .cloned()
            .collect();

        assert!(
            unslashed.is_empty(),
            "paths missing leading slash: {unslashed:?}"
        );
    }

    /// A `parameter_in` left at its `Path` default documents a query parameter
    /// as a path segment, which strict OpenAPI validators reject and which
    /// tells consumers to build the wrong URL.
    #[test]
    fn every_path_parameter_has_a_matching_path_segment() {
        let openapi = ApiDoc::openapi();

        let mut orphans = Vec::new();

        for (path, item) in &openapi.paths.paths {
            let segments: Vec<&str> = path
                .split('/')
                .filter_map(|segment| segment.strip_prefix('{').and_then(|s| s.strip_suffix('}')))
                .collect();

            let operations = [
                &item.get,
                &item.put,
                &item.post,
                &item.delete,
                &item.options,
                &item.head,
                &item.patch,
                &item.trace,
            ];

            for parameter in operations
                .into_iter()
                .flatten()
                .flat_map(|operation| operation.parameters.iter().flatten())
            {
                if parameter.parameter_in == ParameterIn::Path
                    && !segments.contains(&parameter.name.as_str())
                {
                    orphans.push(format!("{path}:{}", parameter.name));
                }
            }
        }

        assert!(
            orphans.is_empty(),
            "path parameters without a matching path segment: {orphans:?}"
        );
    }

    #[test]
    fn clients_children_are_documented_as_combo_rows() {
        let spec = serde_json::to_value(ApiDoc::openapi()).unwrap();
        let schemas = &spec["components"]["schemas"];

        let node = &schemas["ValidatorGroupNode"]["properties"];
        assert_eq!(
            node["children"]["items"]["$ref"],
            "#/components/schemas/ValidatorClientComboRecord"
        );
        assert_eq!(
            node["group"]["$ref"],
            "#/components/schemas/ValidatorClientGroupRecord"
        );

        let combo = &schemas["ValidatorClientComboRecord"]["allOf"];
        assert_eq!(
            combo[0]["$ref"],
            "#/components/schemas/ValidatorGroupRecord"
        );
        let mut own: Vec<_> = combo[1]["properties"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        own.sort();
        assert_eq!(own, ["city_count", "country_count", "version_spread"]);
        assert_eq!(combo.as_array().unwrap().len(), 2);

        let lineage = &schemas["ValidatorClientGroupRecord"]["allOf"][1]["properties"];
        for field in own {
            assert_eq!(
                combo[1]["properties"][&field], lineage[&field],
                "{field} must have the lineage row's shape"
            );
        }
    }

    #[test]
    fn unconsumed_commission_endpoints_are_deprecated() {
        let spec = serde_json::to_value(ApiDoc::openapi()).unwrap();
        for path in [
            "/validators/{vote_account}/commissions",
            "/reports/commission-changes",
        ] {
            assert_eq!(
                spec["paths"][path]["get"]["deprecated"],
                serde_json::Value::Bool(true),
                "{path} must be marked deprecated in the spec"
            );
        }
    }

    #[test]
    fn commission_bps_and_collector_health_fields_are_documented() {
        let spec = serde_json::to_value(ApiDoc::openapi()).unwrap();
        for (schema, field) in [
            ("ValidatorRecord", "commission_effective_bps"),
            ("ValidatorRecord", "inflation_rewards_collector_healthy"),
            ("ValidatorRecord", "block_revenue_collector_healthy"),
            ("ValidatorEpochStats", "inflation_rewards_collector_healthy"),
            ("ValidatorEpochStats", "block_revenue_collector_healthy"),
            ("ValidatorEpochStats", "vote_account_lamports"),
            ("ResponseValidators", "vat_minimum_balances"),
            ("ValidatorEpochStats", "vat_eligible"),
            ("ValidatorEpochStats", "vat_admitted"),
            ("ValidatorRecord", "vat_eligible"),
            ("ValidatorEpochStats", "bls_pubkey"),
            ("ValidatorEpochStats", "vat_rejection_reason"),
            ("ValidatorEpochStats", "vat_runway_epochs"),
            ("ValidatorRecord", "vat_rejection_reason"),
            ("ClusterStats", "slot_time_stats"),
            ("SlotTimeStats", "slot_duration_median_ms"),
            ("ValidatorEpochStats", "slot_duration_median_ms"),
        ] {
            let description = spec["components"]["schemas"][schema]["properties"][field]
                ["description"]
                .as_str()
                .unwrap_or_default();
            assert!(
                !description.is_empty(),
                "{schema}.{field} must be in the spec with its doc comment"
            );
        }
    }
}
