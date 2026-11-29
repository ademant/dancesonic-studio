//! Analysis jobs and results over folksonic's API (#13), instead of copying
//! `jobs.json` and `results.jsonl` by hand (#12).
//!
//! folksonic offers two endpoints for this (ademant/folksonic#163):
//!
//! - `GET /api/analysis/jobs?pending=1` (or `all=1`) returns the document
//!   `tinysonic analysis export` writes; [`jobs::parse`] reads it.
//! - `POST /api/analysis/results` takes result lines (`application/x-ndjson`,
//!   gzip allowed) and runs `tinysonic analysis import` on them, with
//!   `dryRun=1` to check without storing. It answers with the import report.
//!
//! Both take only an API key that a librarian allowed to import analysis
//! results on folksonic's account page, in `X-Api-Key`. A paired device
//! (DPoP), Studio's usual credential, is refused; so that key is kept as its
//! own secret ([`SecretKind::AnalysisImportKey`]).
//!
//! The server reads at most 50 000 lines and 64 MiB (after decompression) per
//! call, so the result file goes up in smaller batches, one after the other.
//! Each batch stands on its own on the server, and sending one again changes
//! nothing, so a stopped upload can simply be started again.
//!
//! Everything the server answers is untrusted: bodies are read up to a
//! limit, texts are shortened and stripped of control characters, counts
//! are only added up.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use flate2::Compression;
use flate2::write::GzEncoder;
use secrecy::{ExposeSecret, SecretSlice};
use serde::Deserialize;

use super::AnalysisError;
use super::jobs::{self, JobList};
use crate::connection::ServerUrl;
use crate::secrets::{SecretBackend, SecretError, SecretId, SecretKind, SecretVault};
use crate::subsonic::{ApiError, ApiKey, ApiKeyError, Auth, SubsonicClient};

/// Most result lines in one upload; folksonic takes up to 50 000.
pub const MAX_BATCH_LINES: usize = 5_000;

/// Most bytes of result lines in one upload, before compression; folksonic
/// takes up to 64 MiB by default.
pub const MAX_BATCH_BYTES: usize = 16 << 20;

/// The longest result line sent. folksonic reads no longer line.
const MAX_LINE: usize = 64 << 20;

/// Longest the job list may take to arrive. A large library's list is tens
/// of megabytes.
const JOBS_TIMEOUT: Duration = Duration::from_secs(300);

/// Longest one batch may take: the server checks every file it names.
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(600);

/// Largest import report read. A batch of 5 000 lines that all fail has an
/// entry for each, a few hundred bytes apiece.
const MAX_REPORT_BYTES: usize = 8 << 20;

/// Largest error answer read.
const MAX_ERROR_BYTES: usize = 64 << 10;

/// Most report entries kept for the user to see; the rest are counted.
pub const MAX_ENTRIES_KEPT: usize = 200;

/// Longest text from the server that is kept, in characters.
const MAX_TEXT: usize = 200;

/// Most different skip reasons kept; more are added up as `other`.
const MAX_REASONS: usize = 32;

/// The refusal code folksonic sends for a key without the grant.
const CODE_IMPORT_REQUIRED: &str = "analysis_import_required";

/// Why fetching jobs or uploading results did not work. Carries no key.
#[derive(Debug, thiserror::Error)]
pub enum ImportError {
    #[error(
        "no key for analysis import is set. On folksonic's account page, allow analysis \
         import for one of your API keys and enter that key here."
    )]
    NoKey,
    #[error(
        "folksonic refused the key for analysis: on folksonic's account page, allow \
         analysis import for this key"
    )]
    NotGranted,
    #[error("folksonic refused the key: it is unknown, revoked or expired")]
    KeyRefused,
    #[error("folksonic accepts analysis only from librarians: {0}")]
    NotLibrarian(String),
    #[error("folksonic refused the request (HTTP {status}): {message}")]
    Refused { status: u16, message: String },
    #[error(transparent)]
    Api(#[from] ApiError),
    #[error(transparent)]
    Jobs(#[from] AnalysisError),
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("the key for analysis cannot be used: {0}")]
    BadKey(#[from] ApiKeyError),
    #[error("the keyring could not be used: {0}")]
    Secret(#[from] SecretError),
    #[error("the upload stopped: {0}")]
    Stopped(String),
}

/// Which jobs to fetch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobQuery {
    /// Songs with features folksentia has not analysed yet.
    Pending,
    /// Every song.
    All,
}

/// How results are imported.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UploadOptions {
    /// Check every line and report, store nothing.
    pub dry_run: bool,
    /// Accept a result when the file size matches, whatever the
    /// modification time (a copy that did not keep modification times).
    pub size_only: bool,
}

