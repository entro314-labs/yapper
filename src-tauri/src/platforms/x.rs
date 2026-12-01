//! X, through the v2 API with OAuth 2.0 + PKCE as a native public client.
//!
//! The flow here is the one proven in Katina (the X analytics app in this same
//! workspace): authorize at `x.com/i/oauth2/authorize`, exchange at
//! `api.x.com/2/oauth2/token`, and keep `offline.access` so the account survives
//! the two-hour access-token life.
//!
//! MEDIA is the chunked v2 flow — `/2/media/upload/initialize`, then one
//! `/append` per segment, then `/finalize`. There is no documented single-shot
//! upload in v2.
//!
//! BILLING, verified 2026-08-28 against `docs.x.com`: X retired its tiered plans
//! in February 2026 and the API is now pay-per-use against purchased credits.
//! There is no free tier, and creating a post costs money on the app the token
//! belongs to. That is the strongest reason the client id must be the USER's own
//! developer app and could never be one Windbag ships — a shared id would bill
//! every user's posts to one account. Errors here therefore separate "out of
//! credit" from "bad credentials": the first is not something reconnecting fixes,
//! and not something retrying fixes either.
//!
//! The 280-character default is the standard one. Premium accounts get far more;
//! X does not report the tier at connect, so the per-account limit is whatever
//! is stored in the account's `char_limit`, and 280 when nothing is.

use serde::Deserialize;
use serde_json::json;
use unicode_segmentation::UnicodeSegmentation;

use super::{
    AccountSecret, AppCredentials, AuthKind, ConnectInput, Connected, FieldSpec, Limits, MediaItem,
    Platform, PlatformId, PlatformInfo, PublishRequest, Published,
};
use crate::error::{AppError, Result, after_send, from_status, unreadable_after_send};
use crate::http;
use crate::oauth::{self, OAuthConfig, REDIRECT_URI};
use crate::platforms::{MB, MediaRule};

pub struct X;

const AUTHORIZE_URL: &str = "https://x.com/i/oauth2/authorize";
const TOKEN_URL: &str = "https://api.x.com/2/oauth2/token";
pub(crate) const API_BASE: &str = "https://api.x.com/2";
const SCOPES: &str = "tweet.read tweet.write users.read media.write offline.access";
/// X caps an APPEND segment at 5 MB.
const SEGMENT_BYTES: usize = 4 * 1024 * 1024;

/// Images up to 5 MB, a GIF up to 15 MB, a post video up to 8 GB
/// (<https://docs.x.com/x-api/media/quickstart/media-upload-chunked>); a post
/// carries up to four photos, OR one GIF, OR one video
/// (<https://docs.x.com/x-api/media/quickstart/best-practices>).
const MEDIA: &[MediaRule] = &[
    MediaRule::up_to("image/png", 5 * MB),
    MediaRule::up_to("image/jpeg", 5 * MB),
    MediaRule::up_to("image/webp", 5 * MB),
    MediaRule::up_to("image/gif", 15 * MB).alone(),
    MediaRule::up_to("video/mp4", 8 * 1024 * MB).alone(),
];

impl Platform for X {
    fn info(&self) -> PlatformInfo {
        PlatformInfo {
            id: PlatformId::X,
            name: "X",
            auth: AuthKind::OAuth2,
            limits: Limits {
                max_chars: 280,
                max_media: 4,
                accepts: MEDIA,
                supports_alt_text: true,
                requires_title: false,
                requires_media: false,
                link_is_content: false,
            },
            connect_fields: Vec::new(),
            app_fields: vec![FieldSpec::text(
                "client_id",
                "Client ID",
                "",
                "From your app's User authentication settings in the X developer portal. \
                 Set the app type to \"Native app\" so it is a public client.",
            )],
            setup_url: Some("https://developer.x.com/en/portal/dashboard"),
            redirect_uri: Some(REDIRECT_URI),
            target_fields: vec![
                FieldSpec::text(
                    "reply_settings",
                    "Who can reply",
                    "everyone",
                    "Restricts who may reply to the post.",
                )
                .optional()
                .choosing(&[
                    "everyone",
                    "following",
                    "mentionedUsers",
                    "subscribers",
                    "verified",
                ]),
            ],
            notes: "Needs your own developer app with Write access. X bills the \
                    app per post — there is no free tier.",
        }
    }

