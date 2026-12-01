use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tempfile::tempdir;

fn collect(dir: &Path, manifest: &Value, output: &str) -> Output {
    fs::write(
        dir.join("manifest.json"),
        serde_json::to_vec(manifest).unwrap(),
    )
    .unwrap();
    Command::new(env!("CARGO_BIN_EXE_vth"))
        .current_dir(dir)
        .args([
            "--root",
            env!("CARGO_MANIFEST_DIR"),
            "collect-results",
            "--input",
            "manifest.json",
            "--output",
            output,
        ])
        .output()
        .unwrap()
}

#[test]
fn collect_binds_environment_and_keeps_failed_attempts_by_build() {
    let dir = tempdir().unwrap();
    let harness = "a".repeat(64);
    let baseline = "b".repeat(64);
    let candidate = "c".repeat(64);
    let baseline_revision = "1".repeat(40);
    let candidate_revision = "2".repeat(40);
    let reports = [("first", &baseline, true), ("failed", &baseline, false), ("other", &candidate, true)]
        .into_iter()
        .map(|(id, binary, graceful)| {
            let path = format!("{id}.json");
            let report = json!({
                "schema_version":1,"case":"tcp_to_tcp_performance", "run_id":id,
                "runner":{"sha256":harness}, "subject":{"name":"vector","sha256":binary},
                "outcome":if graceful {"passed"} else {"failed"}, "passed":graceful,
                "verification":{"passed":true,"drained":true,"unique":1001},
                "process":{"graceful":graceful},
                "measurement":{"method":"input-release-to-receiver-verification-v1","status":"verified","seconds":0.25},
                "config_source_sha256":"d".repeat(64), "inputs":{"measured":{"sha256":"e".repeat(64),"path":"/private/fixture"}},
                "os":"linux", "architecture":"x86_64",
            });
            fs::write(dir.path().join(&path), serde_json::to_vec(&report).unwrap()).unwrap();
            json!({"path":path})
        })
        .collect::<Vec<_>>();
    let mut manifest = json!({
        "schema_version":1, "environment":{"schema_version":1,"os":"linux","architecture":"x86_64"},
        "harness":{"source_revision":"a".repeat(40),"binary_sha256":harness},
        "builds":{baseline:{"source_revision":baseline_revision},candidate:{"source_revision":candidate_revision}},
        "reports":reports,
    });
    let output = collect(dir.path(), &manifest, "bundle");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let environment = fs::read(dir.path().join("bundle/environment.json")).unwrap();
    let data = fs::read_to_string(dir.path().join("bundle/results.json")).unwrap();
    assert!(!data.contains("/private/fixture"));
    let result: Value = serde_json::from_str(&data).unwrap();
    assert_eq!(
        result["environment_sha256"],
        format!("{:x}", Sha256::digest(environment))
    );
    let groups = result["results"].as_array().unwrap();
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0]["subject"]["source_revision"], baseline_revision);
    assert_eq!(groups[0]["samples"][0]["seconds"], 0.25);
    assert_eq!(groups[0]["samples"][1]["outcome"], "failed");
    assert!(groups[0]["samples"][1]["seconds"].is_null());
    assert_eq!(groups[1]["subject"]["source_revision"], candidate_revision);
    assert_eq!(groups[1]["samples"][0]["seconds"], 0.25);

    manifest["reports"][0]["sha256"] = json!("f".repeat(64));
    let output = collect(dir.path(), &manifest, "invalid");
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("receipt SHA-256 mismatch"));
    assert!(!dir.path().join("invalid").exists());
}

#[test]
fn collect_benchmark_preserves_settings_and_starting_rounds() {
    let dir = tempdir().unwrap();
    let harness = "a".repeat(64);
    let binary = "b".repeat(64);
    let revision = "1".repeat(40);
    let mut reports = Vec::new();
    for (path, settings, seconds, trial) in [
        (
            "small.json",
            Some((2, 8)),
            vec![0.25],
            json!({"round":7,"subject_workers":99,"source_chunk_events":99}),
        ),
        (
            "large.json",
            Some((4, 1000)),
            vec![0.31, 0.34],
            json!({"round":11}),
        ),
        (
            "legacy.json",
            None,
            vec![0.27],
            json!({"subject_workers":2,"source_chunk_events":8}),
        ),
    ] {
        let mut receipt = json!({
            "schema_version":1, "case":"klog_remap_to_blackhole", "method":"wall-clock-with-streamed-input-v1",
            "harness_binary_sha256":harness, "harness_revision":revision, "harness_dirty":false,
            "input_sha256":"c".repeat(64), "warmup":1,
            "results":[{"binary_sha256":binary, "config_sha256":"d".repeat(64), "seconds":seconds}],
        });
        if let Some((workers, chunk)) = settings {
            receipt["vector_threads"] = json!(workers);
            receipt["vector_chunk_size_events"] = json!(chunk);
        }
        fs::write(dir.path().join(path), serde_json::to_vec(&receipt).unwrap()).unwrap();
        reports.push(json!({"path":path,"trial":trial}));
    }
    let manifest = json!({
        "schema_version":1, "environment":{"schema_version":1,"os":"linux","architecture":"x86_64"},
        "harness":{"source_revision":revision,"binary_sha256":harness,"source_dirty":false}, "reports":reports,
    });
    let output = collect(dir.path(), &manifest, "bundle");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let data: Value =
        serde_json::from_slice(&fs::read(dir.path().join("bundle/results.json")).unwrap()).unwrap();
    let groups = data["results"].as_array().unwrap();
    assert_eq!(groups.len(), 2);
    for (workers, chunk, rounds) in [(2, 8, [7, 1]), (4, 1000, [11, 12])] {
        let group = groups
            .iter()
            .find(|group| group["settings"]["subject_workers"] == workers)
            .unwrap();
        assert_eq!(group["settings"]["source_chunk_events"], chunk);
        let actual = group["samples"]
            .as_array()
            .unwrap()
            .iter()
            .map(|sample| sample["round"].as_u64().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(actual, rounds);
    }
}
