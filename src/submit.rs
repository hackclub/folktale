use std::collections::{HashMap, HashSet};
use std::future::Ready;
use std::sync::LazyLock;
use std::time::Duration;

use actix_web::{
    HttpRequest, HttpResponse, Responder, cookie::Cookie, get, http::header, post, web,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use hc_helper::airtable::AirtableTable;
use hc_helper::auth::data::{Address, AuthData, forget_auth_token, get_auth_data_with_token};
use hc_helper::auth::login as hca;
use hc_helper::hackatime::data::{
    get_hackatime_project_summaries_with_token, get_hackatime_project_with_token,
};
use hc_helper::hackatime::login as ht;
use hc_helper::keys::{airtable_token, base_url};
use hc_helper::submission::create_unified_with_token;
use serde::{Deserialize, Serialize};
use serde_json::json;

pub const MAX_BODY_BYTES: usize = 9 * 1024 * 1024;
const MAX_SCREENSHOT_BYTES: usize = 5_000_000;
const SCREENSHOT_FIELD: &str = "Screenshot";

pub static AIRTABLE_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(60))
        .build()
        .expect("failed to build HTTP client")
});

fn callback_url(path: &str) -> String {
    format!("{}{path}", base_url().trim_end_matches('/'))
}

#[get("/submit")]
pub async fn submit_page(req: HttpRequest) -> impl Responder {
    let mut classes = Vec::new();
    if hca::get_auth_token_with_handling(&req).is_some() {
        classes.push("authed");
    }
    if ht::get_hackatime_token_with_handling(&req).is_some() {
        classes.push("hackatime");
    }
    let body = include_str!("../ui/submit.html").replacen(
        "<body>",
        &format!("<body class=\"{}\">", classes.join(" ")),
        1,
    );
    HttpResponse::Ok()
        .insert_header((header::CONTENT_TYPE, "text/html; charset=utf-8"))
        .insert_header((header::CACHE_CONTROL, "no-store"))
        .body(body)
}

#[get("/yay")]
pub async fn yay() -> impl Responder {
    HttpResponse::Ok()
        .insert_header((header::CONTENT_TYPE, "text/html; charset=utf-8"))
        .body(include_str!("../ui/yay.html"))
}

#[get("/submit/login")]
pub async fn login(req: HttpRequest) -> HttpResponse {
    let scopes = hca::Scopes {
        openid: false,
        profile: false,
        email: false,
        name: false,
        slack_id: false,
        phone_number: true,
        verification_status: true,
        basic_info: true,
        addresses: true,
    };
    hca::handle_login(&req, scopes, callback_url("/submit/callback")).await
}

#[get("/submit/callback")]
pub async fn callback(req: HttpRequest, query: web::Query<hca::CallbackArgs>) -> HttpResponse {
    hca::handle_callback::<fn(String) -> Ready<()>>(
        &req,
        query,
        callback_url("/submit/callback"),
        "/submit".to_string(),
        None,
        true,
    )
    .await
}

#[post("/submit/logout")]
pub async fn logout(req: HttpRequest) -> HttpResponse {
    if let Some(token) = hca::get_auth_token_with_handling(&req) {
        forget_auth_token(&token);
    }
    let mut response = HttpResponse::SeeOther()
        .insert_header((header::LOCATION, "/submit"))
        .finish();
    for path in ["/submit", "/"] {
        let mut cookie = Cookie::new(hca::TOKEN_COOKIE, "");
        cookie.set_path(path);
        cookie.set_secure(true);
        cookie.set_http_only(true);
        let _ = response.add_removal_cookie(&cookie);
    }
    response
}

#[get("/submit/hackatime/login")]
pub async fn hackatime_login(req: HttpRequest) -> HttpResponse {
    let scopes = ht::Scopes {
        profile: true,
        read: true,
        admin: false,
    };
    ht::handle_login(
        &req,
        scopes,
        callback_url("/submit/hackatime/callback"),
        true,
    )
    .await
}

#[get("/submit/hackatime/callback")]
pub async fn hackatime_callback(
    req: HttpRequest,
    query: web::Query<ht::CallbackArgs>,
) -> HttpResponse {
    ht::handle_callback::<fn(String) -> Ready<()>>(
        &req,
        query,
        callback_url("/submit/hackatime/callback"),
        "/submit".to_string(),
        None,
        true,
    )
    .await
}

fn is_unauthorized(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<reqwest::Error>()
        .and_then(|e| e.status())
        .is_some_and(|s| s == 401 || s == 403)
}

fn shipping_address(data: &AuthData) -> Option<Address> {
    data.primary_address()
        .or_else(|| data.addresses.first().cloned())
}