    /// X's weighted length (twitter-text v3): every URL is 23 whatever its
    /// length, an emoji sequence is 2 however many scalars build it, and every
    /// other character is 1 inside X's light ranges (Latin through Hangul Jamo,
    /// and a few spaces and dashes) and 2 outside them — so CJK halves the
    /// limit. Counted with `chars()`, a URL-heavy or Japanese post passed here
    /// and was refused at publish.
    ///
    /// `twitter-text` has no maintained Rust port (the crate last shipped in
    /// 2020), so the rules are implemented here; see [`url_spans`] for where
    /// URL detection approximates X's. Text is not NFC-normalised first, which
    /// can only count a decomposed accent high, never low.
    fn count_body(&self, body: &str) -> usize {
        let mut total = 0;
        let mut plain_from = 0;
        for (start, end) in url_spans(body) {
            total += weigh(&body[plain_from..start]) + URL_WEIGHT;
            plain_from = end;
        }
        total + weigh(&body[plain_from..])
    }

    fn connect(&self, input: &ConnectInput) -> Result<Connected> {
        let app = input.app()?;
        let (secret, granted_scopes) = oauth::authorize(&config_for(app))?;
        let me = fetch_me(&secret.access_token)?;

        if secret.refresh_token.is_none() {
            return Err(AppError::Unauthorized(
                "X issued no refresh token. Add `offline.access` to your app's scopes, \
                 otherwise the connection dies after two hours."
                    .into(),
            ));
        }

        Ok(Connected {
            remote_id: me.id,
            handle: format!("@{}", me.username),
            display_name: Some(me.name),
            avatar_url: me.profile_image_url,
            instance: None,
            scopes: granted_scopes.or_else(|| Some(SCOPES.to_string())),
            char_limit: None,
            secret,
        })
    }

    fn refresh(
        &self,
        _account: &crate::db::Account,
        secret: &AccountSecret,
        app: Option<&AppCredentials>,
    ) -> Result<Option<AccountSecret>> {
        if !oauth::needs_refresh(secret.expires_at.as_deref()) {
            return Ok(None);
        }
        let app = app.ok_or_else(|| {
            AppError::Unauthorized(
                "X's client id is missing. Re-add it in Settings → Platform apps.".into(),
            )
        })?;
        let refresh_token = secret.refresh_token.as_deref().ok_or_else(|| {
            AppError::Unauthorized("This X account has no refresh token — reconnect it.".into())
        })?;
        Ok(Some(oauth::refresh(&config_for(app), refresh_token)?))
    }

    fn publish(&self, request: &PublishRequest<'_>) -> Result<Published> {
        let token = &request.secret.access_token;

        let media_ids = request
            .media
            .iter()
            .map(|item| upload_media(token, item))
            .collect::<Result<Vec<_>>>()?;

        let mut payload = json!({ "text": request.text() });
        if !media_ids.is_empty() {
            payload["media"] = json!({ "media_ids": media_ids });
        }
        if let Some(reply_settings) = request.option("reply_settings")
            && reply_settings != "everyone"
        {
            payload["reply_settings"] = json!(reply_settings);
        }

        let body = read(
            http::client()
                .post(format!("{API_BASE}/tweets"))
                .bearer_auth(token)
                .json(&payload)
                .send()
                .map_err(after_send)?,
        )?;

        let created: Created =
            serde_json::from_str(&body).map_err(|e| unreadable_after_send("X", e))?;

        let handle = request.account.handle.trim_start_matches('@');
        Ok(Published {
            remote_url: Some(format!("https://x.com/{handle}/status/{}", created.data.id)),
            remote_id: created.data.id,
        })
    }
}

// ─── Weighted length ────────────────────────────────────────────────────────

/// What X charges for any URL: the length of its `t.co` wrapper.
const URL_WEIGHT: usize = 23;

/// The generic top-level domains X links without a scheme. Country codes are
/// handled by shape instead (see [`is_bare_url`]); a TLD missing here only
/// under-counts a scheme-less link on an unusual domain.
const GENERIC_TLDS: &[&str] = &[
    "com", "net", "org", "edu", "gov", "mil", "int", "info", "biz", "name", "pro", "mobi", "app",
    "dev", "page", "blog", "shop", "store", "online", "site", "tech", "xyz", "club", "live",
    "news", "media", "art", "design", "cloud", "top", "wiki", "link", "email", "social", "space",
    "world", "today", "network", "group",
];

