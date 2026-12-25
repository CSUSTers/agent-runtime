use agent_runtime::{
    audit::{
        AuditBodyDigest, AuditCancellationReason, AuditCompletion, AuditOrigin, AuditQuotaUse,
        AuditRedirect, AuditSensitiveHeader, AuditStart, AuditWriter, JsonlAuditSink,
    },
    fetch_auth::CommandIdentity,
};
use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    io,
    net::IpAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use tempfile::tempdir;

#[tokio::test]
async fn jsonl_audit_persists_redacted_start_and_completion_records() {
    let root = tempdir().unwrap();
    let path = root.path().join("fetch.jsonl");
    let sink = JsonlAuditSink::open(&path, 0, 5).unwrap();

    let transaction = sink.begin(audit_start()).await.unwrap();
    sink.complete(transaction, body_completion()).await.unwrap();

    let contents = std::fs::read_to_string(path).unwrap();
    for secret in [
        "namespace-secret",
        "run-secret",
        "command-secret",
        "query-secret",
        "body-secret",
        "Bearer header-secret",
        "Cookie=session-secret",
        "redirect-secret",
        "user-secret",
        "password-secret",
    ] {
        assert!(!contents.contains(secret), "audit contained {secret:?}");
    }

    let records: Vec<Value> = contents
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(records.len(), 2);

    let start = &records[0];
    assert_eq!(start["event"], "start");
    assert_eq!(start["method"], "POST");
    assert_eq!(start["normalized_origin"], "https://public.example:8443");
    assert_eq!(start["query_byte_len"], 20);
    assert_eq!(start.get("request_body_bytes"), None);
    assert_eq!(start.get("request_body_sha256"), None);
    assert_eq!(start["namespace_sha256"].as_str().unwrap().len(), 64);
    assert_eq!(start["run_id_sha256"].as_str().unwrap().len(), 64);
    assert_eq!(start["command_id_sha256"].as_str().unwrap().len(), 64);
    assert_eq!(
        start["query_sha256"].as_str().unwrap(),
        sha256_hex(b"api_key=query-secret")
    );
    assert_eq!(start["sensitive_headers"][0]["byte_len"], 20);
    assert_eq!(
        start["sensitive_headers"][0]["sha256"]
            .as_str()
            .unwrap()
            .len(),
        64
    );
    assert_eq!(start["policy_version"], "policy-v1");

    let completion = &records[1];
    assert_eq!(completion["event"], "completion");
    assert_eq!(completion["normalized_origin"], start["normalized_origin"]);
    assert_eq!(completion["command_id_sha256"], start["command_id_sha256"]);
    assert_eq!(completion["status"], 201);
    assert_eq!(completion["final_origin"], "https://redirect.example");
    assert_eq!(completion["approved_ip"], "93.184.216.34");
    assert_eq!(
        completion["redirect_chain"][0]["normalized_origin"],
        "https://redirect.example"
    );
    assert_eq!(completion["network_bytes"], 512);
    assert_eq!(completion["decoded_bytes"], 768);
    assert_eq!(completion["request_body_bytes"], 11);
    assert_eq!(
        completion["request_body_sha256"],
        sha256_hex(b"body-secret")
    );
    assert_eq!(completion["duration_ms"], 25);
    assert_eq!(completion["quota"]["requests_used"], 3);
    assert_eq!(completion["cancellation_reason"], "broken_pipe");
}

#[tokio::test]
async fn start_and_completion_raw_jsonl_have_unique_object_keys() {
    let records = Arc::new(Mutex::new(Vec::new()));
    let sink = JsonlAuditSink::with_writer(RecordingWriter {
        records: Arc::clone(&records),
    });
    let transaction = sink.begin(audit_start()).await.unwrap();
    sink.complete(transaction, body_completion()).await.unwrap();

    let records = records.lock().unwrap();
    let start = std::str::from_utf8(&records[0]).unwrap();
    let completion = std::str::from_utf8(&records[1]).unwrap();
    assert_unique_object_keys(start);
    assert_unique_object_keys(completion);
}