fn format_address(address: &Address) -> String {
    let name = format!("{} {}", address.first_name, address.last_name);
    let region = [
        address.city.as_str(),
        address.state.as_str(),
        address.postal_code.as_str(),
    ]
    .iter()
    .filter(|part| !part.is_empty())
    .copied()
    .collect::<Vec<_>>()
    .join(", ");
    [
        name.trim(),
        address.line_1.as_str(),
        address.line_2.as_str(),
        region.as_str(),
        address.country.as_str(),
    ]
    .iter()
    .filter(|line| !line.is_empty())
    .copied()
    .collect::<Vec<_>>()
    .join("\n")
}

#[derive(Serialize)]
struct Me {
    signed_in: bool,
    address: Option<String>,
}

async fn me_response(req: &HttpRequest) -> HttpResponse {
    let signed_out = || {
        HttpResponse::Ok().json(Me {
            signed_in: false,
            address: None,
        })
    };
    let Some(token) = hca::get_auth_token_with_handling(req) else {
        return signed_out();
    };
    match get_auth_data_with_token(&token).await {
        Ok(data) => HttpResponse::Ok()
            .insert_header((header::CACHE_CONTROL, "no-store"))
            .json(Me {
                signed_in: true,
                address: shipping_address(&data).map(|a| format_address(&a)),
            }),
        Err(e) if is_unauthorized(&e) => signed_out(),
        Err(e) => {
            eprintln!("Could not fetch Hack Club Auth data: {e:#}");
            HttpResponse::BadGateway().finish()
        }
    }
}

#[get("/submit/me")]
pub async fn me(req: HttpRequest) -> HttpResponse {
    me_response(&req).await
}

#[post("/submit/address/refetch")]
pub async fn refetch_address(req: HttpRequest) -> HttpResponse {
    if let Some(token) = hca::get_auth_token_with_handling(&req) {
        forget_auth_token(&token);
    }
    me_response(&req).await
}

#[derive(Serialize)]
struct ProjectView {
    name: String,
    hours: f64,
    last_modified: Option<String>,
}

#[get("/submit/hackatime/projects")]
pub async fn hackatime_projects(req: HttpRequest) -> HttpResponse {
    let Some(token) = ht::get_hackatime_token_with_handling(&req) else {
        return HttpResponse::Unauthorized().finish();
    };
    match get_hackatime_project_summaries_with_token(&token).await {
        Ok(projects) => {
            let mut projects: Vec<ProjectView> = projects
                .into_iter()
                .map(|p| ProjectView {
                    name: p.name,
                    hours: p.total_duration_seconds / 3600.0,
                    last_modified: p.most_recent_heartbeat,
                })
                .collect();
            projects.sort_by(|a, b| b.last_modified.cmp(&a.last_modified));
            HttpResponse::Ok()
                .insert_header((header::CACHE_CONTROL, "no-store"))
                .json(projects)
        }
        Err(e) if is_unauthorized(&e) => HttpResponse::Unauthorized().finish(),
        Err(e) => {
            eprintln!("Could not fetch Hackatime projects: {e:#}");
            HttpResponse::BadGateway().finish()
        }
    }
}

#[derive(Deserialize)]
pub struct Submission {
    code_url: String,
    description: String,
    screenshot: String,
    #[serde(default)]
    hackatime_projects: Vec<String>,
    address_confirmed: bool,
    customs_confirmed: bool,
    #[serde(default)]
    heard_from: String,
    #[serde(default)]
    doing_well: String,
    #[serde(default)]
    improve: String,
    recommend: u8,
}

#[derive(Serialize)]
struct ExtraFields {
    #[serde(
        rename = "How did you hear about this?",
        skip_serializing_if = "Option::is_none"
    )]
    heard_from: Option<String>,
    #[serde(
        rename = "What are we doing well?",
        skip_serializing_if = "Option::is_none"
    )]
    doing_well: Option<String>,
    #[serde(
        rename = "How can we improve?",
        skip_serializing_if = "Option::is_none"
    )]
    improve: Option<String>,
    #[serde(rename = "NPS")]
    recommend: u8,
    #[serde(rename = "Phone Number", skip_serializing_if = "Option::is_none")]
    phone_number: Option<String>,
    #[serde(rename = "Hackatime Project", skip_serializing_if = "Option::is_none")]
    hackatime_projects: Option<String>,
    #[serde(
        rename = "Optional - Override Hours Spent",
        skip_serializing_if = "Option::is_none"
    )]
    override_hours: Option<f64>,
}

fn optional(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_string())
}

#[derive(Default)]
struct HackatimeFields {
    names: Vec<String>,
    dated_names: Vec<String>,
    override_hours: Option<f64>,
}

fn has_date(heartbeat: &Option<String>) -> bool {
    heartbeat
        .as_deref()
        .and_then(|hb| hb.split('T').next())
        .is_some_and(|date| !date.is_empty())
}

