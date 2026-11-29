use std::sync::Mutex;

use serde_json::json;
use wiremock::matchers::{header, method, path, query_param, query_param_is_missing};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use super::*;
use crate::connection::HttpPolicy;
use crate::dpop::DeviceKey;
use crate::http::{HttpSettings, client};
use crate::secrets::BackendError;

const KEY: &str = "tsk_analysis";

fn http() -> reqwest::Client {
    client(&HttpSettings {
        policy: HttpPolicy::ALLOW_PRIVATE_HTTP,
        pinned_certificate_pem: None,
    })
    .unwrap()
}

fn server(mock: &MockServer) -> ServerUrl {
    ServerUrl::parse(&mock.uri(), HttpPolicy::ALLOW_PRIVATE_HTTP).unwrap()
}

fn api(mock: &MockServer) -> AnalysisApi {
    AnalysisApi::new(http(), server(mock), ApiKey::new(KEY).unwrap())
}

fn jobs_doc() -> serde_json::Value {
    json!({
        "format": "tinysonic-analysis-jobs",
        "version": 1,
        "tool": "folksentia",
        "schema": 1,
        "created": "2026-11-29T10:00:00Z",
        "options": {"downbeats": true, "waveform": 512},
        "jobs": [
            {"id": "so-1", "path": "a/one.flac", "size": 10, "mtimeMs": 1000, "features": ["bpm"]},
            {"id": "so-2", "path": "b/two.flac", "size": 20, "mtimeMs": 2000, "features": ["bpm"]},
        ],
    })
}

fn gunzip(body: &[u8]) -> String {
    let mut text = String::new();
    flate2::read::GzDecoder::new(body)
        .read_to_string(&mut text)
        .unwrap();
    text
}

fn report(lines: u64) -> serde_json::Value {
    json!({
        "dryRun": false, "lines": lines, "applied": lines, "changed": 0,
        "unchanged": lines, "failed": 0, "skipped": {}, "rejected": 0,
        "changedBy": {}, "entries": [], "changedSongs": [],
    })
}

fn result_file(text: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("results.jsonl");
    std::fs::write(&path, text).unwrap();
    (dir, path)
}

fn line(id: &str) -> String {
    format!(r#"{{"job":{{"id":"{id}"}},"toolVersion":"0.4.0","result":{{"schema":2}}}}"#)
}

#[tokio::test]
async fn pending_jobs_come_with_the_key_in_the_header() {
    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/analysis/jobs"))
        .and(query_param("pending", "1"))
        .and(query_param_is_missing("all"))
        .and(query_param_is_missing("apiKey"))
        .and(header("X-Api-Key", KEY))
        .respond_with(ResponseTemplate::new(200).set_body_json(jobs_doc()))
        .expect(1)
        .mount(&mock)
        .await;
    let list = api(&mock).jobs(JobQuery::Pending).await.unwrap();
    assert_eq!(list.jobs.len(), 2);
    assert_eq!(list.jobs[1].path, "b/two.flac");
    assert_eq!(list.options, ["--downbeats", "--waveform=512"]);
}

#[tokio::test]
async fn all_jobs_ask_for_all() {
    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/analysis/jobs"))
        .and(query_param("all", "1"))
        .and(query_param_is_missing("pending"))
        .respond_with(ResponseTemplate::new(200).set_body_json(jobs_doc()))
        .expect(1)
        .mount(&mock)
        .await;
    assert_eq!(api(&mock).jobs(JobQuery::All).await.unwrap().jobs.len(), 2);
}

#[tokio::test]
async fn a_job_list_of_another_format_is_refused() {
    let mock = MockServer::start().await;
    Mock::given(path("/api/analysis/jobs"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"format": "other"})))
        .mount(&mock)
        .await;
    let error = api(&mock).jobs(JobQuery::Pending).await.unwrap_err();
    assert!(matches!(error, ImportError::Jobs(AnalysisError::Jobs(_))));
}

