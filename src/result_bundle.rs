//! Stable, path-free result records projected from the harness's diagnostic receipts.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
};

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::{cli::CollectResultsArgs, delivery::environment, runtime::Runtime};

const SCHEMA_VERSION: u32 = 1;
const MAX_JSON_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Environment {
    schema_version: u32,
    os: String,
    architecture: String,
    os_release: Option<String>,
    kernel_release: Option<String>,
    cpu_model: Option<String>,
    logical_cpus: Option<u64>,
    threads_per_core: Option<u64>,
    memory_bytes: Option<u64>,
    instance_type: Option<String>,
}

impl Environment {
    fn capture() -> Result<Self> {
        let host = environment::capture();
        serde_json::from_value(json!({
            "schema_version": SCHEMA_VERSION, "os": std::env::consts::OS,
            "architecture": std::env::consts::ARCH, "os_release": host["os_release"],
            "kernel_release": host["kernel_release"], "cpu_model": host["cpu_model"],
            "logical_cpus": host["logical_cpus"], "threads_per_core": host["threads_per_core"],
            "memory_bytes": host["memory_bytes"], "instance_type": host["instance_type"],
        }))
        .context("capture benchmark environment")
    }

    fn verify(&self, report: &Value) -> Result<()> {
        let expected = serde_json::to_value(self)?;
        for (actual, keys) in [
            (report, &["os", "architecture"][..]),
            (
                &report["environment"],
                &[
                    "os_release",
                    "kernel_release",
                    "cpu_model",
                    "logical_cpus",
                    "threads_per_core",
                    "memory_bytes",
                    "instance_type",
                ][..],
            ),
        ] {
            for key in keys {
                ensure!(
                    actual[*key].is_null()
                        || expected[*key].is_null()
                        || actual[*key] == expected[*key],
                    "receipt environment differs in {key}"
                );
            }
        }
        Ok(())
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Harness {
    source_revision: Option<String>,
    binary_sha256: String,
    source_dirty: Option<bool>,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Build {
    source_revision: Option<String>,
    package_sha256: Option<String>,
    package_version: Option<String>,
}

// Settings the older raw receipts did not record, plus labels for a sequence of trials.
#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Trial {
    cohort: Option<String>,
    variant: Option<String>,
    round: Option<u64>,
    source_chunk_events: Option<u64>,
    subject_workers: Option<u64>,
    harness_cpus: Option<String>,
    subject_cpus: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InputReport {
    path: PathBuf,
    sha256: Option<String>,
    /// Connect a direct calibration receipt to the case it calibrates.
    case: Option<String>,
    #[serde(default)]
    trial: Trial,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Import {
    schema_version: u32,
    harness: Harness,
    environment: Environment,
    #[serde(default)]
    builds: BTreeMap<String, Build>,
    reports: Vec<InputReport>,
}

struct Bundle {
    harness: Harness,
    environment: Environment,
    builds: BTreeMap<String, Build>,
    groups: BTreeMap<String, (Value, Vec<Value>)>,
    receipts: BTreeSet<String>,
}

fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn json_bytes(value: &impl Serialize) -> Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec_pretty(value)?;
    bytes.push(b'\n');
    Ok(bytes)
}

fn read_json(path: &Path) -> Result<(Value, String)> {
    let read = || -> Result<(Value, String)> {
        ensure!(
            fs::metadata(path)?.len() <= MAX_JSON_BYTES,
            "JSON exceeds 8 MiB"
        );
        let bytes = fs::read(path)?;
        Ok((serde_json::from_slice(&bytes)?, hash(&bytes)))
    };
    read().with_context(|| format!("read {}", path.display()))
}

fn required<'a>(value: &'a Value, field: &str) -> Result<&'a str> {
    value[field]
        .as_str()
        .filter(|value| !value.is_empty())
        .with_context(|| format!("missing {field} in result input"))
}

pub(crate) fn verify_revision(revision: &str) -> Result<()> {
    verify_hex(revision, 40, "source revision")
}

fn verify_hex(value: &str, len: usize, name: &str) -> Result<()> {
    ensure!(
        value.len() == len
            && value
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "{name} must be {len} lowercase hex characters"
    );
    Ok(())
}

fn write_new(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .with_context(|| format!("create {}", path.display()))?;
    if let Err(error) = file.write_all(bytes) {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(error).with_context(|| format!("write {}", path.display()));
    }
    Ok(())
}

fn require_new(output: &Path) -> Result<()> {
    for file in ["environment.json", "results.json"] {
        let path = output.join(file);
        match fs::symlink_metadata(&path) {
            Ok(_) => anyhow::bail!("result already exists: {}", path.display()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).with_context(|| format!("inspect {}", path.display())),
        }
    }
    Ok(())
}

/// Retain only fields from the verifier that describe the outcome, without
/// copying paths, receiver addresses, captured records, or native logs.
fn verification(value: &Value, process: &Value) -> Value {
    let mut proof = json!({"graceful_exit":process["graceful"]});
    for key in [
        "passed",
        "kind",
        "expected",
        "unique",
        "received",
        "processed",
        "wire_bytes",
        "drained",
        "missing",
        "duplicates",
        "unknown",
        "corrupt",
        "malformed",
        "payloads_verified",
        "identities_verified",
        "multiset_verified",
        "native_health_verified",
        "capture_sha256",
    ] {
        if let Some(value) = value.get(key).filter(|value| {
            value.is_number()
                || value.is_boolean()
                || value.is_null()
                || (matches!(key, "kind" | "capture_sha256") && value.is_string())
        }) {
            proof[key] = value.clone();
        }
    }
    if let Some(receivers) = value["receivers"].as_object() {
        proof["receivers"] = json!(receivers
            .iter()
            .map(|(name, value)| (name, verification(value, &Value::Null)))
            .collect::<BTreeMap<_, _>>());
    }
    proof
}

fn input_hashes(report: &Value) -> Value {
    let mut hashes = json!({});
    if let Some(inputs) = report["inputs"].as_object() {
        for (name, input) in inputs {
            if let Some(hash) = input["sha256"].as_str() {
                hashes[name] = json!(hash);
            }
        }
    }
    if let Some(hash) = report["input"]["compressed_sha256"].as_str() {
        hashes["fixture"] = json!(hash);
    }
    hashes
}

fn first<'a>(left: &'a Value, right: &'a Value) -> &'a Value {
    if left.is_null() {
        right
    } else {
        left
    }
}

impl Bundle {
    fn new(
        harness: Harness,
        environment: Environment,
        builds: BTreeMap<String, Build>,
    ) -> Result<Self> {
        ensure!(
            environment.schema_version == SCHEMA_VERSION,
            "unsupported environment schema"
        );
        verify_hex(&harness.binary_sha256, 64, "harness binary SHA-256")?;
        if let Some(revision) = &harness.source_revision {
            verify_revision(revision)?;
        }
        for (sha, build) in &builds {
            verify_hex(sha, 64, "subject binary SHA-256")?;
            if let Some(revision) = &build.source_revision {
                verify_revision(revision)?;
            }
            if let Some(sha) = &build.package_sha256 {
                verify_hex(sha, 64, "package SHA-256")?;
            }
        }
        Ok(Self {
            harness,
            environment,
            builds,
            groups: BTreeMap::new(),
            receipts: BTreeSet::new(),
        })
    }