async fn hackatime_fields(token: Option<&str>, requested: &[String]) -> HackatimeFields {
    let mut fields = HackatimeFields::default();
    if requested.is_empty() {
        return fields;
    }
    let Some(token) = token else {
        eprintln!("Hackatime projects were submitted without a Hackatime token; leaving them out");
        return fields;
    };
    let summaries = match get_hackatime_project_summaries_with_token(token).await {
        Ok(summaries) => summaries,
        Err(e) => {
            eprintln!("Could not fetch Hackatime projects; leaving them out: {e:#}");
            return fields;
        }
    };
    let seconds_by_name: HashMap<&str, f64> = summaries
        .iter()
        .map(|p| (p.name.as_str(), p.total_duration_seconds))
        .collect();

    let mut seen = HashSet::new();
    let mut seconds = 0.0;
    let mut unknown = 0usize;
    for name in requested {
        let name = name.as_str();
        if !seen.insert(name) {
            continue;
        }
        let Some(project_seconds) = seconds_by_name.get(name) else {
            unknown += 1;
            continue;
        };
        seconds += project_seconds;
        fields.names.push(name.to_string());
        match get_hackatime_project_with_token(token, name.trim()).await {
            Ok(project)
                if has_date(&project.first_heartbeat) && has_date(&project.last_heartbeat) =>
            {
                fields.dated_names.push(name.to_string());
            }
            Ok(_) => eprintln!(
                "Hackatime project {name:?} has no heartbeat dates; leaving its date range out"
            ),
            Err(e) => eprintln!(
                "Could not fetch Hackatime project {name:?}; leaving its date range out: {e:#}"
            ),
        }
    }
    if unknown > 0 {
        eprintln!(
            "{unknown} submitted Hackatime project(s) aren't on the user's account; leaving them out"
        );
    }
    if !fields.names.is_empty() {
        fields.override_hours = Some((seconds / 3600.0 * 10.0).round() / 10.0);
    }
    fields
}

enum SubmitError {
    Invalid(&'static str),
    SessionExpired,
    NotEligible,
    NoAddress,
    Internal(anyhow::Error),
}

impl From<anyhow::Error> for SubmitError {
    fn from(error: anyhow::Error) -> Self {
        SubmitError::Internal(error)
    }
}

impl SubmitError {
    fn into_response(self) -> HttpResponse {
        let (mut response, message) = match self {
            SubmitError::Invalid(message) => {
                (HttpResponse::BadRequest(), Some(message.to_string()))
            }
            SubmitError::SessionExpired => (
                HttpResponse::Unauthorized(),
                Some(
                    "Your Hack Club Auth session expired. Reload the page and sign in again."
                        .to_string(),
                ),
            ),
            SubmitError::NotEligible => (
                HttpResponse::Forbidden(),
                Some(
                    "Hack Club Auth says your account isn't eligible to submit. Check your verification status on Hack Club Auth."
                        .to_string(),
                ),
            ),
            SubmitError::NoAddress => (
                HttpResponse::UnprocessableEntity(),
                Some(
                    "You don't have an address on Hack Club Auth. Add one there, then refetch it above."
                        .to_string(),
                ),
            ),
            SubmitError::Internal(error) => {
                eprintln!("Submission failed: {error:#}");
                (HttpResponse::InternalServerError(), None)
            }
        };
        response.json(json!({ "ok": false, "message": message }))
    }
}

fn sniff_image(bytes: &[u8]) -> Option<(&'static str, &'static str)> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
        Some(("image/png", "png"))
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some(("image/jpeg", "jpg"))
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some(("image/webp", "webp"))
    } else if bytes.len() >= 12
        && &bytes[4..8] == b"ftyp"
        && matches!(
            &bytes[8..12],
            b"heic" | b"heix" | b"hevc" | b"hevx" | b"mif1" | b"msf1"
        )
    {
        Some(("image/heic", "heic"))
    } else {
        None
    }
}

pub fn airtable_table() -> anyhow::Result<AirtableTable> {
    let base_id = std::env::var("AIRTABLE_BASE_ID").unwrap_or_default();
    let table_id_or_name = std::env::var("AIRTABLE_TABLE").unwrap_or_default();
    let token = airtable_token();
    if base_id.is_empty() || table_id_or_name.is_empty() || token.is_empty() {
        anyhow::bail!("AIRTABLE_TOKEN, AIRTABLE_BASE_ID and AIRTABLE_TABLE must be set");
    }
    Ok(AirtableTable {
        token,
        base_id,
        table_id_or_name,
    })
}