#[tokio::test]
async fn refusals_say_what_to_do() {
    let cases = [
        (
            403,
            json!({"error": "analysis_import_required", "message": "x"}),
            "not granted",
        ),
        (
            403,
            json!({"error": "librarian_required", "message": "librarians only"}),
            "librarian",
        ),
        (
            401,
            json!({"error": "unauthorized", "message": "no"}),
            "key refused",
        ),
        (
            409,
            json!({"error": "conflict", "message": "another analysis import is running"}),
            "refused",
        ),
    ];
    for (status, body, case) in cases {
        let mock = MockServer::start().await;
        Mock::given(path("/api/analysis/jobs"))
            .respond_with(ResponseTemplate::new(status).set_body_json(body))
            .mount(&mock)
            .await;
        let error = api(&mock).jobs(JobQuery::Pending).await.unwrap_err();
        let ok = match case {
            "not granted" => matches!(error, ImportError::NotGranted),
            "librarian" => {
                matches!(&error, ImportError::NotLibrarian(m) if m == "librarians only")
            }
            "key refused" => matches!(error, ImportError::KeyRefused),
            _ => matches!(
                &error,
                ImportError::Refused { status: 409, message }
                    if message == "another analysis import is running"
            ),
        };
        assert!(ok, "{case}: {error:?}");
        assert!(!error.to_string().contains(KEY));
    }
}

#[tokio::test]
async fn server_messages_are_shortened_and_cleaned() {
    let mock = MockServer::start().await;
    let long = format!("bad\u{1b}[31m{}", "x".repeat(5000));
    Mock::given(path("/api/analysis/jobs"))
        .respond_with(ResponseTemplate::new(500).set_body_json(json!({"message": long})))
        .mount(&mock)
        .await;
    let ImportError::Refused { status, message } =
        api(&mock).jobs(JobQuery::Pending).await.unwrap_err()
    else {
        panic!("not a refusal");
    };
    assert_eq!(status, 500);
    assert!(message.chars().count() <= MAX_TEXT);
    assert!(!message.chars().any(char::is_control));
}

#[tokio::test]
async fn a_dry_run_sends_gzipped_lines_and_reports() {
    let mock = MockServer::start().await;
    let bodies = std::sync::Arc::new(Mutex::new(Vec::new()));
    let seen = std::sync::Arc::clone(&bodies);
    Mock::given(method("POST"))
        .and(path("/api/analysis/results"))
        .and(query_param("dryRun", "1"))
        .and(query_param("sizeOnly", "1"))
        .and(header("X-Api-Key", KEY))
        .and(header("Content-Type", "application/x-ndjson"))
        .and(header("Content-Encoding", "gzip"))
        .respond_with(move |request: &Request| {
            seen.lock().unwrap().push(gunzip(&request.body));
            ResponseTemplate::new(200).set_body_json(json!({
                "dryRun": true, "lines": 3, "applied": 2, "changed": 1, "unchanged": 1,
                "failed": 1, "rejected": 0,
                "skipped": {"stale": 1},
                "entries": [
                    {"line": 2, "songId": "so-2", "status": "failed", "reason": "tool_error",
                     "message": "could not decode"},
                    {"line": 3, "songId": "so-3", "status": "skipped", "reason": "stale"},
                ],
                "changedSongs": [{"songId": "so-1", "features": ["bpm"]}],
            }))
        })
        .expect(1)
        .mount(&mock)
        .await;
    // Blank lines are left out; the report's lines are the file's.
    let text = format!("{}\n\n{}\n{}\n", line("so-1"), line("so-2"), line("so-3"));
    let (_dir, file) = result_file(&text);
    let progress = Mutex::new(Vec::new());
    let report = api(&mock)
        .upload(
            &file,
            UploadOptions {
                dry_run: true,
                size_only: true,
            },
            |p| progress.lock().unwrap().push(p.clone()),
        )
        .await
        .unwrap();
    assert_eq!(
        bodies.lock().unwrap().as_slice(),
        [format!(
            "{}\n{}\n{}\n",
            line("so-1"),
            line("so-2"),
            line("so-3")
        )]
    );
    assert!(report.dry_run);
    assert_eq!(
        (report.batches, report.lines, report.applied, report.changed),
        (1, 3, 2, 1)
    );
    assert_eq!((report.failed, report.skipped_total()), (1, 1));
    assert_eq!(report.changed_songs, 1);
    assert_eq!(report.entry_count, 2);
    assert_eq!(report.entries[0].line, Some(3));
    assert_eq!(report.entries[0].reason, "tool_error");
    assert_eq!(
        report.entries[0].message.as_deref(),
        Some("could not decode")
    );
    assert_eq!(report.entries[1].line, Some(4));
    let progress = progress.lock().unwrap();
    let last = progress.last().unwrap();
    assert_eq!((last.batches, last.lines), (1, 3));
    assert_eq!(last.read_bytes, last.total_bytes);
}