    fn subject(&self, name: &str, sha: &Value, version: &Value) -> Result<Value> {
        if let Some(sha) = sha.as_str() {
            verify_hex(sha, 64, "subject binary SHA-256")?;
        }
        let build = sha.as_str().and_then(|sha| self.builds.get(sha));
        Ok(json!({
            "name": name, "binary_sha256": sha, "version": version,
            "source_revision": build.and_then(|b| b.source_revision.as_ref()),
            "package_sha256": build.and_then(|b| b.package_sha256.as_ref()),
            "package_version": build.and_then(|b| b.package_version.as_ref()),
        }))
    }

    fn add(&mut self, mut key: Value, sample: Value) -> Result<()> {
        for field in [
            "cohort",
            "variant",
            "config_sha256",
            "input_sha256",
            "method",
            "measured_records",
            "measured_input_bytes",
            "settings",
        ] {
            key.as_object_mut()
                .unwrap()
                .entry(field)
                .or_insert(Value::Null);
        }
        self.groups
            .entry(serde_json::to_string(&key)?)
            .or_insert_with(|| (key, Vec::new()))
            .1
            .push(sample);
        Ok(())
    }

    fn add_report(
        &mut self,
        report: &Value,
        sha: &str,
        input: &InputReport,
        outcome_override: Option<&str>,
    ) -> Result<()> {
        ensure!(
            report["schema_version"] == SCHEMA_VERSION,
            "unsupported receipt schema"
        );
        if let Some(expected) = &input.sha256 {
            ensure!(expected == sha, "receipt SHA-256 mismatch");
        }
        ensure!(
            self.receipts.insert(sha.to_owned()),
            "duplicate receipt {sha}"
        );
        self.environment.verify(report)?;
        if report["results"].is_array() {
            return self.add_benchmark(report, sha, &input.trial);
        }
        ensure!(
            report["runner"]["sha256"] == self.harness.binary_sha256,
            "receipt harness SHA-256 mismatch"
        );
        let calibration = report["purpose"] == "direct_path_calibration";
        let case = if calibration {
            input
                .case
                .as_deref()
                .context("provide a case for a calibration receipt")?
        } else {
            let case = required(report, "case")?;
            ensure!(
                input
                    .case
                    .as_deref()
                    .is_none_or(|expected| expected == case),
                "receipt case mismatch"
            );
            case
        };
        let subject = if calibration {
            Value::Null
        } else {
            self.subject(
                required(&report["subject"], "name")?,
                &report["subject"]["sha256"],
                &report["subject"]["version"],
            )?
        };
        let outcome = outcome_override.unwrap_or(required(report, "outcome")?);
        let measure = &report["measurement"];
        let seconds = if outcome == "passed"
            && report["passed"] == true
            && measure["status"] == "verified"
            && report["verification"]["passed"] == true
            && report["verification"]["drained"] == true
            && (calibration || report["process"]["graceful"] == true)
        {
            measure["seconds"]
                .as_f64()
                .filter(|s| s.is_finite() && *s > 0.0)
        } else {
            None
        };
        let trial = &input.trial;
        let io = first(&report["delivery"], &report["io"]);
        let mut key = json!({
            "case":case, "kind":if calibration {"calibration"} else {"check"},
            "subject":subject, "cohort":trial.cohort, "variant":trial.variant,
            "config_sha256": report["config_source_sha256"], "input_sha256": input_hashes(report),
            "method": measure["method"], "measured_records": measure["measured_events"], "measured_input_bytes": measure["input_bytes"],
            "settings": {
                "seed":io["seed"], "fixture":report["fixture"]["version"], "fixture_token":report["fixture"]["token"], "canary":report["fixture"]["canary"],
                "warmup": report["fixture"]["warmup"], "transport": first(&report["transport"], &report["verification"]["transport"]),
                "producer_chunk_bytes":io["producer_chunk_bytes"], "receiver_reads_per_pass":io["receiver_reads_per_pass"],
                "source_chunk_events":if calibration {None} else {trial.source_chunk_events}, "subject_workers":trial.subject_workers,
                "harness_cpus":first(&report["environment"]["harness_cpus"], &json!(trial.harness_cpus)),
                "subject_cpus":first(&report["cpu_placement"]["observed_subject_cpus"], &json!(trial.subject_cpus)),
            },
        });
        let mut sample = json!({
            "id": report["run_id"].as_str().unwrap_or(sha), "round":trial.round, "outcome":outcome,
            "seconds":seconds, "raw_report_sha256":sha, "rendered_config_sha256":report["config_sha256"],
            "verification":verification(&report["verification"], &report["process"]),
        });
        if let Some(variants) = report["variants"]
            .as_array()
            .filter(|variants| !variants.is_empty())
        {
            for variant in variants {
                let name = required(variant, "name")?;
                let full = &variant["full_fixture"];
                let canary = &variant["canary"];
                key["variant"] = json!(name);
                key["config_sha256"] = full["config_source_sha256"].clone();
                sample["id"] = json!(format!("{sha}:{name}"));
                sample["rendered_config_sha256"] = full["rendered_config_sha256"].clone();
                sample["verification"] = json!({
                    "canary": verification(&canary["verification"], &canary["process"]),
                    "full_fixture": verification(&full["verification"], &full["process"]),
                });
                self.add(key.clone(), sample.clone())?;
            }
        } else {
            self.add(key, sample)?;
        }
        Ok(())
    }