/// How far an upload is.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UploadProgress {
    /// Bytes of the result file read so far.
    pub read_bytes: u64,
    /// Size of the result file.
    pub total_bytes: u64,
    /// Batches the server has answered.
    pub batches: usize,
    /// Lines sent and answered.
    pub lines: u64,
}

/// One line the server did not store as it was, or a failed run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportEntry {
    /// The line in the result file, counted from 1.
    pub line: Option<u64>,
    pub song_id: Option<String>,
    /// `skipped`, `rejected` or `failed`.
    pub status: String,
    /// Such as `stale`, `missing`, `schema` or `tool_error`.
    pub reason: String,
    pub message: Option<String>,
}

/// The import reports of every batch, added up.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ImportReport {
    pub dry_run: bool,
    pub batches: usize,
    /// Lines the server read.
    pub lines: u64,
    /// Results stored, or that would be in a dry run.
    pub applied: u64,
    /// Of those, results that changed a value.
    pub changed: u64,
    pub unchanged: u64,
    /// Of those, failed runs (a folksentia error or an impossible value).
    pub failed: u64,
    /// Lines that are not result lines.
    pub rejected: u64,
    /// Skipped lines by reason (`stale`, `missing`, `unknown`, …).
    pub skipped: BTreeMap<String, u64>,
    /// Songs with a changed value.
    pub changed_songs: u64,
    /// Lines Studio did not send: longer than folksonic reads, or a
    /// half-written last line.
    pub not_sent: u64,
    /// The first [`MAX_ENTRIES_KEPT`] entries.
    pub entries: Vec<ImportEntry>,
    /// Entries in all, kept or not.
    pub entry_count: u64,
}

impl ImportReport {
    /// Skipped lines, all reasons together.
    pub fn skipped_total(&self) -> u64 {
        self.skipped.values().sum()
    }
}

/// The client for folksonic's analysis endpoints.
#[derive(Clone)]
pub struct AnalysisApi {
    http: reqwest::Client,
    server: ServerUrl,
    key: ApiKey,
}

impl std::fmt::Debug for AnalysisApi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AnalysisApi").finish_non_exhaustive()
    }
}

impl AnalysisApi {
    /// A client on `http` (from [`crate::http::client`]) with `key`.
    pub fn new(http: reqwest::Client, server: ServerUrl, key: ApiKey) -> Self {
        Self { http, server, key }
    }

    /// A client for the server `client` talks to: with `saved`, the key
    /// kept for analysis import, or else the connection's own API key.
    /// `None` when there is neither (the connection is a paired device).
    pub fn for_client(client: &SubsonicClient, saved: Option<ApiKey>) -> Option<Self> {
        let key = saved.or_else(|| match client.auth() {
            Auth::ApiKey(key) => Some(key.clone()),
            Auth::Device(_) => None,
        })?;
        Some(Self::new(
            client.http().clone(),
            client.server().clone(),
            key,
        ))
    }

    /// The job list for an offline folksentia run.
    pub async fn jobs(&self, query: JobQuery) -> Result<JobList, ImportError> {
        let mut url = self.endpoint("api/analysis/jobs")?;
        url.query_pairs_mut().append_pair(
            match query {
                JobQuery::Pending => "pending",
                JobQuery::All => "all",
            },
            "1",
        );
        let response = self
            .http
            .get(url)
            .header("X-Api-Key", self.key.expose())
            .header("Accept", "application/json")
            .timeout(JOBS_TIMEOUT)
            .send()
            .await
            .map_err(crate::subsonic::map_transport)?;
        let response = refuse_errors(response).await?;
        let limit = usize::try_from(jobs::MAX_JOBS_FILE).unwrap_or(usize::MAX);
        let body = crate::subsonic::read_limited_to(response, limit).await?;
        let list = jobs::parse(&body)?;
        tracing::info!(jobs = list.jobs.len(), "analysis jobs fetched");
        Ok(list)
    }