/// Fails while the flag is set, like a full disk.
struct FullDisk {
    full: Arc<AtomicBool>,
    records: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl AuditWriter for FullDisk {
    fn append(&mut self, serialized_record: &[u8]) -> io::Result<()> {
        if self.full.load(Ordering::Relaxed) {
            return Err(io::ErrorKind::StorageFull.into());
        }
        self.records
            .lock()
            .unwrap()
            .push(serialized_record.to_vec());
        Ok(())
    }
}

fn events(records: &Mutex<Vec<Vec<u8>>>) -> Vec<Value> {
    let records = records.lock().unwrap();
    records
        .iter()
        .map(|record| serde_json::from_slice(record).unwrap())
        .collect()
}

#[tokio::test]
async fn a_failed_write_only_affects_its_own_request() {
    let full = Arc::new(AtomicBool::new(false));
    let records = Arc::new(Mutex::new(Vec::new()));
    let sink = JsonlAuditSink::with_writer(FullDisk {
        full: Arc::clone(&full),
        records: Arc::clone(&records),
    });
    let transaction = sink.begin(audit_start()).await.unwrap();
    full.store(true, Ordering::Relaxed);
    let error = sink
        .complete(transaction, successful_completion())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("no storage space"), "{error}");
    assert!(sink.begin(audit_start()).await.is_err());
    assert!(sink.check().await.is_err());

    full.store(false, Ordering::Relaxed);
    let transaction = sink.begin(audit_start()).await.unwrap();
    sink.complete(transaction, successful_completion())
        .await
        .unwrap();
    let events = events(&records);
    let names = events.iter().map(|event| event["event"].as_str().unwrap());
    assert_eq!(
        names.collect::<Vec<_>>(),
        ["start", "outage", "start", "completion"]
    );
    assert_eq!(events[1]["lost_records"], 2);
    let time = |record: usize, name: &str| events[record][name].as_u64().unwrap();
    assert!(time(1, "since_unix_ms") >= time(0, "unix_time_ms"));
    assert!(time(1, "since_unix_ms") <= time(1, "unix_time_ms"));
}

#[tokio::test]
async fn a_check_ends_the_outage_without_a_request() {
    let full = Arc::new(AtomicBool::new(true));
    let records = Arc::new(Mutex::new(Vec::new()));
    let sink = JsonlAuditSink::with_writer(FullDisk {
        full: Arc::clone(&full),
        records: Arc::clone(&records),
    });
    sink.check().await.unwrap();
    assert!(events(&records).is_empty(), "a healthy sink writes nothing");
    assert!(sink.begin(audit_start()).await.is_err());
    full.store(false, Ordering::Relaxed);
    sink.check().await.unwrap();
    sink.check().await.unwrap();
    let events = events(&records);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["event"], "outage");
    assert_eq!(events[0]["lost_records"], 1);
}

#[tokio::test]
async fn an_interrupted_record_spoils_only_its_own_line() {
    let root = tempdir().unwrap();
    let path = root.path().join("fetch.jsonl");
    std::fs::write(&path, b"{\"event\":\"start\"}\n{\"event\":\"compl").unwrap();
    let sink = JsonlAuditSink::open(&path, 0, 5).unwrap();
    sink.begin(audit_start()).await.unwrap();
    let contents = std::fs::read_to_string(&path).unwrap();
    let valid = contents
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).is_ok());
    assert_eq!(valid.collect::<Vec<_>>(), [true, false, true]);
}

#[cfg(unix)]
#[tokio::test]
async fn the_audit_file_is_rotated_by_size_and_by_other_programs() {
    let root = tempdir().unwrap();
    let path = root.path().join("fetch.jsonl");
    let sink = JsonlAuditSink::open(&path, 2000, 2).unwrap();
    for _ in 0..20 {
        sink.begin(audit_start()).await.unwrap();
    }
    let mut names = std::fs::read_dir(root.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect::<Vec<_>>();
    names.sort();
    assert_eq!(names, ["fetch.jsonl", "fetch.jsonl.1", "fetch.jsonl.2"]);
    for name in names {
        assert!(std::fs::metadata(root.path().join(name)).unwrap().len() <= 2000);
    }

    let moved = root.path().join("moved");
    std::fs::rename(&path, &moved).unwrap();
    let before = std::fs::read(&moved).unwrap();
    sink.begin(audit_start()).await.unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 1);
    assert_eq!(std::fs::read(&moved).unwrap(), before);
}

