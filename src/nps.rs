use std::collections::HashSet;
use std::time::Duration;

use actix_web::rt::time::interval;
use hc_helper::airtable::{AirtableTable, create_records};
use hc_helper::keys::airtable_token;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::submit::{AIRTABLE_CLIENT, airtable_table};

const PUSH_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
const TAG: &str = "folktale";
const TAGS_FIELD: &str = "Tags (Comma Separated)";
const NPS_FIELD: &str = "NPS";
const POSITIVES_FIELD: &str = "What are we doing well?";
const IMPROVEMENTS_FIELD: &str = "How can we improve?";

fn var(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|value| !value.is_empty())
}

fn unified() -> Option<(AirtableTable, String)> {
    let table = AirtableTable {
        token: airtable_token(),
        base_id: var("AIRTABLE_UNIFIED_BASE_ID")?,
        table_id_or_name: var("AIRTABLE_UNIFIED_NPS_TABLE").unwrap_or_else(|| "NPS".to_string()),
    };
    Some((table, var("AIRTABLE_UNIFIED_YSWS_RECORD_ID")?))
}

#[derive(Deserialize)]
struct Page<T> {
    records: Vec<Record<T>>,
    offset: Option<String>,
}

#[derive(Deserialize)]
struct Record<T> {
    id: String,
    #[serde(rename = "createdTime")]
    created_time: String,
    fields: T,
}

async fn list_records<T: DeserializeOwned>(
    table: &AirtableTable,
    formula: &str,
    fields: &[&str],
) -> anyhow::Result<Vec<Record<T>>> {
    let mut url = reqwest::Url::parse("https://api.airtable.com/v0")?;
    url.path_segments_mut()
        .map_err(|_| anyhow::anyhow!("cannot build the Airtable table URL"))?
        .extend([table.base_id.as_str(), table.table_id_or_name.as_str()]);

    let mut records = Vec::new();
    let mut offset: Option<String> = None;
    loop {
        let mut page_url = url.clone();
        {
            let mut query = page_url.query_pairs_mut();
            query.append_pair("filterByFormula", formula);
            for field in fields {
                query.append_pair("fields[]", field);
            }
            if let Some(offset) = &offset {
                query.append_pair("offset", offset);
            }
        }
        let response = AIRTABLE_CLIENT
            .get(page_url)
            .bearer_auth(&table.token)
            .send()
            .await?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            anyhow::bail!(
                "Airtable returned {status} listing {}: {body}",
                table.table_id_or_name
            );
        }
        let page: Page<T> = response.json().await?;
        records.extend(page.records);
        match page.offset {
            Some(next) => offset = Some(next),
            None => return Ok(records),
        }
    }
}

#[derive(Deserialize)]
struct Tagged {
    #[serde(rename = "Tags (Comma Separated)")]
    tags: String,
}

#[derive(Deserialize)]
struct Response {
    #[serde(rename = "NPS")]
    score: f64,
    #[serde(rename = "What are we doing well?")]
    positives: Option<String>,
    #[serde(rename = "How can we improve?")]
    improvements: Option<String>,
}

#[derive(Serialize)]
struct NpsFields<'a> {
    #[serde(rename = "On a scale from 1-10, how likely are you to recommend this YSWS to a friend?")]
    score: f64,
    #[serde(rename = "YSWS")]
    ysws: [&'a str; 1],
    #[serde(
        rename = "What are we doing well?",
        skip_serializing_if = "Option::is_none"
    )]
    positives: Option<&'a str>,
    #[serde(
        rename = "How can we improve?",
        skip_serializing_if = "Option::is_none"
    )]
    improvements: Option<&'a str>,
    #[serde(rename = "Override Created At")]
    created_at: &'a str,
    #[serde(rename = "Tags (Comma Separated)")]
    tags: String,
}

async fn push(unified: &AirtableTable, ysws: &str) -> anyhow::Result<usize> {
    let source = airtable_table()?;
    let prefix = format!("{TAG},");

    let pushed: HashSet<String> = list_records::<Tagged>(
        unified,
        &format!("LEFT({{{TAGS_FIELD}}}, {}) = '{prefix}'", prefix.len()),
        &[TAGS_FIELD],
    )
    .await?
    .into_iter()
    .filter_map(|record| {
        record
            .fields
            .tags
            .strip_prefix(&prefix)
            .map(|id| id.trim().to_string())
    })
    .collect();

    let responses = list_records::<Response>(
        &source,
        &format!("{{{NPS_FIELD}}}"),
        &[NPS_FIELD, POSITIVES_FIELD, IMPROVEMENTS_FIELD],
    )
    .await?;

    let unsent: Vec<NpsFields> = responses
        .iter()
        .filter(|record| !pushed.contains(&record.id))
        .map(|record| NpsFields {
            score: record.fields.score,
            ysws: [ysws],
            positives: record.fields.positives.as_deref(),
            improvements: record.fields.improvements.as_deref(),
            created_at: &record.created_time,
            tags: format!("{prefix}{}", record.id),
        })
        .collect();
    let count = unsent.len();
    if count > 0 {
        create_records(unified.clone(), unsent).await?;
    }
    Ok(count)
}

pub fn spawn() {
    let Some((unified, ysws)) = unified() else {
        eprintln!("Unified NPS isn't configured; NPS responses won't be pushed");
        return;
    };
    actix_web::rt::spawn(async move {
        let mut ticks = interval(PUSH_INTERVAL);
        loop {
            ticks.tick().await;
            match push(&unified, &ysws).await {
                Ok(count) => println!("Pushed {count} NPS response(s) to Unified"),
                Err(e) => eprintln!("Pushing NPS responses to Unified failed: {e:#}"),
            }
        }
    });
}