#[tokio::test]
async fn a_large_file_goes_up_in_batches() {
    let mock = MockServer::start().await;
    let sizes = std::sync::Arc::new(Mutex::new(Vec::new()));
    let seen = std::sync::Arc::clone(&sizes);
    Mock::given(method("POST"))
        .and(path("/api/analysis/results"))
        .and(query_param_is_missing("dryRun"))
        .respond_with(move |request: &Request| {
            let lines = gunzip(&request.body).lines().count() as u64;
            seen.lock().unwrap().push(lines);
            ResponseTemplate::new(200).set_body_json(report(lines))
        })
        .mount(&mock)
        .await;
    let count = MAX_BATCH_LINES * 2 + 7;
    let text: String = (0..count)
        .map(|i| line(&format!("so-{i}")) + "\n")
        .collect();
    let (_dir, file) = result_file(&text);
    let report = api(&mock)
        .upload(&file, UploadOptions::default(), |_| {})
        .await
        .unwrap();
    assert_eq!(
        sizes.lock().unwrap().as_slice(),
        [MAX_BATCH_LINES as u64, MAX_BATCH_LINES as u64, 7]
    );
    assert_eq!(report.batches, 3);
    assert_eq!(report.applied, count as u64);
    assert!(!report.dry_run);
}

#[tokio::test]
async fn a_refused_batch_stops_the_upload() {
    let mock = MockServer::start().await;
    Mock::given(path("/api/analysis/results"))
        .respond_with(
            ResponseTemplate::new(409)
                .set_body_json(json!({"message": "another analysis import is running"})),
        )
        .expect(1)
        .mount(&mock)
        .await;
    let (_dir, file) = result_file(&(line("so-1") + "\n"));
    let error = api(&mock)
        .upload(&file, UploadOptions::default(), |_| {})
        .await
        .unwrap_err();
    assert!(matches!(error, ImportError::Refused { status: 409, .. }));
}

#[tokio::test]
async fn an_empty_file_sends_nothing() {
    let mock = MockServer::start().await;
    Mock::given(path("/api/analysis/results"))
        .respond_with(ResponseTemplate::new(200).set_body_json(report(0)))
        .expect(0)
        .mount(&mock)
        .await;
    let (_dir, file) = result_file("\n\n");
    let report = api(&mock)
        .upload(&file, UploadOptions::default(), |_| {})
        .await
        .unwrap();
    assert_eq!(report.batches, 0);
}

#[test]
fn batches_respect_line_and_byte_limits() {
    let limits = Limits {
        batch_lines: 3,
        batch_bytes: 25,
        line: 12,
    };
    // Lines 1-2 fit 25 bytes; line 3 starts the next batch; line 4 is too
    // long and not sent; line 5 is blank; the last line is half-written.
    let text = "aaaaaaaaa\nbbbbbbbbb\nccccccccc\ndddddddddddddddddddd\n\neee\nhalf";
    let (_dir, file) = result_file(text);
    let mut batcher = Batcher::new(std::fs::File::open(&file).unwrap(), limits);
    let first = batcher.next_batch().unwrap().unwrap();
    assert_eq!(first.lines, [1, 2]);
    assert_eq!(gunzip(&first.body), "aaaaaaaaa\nbbbbbbbbb\n");
    let second = batcher.next_batch().unwrap().unwrap();
    assert_eq!(second.lines, [3, 6]);
    assert_eq!(gunzip(&second.body), "ccccccccc\neee\n");
    assert!(batcher.next_batch().unwrap().is_none());
    assert_eq!(batcher.not_sent, 2);
    assert_eq!(batcher.read_bytes, text.len() as u64);
}

#[test]
fn reports_keep_only_so_much_of_what_the_server_says() {
    let mut report = ImportReport::default();
    let entries: Vec<EntryDto> = (1..=300)
        .map(|n| EntryDto {
            line: Some(n),
            song_id: Some(format!("so-{n}")),
            status: "skipped".to_owned(),
            reason: if n == 1 {
                "Not A Word!".to_owned()
            } else {
                "stale".to_owned()
            },
            message: None,
        })
        .collect();
    let mut skipped: BTreeMap<String, u64> = (0..40).map(|n| (format!("r{n}"), 1)).collect();
    skipped.insert("<script>".to_owned(), 2);
    let lines: Vec<u64> = (1..=300).map(|n| n * 2).collect();
    report.add(
        ReportDto {
            entries,
            skipped,
            ..ReportDto::default()
        },
        &lines,
    );
    assert_eq!(report.entries.len(), MAX_ENTRIES_KEPT);
    assert_eq!(report.entry_count, 300);
    assert_eq!(report.entries[0].reason, "other");
    assert_eq!(report.entries[0].line, Some(2));
    assert!(report.skipped.len() <= MAX_REASONS);
    assert_eq!(report.skipped_total(), 42);
    // A line number outside the batch maps to nothing.
    let mut other = ImportReport::default();
    other.add(
        ReportDto {
            entries: vec![EntryDto {
                line: Some(9),
                song_id: None,
                status: "rejected".to_owned(),
                reason: "schema".to_owned(),
                message: None,
            }],
            ..ReportDto::default()
        },
        &[1],
    );
    assert_eq!(other.entries[0].line, None);
}