#[tokio::test]
async fn a_file_that_cannot_be_rotated_yet_is_used_further() {
    let lines = |path| std::fs::read_to_string(path).unwrap().lines().count();
    let root = tempdir().unwrap();
    let path = root.path().join("fetch.jsonl");
    let old_path = root.path().join("fetch.jsonl.1");
    // A file cannot replace a directory.
    std::fs::create_dir(&old_path).unwrap();
    let sink = JsonlAuditSink::open(&path, 2000, 1).unwrap();
    for _ in 0..20 {
        sink.begin(audit_start()).await.unwrap();
    }
    assert_eq!(lines(&path), 20);

    std::fs::remove_dir(&old_path).unwrap();
    sink.begin(audit_start()).await.unwrap();
    assert_eq!(lines(&old_path), 20);
    assert_eq!(lines(&path), 1);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn the_file_is_used_again_after_a_full_disk() {
    let root = tempdir().unwrap();
    let path = root.path().join("fetch.jsonl");
    std::os::unix::fs::symlink("/dev/full", &path).unwrap();
    let sink = JsonlAuditSink::open(&path, 0, 5).unwrap();
    let error = sink.begin(audit_start()).await.unwrap_err();
    assert!(error.to_string().contains("os error 28"), "{error}");

    std::fs::remove_file(&path).unwrap();
    sink.begin(audit_start()).await.unwrap();
    let records = std::fs::read_to_string(&path).unwrap();
    assert!(records.starts_with("{\"unix_time_ms\":"), "{records}");
    assert_eq!(records.lines().count(), 2);
}

fn audit_start() -> AuditStart {
    AuditStart::new(
        &CommandIdentity::new("namespace-secret", "run-secret", "command-secret"),
        "POST",
        Some(
            &"https://user-secret:password-secret@public.example:8443/request?api_key=query-secret"
                .parse()
                .unwrap(),
        ),
        [
            AuditSensitiveHeader::new("Authorization", b"Bearer header-secret"),
            AuditSensitiveHeader::new("Cookie", b"Cookie=session-secret"),
        ],
        "policy-v1",
        "public",
    )
}

fn body_completion() -> AuditCompletion {
    let redirect = "https://redirect.example/next?redirect_token=redirect-secret";
    let redirect = AuditOrigin::from(&redirect.parse().unwrap());
    AuditCompletion {
        status: Some(201),
        final_origin: Some(redirect.clone()),
        approved_ip: Some("93.184.216.34".parse::<IpAddr>().unwrap()),
        redirect_chain: vec![AuditRedirect {
            normalized_origin: redirect,
            approved_ip: Some("93.184.216.35".parse().unwrap()),
            connected_ip: None,
        }],
        network_bytes: 512,
        decoded_bytes: 768,
        request_body: AuditBodyDigest {
            request_body_bytes: 11,
            request_body_sha256: sha256_hex(b"body-secret"),
        },
        duration_ms: 25,
        quota: AuditQuotaUse {
            requests_used: 3,
            concurrent_requests: 1,
        },
        cancellation_reason: Some(AuditCancellationReason::BrokenPipe),
        ..Default::default()
    }
}

fn successful_completion() -> AuditCompletion {
    AuditCompletion {
        status: Some(200),
        approved_ip: Some("93.184.216.34".parse().unwrap()),
        network_bytes: 1,
        decoded_bytes: 1,
        duration_ms: 1,
        ..Default::default()
    }
}

fn sha256_hex(value: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(value);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

struct RecordingWriter {
    records: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl AuditWriter for RecordingWriter {
    fn append(&mut self, serialized_record: &[u8]) -> io::Result<()> {
        self.records
            .lock()
            .unwrap()
            .push(serialized_record.to_vec());
        Ok(())
    }
}

fn assert_unique_object_keys(raw: &str) {
    let mut deserializer = serde_json::Deserializer::from_str(raw);
    UniqueObjectKeys.deserialize(&mut deserializer).unwrap();
    deserializer.end().unwrap();
}

struct UniqueObjectKeys;

impl<'de> DeserializeSeed<'de> for UniqueObjectKeys {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(UniqueObjectKeysVisitor)
    }
}

struct UniqueObjectKeysVisitor;

impl<'de> Visitor<'de> for UniqueObjectKeysVisitor {
    type Value = ();

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("JSON with unique keys in every object")
    }

    fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
        Ok(())
    }
    fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
        Ok(())
    }
    fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
        Ok(())
    }
    fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
        Ok(())
    }
    fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
        Ok(())
    }
    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(())
    }
    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        while sequence.next_element_seed(UniqueObjectKeys)?.is_some() {}
        Ok(())
    }

    fn visit_map<A>(self, mut object: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut keys = std::collections::HashSet::new();
        while let Some(key) = object.next_key::<String>()? {
            if !keys.insert(key.clone()) {
                return Err(de::Error::custom(format!("duplicate object key {key:?}")));
            }
            object.next_value_seed(UniqueObjectKeys)?;
        }
        Ok(())
    }
}