    /// Uploads the result file in batches and adds up the reports.
    /// `progress` is called after every batch. Drop the future to stop; the
    /// batches the server answered are stored (unless it is a dry run), and
    /// sending them again changes nothing.
    pub async fn upload(
        &self,
        results: &Path,
        options: UploadOptions,
        progress: impl Fn(&UploadProgress) + Send + Sync,
    ) -> Result<ImportReport, ImportError> {
        let io = |source| ImportError::Io {
            path: results.to_owned(),
            source,
        };
        let file = std::fs::File::open(results).map_err(io)?;
        let total_bytes = file.metadata().map_err(io)?.len();
        let mut batcher = Some(Batcher::new(file, Limits::SERVER));
        let mut report = ImportReport {
            dry_run: options.dry_run,
            ..ImportReport::default()
        };
        let mut state = UploadProgress {
            total_bytes,
            ..UploadProgress::default()
        };
        progress(&state);
        loop {
            let Some(mut current) = batcher.take() else {
                break;
            };
            let (current, batch) = tokio::task::spawn_blocking(move || {
                let batch = current.next_batch();
                (current, batch)
            })
            .await
            .map_err(|e| ImportError::Stopped(e.to_string()))?;
            let Some(batch) = batch.map_err(io)? else {
                report.not_sent = current.not_sent;
                break;
            };
            state.read_bytes = current.read_bytes;
            batcher = Some(current);
            let answer = self.send_batch(&batch, options).await?;
            report.add(answer, &batch.lines);
            state.batches += 1;
            state.lines += batch.lines.len() as u64;
            progress(&state);
        }
        tracing::info!(
            dry_run = options.dry_run,
            batches = report.batches,
            lines = report.lines,
            applied = report.applied,
            changed = report.changed,
            failed = report.failed,
            skipped = report.skipped_total(),
            rejected = report.rejected,
            not_sent = report.not_sent,
            "analysis results uploaded"
        );
        Ok(report)
    }

    async fn send_batch(
        &self,
        batch: &Batch,
        options: UploadOptions,
    ) -> Result<ReportDto, ImportError> {
        let mut url = self.endpoint("api/analysis/results")?;
        {
            let mut pairs = url.query_pairs_mut();
            if options.dry_run {
                pairs.append_pair("dryRun", "1");
            }
            if options.size_only {
                pairs.append_pair("sizeOnly", "1");
            }
        }
        // Not retried: the request may have reached the server. Starting
        // the upload again is safe, and that is the user's choice.
        let response = self
            .http
            .post(url)
            .header("X-Api-Key", self.key.expose())
            .header("Content-Type", "application/x-ndjson")
            .header("Content-Encoding", "gzip")
            .header("Accept", "application/json")
            .timeout(UPLOAD_TIMEOUT)
            .body(batch.body.clone())
            .send()
            .await
            .map_err(crate::subsonic::map_transport)?;
        let response = refuse_errors(response).await?;
        let body = crate::subsonic::read_limited_to(response, MAX_REPORT_BYTES).await?;
        serde_json::from_slice(&body).map_err(|_| ApiError::Invalid("import report JSON").into())
    }

    fn endpoint(&self, relative: &str) -> Result<url::Url, ImportError> {
        self.server
            .endpoint(relative)
            .map_err(|_| ApiError::Invalid("the endpoint address").into())
    }
}

/// Turns an error answer into an [`ImportError`].
async fn refuse_errors(response: reqwest::Response) -> Result<reqwest::Response, ImportError> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    #[derive(Deserialize, Default)]
    struct ErrorDto {
        #[serde(default)]
        error: Option<String>,
        #[serde(default)]
        message: Option<String>,
    }
    let body = crate::subsonic::read_limited_to(response, MAX_ERROR_BYTES)
        .await
        .unwrap_or_default();
    let dto: ErrorDto = serde_json::from_slice(&body).unwrap_or_default();
    let message = dto
        .message
        .as_deref()
        .map(clean)
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| status.canonical_reason().unwrap_or("no reason").to_owned());
    Err(match status.as_u16() {
        401 => ImportError::KeyRefused,
        403 if dto.error.as_deref() == Some(CODE_IMPORT_REQUIRED) => ImportError::NotGranted,
        403 => ImportError::NotLibrarian(message),
        code => ImportError::Refused {
            status: code,
            message,
        },
    })
}

