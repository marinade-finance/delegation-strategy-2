use anyhow::Context;
use base64::{prelude::BASE64_STANDARD, Engine};
use google_cloud_auth::credentials::{service_account, Credentials};
use google_cloud_bigquery::client::BigQuery as BqClient;

pub const GOOGLE_BQ_PROJECT_ID: &str = "data-store-406413";

/// The deployments pass the service-account key in this variable. google-cloud-auth 1.x does not
/// read it: it takes only a key file from `GOOGLE_APPLICATION_CREDENTIALS`, else asks the GCE
/// metadata server, which our cluster does not have.
const CREDENTIALS_JSON_ENV: &str = "GOOGLE_APPLICATION_CREDENTIALS_JSON";

/// The key from `GOOGLE_APPLICATION_CREDENTIALS_JSON` when set, else Application Default Credentials.
pub async fn create_bigquery_client() -> anyhow::Result<BqClient> {
    let mut builder = BqClient::builder().with_project_id(GOOGLE_BQ_PROJECT_ID);
    if let Some(key) = std::env::var(CREDENTIALS_JSON_ENV)
        .ok()
        .filter(|k| !k.is_empty())
    {
        builder = builder.with_credentials(service_account_credentials(&key)?);
    }
    Ok(builder.build().await?)
}

/// Raw or base64-encoded JSON, both of which google-cloud-auth 0.17 accepted.
fn service_account_credentials(key: &str) -> anyhow::Result<Credentials> {
    let json = BASE64_STANDARD
        .decode(key.trim())
        .unwrap_or_else(|_| key.as_bytes().to_vec());
    let key = serde_json::from_slice(&json)
        .with_context(|| format!("{CREDENTIALS_JSON_ENV} is not JSON"))?;
    service_account::Builder::new(key)
        .build()
        .with_context(|| format!("{CREDENTIALS_JSON_ENV} is not a service-account key"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = r#"{"type":"service_account","client_email":"c@p.iam.gserviceaccount.com","private_key_id":"id","private_key":"-----BEGIN PRIVATE KEY-----\nTEST\n-----END PRIVATE KEY-----\n","project_id":"p"}"#;

    #[tokio::test]
    async fn reads_a_raw_or_base64_key() {
        service_account_credentials(KEY).unwrap();
        service_account_credentials(&BASE64_STANDARD.encode(KEY)).unwrap();
    }

    #[test]
    fn rejects_what_is_not_a_service_account_key() {
        service_account_credentials("not a key!").unwrap_err();
        service_account_credentials(r#"{"type":"service_account"}"#).unwrap_err();
    }
}