/// Byte spans of the URLs X would shorten: anything starting `http://` or
/// `https://`, and scheme-less domains X links, minus the sentence's trailing
/// punctuation.
fn url_spans(text: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut cursor = 0;
    for token in text.split(char::is_whitespace) {
        let token_start = cursor;
        cursor += token.len()
            + text[cursor + token.len()..]
                .chars()
                .next()
                .map_or(0, char::len_utf8);
        let trimmed_start = token.trim_start_matches(['(', '"', '\'']);
        let candidate =
            trimmed_start.trim_end_matches(['.', ',', ';', ':', '!', '?', ')', '"', '\'']);
        if candidate.is_empty() {
            continue;
        }
        let start = token_start + (token.len() - trimmed_start.len());
        let lowered = candidate.to_ascii_lowercase();
        let schemed = ["https://", "http://"].iter().any(|scheme| {
            lowered
                .strip_prefix(scheme)
                .is_some_and(|rest| !rest.is_empty())
        });
        if schemed || is_bare_url(&lowered) {
            spans.push((start, start + candidate.len()));
        }
    }
    spans
}

/// Whether a scheme-less token is a link to X: a dotted host of letters,
/// digits and hyphens ending in a generic TLD, or in a two-letter country code
/// when there is a path or more than one label before it — `README.md` is a
/// file name, `www.example.io` and `example.io/x` are links. An `@` makes it an
/// address, not a link.
fn is_bare_url(token: &str) -> bool {
    if token.contains('@') {
        return false;
    }
    let host_end = token.find(['/', '?', '#', ':']).unwrap_or(token.len());
    let (host, rest) = token.split_at(host_end);
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() < 2
        || labels.iter().any(|label| {
            label.is_empty()
                || !label
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '-')
        })
    {
        return false;
    }
    let tld = labels[labels.len() - 1];
    if !tld.chars().all(|ch| ch.is_ascii_alphabetic()) {
        return false;
    }
    GENERIC_TLDS.contains(&tld) || (tld.len() == 2 && (rest.starts_with('/') || labels.len() > 2))
}

/// The weight of text with the URLs taken out: 2 per emoji sequence, else 1 or
/// 2 per character by X's ranges.
fn weigh(text: &str) -> usize {
    text.graphemes(true)
        .map(|grapheme| {
            if grapheme.chars().any(super::is_pictographic) {
                2
            } else {
                grapheme.chars().map(char_weight).sum()
            }
        })
        .sum()
}

/// twitter-text v3's ranges: weight 1 inside them, 2 everywhere else.
fn char_weight(ch: char) -> usize {
    match ch as u32 {
        0..=4351 | 8192..=8205 | 8208..=8223 | 8242..=8247 => 1,
        _ => 2,
    }
}

fn config_for(app: &AppCredentials) -> OAuthConfig<'_> {
    OAuthConfig {
        platform: PlatformId::X,
        authorize_url: AUTHORIZE_URL.to_string(),
        token_url: TOKEN_URL.to_string(),
        client_id: &app.client_id,
        // A native app on X is a public client: PKCE stands in for the secret.
        client_secret: None,
        scopes: SCOPES,
        extra_authorize_params: &[],
        basic_auth: false,
    }
}

/// `POST /2/tweets` and `GET /2/users/me` both wrap their payload in `data`.
#[derive(Debug, Deserialize)]
struct Created {
    data: CreatedData,
}

#[derive(Debug, Deserialize)]
struct CreatedData {
    id: String,
}

#[derive(Debug, Deserialize)]
struct Envelope {
    data: MeData,
}

#[derive(Debug, Deserialize)]
struct MeData {
    id: String,
    name: String,
    username: String,
    profile_image_url: Option<String>,
}

