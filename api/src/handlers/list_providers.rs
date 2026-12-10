use crate::context::WrappedContext;
use crate::metrics;
use crate::utils::order::{
    OrderDirection, OrderField, DEFAULT_ORDER_DIRECTION, DEFAULT_ORDER_FIELD,
};
use crate::utils::validator_groups::{page_groups, GetGroupsConfig, DEFAULT_LIMIT};
use jiff::Timestamp;
use rust_decimal::prelude::*;
use serde::{Deserialize, Serialize};
use store::dto::ValidatorProviderGroupRecord;
use warp::{http::StatusCode, reply::json, Reply};

/// Groups by hosting organisation (`dc_aso`); the data never resolves the building.
#[derive(Serialize, Debug, utoipa::ToSchema)]
pub struct ResponseProviders {
    providers: Vec<ValidatorProviderGroupRecord>,
    /// Number of providers matching `query`, before `offset`/`limit`.
    total_count: usize,
    /// Activated stake of every validator counted, in lamports — the denominator behind `stake_share`.
    total_activated_stake: Decimal,
    /// Epoch the rows describe.
    current_epoch: Option<u64>,
    /// When apy-api last answered for the net APY the rates are derived from. Older than a few
    /// minutes means those values are being reused because that API is failing.
    #[serde(serialize_with = "marinade_utils::timefmt::serialize_opt_utc")]
    #[schema(value_type = Option<String>, format = DateTime)]
    net_apy_updated_at: Option<Timestamp>,
}

#[derive(Deserialize, Serialize, Debug, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct QueryParams {
    /// Case-insensitive text search over the provider name.
    query: Option<String>,
    order_field: Option<OrderField>,
    order_direction: Option<OrderDirection>,
    offset: Option<usize>,
    limit: Option<usize>,
}

#[utoipa::path(
    get,
    tag = "Validators",
    operation_id = "List providers",
    path = "/providers",
    params(QueryParams),
    responses(
        (status = 200, body = ResponseProviders)
    )
)]
pub async fn handler(
    query_params: QueryParams,
    context: WrappedContext,
) -> Result<impl Reply, warp::Rejection> {
    metrics::REQUEST_COUNT_PROVIDERS.inc();

    let config = GetGroupsConfig {
        order_field: query_params.order_field.unwrap_or(DEFAULT_ORDER_FIELD),
        order_direction: query_params
            .order_direction
            .unwrap_or(DEFAULT_ORDER_DIRECTION),
        offset: query_params.offset.unwrap_or(0),
        limit: query_params.limit.unwrap_or(DEFAULT_LIMIT),
        query: query_params.query,
    };

    log::info!("Query providers {config:?}");

    let (groups, net_apy_updated_at) = {
        let cache = &context.read().await.cache;
        (
            cache.get_provider_groups(),
            cache
                .net_apy_updated_at()
                .map(|t| Timestamp::try_from(t).unwrap()),
        )
    };
    let page = page_groups(groups, &config);

    Ok(warp::reply::with_status(
        json(&ResponseProviders {
            providers: page.groups,
            total_count: page.total_count,
            total_activated_stake: page.total_activated_stake,
            current_epoch: page.current_epoch,
            net_apy_updated_at,
        }),
        StatusCode::OK,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(secs: i64, nanos: u32) -> Timestamp {
        Timestamp::from_nanosecond(secs as i128 * 1_000_000_000 + nanos as i128).unwrap()
    }

    #[test]
    fn net_apy_updated_at_keeps_timestamp_text() {
        let response = |net_apy_updated_at| ResponseProviders {
            providers: Vec::new(),
            total_count: 0,
            total_activated_stake: Decimal::ZERO,
            current_epoch: None,
            net_apy_updated_at,
        };
        let value = serde_json::to_value(response(Some(ts(1_785_456_000, 120_000_000)))).unwrap();
        assert_eq!(value["net_apy_updated_at"], "2026-07-31T00:00:00.120Z");
        let value = serde_json::to_value(response(None)).unwrap();
        assert_eq!(value["net_apy_updated_at"], serde_json::Value::Null);
    }
}