/// A text from the server, shortened and without control characters.
fn clean(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(MAX_TEXT)
        .collect::<String>()
        .trim()
        .to_owned()
}

/// A reason or status as a short word, or `other`.
fn word(text: &str) -> String {
    let plain = !text.is_empty()
        && text.len() <= 32
        && text
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b == b'_' || b.is_ascii_digit());
    if plain {
        text.to_owned()
    } else {
        "other".to_owned()
    }
}

/// The import report of one batch, as folksonic sends it.
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ReportDto {
    #[serde(default)]
    lines: u64,
    #[serde(default)]
    applied: u64,
    #[serde(default)]
    changed: u64,
    #[serde(default)]
    unchanged: u64,
    #[serde(default)]
    failed: u64,
    #[serde(default)]
    rejected: u64,
    #[serde(default)]
    skipped: BTreeMap<String, u64>,
    #[serde(default)]
    entries: Vec<EntryDto>,
    #[serde(default)]
    changed_songs: Vec<serde::de::IgnoredAny>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EntryDto {
    #[serde(default)]
    line: Option<u64>,
    #[serde(default)]
    song_id: Option<String>,
    #[serde(default)]
    status: String,
    #[serde(default)]
    reason: String,
    #[serde(default)]
    message: Option<String>,
}

impl ImportReport {
    /// Adds the report of a batch whose lines are `lines` of the file.
    fn add(&mut self, batch: ReportDto, lines: &[u64]) {
        self.batches += 1;
        self.lines = self.lines.saturating_add(batch.lines);
        self.applied = self.applied.saturating_add(batch.applied);
        self.changed = self.changed.saturating_add(batch.changed);
        self.unchanged = self.unchanged.saturating_add(batch.unchanged);
        self.failed = self.failed.saturating_add(batch.failed);
        self.rejected = self.rejected.saturating_add(batch.rejected);
        self.changed_songs = self
            .changed_songs
            .saturating_add(batch.changed_songs.len() as u64);
        for (reason, count) in batch.skipped {
            let mut reason = word(&reason);
            if !self.skipped.contains_key(&reason) && self.skipped.len() >= MAX_REASONS {
                reason = "other".to_owned();
            }
            let total = self.skipped.entry(reason).or_default();
            *total = total.saturating_add(count);
        }
        self.entry_count = self.entry_count.saturating_add(batch.entries.len() as u64);
        let room = MAX_ENTRIES_KEPT.saturating_sub(self.entries.len());
        self.entries
            .extend(batch.entries.into_iter().take(room).map(|e| {
                ImportEntry {
                    // The server counts the lines of the batch from 1.
                    line: e
                        .line
                        .and_then(|n| usize::try_from(n).ok())
                        .and_then(|n| n.checked_sub(1))
                        .and_then(|i| lines.get(i).copied()),
                    song_id: e.song_id.as_deref().map(clean).filter(|s| !s.is_empty()),
                    status: word(&e.status),
                    reason: word(&e.reason),
                    message: e.message.as_deref().map(clean).filter(|m| !m.is_empty()),
                }
            }));
    }
}

/// One upload: gzipped result lines and where they are in the file.
struct Batch {
    body: Vec<u8>,
    /// The file's line number (from 1) of each line sent, in order.
    lines: Vec<u64>,
}

/// How large batches and lines may be.
#[derive(Clone, Copy, Debug)]
struct Limits {
    batch_lines: usize,
    batch_bytes: usize,
    line: usize,
}

impl Limits {
    /// Well below what folksonic reads per call.
    const SERVER: Limits = Limits {
        batch_lines: MAX_BATCH_LINES,
        batch_bytes: MAX_BATCH_BYTES,
        line: MAX_LINE,
    };
}

/// Cuts a result file into batches. Blank lines are left out, so the
/// server's line numbers map to the file through [`Batch::lines`].
struct Batcher {
    reader: BufReader<std::fs::File>,
    limits: Limits,
    /// Lines of the file read so far.
    line_no: u64,
    read_bytes: u64,
    /// A line read but not yet in a batch, with its number.
    held: Option<(u64, Vec<u8>)>,
    not_sent: u64,
    done: bool,
}

impl Batcher {
    fn new(file: std::fs::File, limits: Limits) -> Self {
        Self {
            reader: BufReader::new(file),
            limits,
            line_no: 0,
            read_bytes: 0,
            held: None,
            not_sent: 0,
            done: false,
        }
    }

    /// The next complete line with its number, or `None` at the end.
    fn next_line(&mut self) -> std::io::Result<Option<(u64, Vec<u8>)>> {
        if let Some(held) = self.held.take() {
            return Ok(Some(held));
        }
        while !self.done {
            let mut line = Vec::new();
            let limit = u64::try_from(self.limits.line).unwrap_or(u64::MAX) + 1;
            let read = (&mut self.reader)
                .take(limit)
                .read_until(b'\n', &mut line)?;
            self.read_bytes += read as u64;
            if read == 0 {
                self.done = true;
                break;
            }
            let complete = line.last() == Some(&b'\n');
            if !complete && read > self.limits.line {
                // Too long for the server: skip the rest of it.
                self.read_bytes += skip_line(&mut self.reader)?;
                self.line_no += 1;
                self.not_sent += 1;
                continue;
            }
            if !complete {
                // A half-written last line of a run that was stopped.
                self.done = true;
                if !line.trim_ascii().is_empty() {
                    self.not_sent += 1;
                }
                break;
            }
            self.line_no += 1;
            if line.trim_ascii().is_empty() {
                continue;
            }
            return Ok(Some((self.line_no, line)));
        }
        Ok(None)
    }

    /// The next batch, or `None` when the file is sent.
    fn next_batch(&mut self) -> std::io::Result<Option<Batch>> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        let mut lines = Vec::new();
        let mut bytes = 0;
        while lines.len() < self.limits.batch_lines {
            let Some((number, line)) = self.next_line()? else {
                break;
            };
            if !lines.is_empty() && bytes + line.len() > self.limits.batch_bytes {
                self.held = Some((number, line));
                break;
            }
            encoder.write_all(&line)?;
            bytes += line.len();
            lines.push(number);
        }
        if lines.is_empty() {
            return Ok(None);
        }
        Ok(Some(Batch {
            body: encoder.finish()?,
            lines,
        }))
    }
}