fn fetch_me(token: &str) -> Result<MeData> {
    let body = read(
        http::client()
            .get(format!("{API_BASE}/users/me"))
            .query(&[("user.fields", "profile_image_url")])
            .bearer_auth(token)
            .send()?,
    )?;

    let envelope: Envelope = serde_json::from_str(&body)
        .map_err(|e| AppError::Platform(format!("X returned an unreadable profile: {e}")))?;
    Ok(envelope.data)
}

/// initialize → append(×n) → finalize, then a best-effort alt-text call.
fn upload_media(token: &str, item: &MediaItem) -> Result<String> {
    let media_id = initialize_upload(token, item)?;

    for (index, chunk) in item.bytes.chunks(SEGMENT_BYTES).enumerate() {
        append_segment(token, &media_id, index, chunk, &item.mime)?;
    }

    finalize_upload(token, &media_id)?;

    if let Some(alt) = &item.alt_text
        && !alt.trim().is_empty()
    {
        // Alt text is a separate endpoint with its own rate limit, and losing it
        // is not worth losing the post: a failure here is logged, not raised.
        if let Err(err) = set_alt_text(token, &media_id, alt) {
            log::warn!("X accepted the image but rejected its alt text: {err}");
        }
    }
    Ok(media_id)
}

fn initialize_upload(token: &str, item: &MediaItem) -> Result<String> {
    let body = read(
        http::client()
            .post(format!("{API_BASE}/media/upload/initialize"))
            .bearer_auth(token)
            .json(&json!({
                "media_type": item.mime,
                "total_bytes": item.bytes.len(),
                "media_category": media_category(&item.mime),
            }))
            .send()?,
    )?;
    let parsed: serde_json::Value = serde_json::from_str(&body).map_err(|e| {
        AppError::Platform(format!("X returned an unreadable upload response: {e}"))
    })?;
    parsed
        .pointer("/data/id")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| AppError::Platform("X's upload response carried no media id.".into()))
}

fn append_segment(
    token: &str,
    media_id: &str,
    index: usize,
    chunk: &[u8],
    mime: &str,
) -> Result<()> {
    let part = reqwest::blocking::multipart::Part::bytes(chunk.to_vec())
        .file_name("segment")
        .mime_str(mime)
        .map_err(|e| AppError::InvalidInput(format!("Unsupported attachment type: {e}")))?;
    let form = reqwest::blocking::multipart::Form::new()
        .text("segment_index", index.to_string())
        .part("media", part);

    // APPEND answers 204 with no body when it works.
    read(
        http::client()
            .post(format!("{API_BASE}/media/upload/{media_id}/append"))
            .bearer_auth(token)
            .timeout(http::upload_timeout(chunk.len()))
            .multipart(form)
            .send()?,
    )?;
    Ok(())
}

/// FINALIZE, then — for video and GIF, which X transcodes off the request path —
/// STATUS until the media is usable. A post naming it earlier is refused.
fn finalize_upload(token: &str, media_id: &str) -> Result<()> {
    let mut body = read(
        http::client()
            .post(format!("{API_BASE}/media/upload/{media_id}/finalize"))
            .bearer_auth(token)
            .send()?,
    )?;
    let deadline = std::time::Instant::now() + PROCESSING_BUDGET;
    while let Some(seconds) = processing_wait(&body)? {
        let wait = std::time::Duration::from_secs(seconds);
        if std::time::Instant::now() + wait > deadline {
            return Err(AppError::Platform(format!(
                "X is still processing the attachment after {}s.",
                PROCESSING_BUDGET.as_secs()
            )));
        }
        std::thread::sleep(wait);
        body = read(
            http::client()
                .get(format!("{API_BASE}/media/upload"))
                .query(&[("command", "STATUS"), ("media_id", media_id)])
                .bearer_auth(token)
                .send()?,
        )?;
    }
    Ok(())
}

/// How long one attempt waits for X to process a video. Longer fails
/// retryably; the next attempt uploads again.
const PROCESSING_BUDGET: std::time::Duration = std::time::Duration::from_secs(120);