    fn add_benchmark(&mut self, report: &Value, sha: &str, trial: &Trial) -> Result<()> {
        ensure!(
            report["harness_binary_sha256"] == self.harness.binary_sha256,
            "receipt harness SHA-256 mismatch"
        );
        ensure!(
            report["harness_revision"] == json!(self.harness.source_revision),
            "benchmark harness revision mismatch"
        );
        ensure!(
            report["harness_dirty"] == json!(self.harness.source_dirty),
            "benchmark harness source state mismatch"
        );
        let case = required(report, "case")?;
        let method = required(report, "method")?;
        let subject_workers = report["vector_threads"].as_u64().or(trial.subject_workers);
        let source_chunk_events = report["vector_chunk_size_events"]
            .as_u64()
            .or(trial.source_chunk_events);
        let first_round = trial.round.unwrap_or(1);
        for (index, run) in report["results"].as_array().unwrap().iter().enumerate() {
            let binary_sha = required(run, "binary_sha256")?;
            let subject = self.subject("vector", &json!(binary_sha), &Value::Null)?;
            let variant = run["config"]
                .as_str()
                .and_then(|config| Path::new(config).file_stem())
                .and_then(|name| name.to_str());
            let key = json!({
                "case":case, "kind":"process_benchmark", "subject":subject, "cohort":trial.cohort,
                "variant":trial.variant.as_deref().or(variant), "config_sha256":run["config_sha256"],
                "input_sha256":{"fixture":report["input_sha256"]}, "method":method,
                "settings":{"warmup_runs":report["warmup"], "subject_workers":subject_workers,
                    "source_chunk_events":source_chunk_events,
                    "harness_cpus":first(&report["environment"]["harness_cpus"], &json!(trial.harness_cpus)),
                    "subject_cpus":trial.subject_cpus},
            });
            let samples = run["seconds"]
                .as_array()
                .filter(|samples| !samples.is_empty())
                .context("benchmark has no samples")?;
            for (offset, seconds) in samples.iter().enumerate() {
                ensure!(
                    seconds.as_f64().is_some_and(|s| s.is_finite() && s > 0.0),
                    "invalid benchmark duration"
                );
                let round = first_round
                    .checked_add(offset as u64)
                    .context("benchmark sample round exceeds u64")?;
                self.add(key.clone(), json!({
                    "id":format!("{sha}:{index}:{offset}"), "round":round, "outcome":"completed",
                    "series":run["label"],
                    "seconds":seconds, "raw_report_sha256":sha,
                    "verification":{"kind":"process_exit_only"},
                }))?;
            }
        }
        Ok(())
    }