/// Reads up to and including the next newline; returns the bytes read.
fn skip_line(reader: &mut impl BufRead) -> std::io::Result<u64> {
    let mut skipped = 0;
    loop {
        let buffer = reader.fill_buf()?;
        if buffer.is_empty() {
            return Ok(skipped);
        }
        match buffer.iter().position(|&b| b == b'\n') {
            Some(at) => {
                reader.consume(at + 1);
                return Ok(skipped + at as u64 + 1);
            }
            None => {
                let n = buffer.len();
                reader.consume(n);
                skipped += n as u64;
            }
        }
    }
}

fn key_id(server: &ServerUrl) -> Result<SecretId, SecretError> {
    SecretId::new(SecretKind::AnalysisImportKey, server.key())
}

/// The key for analysis import kept for `server`, if any.
pub async fn saved_key<B: SecretBackend>(
    vault: &SecretVault<B>,
    server: &ServerUrl,
) -> Result<Option<ApiKey>, ImportError> {
    let Some(secret) = vault.read(&key_id(server)?).await? else {
        return Ok(None);
    };
    let text = std::str::from_utf8(secret.expose_secret())
        .map_err(|_| ImportError::BadKey(ApiKeyError::BadCharacters))?;
    Ok(Some(ApiKey::new(text)?))
}

/// Keeps `key` as the key for analysis import on `server`.
pub async fn save_key<B: SecretBackend>(
    vault: &SecretVault<B>,
    server: &ServerUrl,
    key: &ApiKey,
) -> Result<(), ImportError> {
    let secret = SecretSlice::from(key.expose().as_bytes().to_vec());
    vault.store(&key_id(server)?, &secret).await?;
    Ok(())
}

/// Forgets the key for analysis import on `server`.
pub async fn forget_key<B: SecretBackend>(
    vault: &SecretVault<B>,
    server: &ServerUrl,
) -> Result<(), ImportError> {
    vault.delete(&key_id(server)?).await?;
    Ok(())
}

#[cfg(test)]
mod tests;
