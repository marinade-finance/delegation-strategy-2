use crate::context::WrappedContext;
use crate::utils::response::{resolve_from_epoch, response_error};
use jiff::Timestamp;
use log::{error, info};
use serde::{Deserialize, Serialize};
use store::dto::EventEpochRecord;
use store::validators_events::get_events_with_context;
use tokio_postgres::Client;
use warp::{http::StatusCode, reply::json, Reply};

#[derive(Serialize, Debug, utoipa::ToSchema)]
pub struct ResponseEvents {
    events: Vec<EventEpochRecord>,
}

#[derive(Deserialize, Serialize, Debug, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct QueryParams {
    /// Lower-bound epoch (inclusive). Mutually exclusive with `query_from_date`. Defaults to the last 90 epochs.
    query_from_epoch: Option<u64>,
    /// Lower-bound date (RFC3339), resolved to the first epoch ending on/after it. Mutually exclusive with `query_from_epoch`.
    #[param(value_type = Option<String>, format = DateTime)]
    query_from_date: Option<Timestamp>,
}

impl QueryParams {
    async fn resolve_from_epoch(&self, psql: &Client) -> Result<Option<u64>, (StatusCode, String)> {
        resolve_from_epoch(psql, self.query_from_epoch, self.query_from_date).await
    }
}

#[utoipa::path(
    get,
    tag = "Validators",
    operation_id = "List per-epoch validator events",
    description = "Per-epoch performance, downtime and PSR settlement events for a validator. `settlements[].reason` / `.meta` are raw upstream JSON.",
    path = "/validators/{vote_account}/events",
    params(
        ("vote_account" = String, Path, description = "Vote account or identity of the validator"),
        QueryParams
    ),
    responses(
        (status = 200, body = ResponseEvents),
        (status = 400, description = "Invalid query params (query_from_epoch / query_from_date are mutually exclusive, or query_from_date is outside the recorded epoch range)"),
        (status = 404, description = "No validator found for the given vote account or identity"),
        (status = 500, description = "Failed to fetch records")
    )
)]
pub async fn handler(
    vote_account: String,
    query_params: QueryParams,
    context: WrappedContext,
) -> Result<impl Reply, warp::Rejection> {
    info!("Fetching events {:?}", vote_account);

    let validators = context.read().await.cache.get_validators();
    let validator = validators.iter().find(|(_vote_key, record)| {
        record.identity == vote_account || record.vote_account == vote_account
    });

    let vote_key = match validator {
        Some((vote_key, _validator)) => vote_key.clone(),
        None => {
            error!("No validator found for {}", vote_account);
            return Ok(response_error(
                StatusCode::NOT_FOUND,
                "Failed to fetch records!".into(),
            ));
        }
    };

    let ctx = context.read().await;

    let from_epoch = match query_params.resolve_from_epoch(&ctx.psql_client).await {
        Ok(from_epoch) => from_epoch,
        Err((status, message)) => return Ok(response_error(status, message)),
    };

    let events = match get_events_with_context(&ctx.psql_client, &vote_key, from_epoch).await {
        Ok(events) => events,
        Err(err) => {
            error!("Failed to fetch events for {vote_account}: {err}");
            return Ok(response_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to fetch records!".into(),
            ));
        }
    };

    Ok(warp::reply::with_status(
        json(&ResponseEvents { events }),
        StatusCode::OK,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn query(path: &str) -> Result<Option<Timestamp>, warp::Rejection> {
        warp::test::request()
            .path(path)
            .filter(&warp::query::<QueryParams>())
            .await
            .map(|params| params.query_from_date)
    }

    #[tokio::test]
    async fn query_from_date_decodes() {
        let accepted = [
            (
                "/?query_from_date=2024-01-01T00:00:00Z",
                Timestamp::new(1_704_067_200, 0).unwrap(),
            ),
            (
                "/?query_from_date=2024-01-01T00:00:00.123Z",
                Timestamp::new(1_704_067_200, 123_000_000).unwrap(),
            ),
            (
                "/?query_from_date=2024-01-01T00:00:00%2B00:00",
                Timestamp::new(1_704_067_200, 0).unwrap(),
            ),
            (
                "/?query_from_date=2024-01-01T02:00:00%2B02:00",
                Timestamp::new(1_704_067_200, 0).unwrap(),
            ),
        ];
        for (path, expected) in accepted {
            assert_eq!(query(path).await.unwrap(), Some(expected), "{path}");
        }
        assert_eq!(query("/?").await.unwrap(), None);

        for path in [
            "/?query_from_date=2024-01-01",
            "/?query_from_date=garbage",
            "/?query_from_date=",
        ] {
            assert!(query(path).await.is_err(), "{path}");
        }
    }

    #[tokio::test]
    async fn query_from_date_exotic_inputs() {
        let cases = [
            ("2024-01-01T00:00Z", Some((1_704_067_200, 0))),
            ("20240101T000000Z", Some((1_704_067_200, 0))),
            ("2024-01-01T00:00:00%2B02", Some((1_704_060_000, 0))),
            ("2024-01-01T00:00:00%2B02:00:00", Some((1_704_060_000, 0))),
            ("2024-01-01T00:00:00%2B25:00", Some((1_703_977_200, 0))),
            ("2024-01-01T00:00:00,5Z", Some((1_704_067_200, 500_000_000))),
            (
                "2024-01-01T00:00:00%2B00:00%5BUTC%5D",
                Some((1_704_067_200, 0)),
            ),
            ("2024-01-01T23:59:60Z", Some((1_704_153_599, 0))),
            ("2024-01-01T00:00:00.1234567891Z", None),
            ("2024-01-01T00:00:00%20UTC", None),
            ("2024-01-01T00:00:00%20Z", None),
            ("2024-1-01T00:00:00Z", None),
            ("%202024-01-01T00:00:00Z", None),
            ("%2B2024-01-01T00:00:00Z", None),
            ("2024-01-01%20%2000:00:00Z", None),
            ("2024-01-01T00:00:00%E2%88%9202:00", None),
        ];
        for (value, expected) in cases {
            let path = format!("/?query_from_date={value}");
            let read = query(&path).await.ok().flatten();
            assert_eq!(
                read,
                expected.map(|(s, n)| Timestamp::new(s, n).unwrap()),
                "{path}"
            );
        }
    }
}