async fn upload_screenshot(
    table: &AirtableTable,
    record_id: &str,
    content_type: &str,
    filename: &str,
    base64_data: &str,
) -> anyhow::Result<()> {
    let url = format!(
        "https://content.airtable.com/v0/{}/{record_id}/{SCREENSHOT_FIELD}/uploadAttachment",
        table.base_id
    );
    let response = AIRTABLE_CLIENT
        .post(url)
        .bearer_auth(&table.token)
        .json(&json!({
            "contentType": content_type,
            "file": base64_data,
            "filename": filename,
        }))
        .send()
        .await?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        anyhow::bail!("Airtable screenshot upload returned {status}: {body}");
    }
    Ok(())
}

async fn delete_record(table: &AirtableTable, record_id: &str) -> anyhow::Result<()> {
    let mut url = reqwest::Url::parse("https://api.airtable.com/v0")?;
    url.path_segments_mut()
        .map_err(|_| anyhow::anyhow!("cannot build the Airtable record URL"))?
        .extend([
            table.base_id.as_str(),
            table.table_id_or_name.as_str(),
            record_id,
        ]);
    AIRTABLE_CLIENT
        .delete(url)
        .bearer_auth(&table.token)
        .send()
        .await?
        .error_for_status()?;
    Ok(())
}

async fn process(req: &HttpRequest, body: Submission) -> Result<(), SubmitError> {
    let code_url = body.code_url.trim().to_string();
    let description = body.description.trim().to_string();
    if code_url.is_empty() {
        return Err(SubmitError::Invalid("Enter your GitHub repository URL."));
    }
    if description.is_empty() {
        return Err(SubmitError::Invalid("Enter a description of your project."));
    }
    if !(1..=10).contains(&body.recommend) {
        return Err(SubmitError::Invalid(
            "Pick how likely you are to recommend Hack Club Folktale.",
        ));
    }
    if !body.address_confirmed || !body.customs_confirmed {
        return Err(SubmitError::Invalid(
            "Confirm your address and the customs notice.",
        ));
    }

    let auth_token = hca::get_auth_token_with_handling(req).ok_or(SubmitError::SessionExpired)?;

    let base64_data = body.screenshot.trim();
    let bytes = STANDARD
        .decode(base64_data)
        .map_err(|_| SubmitError::Invalid("The screenshot couldn't be read. Try another image."))?;
    if bytes.len() > MAX_SCREENSHOT_BYTES {
        return Err(SubmitError::Invalid("The screenshot must be under 5 MB."));
    }
    let (content_type, extension) = sniff_image(&bytes).ok_or(SubmitError::Invalid(
        "The screenshot must be a PNG, JPG, WEBP or HEIC image.",
    ))?;

    let data = match get_auth_data_with_token(&auth_token).await {
        Ok(data) => data,
        Err(error) if is_unauthorized(&error) => return Err(SubmitError::SessionExpired),
        Err(error) => return Err(SubmitError::Internal(error)),
    };
    if !data.ysws_eligible {
        return Err(SubmitError::NotEligible);
    }
    let Some(address) = shipping_address(&data) else {
        return Err(SubmitError::NoAddress);
    };

    let table = airtable_table()?;

    let hackatime_token = ht::get_hackatime_token_with_handling(req);
    let hackatime = hackatime_fields(hackatime_token.as_deref(), &body.hackatime_projects).await;

    let extra = ExtraFields {
        heard_from: optional(&body.heard_from),
        doing_well: optional(&body.doing_well),
        improve: optional(&body.improve),
        recommend: body.recommend,
        phone_number: optional(&data.phone_number).or_else(|| optional(&address.phone_number)),
        hackatime_projects: optional(&hackatime.names.join(", ")),
        override_hours: hackatime.override_hours,
    };
    let record_id = create_unified_with_token(
        &auth_token,
        hackatime_token.as_deref().unwrap_or(""),
        table.clone(),
        code_url,
        String::new(),
        String::new(),
        description,
        hackatime.dated_names,
        extra,
    )
    .await?;

    if let Err(error) = upload_screenshot(
        &table,
        &record_id,
        content_type,
        &format!("screenshot.{extension}"),
        base64_data,
    )
    .await
    {
        match delete_record(&table, &record_id).await {
            Ok(()) => eprintln!("Removed record {record_id} after its screenshot upload failed"),
            Err(e) => eprintln!(
                "Could not remove record {record_id} after its screenshot upload failed: {e:#}"
            ),
        }
        return Err(SubmitError::Internal(
            error.context("screenshot upload failed"),
        ));
    }

    Ok(())
}

#[post("/submit")]
pub async fn submit(req: HttpRequest, body: web::Json<Submission>) -> HttpResponse {
    match process(&req, body.into_inner()).await {
        Ok(()) => HttpResponse::Ok().json(json!({ "ok": true })),
        Err(error) => error.into_response(),
    }
}