/// Reads `processing_info` out of a FINALIZE or STATUS answer: `None` when the
/// media is ready (no `processing_info` at all means it never needed any),
/// otherwise the seconds X asked us to wait before looking again.
fn processing_wait(body: &str) -> Result<Option<u64>> {
    let parsed: serde_json::Value = serde_json::from_str(body)
        .map_err(|e| AppError::Platform(format!("X returned an unreadable media status: {e}")))?;
    let Some(info) = parsed.pointer("/data/processing_info") else {
        return Ok(None);
    };
    match info.get("state").and_then(serde_json::Value::as_str) {
        Some("succeeded") => Ok(None),
        Some("failed") => Err(AppError::InvalidInput(format!(
            "X could not process the attachment: {}",
            info.pointer("/error/message")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("no reason given")
        ))),
        _ => Ok(Some(
            info.get("check_after_secs")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(1)
                .max(1),
        )),
    }
}

fn set_alt_text(token: &str, media_id: &str, alt: &str) -> Result<()> {
    read(
        http::client()
            .post(format!("{API_BASE}/media/metadata"))
            .bearer_auth(token)
            .json(&json!({
                "id": media_id,
                // X caps alt text at 1,000 characters and rejects the whole call
                // when it is longer, so it is truncated here rather than lost.
                "metadata": { "alt_text": { "text": truncate(alt, 1000) } },
            }))
            .send()?,
    )?;
    Ok(())
}

/// Every X response goes through here: the body on a 2xx, otherwise the
/// mapped error — carrying, for a rate limit, the wait X's headers named.
fn read(response: reqwest::blocking::Response) -> Result<String> {
    let reset = reset_delay(response.headers(), chrono::Utc::now().timestamp());
    let (status, body) = http::read_body(response);
    if (200..300).contains(&status) {
        Ok(body)
    } else {
        Err(map_error(status, &body).with_retry_after(reset))
    }
}

/// How long a rate-limited response asked us to wait: `Retry-After` when it is
/// sent, otherwise the reset of whichever window is spent — the 15-minute one
/// (`x-rate-limit-*`) or the 24-hour user and app caps on posting
/// (`x-user-limit-24hour-*`, `x-app-limit-24hour-*`). Resets are epoch
/// seconds; the latest spent one wins, because every spent window refuses.
fn reset_delay(headers: &reqwest::header::HeaderMap, now: i64) -> Option<std::time::Duration> {
    let number = |name: &str| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<i64>().ok())
    };
    if let Some(seconds) = number("retry-after") {
        return u64::try_from(seconds)
            .ok()
            .map(std::time::Duration::from_secs);
    }
    ["x-rate-limit", "x-user-limit-24hour", "x-app-limit-24hour"]
        .iter()
        .filter(|window| number(&format!("{window}-remaining")) == Some(0))
        .filter_map(|window| number(&format!("{window}-reset")))
        .max()
        .and_then(|reset| u64::try_from(reset - now).ok())
        .map(std::time::Duration::from_secs)
}

fn media_category(mime: &str) -> &'static str {
    match mime {
        "image/gif" => "tweet_gif",
        mime if mime.starts_with("video/") => "tweet_video",
        _ => "tweet_image",
    }
}

fn truncate(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

/// X answers a duplicate post with 403 and a `duplicate` detail. That is not a
/// credential problem, and letting the generic mapper call it `Unauthorized`
/// would flag a perfectly good account for reconnection.
fn map_error(status: u16, body: &str) -> AppError {
    let lowered = body.to_ascii_lowercase();
    if status == 403 && lowered.contains("duplicate") {
        return AppError::Conflict(
            "X refused this as a duplicate of something already posted from this account.".into(),
        );
    }
    // Out of credit is neither a credential problem nor something a retry fixes:
    // it clears when the app's owner buys more. Terminal, with the fix named,
    // beats five silent retries into a dead end.
    //
    // The spend cap also arrives as a 429 — the rate limit's status — told
    // apart only by its problem type, `.../problems/usage-capped` (seen in
    // developer-community reports from mid-2026; X's docs do not list it).
    let usage_capped = lowered.contains("usage-capped") || lowered.contains("usagecapexceeded");
    if ((status == 403 || status == 402)
        && (lowered.contains("usage")
            || lowered.contains("cap")
            || lowered.contains("credit")
            || lowered.contains("payment")))
        || (status == 429 && usage_capped)
    {
        return AppError::InvalidInput(
            "X refused this because the developer app is out of API credit. Posting is \
             pay-per-use; top the app up in the X developer portal, then retry."
                .into(),
        );
    }
    from_status(status, body, "X")
}
