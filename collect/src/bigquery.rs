use anyhow::{bail, Context};
use base64::{prelude::BASE64_STANDARD, Engine};
use google_cloud_auth::credentials::{service_account, user_account, Credentials};
use google_cloud_bigquery::client::BigQuery as BqClient;
use log::info;

pub(crate) const GOOGLE_BQ_PROJECT_ID: &str = "data-store-406413";

/// The deployments hand the key over in this variable, not as a file. google-cloud-auth 1.x reads
/// only `GOOGLE_APPLICATION_CREDENTIALS` (a path) and otherwise falls back to the GCE metadata
/// server, which does not exist outside Google Cloud.
const CREDENTIALS_JSON_ENV: &str = "GOOGLE_APPLICATION_CREDENTIALS_JSON";

/// The BigQuery client for every collector. A key in `GOOGLE_APPLICATION_CREDENTIALS_JSON` wins;
/// without it the client takes Application Default Credentials (`GOOGLE_APPLICATION_CREDENTIALS`
/// file, gcloud login), as local runs do.
pub(crate) async fn create_bigquery_client() -> anyhow::Result<BqClient> {
    let builder = BqClient::builder().with_project_id(GOOGLE_BQ_PROJECT_ID);
    let builder = match std::env::var(CREDENTIALS_JSON_ENV) {
        Ok(raw) if !raw.trim().is_empty() => {
            info!("Authenticating to BigQuery with the key from {CREDENTIALS_JSON_ENV}");
            builder.with_credentials(credentials_from_json_env(&raw)?)
        }
        _ => builder,
    };
    Ok(builder.build().await?)
}

/// Accepts the key as raw JSON or base64-encoded JSON, as google-cloud-auth 0.17 did.
fn credentials_from_json_env(raw: &str) -> anyhow::Result<Credentials> {
    let raw = raw.trim();
    let json = if raw.starts_with('{') {
        raw.as_bytes().to_vec()
    } else {
        BASE64_STANDARD
            .decode(raw)
            .with_context(|| format!("{CREDENTIALS_JSON_ENV} is neither JSON nor base64"))?
    };
    let key: serde_json::Value = serde_json::from_slice(&json)
        .with_context(|| format!("{CREDENTIALS_JSON_ENV} does not hold valid JSON"))?;
    let credentials = match key.get("type").and_then(|t| t.as_str()) {
        Some("service_account") => service_account::Builder::new(key).build(),
        Some("authorized_user") => user_account::Builder::new(key).build(),
        other => bail!("{CREDENTIALS_JSON_ENV} holds an unsupported credential type: {other:?}"),
    };
    credentials.with_context(|| format!("{CREDENTIALS_JSON_ENV} holds a malformed key"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn service_account_key() -> String {
        serde_json::json!({
            "type": "service_account",
            "client_email": "collector@test-project.iam.gserviceaccount.com",
            "private_key_id": "test-private-key-id",
            "private_key": "-----BEGIN PRIVATE KEY-----\nTEST\n-----END PRIVATE KEY-----\n",
            "project_id": "test-project",
        })
        .to_string()
    }

    #[tokio::test]
    async fn reads_a_raw_json_service_account_key() {
        credentials_from_json_env(&service_account_key()).unwrap();
    }

    #[tokio::test]
    async fn reads_a_base64_service_account_key() {
        credentials_from_json_env(&BASE64_STANDARD.encode(service_account_key())).unwrap();
    }

    #[tokio::test]
    async fn reads_an_authorized_user_key() {
        let key = serde_json::json!({
            "type": "authorized_user",
            "client_id": "test-client-id",
            "client_secret": "test-client-secret",
            "refresh_token": "test-refresh-token",
        });
        credentials_from_json_env(&key.to_string()).unwrap();
    }

    #[test]
    fn rejects_an_unsupported_type() {
        let err = credentials_from_json_env(r#"{"type":"external_account"}"#).unwrap_err();
        assert!(
            err.to_string().contains("unsupported credential type"),
            "{err:#}"
        );
    }

    #[test]
    fn rejects_garbage() {
        credentials_from_json_env("not a key!").unwrap_err();
    }

    #[test]
    fn rejects_a_service_account_key_missing_fields() {
        credentials_from_json_env(r#"{"type":"service_account"}"#).unwrap_err();
    }
}