/// A Secret Service that is never there.
struct NoBackend;

impl SecretBackend for NoBackend {
    async fn store(&self, _: &SecretId, _: &SecretSlice<u8>) -> Result<(), BackendError> {
        unreachable!()
    }
    async fn read(&self, _: &SecretId) -> Result<Option<SecretSlice<u8>>, BackendError> {
        unreachable!()
    }
    async fn delete(&self, _: &SecretId) -> Result<(), BackendError> {
        unreachable!()
    }
}

#[tokio::test]
async fn the_key_is_kept_per_server_and_removed_on_sign_out() {
    let vault = SecretVault::<NoBackend>::session_only("test");
    let one = ServerUrl::parse("https://one.example", HttpPolicy::HTTPS_ONLY).unwrap();
    let two = ServerUrl::parse("https://two.example", HttpPolicy::HTTPS_ONLY).unwrap();
    assert!(saved_key(&vault, &one).await.unwrap().is_none());
    save_key(&vault, &one, &ApiKey::new(KEY).unwrap())
        .await
        .unwrap();
    assert_eq!(
        saved_key(&vault, &one).await.unwrap().unwrap().expose(),
        KEY
    );
    assert!(saved_key(&vault, &two).await.unwrap().is_none());
    forget_key(&vault, &one).await.unwrap();
    assert!(saved_key(&vault, &one).await.unwrap().is_none());

    save_key(&vault, &two, &ApiKey::new(KEY).unwrap())
        .await
        .unwrap();
    vault.delete_account(&two.key()).await.unwrap();
    assert!(saved_key(&vault, &two).await.unwrap().is_none());
}

#[tokio::test]
async fn a_paired_device_needs_the_saved_key_and_never_sends_its_proof() {
    let mock = MockServer::start().await;
    let device = Auth::Device(DeviceKey::generate().unwrap());
    let client = SubsonicClient::new(http(), server(&mock), device);
    assert!(AnalysisApi::for_client(&client, None).is_none());

    Mock::given(path("/api/analysis/jobs"))
        .and(header("X-Api-Key", KEY))
        .respond_with(move |request: &Request| {
            assert!(!request.headers.contains_key("DPoP"));
            assert!(!request.headers.contains_key("Authorization"));
            ResponseTemplate::new(200).set_body_json(jobs_doc())
        })
        .expect(1)
        .mount(&mock)
        .await;
    let api = AnalysisApi::for_client(&client, Some(ApiKey::new(KEY).unwrap())).unwrap();
    api.jobs(JobQuery::Pending).await.unwrap();
}

#[tokio::test]
async fn a_connection_with_an_api_key_uses_it_unless_another_is_saved() {
    let mock = MockServer::start().await;
    Mock::given(path("/api/analysis/jobs"))
        .and(header("X-Api-Key", "tsk_connection"))
        .respond_with(ResponseTemplate::new(200).set_body_json(jobs_doc()))
        .expect(1)
        .mount(&mock)
        .await;
    Mock::given(path("/api/analysis/jobs"))
        .and(header("X-Api-Key", KEY))
        .respond_with(ResponseTemplate::new(200).set_body_json(jobs_doc()))
        .expect(1)
        .mount(&mock)
        .await;
    let auth = Auth::ApiKey(ApiKey::new("tsk_connection").unwrap());
    let client = SubsonicClient::new(http(), server(&mock), auth);
    AnalysisApi::for_client(&client, None)
        .unwrap()
        .jobs(JobQuery::Pending)
        .await
        .unwrap();
    AnalysisApi::for_client(&client, Some(ApiKey::new(KEY).unwrap()))
        .unwrap()
        .jobs(JobQuery::Pending)
        .await
        .unwrap();
}