    fn write(self, output: &Path) -> Result<()> {
        require_new(output)?;
        let environment = json_bytes(&self.environment)?;
        let results = self
            .groups
            .into_values()
            .map(|(mut group, samples)| {
                group["samples"] = json!(samples);
                group
            })
            .collect::<Vec<_>>();
        let results = json_bytes(&json!({
            "schema_version":SCHEMA_VERSION, "environment_sha256":hash(&environment),
            "harness":self.harness, "results":results,
        }))?;
        let environment_path = output.join("environment.json");
        write_new(&environment_path, &environment)?;
        if let Err(error) = write_new(&output.join("results.json"), &results) {
            let _ = fs::remove_file(environment_path);
            return Err(error);
        }
        Ok(())
    }
}

pub fn collect(runtime: &Runtime, args: CollectResultsArgs) -> Result<()> {
    let input = runtime.path(args.input)?;
    let output = runtime.path(args.output)?;
    let manifest: Import =
        serde_json::from_value(read_json(&input)?.0).context("read result import manifest")?;
    ensure!(
        manifest.schema_version == SCHEMA_VERSION,
        "unsupported result import schema"
    );
    ensure!(!manifest.reports.is_empty(), "result import has no reports");
    let mut bundle = Bundle::new(manifest.harness, manifest.environment, manifest.builds)?;
    let parent = input.parent().context("input has no parent")?;
    for entry in &manifest.reports {
        let path = parent.join(&entry.path);
        let (report, sha) = read_json(&path)?;
        bundle
            .add_report(&report, &sha, entry, None)
            .with_context(|| format!("collect {}", path.display()))?;
    }
    if runtime.dry_run {
        println!(
            "{}",
            json!({"action":"collect_results","output":output,"receipts":bundle.receipts.len()})
        );
        return Ok(());
    }
    fs::create_dir_all(output.parent().context("output has no parent")?)?;
    fs::create_dir(&output).context("result output must be a new directory")?;
    bundle.write(&output)?;
    println!("{}", output.join("results.json").display());
    Ok(())
}

pub(crate) fn campaign(output: &Path, receipt: &Value, matrix: &Value) -> Result<()> {
    let harness = Harness {
        source_revision: Some(required(&receipt["harness"], "revision")?.to_owned()),
        binary_sha256: required(&receipt["harness"], "binary_sha256")?.to_owned(),
        source_dirty: Some(false),
    };
    let mut builds = BTreeMap::new();
    for distribution in receipt["distributions"]
        .as_object()
        .context("campaign distributions missing")?
        .values()
    {
        builds.insert(
            required(distribution, "binary_sha256")?.to_owned(),
            Build {
                source_revision: distribution["distribution"]["source_revision"]
                    .as_str()
                    .map(str::to_owned),
                package_sha256: Some(required(distribution, "archive_sha256")?.to_owned()),
                package_version: Some(
                    required(&distribution["distribution"], "version")?.to_owned(),
                ),
            },
        );
    }
    let mut bundle = Bundle::new(harness, Environment::capture()?, builds)?;
    let root = output.canonicalize()?;
    for (index, row) in matrix["rows"]
        .as_array()
        .context("matrix rows missing")?
        .iter()
        .enumerate()
    {
        let case = required(row, "case")?;
        let name = required(row, "subject")?;
        let outcome = required(row, "outcome")?;
        let round = row["run"].as_u64();
        let binary_sha = &receipt["distributions"][name]["binary_sha256"];
        if row["raw_report_exists"] == true {
            let path = PathBuf::from(required(row, "raw_report_path")?).canonicalize()?;
            ensure!(
                path.starts_with(&root),
                "matrix receipt is outside its output directory"
            );
            let (report, sha) = read_json(&path)?;
            ensure!(
                report["subject"]["name"] == name && report["subject"]["sha256"] == *binary_sha,
                "matrix subject differs from pinned binary"
            );
            bundle.add_report(
                &report,
                &sha,
                &InputReport {
                    path,
                    sha256: None,
                    case: Some(case.to_owned()),
                    trial: Trial {
                        round,
                        ..Trial::default()
                    },
                },
                Some(outcome),
            )?;
        } else {
            // Unsupported and failed rows without a receipt remain visible.
            let subject = bundle.subject(name, binary_sha, &Value::Null)?;
            bundle.add(
                json!({"case":case, "kind":"check", "subject":subject}),
                json!({
                    "id":format!("matrix:{}:{index}", required(&receipt["matrix"], "sha256")?),
                    "round":round, "outcome":outcome, "seconds":null, "verification":null,
                }),
            )?;
        }
    }
    bundle.write(output)
}

pub(crate) fn benchmark(
    path: &Path,
    vector_revision: Option<String>,
    baseline_revision: Option<String>,
) -> Result<()> {
    let (report, sha) = read_json(path)?;
    let mut builds = BTreeMap::new();
    for row in report["results"]
        .as_array()
        .context("benchmark samples missing")?
    {
        let source_revision = if row["label"] == "baseline" {
            &baseline_revision
        } else {
            &vector_revision
        };
        let digest = required(row, "binary_sha256")?.to_owned();
        let build: &mut Build = builds.entry(digest).or_default();
        if let Some(revision) = source_revision {
            ensure!(
                build
                    .source_revision
                    .as_ref()
                    .is_none_or(|prior| prior == revision),
                "the same binary has conflicting revisions"
            );
            build.source_revision = Some(revision.clone());
        }
    }
    let harness = Harness {
        source_revision: report["harness_revision"].as_str().map(str::to_owned),
        binary_sha256: required(&report, "harness_binary_sha256")?.to_owned(),
        source_dirty: report["harness_dirty"].as_bool(),
    };
    let mut bundle = Bundle::new(harness, Environment::capture()?, builds)?;
    let cpus = report["environment"]["harness_cpus"]
        .as_str()
        .map(str::to_owned);
    let trial = Trial {
        // Standalone Vector children inherit the launcher's CPU mask.
        subject_cpus: cpus,
        ..Trial::default()
    };
    bundle.add_report(
        &report,
        &sha,
        &InputReport {
            path: path.to_owned(),
            sha256: None,
            case: None,
            trial,
        },
        None,
    )?;
    bundle.write(path.parent().context("benchmark output has no parent")?)
}
