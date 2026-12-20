use crate::auth::AssemblyApiKey;
use klaw_spec::CalendarDate;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use thiserror::Error;
use url::Url;

pub const OPEN_ASSEMBLY_ENDPOINT: &str =
    "https://open.assembly.go.kr/portal/openapi/nzmimeepazxkubdpn";
pub const USER_AGENT: &str = concat!("klaw-bills/", env!("CARGO_PKG_VERSION"));
const SERVICE_KEY: &str = "nzmimeepazxkubdpn";
const SUCCESS_CODE: &str = "INFO-000";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BillQuery {
    pub age: String,
    pub page_index: u32,
    pub page_size: u32,
    pub bill_no: Option<String>,
}

impl BillQuery {
    pub fn new(age: impl Into<String>, page_index: u32, page_size: u32) -> Self {
        Self {
            age: age.into(),
            page_index,
            page_size,
            bill_no: None,
        }
    }

    pub fn with_bill_no(mut self, bill_no: impl Into<String>) -> Self {
        self.bill_no = Some(bill_no.into());
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssemblyBillSummary {
    pub bill_id: String,
    pub bill_no: String,
    pub bill_name: String,
    pub proposer: String,
    pub propose_dt: CalendarDate,
    pub committee: Option<String>,
    pub proc_result: Option<String>,
    pub detail_link: Option<String>,
    pub age: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BillPage {
    pub total_count: u64,
    pub result_code: String,
    pub result_message: String,
    pub source_url_redacted: String,
    pub payload_sha256: String,
    pub items: Vec<AssemblyBillSummary>,
}

#[derive(Debug, Error)]
pub enum ClientError {
    #[error("invalid endpoint URL: {0}")]
    InvalidUrl(String),
    #[error("HTTP request failed: {0}")]
    Http(String),
    #[error("failed to parse Open Assembly JSON response: {0}")]
    ParseJson(String),
    #[error("Open Assembly API returned error {code}: {message}")]
    ApiError { code: String, message: String },
    #[error("unexpected Open Assembly response structure: {0}")]
    InvalidResponse(String),
    #[error("invalid PROPOSE_DT {raw:?} for bill {bill_no}")]
    InvalidDate { bill_no: String, raw: String },
}

pub trait BillSource {
    fn fetch_bills(&self, query: &BillQuery) -> Result<BillPage, ClientError>;
}

pub struct OpenAssemblyClient {
    key: AssemblyApiKey,
    endpoint: String,
    http: reqwest::blocking::Client,
}

impl OpenAssemblyClient {
    pub fn new(key: AssemblyApiKey) -> Result<Self, ClientError> {
        Self::with_endpoint(key, OPEN_ASSEMBLY_ENDPOINT)
    }

    pub fn with_endpoint(
        key: AssemblyApiKey,
        endpoint: impl Into<String>,
    ) -> Result<Self, ClientError> {
        let http = reqwest::blocking::Client::builder()
            .user_agent(USER_AGENT)
            .build()
            .map_err(|e| ClientError::Http(e.to_string()))?;
        Ok(Self {
            key,
            endpoint: endpoint.into(),
            http,
        })
    }

    fn build_urls(&self, query: &BillQuery) -> Result<(Url, String), ClientError> {
        let mut live = Url::parse(&self.endpoint)
            .map_err(|e| ClientError::InvalidUrl(self.key.redact_text(&e.to_string())))?;
        let mut redacted = live.clone();

        {
            let mut pairs = live.query_pairs_mut();
            pairs.append_pair("KEY", self.key.expose());
            pairs.append_pair("Type", "json");
            pairs.append_pair("AGE", &query.age);
            pairs.append_pair("pIndex", &query.page_index.to_string());
            pairs.append_pair("pSize", &query.page_size.to_string());
            if let Some(bill_no) = &query.bill_no {
                pairs.append_pair("BILL_NO", bill_no);
            }
        }

        {
            let mut pairs = redacted.query_pairs_mut();
            pairs.append_pair("KEY", "[REDACTED]");
            pairs.append_pair("Type", "json");
            pairs.append_pair("AGE", &query.age);
            pairs.append_pair("pIndex", &query.page_index.to_string());
            pairs.append_pair("pSize", &query.page_size.to_string());
            if let Some(bill_no) = &query.bill_no {
                pairs.append_pair("BILL_NO", bill_no);
            }
        }

        Ok((live, redacted.to_string()))
    }
}

impl BillSource for OpenAssemblyClient {
    fn fetch_bills(&self, query: &BillQuery) -> Result<BillPage, ClientError> {
        let (live_url, redacted_url) = self.build_urls(query)?;
        let resp = self
            .http
            .get(live_url)
            .send()
            .map_err(|e| ClientError::Http(self.key.redact_text(&e.to_string())))?;
        let status = resp.status();
        let bytes = resp
            .bytes()
            .map_err(|e| ClientError::Http(self.key.redact_text(&e.to_string())))?;
        if !status.is_success() {
            return Err(ClientError::Http(format!(
                "HTTP {} from {}",
                status.as_u16(),
                redacted_url
            )));
        }
        parse_open_assembly_response(&bytes, redacted_url)
    }
}

#[derive(Debug, Deserialize)]
struct RawBillRow {
    #[serde(rename = "BILL_ID")]
    bill_id: String,
    #[serde(rename = "BILL_NO")]
    bill_no: String,
    #[serde(rename = "BILL_NAME")]
    bill_name: String,
    #[serde(rename = "PROPOSER", default)]
    proposer: String,
    #[serde(rename = "PROPOSE_DT")]
    propose_dt: String,
    #[serde(rename = "COMMITTEE", default)]
    committee: Option<String>,
    #[serde(rename = "PROC_RESULT", default)]
    proc_result: Option<String>,
    #[serde(rename = "DETAIL_LINK", default)]
    detail_link: Option<String>,
    #[serde(rename = "AGE", default)]
    age: String,
}

fn non_empty_opt(v: Option<String>) -> Option<String> {
    v.and_then(|s| {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

/// Parses a raw Open Assembly `nzmimeepazxkubdpn` JSON payload and computes its SHA-256 digest.
pub fn parse_open_assembly_response(
    body: &[u8],
    source_url_redacted: impl Into<String>,
) -> Result<BillPage, ClientError> {
    let payload_sha256 = hex::encode(Sha256::digest(body));
    let root: Value =
        serde_json::from_slice(body).map_err(|e| ClientError::ParseJson(e.to_string()))?;

    // Top-level RESULT error envelope (e.g., invalid key or no data)
    if let Some(result) = root.get("RESULT") {
        let code = result
            .get("CODE")
            .and_then(Value::as_str)
            .unwrap_or("UNKNOWN")
            .to_string();
        let message = result
            .get("MESSAGE")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if code != SUCCESS_CODE {
            return Err(ClientError::ApiError { code, message });
        }
    }

    let sections = root
        .get(SERVICE_KEY)
        .and_then(Value::as_array)
        .ok_or_else(|| {
            ClientError::InvalidResponse(format!("missing `{SERVICE_KEY}` array"))
        })?;

    let head = sections
        .first()
        .and_then(|v| v.get("head"))
        .and_then(Value::as_array)
        .ok_or_else(|| {
            ClientError::InvalidResponse(format!("missing `{SERVICE_KEY}[0].head` array"))
        })?;

    let mut total_count: Option<u64> = None;
    let mut result_code: Option<String> = None;
    let mut result_message = String::new();

    for entry in head {
        if let Some(count) = entry.get("list_total_count").and_then(Value::as_u64) {
            total_count = Some(count);
        }
        if let Some(res) = entry.get("RESULT") {
            if let Some(code) = res.get("CODE").and_then(Value::as_str) {
                result_code = Some(code.to_string());
            }
            if let Some(msg) = res.get("MESSAGE").and_then(Value::as_str) {
                result_message = msg.to_string();
            }
        }
    }

    let code = result_code.ok_or_else(|| {
        ClientError::InvalidResponse("missing RESULT.CODE in head".to_string())
    })?;
    if code != SUCCESS_CODE {
        return Err(ClientError::ApiError {
            code,
            message: result_message,
        });
    }

    let rows_val = sections
        .get(1)
        .and_then(|v| v.get("row"))
        .and_then(Value::as_array)
        .ok_or_else(|| {
            ClientError::InvalidResponse(format!("missing `{SERVICE_KEY}[1].row` array"))
        })?;

    let mut items = Vec::with_capacity(rows_val.len());
    for row_val in rows_val {
        let raw: RawBillRow = serde_json::from_value(row_val.clone())
            .map_err(|e| ClientError::ParseJson(e.to_string()))?;
        let propose_dt =
            CalendarDate::parse(raw.propose_dt.trim()).map_err(|_| ClientError::InvalidDate {
                bill_no: raw.bill_no.clone(),
                raw: raw.propose_dt.clone(),
            })?;
        items.push(AssemblyBillSummary {
            bill_id: raw.bill_id.trim().to_string(),
            bill_no: raw.bill_no.trim().to_string(),
            bill_name: raw.bill_name.trim().to_string(),
            proposer: raw.proposer.trim().to_string(),
            propose_dt,
            committee: non_empty_opt(raw.committee),
            proc_result: non_empty_opt(raw.proc_result),
            detail_link: non_empty_opt(raw.detail_link),
            age: raw.age.trim().to_string(),
        });
    }

    Ok(BillPage {
        total_count: total_count.unwrap_or(items.len() as u64),
        result_code: code,
        result_message,
        source_url_redacted: source_url_redacted.into(),
        payload_sha256,
        items,
    })
}
