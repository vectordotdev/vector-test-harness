//! Finite workload verification and uncalibrated batch timing.
//! A duration is accepted only after full verification and cleanup. Receivers do not depend on
//! subject's transport envelopes beyond the explicitly selected output format.

mod adapters;
mod calibration;
mod docker;
pub(crate) mod environment;
mod fixture;
mod functional;
mod metrics;
mod protocol;
mod receiver;
pub(crate) mod standalone;
pub(crate) mod subject;

pub use calibration::run as calibrate;

use std::{
    error::Error,
    fmt, fs,
    io::{self, Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    path::Path,
    process::{Child, Command, ExitStatus, Stdio},
    sync::atomic::Ordering,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};

use crate::{
    cli::{CheckArgs, CheckCase},
    runtime::{check_file, sha256, Invocation, Runtime, INTERRUPTED},
};
use fixture::Fixture;
use receiver::Receiver;
use subject::Subject;

const WARMUP: usize = 1_000;
const POLL: Duration = Duration::from_millis(5);
const LOG_LIMIT: usize = 1_048_576;

#[derive(Debug)]
struct Stop(&'static str, String);

impl fmt::Display for Stop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.1.fmt(f)
    }
}

impl Error for Stop {}

fn stopped(outcome: &'static str, reason: impl Into<String>) -> anyhow::Error {
    Stop(outcome, reason.into()).into()
}

fn budget(deadline: Instant) -> Result<()> {
    if INTERRUPTED.load(Ordering::SeqCst) {
        return Err(stopped("interrupted", "check interrupted"));
    }
    if Instant::now() >= deadline {
        return Err(stopped("timed_out", "case deadline expired"));
    }
    Ok(())
}

struct Target {
    child: Child,
    status: Option<ExitStatus>,
    subject: Subject,
    last_count: Option<u64>,
    count_output: bool,
}

impl Target {
    fn spawn(
        runtime: &Runtime,
        invocation: &Invocation,
        output: &Path,
        prefix: &str,
        subject: Subject,
    ) -> Result<Self> {
        Self::spawn_with_stdin(runtime, invocation, output, prefix, subject, Stdio::null())
    }

    fn spawn_with_stdin(
        runtime: &Runtime,
        invocation: &Invocation,
        output: &Path,
        prefix: &str,
        subject: Subject,
        stdin: Stdio,
    ) -> Result<Self> {
        let mut command = runtime.command(invocation);
        command
            .stdin(stdin)
            .stdout(fs::File::create(
                output.join(format!("{prefix}.stdout.log")),
            )?)
            .stderr(fs::File::create(
                output.join(format!("{prefix}.stderr.log")),
            )?);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        Ok(Self {
            child: command.spawn().context("start subject process")?,
            status: None,
            subject,
            last_count: None,
            count_output: false,
        })
    }

    fn status(&mut self) -> Result<Option<ExitStatus>> {
        if self.status.is_none() {
            self.status = self.child.try_wait()?;
        }
        Ok(self.status)
    }

    fn running(&mut self) -> Result<()> {
        if let Some(status) = self.status()? {
            return Err(stopped(
                "failed",
                format!(
                    "{} exited unexpectedly: {status}",
                    self.subject.display_name()
                ),
            ));
        }
        Ok(())
    }

    fn signal(&self, signal: &str) -> Result<bool> {
        Ok(Command::new("/bin/kill")
            .args([
                &format!("-{signal}"),
                "--",
                &format!("-{}", self.child.id()),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?
            .success())
    }

    fn stop(&mut self, deadline: Instant) -> Result<Value> {
        let already_exited = self.status()?.is_some();
        let signaled = self.signal("TERM")?;
        while (self.status()?.is_none() || self.signal("0")?)
            && Instant::now() < deadline
            && !INTERRUPTED.load(Ordering::SeqCst)
        {
            thread::sleep(POLL);
        }
        let forced = self.status()?.is_none() || self.signal("0")?;
        if forced {
            let _ = self.signal("KILL");
            let _ = self.child.kill();
            self.status = Some(self.child.wait()?);
        }
        let status = self.status.context("missing process status")?;
        Ok(json!({
            "pid": self.child.id(),
            "exit_code": status.code(),
            "unexpected_exit": already_exited,
            "forced": forced,
            "graceful": !already_exited && signaled && !forced && status.success(),
        }))
    }
}

impl Drop for Target {
    fn drop(&mut self) {
        // A supervisor can exit while its workers still own the output sockets.
        let _ = self.signal("KILL");
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.signal("KILL");
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[derive(Default)]
struct Logs {
    events: Option<u64>,
    errors: Vec<String>,
}

fn logs(output: &Path, subject: Subject) -> Result<Logs> {
    read_logs(output, subject, false)
}

fn read_logs(output: &Path, subject: Subject, finalized: bool) -> Result<Logs> {
    let mut result = Logs::default();
    let mut paths = vec![
        output.join(format!("{}.stdout.log", subject.name())),
        output.join(format!("{}.stderr.log", subject.name())),
    ];
    if matches!(subject, Subject::SplunkHf | Subject::SplunkUf) {
        paths.extend(
            adapters::splunk::extra_logs(output)
                .into_iter()
                .filter(|path| path.exists()),
        );
    }
    for path in paths {
        ensure!(
            fs::metadata(&path)?.len() <= LOG_LIMIT as u64,
            "subject log exceeds 1 MiB"
        );
        let bytes = fs::read(path)?;
        for line in bytes.split_inclusive(|byte| *byte == b'\n') {
            if subject != Subject::Vector {
                if result.errors.len() < 8 {
                    if let Some(error) = subject.text_error(line) {
                        result.errors.push(error);
                    }
                }
                let delta = match subject {
                    Subject::Telegraf => adapters::telegraf::count_delta(line),
                    Subject::Filebeat => adapters::filebeat::count_delta(line),
                    _ => None,
                };
                if let Some(delta) = delta {
                    result.events = Some(
                        result
                            .events
                            .unwrap_or(0)
                            .checked_add(delta)
                            .context("native output counter overflow")?,
                    );
                }
                if subject == Subject::Filebeat {
                    if let Some(total) = adapters::filebeat::count_total(line) {
                        ensure!(
                            total >= result.events.unwrap_or(0),
                            "native total is below observed output counter deltas"
                        );
                        result.events = Some(total);
                    }
                }
                continue;
            }
            if !line.ends_with(b"\n") && !finalized {
                continue;
            }
            let value = match serde_json::from_slice::<Value>(line) {
                Ok(value) => value,
                Err(error) if finalized && !line.ends_with(b"\n") => {
                    return Err(error).context("incomplete final Vector log record");
                }
                Err(_) => continue,
            };
            let fields = value.get("fields").unwrap_or(&value);
            if value["level"] == "ERROR" && result.errors.len() < 8 {
                result.errors.push(
                    fields["message"]
                        .as_str()
                        .unwrap_or("Vector logged an error")
                        .to_owned(),
                );
            }
            if fields["message"] == "Collected events."
                && value["target"]
                    .as_str()
                    .is_some_and(|target| target.ends_with("blackhole::sink"))
            {
                let count = fields["events"]
                    .as_u64()
                    .context("invalid blackhole event counter")?;
                ensure!(
                    result.events.is_none_or(|previous| count >= previous),
                    "blackhole counter decreased"
                );
                result.events = Some(count);
            }
        }
    }
    Ok(result)
}

fn logs_final(output: &Path, subject: Subject) -> Result<Logs> {
    if matches!(subject, Subject::SplunkHf | Subject::SplunkUf) {
        for path in adapters::splunk::extra_logs(output) {
            ensure!(
                fs::metadata(&path).is_ok_and(|metadata| metadata.len() > 0),
                "required native subject log missing or empty: {}",
                path.display()
            );
        }
        adapters::splunk::capture_logs(output)?;
    }
    let mut result = read_logs(output, subject, true)?;
    if matches!(subject, Subject::SplunkHf | Subject::SplunkUf) {
        result.events = adapters::splunk::count(output)?;
        ensure!(
            !output.join("splunk-counter.json").exists() || result.events.is_some(),
            "final native Splunk discard count missing"
        );
        if result.events.is_some() {
            fs::copy(
                output.join("native-metrics.json"),
                output.join("native-metrics.final.json"),
            )?;
        }
    }
    Ok(result)
}

fn observe(
    target: &mut Target,
    receiver: Option<&Receiver>,
    log: &Path,
    deadline: Instant,
) -> Result<usize> {
    budget(deadline)?;
    target.running()?;
    let observed = logs(log, target.subject)?;
    // Retain Splunk's complete record proof even when its startup diagnostics
    // are unrelated to this pipeline. Final health still rejects every ERROR
    // and clears the timing; no diagnostic is hidden or treated as benign.
    if !observed.errors.is_empty()
        && !matches!(target.subject, Subject::SplunkHf | Subject::SplunkUf)
    {
        return Err(stopped("failed", observed.errors.join("; ")));
    }
    if let Some(receiver) = receiver {
        if receiver.has_errors() {
            return Err(stopped(
                "failed",
                "receiver detected an invalid, duplicate or unexpected record",
            ));
        }
        Ok(receiver.unique())
    } else {
        let count = if target.count_output {
            observed.events.or(metrics::count(target.subject, log)?)
        } else {
            None
        };
        if let Some(count) = count {
            ensure!(
                target.last_count.is_none_or(|previous| count >= previous),
                "native output counter decreased"
            );
            target.last_count = Some(count);
        }
        Ok(count.unwrap_or(0) as usize)
    }
}

fn wait_for(
    target: &mut Target,
    receiver: Option<&Receiver>,
    log: &Path,
    count: usize,
    deadline: Instant,
) -> Result<()> {
    loop {
        let seen = observe(target, receiver, log, deadline)?;
        if seen > count {
            return Err(stopped(
                "failed",
                "received records before their input phase was released",
            ));
        }
        if seen == count {
            return Ok(());
        }
        thread::sleep(POLL);
    }
}

enum Input {
    File(fs::File, usize),
    Tcp(TcpStream, usize),
}

impl Write for Input {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        match self {
            Self::File(file, _) => file.write(bytes),
            Self::Tcp(stream, _) => stream.write(bytes),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::File(file, _) => file.flush(),
            Self::Tcp(stream, _) => stream.flush(),
        }
    }
}

/// Shared finite publisher for both direct calibration and Vector workloads.
fn publish(
    path: &Path,
    output: &mut impl Write,
    chunk_bytes: usize,
    published: &mut u64,
    deadline: Instant,
    mut observe: impl FnMut() -> Result<()>,
) -> Result<()> {
    let mut input = fs::File::open(path)?;
    let mut chunk = vec![0; chunk_bytes];
    let mut next_observation = Instant::now();
    loop {
        let length = input.read(&mut chunk)?;
        if length == 0 {
            return Ok(());
        }
        let mut sent = 0;
        while sent < length {
            budget(deadline)?;
            if Instant::now() >= next_observation {
                observe()?;
                next_observation = Instant::now() + POLL;
            }
            match output.write(&chunk[sent..length]) {
                Ok(0) => bail!("input writer made no progress"),
                Ok(length) => {
                    sent += length;
                    *published += length as u64;
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                            | io::ErrorKind::Interrupted
                    ) => {}
                Err(error) => return Err(error).context("publish fixture input"),
            }
        }
    }
}

impl Input {
    fn send(
        &mut self,
        path: &Path,
        target: &mut Target,
        receiver: Option<&Receiver>,
        log: &Path,
        deadline: Instant,
        published: &mut u64,
    ) -> Result<()> {
        let chunk_bytes = match self {
            Self::File(_, chunk_bytes) | Self::Tcp(_, chunk_bytes) => *chunk_bytes,
        };
        publish(path, self, chunk_bytes, published, deadline, || {
            observe(target, receiver, log, deadline).map(|_| ())
        })
    }
}

fn connect(
    address: SocketAddr,
    target: &mut Target,
    log: &Path,
    deadline: Instant,
) -> Result<TcpStream> {
    loop {
        observe(target, None, log, deadline)?;
        match TcpStream::connect_timeout(&address, Duration::from_millis(50)) {
            Ok(stream) => {
                stream.set_write_timeout(Some(Duration::from_millis(50)))?;
                stream.set_nodelay(true)?;
                return Ok(stream);
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::ConnectionRefused
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::Interrupted
                ) =>
            {
                thread::sleep(POLL)
            }
            Err(error) => return Err(error).context("connect to subject source"),
        }
    }
}

fn render(
    template: &str,
    output: &Path,
    source: SocketAddr,
    receiver: SocketAddr,
    metrics_port: u16,
    subject: Subject,
    case: CheckCase,
) -> Result<String> {
    let values = [
        (
            "data_dir",
            output.join("data").to_string_lossy().into_owned(),
        ),
        (
            "input_file",
            output
                .join("input/input.log")
                .to_string_lossy()
                .into_owned(),
        ),
        (
            "position_file",
            output.join("data/position").to_string_lossy().into_owned(),
        ),
        ("container_name", docker::name(output)),
        (
            "container_log",
            output
                .join("docker-container.log")
                .to_string_lossy()
                .into_owned(),
        ),
        ("docker_socket", "unix:///var/run/docker.sock".to_owned()),
        ("source_address", source.to_string()),
        ("source_host", source.ip().to_string()),
        ("source_port", source.port().to_string()),
        ("source_uri", format!("tcp://{source}")),
        ("receiver_address", receiver.to_string()),
        ("receiver_host", receiver.ip().to_string()),
        ("receiver_port", receiver.port().to_string()),
        (
            "receiver_uri",
            if matches!(case, CheckCase::TcpToHttp) {
                format!("http://{receiver}/")
            } else {
                format!("tcp://{receiver}")
            },
        ),
        ("metrics_port", metrics_port.to_string()),
    ];
    if matches!(subject, Subject::SplunkHf | Subject::SplunkUf) {
        let mut bundle: Value =
            serde_json::from_str(template).context("invalid Splunk config bundle")?;
        for value in bundle
            .as_object_mut()
            .context("Splunk bundle must be an object")?
            .values_mut()
        {
            let mut rendered = value
                .as_str()
                .context("Splunk config must be a string")?
                .to_owned();
            for (key, value) in &values {
                rendered = rendered.replace(&format!("@VTH_{}@", key.to_ascii_uppercase()), value);
            }
            ensure!(
                !rendered.contains("@VTH_"),
                "unresolved Splunk config marker"
            );
            *value = json!(rendered);
        }
        return Ok(serde_json::to_string_pretty(&bundle)?);
    }
    let native_templates = template.contains("@VTH_");
    let mut result = template.to_owned();
    for (key, value) in values {
        let value = serde_json::to_string(&value)?;
        result = result.replace(&format!("{{{{ {key} }}}}"), &value);
        result = result.replace(&format!("@VTH_{}@", key.to_ascii_uppercase()), &value);
    }
    ensure!(
        !result.contains("@VTH_") && (native_templates || !result.contains("{{")),
        "unresolved workload config template"
    );
    Ok(result)
}

fn save(output: &Path, report: &Value) -> Result<()> {
    let temporary = output.join("result.json.tmp");
    fs::write(&temporary, serde_json::to_vec_pretty(report)?)?;
    fs::rename(temporary, output.join("result.json"))?;
    Ok(())
}

fn phase(output: &Path, report: &mut Value, name: &str) -> Result<()> {
    report["phase"] = json!(name);
    save(output, report)
}

fn execute(
    runtime: &Runtime,
    args: &CheckArgs,
    binary: &Path,
    output: &Path,
    template: &str,
    report: &mut Value,
    deadline: Instant,
) -> Result<()> {
    if matches!(args.case, CheckCase::DockerPartial) {
        return docker::execute(runtime, args, binary, output, template, report, deadline);
    }
    if !args.case.is_workload() {
        return functional::execute(runtime, args, binary, output, template, report, deadline);
    }
    let token = report["run_id"]
        .as_str()
        .context("missing run identifier")?
        .to_owned();
    let subject = args.selected_subject();
    let fixture_token = args
        .delivery
        .seed
        .map_or(token, |seed| format!("{seed:032x}"));
    let mut fixture = Fixture::new(args.delivery.events as usize, WARMUP, fixture_token);
    if !matches!(args.case, CheckCase::TcpToBlackhole) {
        fixture.prepare_text(|| budget(deadline))?;
    }
    for dir in ["input", "fixtures", "data"] {
        fs::create_dir(output.join(dir))?;
    }
    let mut inputs = Vec::new();
    for (name, range) in [
        ("canary", 0..1),
        ("warmup", 1..WARMUP + 1),
        ("measured", WARMUP + 1..fixture.total()),
    ] {
        let path = output.join("fixtures").join(format!("{name}.log"));
        fixture.write(&path, range, || budget(deadline))?;
        inputs.push(path.clone());
        report["inputs"][name] =
            json!({"path":path,"sha256":sha256(&path)?,"bytes":fs::metadata(&path)?.len()});
    }
    report["fixture"] = json!({"version":"apache-records-v1","token":fixture.token,"canary":1,"warmup":WARMUP,"measured":fixture.events,"expected_total":fixture.total()});
    report["fixture"]["verification_reference_bytes"] = json!(fixture.cache_bytes());
    let receiver = match args.case {
        CheckCase::TcpToBlackhole => None,
        case => Some(Receiver::start_with_reads(
            fixture.clone(),
            subject.transport(case),
            args.delivery.receiver_reads_per_pass as usize,
        )?),
    };
    let reservation = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let source_address = reservation.local_addr()?;
    let metrics_reservation = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let metrics_port = metrics_reservation.local_addr()?.port();
    let receiver_address = SocketAddr::from((
        Ipv4Addr::LOCALHOST,
        receiver.as_ref().map_or(1, Receiver::port),
    ));
    let config = output.join(subject.config_name());
    budget(deadline)?;
    fs::write(
        &config,
        render(
            template,
            output,
            source_address,
            receiver_address,
            metrics_port,
            subject,
            args.case,
        )?,
    )?;
    if matches!(args.case, CheckCase::TcpToBlackhole)
        && matches!(subject, Subject::FluentBit | Subject::Fluentd)
    {
        fs::write(
            output.join("metrics-endpoint.json"),
            serde_json::to_vec_pretty(&json!({
                "url":format!("http://127.0.0.1:{metrics_port}/{}", if subject == Subject::FluentBit { "api/v1/metrics" } else { "api/plugins.json" }),
                "basis":"native completed-output counter observed before shutdown; count-only, no payload proof",
            }))?,
        )?;
    }
    if matches!(subject, Subject::SplunkHf | Subject::SplunkUf) {
        adapters::splunk::prepare(binary, output, &fs::read_to_string(&config)?)?;
        report["subject"]["engine_binary_sha256"] =
            json!(sha256(&adapters::splunk::engine_binary(binary)?)?);
    }
    fs::copy(&inputs[0], output.join("input/input.log"))?;
    report["config_sha256"] = json!(sha256(&config)?);

    phase(output, report, "version")?;
    budget(deadline)?;
    if subject == Subject::Logstash {
        adapters::logstash::prepare(output)?;
    }
    let version_spec = Invocation::new(&binary.to_string_lossy(), output)
        .args(subject.version_args().iter().copied());
    let mut version = Target::spawn(runtime, &version_spec, output, "version", subject)?;
    while version.status()?.is_none() {
        budget(deadline)?;
        thread::sleep(POLL);
    }
    ensure!(
        version.status.unwrap().success(),
        "subject --version failed"
    );
    ensure!(
        fs::metadata(output.join("version.stdout.log"))?.len() <= 16 * 1024,
        "subject version output exceeds 16 KiB"
    );
    let version_text = fs::read_to_string(output.join("version.stdout.log"))?;
    ensure!(
        subject.identifies(&version_text),
        "supplied binary did not identify itself as {}",
        subject.display_name()
    );
    report["subject"]["version"] = json!(version_text.trim());
    drop(version);

    let invocation = subject.invocation(
        binary,
        output,
        &config,
        args.vector_cpus.as_deref(),
        args.timeout_secs,
    );
    report["invocation"] = serde_json::to_value(&invocation)?;
    phase(output, report, "startup")?;
    drop(reservation);
    drop(metrics_reservation);
    let mut target = Target::spawn(runtime, &invocation, output, subject.name(), subject)?;
    target.count_output = matches!(args.case, CheckCase::TcpToBlackhole);
    report["process"] = json!({"pid":target.child.id(),"state":"running"});
    save(output, report)?;
    let log = output.to_path_buf();
    let mut published = [0_u64; 3];
    let work = (|| -> Result<()> {
        let mut input = if matches!(args.case, CheckCase::FileToTcp) {
            published[0] = fs::metadata(&inputs[0])?.len();
            Input::File(
                fs::OpenOptions::new()
                    .append(true)
                    .open(output.join("input/input.log"))?,
                args.delivery.producer_chunk_bytes as usize,
            )
        } else {
            let mut input = Input::Tcp(
                connect(source_address, &mut target, &log, deadline)?,
                args.delivery.producer_chunk_bytes as usize,
            );
            input.send(
                &inputs[0],
                &mut target,
                receiver.as_ref(),
                &log,
                deadline,
                &mut published[0],
            )?;
            input
        };
        phase(output, report, "canary")?;
        wait_for(&mut target, receiver.as_ref(), &log, 1, deadline)?;
        phase(output, report, "warmup")?;
        input.send(
            &inputs[1],
            &mut target,
            receiver.as_ref(),
            &log,
            deadline,
            &mut published[1],
        )?;
        wait_for(&mut target, receiver.as_ref(), &log, WARMUP + 1, deadline)?;
        report["cpu_placement"] = environment::placement(
            args.vector_cpus.as_deref(),
            target.child.id(),
            subject.name(),
        )?;
        phase(output, report, "measured_input")?;
        if let Some(receiver) = &receiver {
            receiver.start_measurement().map_err(|error| {
                stopped("failed", format!("cannot start measured input: {error:#}"))
            })?;
        }
        input.send(
            &inputs[2],
            &mut target,
            receiver.as_ref(),
            &log,
            deadline,
            &mut published[2],
        )?;
        wait_for(
            &mut target,
            receiver.as_ref(),
            &log,
            fixture.total(),
            deadline,
        )?;
        Ok(())
    })();
    report["published_input_bytes"] =
        json!({"canary":published[0],"warmup":published[1],"measured":published[2]});
    report["verification_phase"] = report["phase"].clone();
    phase(output, report, "shutdown")?;
    // Even a failed verification reaps the subject before the receiver is drained.
    let cleanup_deadline = if work.is_ok() {
        deadline
    } else {
        deadline.min(Instant::now() + Duration::from_secs(2))
    };
    let count_before_shutdown = target.last_count;
    let cleanup = target.stop(cleanup_deadline);
    // Drop guarantees a kill/reap if the explicit shutdown encountered an I/O error.
    drop(target);
    let mut finalization_errors = Vec::new();
    report["process"] = match cleanup {
        Ok(value) => value,
        Err(error) => {
            finalization_errors.push(format!("process cleanup: {error:#}"));
            json!({"graceful":false,"error":error.to_string()})
        }
    };
    let final_logs = match logs_final(&log, subject) {
        Ok(logs) => Some(logs),
        Err(error) => {
            finalization_errors.push(format!("log inspection: {error:#}"));
            None
        }
    };
    // Drain and retain receiver diagnostics even when log inspection failed.
    report["verification"] = match receiver {
        Some(receiver) => match receiver.finish() {
            Ok(value) => value,
            Err(error) => {
                finalization_errors.push(format!("receiver drain: {error:#}"));
                json!({"passed":false,"error":error.to_string()})
            }
        },
        None => {
            let final_count = final_logs.as_ref().and_then(|logs| logs.events);
            let count = final_count.or(count_before_shutdown);
            json!({
                "kind":"terminal_count_only", "passed":count == Some(fixture.total() as u64),
                "expected":fixture.total(), "processed":count,
                "identities_verified":false, "payloads_verified":false,
                "counter_basis":if final_count.is_some() { "last native output counter in final logs" } else { "last observed native completed-output counter before shutdown" },
                "counter_read_from_final_logs":final_count.is_some(),
            })
        }
    };
    let subject_errors = final_logs.map_or_else(Vec::new, |logs| logs.errors);
    report["subject_errors"] = json!(subject_errors);
    if subject == Subject::Vector {
        report["vector_errors"] = json!(subject_errors);
    }
    report["finalization_errors"] = json!(finalization_errors);
    // A cleanup/logging problem must not erase the primary verification failure.
    work?;
    ensure!(
        finalization_errors.is_empty(),
        "{}",
        finalization_errors.join("; ")
    );
    budget(deadline)?;
    if report["process"]["graceful"] != true {
        return Err(stopped("failed", "subject did not shut down gracefully"));
    }
    if report["verification"]["passed"] != true || !subject_errors.is_empty() {
        return Err(stopped("failed", "final workload verification failed"));
    }
    if !matches!(args.case, CheckCase::TcpToBlackhole) {
        ensure!(
            report["verification"]["measurement"]["seconds"]
                .as_f64()
                .is_some_and(|seconds| seconds.is_finite() && seconds > 0.0),
            "verified workload has no complete measurement interval"
        );
    }
    Ok(())
}

fn finish_measurement(report: &mut Value, case: CheckCase, passed: bool) {
    let candidate = report["verification"]
        .as_object_mut()
        .and_then(|verification| verification.remove("measurement"));
    let mut measurement = candidate.unwrap_or_else(|| {
        json!({
            "status":"unavailable", "seconds":null, "calibrated":false,
            "method":"input-release-to-receiver-verification-v1",
        })
    });
    measurement["measured_events"] = report["fixture"]["measured"].clone();
    measurement["input_bytes"] = report["inputs"]["measured"]["bytes"].clone();
    measurement["calibrated"] = json!(false);
    if matches!(case, CheckCase::TcpToBlackhole) {
        measurement["status"] = json!("unavailable");
        measurement["seconds"] = Value::Null;
        measurement["reason"] =
            json!("blackhole verifies a sampled log counter, not receiver completion time");
    } else if passed
        && measurement["seconds"]
            .as_f64()
            .is_some_and(|seconds| seconds.is_finite() && seconds > 0.0)
    {
        measurement["status"] = json!("verified");
    } else {
        measurement["status"] = json!("invalid");
        measurement["seconds"] = Value::Null;
        measurement["invalidated_by"] = report["outcome"].clone();
    }
    report["measurement"] = measurement;
}

pub fn run(runtime: &Runtime, args: CheckArgs) -> Result<i32> {
    if args.case.is_standalone() {
        return standalone::run(runtime, args);
    }
    ensure!(
        args.case.is_workload() || (args.delivery.is_default() && args.vector_cpus.is_none()),
        "finite delivery controls apply only to workload cases"
    );
    ensure!(cfg!(unix), "workload checks currently require a Unix host");
    ensure!(
        args.vector_cpus.is_none() || cfg!(target_os = "linux"),
        "--subject-cpus/--vector-cpus currently requires Linux and taskset"
    );
    ensure!(
        !matches!(args.case, CheckCase::TcpToHttp | CheckCase::TcpToBlackhole)
            || args.delivery.receiver_reads_per_pass == 16,
        "--receiver-reads-per-pass applies only to TCP receivers"
    );
    let subject = args.selected_subject();
    if matches!(args.case, CheckCase::Sighup) {
        ensure!(
            !matches!(
                subject,
                Subject::Filebeat | Subject::SplunkHf | Subject::SplunkUf
            ),
            "{} cannot reload the output destination through SIGHUP without restarting",
            subject.display_name()
        );
    }
    let binary = args.binary().context("supply a subject binary")?;
    let binary = runtime.path(binary)?;
    check_file(&binary)?;
    let source = runtime
        .root
        .join("cases")
        .join(args.case.name())
        .join(subject.config_name());
    let template = fs::read_to_string(&source).context("read workload config")?;
    let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let output = args
        .output
        .as_ref()
        .map(|path| runtime.path(path))
        .transpose()?
        .unwrap_or_else(|| {
            runtime
                .root
                .join(".cache/runs")
                .join(format!("check-{}-{nonce}", args.case.name()))
        });
    ensure!(
        !output.exists(),
        "output directory already exists: {}",
        output.display()
    );
    render(
        &template,
        &output,
        SocketAddr::from((Ipv4Addr::LOCALHOST, 1)),
        SocketAddr::from((Ipv4Addr::LOCALHOST, 2)),
        3,
        subject,
        args.case,
    )?;
    if runtime.dry_run {
        println!(
            "{}",
            json!({"action":"verify_workload","case":args.case.name(),"subject":subject.name(),"binary":binary,"output":output,"config_source":source,"delivery":args.delivery,"subject_cpus":args.vector_cpus,"vector_cpus":if subject == Subject::Vector { args.vector_cpus.as_deref() } else { None },"warmup":if args.case.is_workload() { WARMUP } else { 0 },"canary":if args.case.is_workload() { 1 } else { 0 },"performance_result":false})
        );
        return Ok(0);
    }
    let binary_sha256 = sha256(&binary)?;
    let config_sha256 = sha256(&source)?;
    let runner_sha256 = sha256(&std::env::current_exe()?)?;
    fs::create_dir_all(output.parent().context("output has no parent")?)?;
    fs::create_dir(&output)?;
    println!("{}", output.display());
    let started = Instant::now();
    let deadline = started + Duration::from_secs(args.timeout_secs);
    let mut report = json!({
        "schema_version":1,"case":args.case.name(),"outcome":"running","passed":null,
        "phase":"setup","purpose":if args.case.is_workload() { "workload_verification" } else { "application_correctness" },"performance_result":false,
        "timeout_secs":args.timeout_secs,"os":std::env::consts::OS,"architecture":std::env::consts::ARCH,
        "run_id":format!("{nonce:032x}"),
        "subject":{"name":subject.name(),"binary":binary,"sha256":binary_sha256},
        "runner":{"version":env!("CARGO_PKG_VERSION"),"sha256":runner_sha256},
        "config_source":source,"config_source_sha256":config_sha256,"inputs":{},
        "delivery":args.delivery,
        "environment":environment::capture(),
        "cpu_placement":{"requested_subject_cpus":args.vector_cpus,"observed_subject_cpus":null,"observed_harness_cpus":environment::affinity(std::process::id()),"exclusive_reservation":false},
        "scope":"same-host finite batch; optional CPU affinity is not exclusive reservation; no sustainable-capacity claim",
        "input_storage":"freshly written fixture files; filesystem cache not evicted",
        "producer_observation_interval_ms":POLL.as_millis(),
    });
    if subject == Subject::Vector {
        report["cpu_placement"]["requested_vector_cpus"] = json!(args.vector_cpus);
        report["cpu_placement"]["observed_vector_cpus"] = Value::Null;
    }
    save(&output, &report)?;
    let result = execute(
        runtime,
        &args,
        &binary,
        &output,
        &template,
        &mut report,
        deadline,
    );
    let (outcome, reason, code) = match result {
        Ok(()) => ("passed", None, 0),
        Err(error) => {
            let outcome = error
                .downcast_ref::<Stop>()
                .map_or("errored", |stop| stop.0);
            (
                outcome,
                Some(format!("{error:#}")),
                if outcome == "failed" { 1 } else { 2 },
            )
        }
    };
    report["outcome"] = json!(outcome);
    report["passed"] = json!(code == 0);
    report["reason"] = json!(reason);
    if args.case.is_workload() {
        finish_measurement(&mut report, args.case, code == 0);
    } else {
        report["measurement"] = json!({"status":"unavailable","seconds":null,"reason":"functional application contract; no performance measurement"});
    }
    report["elapsed_seconds"] = json!(started.elapsed().as_secs_f64());
    save(&output, &report)?;
    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_successful_runs_keep_receiver_completion_times() {
        for outcome in ["passed", "failed", "timed_out", "interrupted", "errored"] {
            let mut report = json!({
                "outcome":outcome, "performance_result":false,
                "inputs":{"measured":{"bytes":1234}},
                "verification":{"passed":true,"measurement":{
                    "method":"input-release-to-receiver-verification-v1",
                    "status":"candidate","seconds":0.25,"calibrated":false,
                }},
            });
            finish_measurement(&mut report, CheckCase::FileToTcp, outcome == "passed");
            assert!(report["verification"].get("measurement").is_none());
            assert_eq!(report["measurement"]["calibrated"], false);
            assert_eq!(report["performance_result"], false);
            if outcome == "passed" {
                assert_eq!(report["measurement"]["status"], "verified");
                assert_eq!(report["measurement"]["seconds"], 0.25);
            } else {
                assert_eq!(report["measurement"]["status"], "invalid");
                assert!(report["measurement"]["seconds"].is_null());
            }
        }
        let mut blackhole = json!({"outcome":"passed","inputs":{}});
        finish_measurement(&mut blackhole, CheckCase::TcpToBlackhole, true);
        assert_eq!(blackhole["measurement"]["status"], "unavailable");
        assert!(blackhole["measurement"]["seconds"].is_null());
    }

    #[test]
    fn reads_processed_counters_and_errors_from_both_log_streams() {
        let dir = tempfile::tempdir().unwrap();
        let counter = |count: Value| {
            format!(
                "{}\n",
                json!({
                    "level":"INFO", "target":"vector::sinks::blackhole::sink",
                    "message":"Collected events.", "events":count,
                })
            )
        };
        fs::write(dir.path().join("vector.stdout.log"), counter(json!(11_001))).unwrap();
        fs::write(
            dir.path().join("vector.stderr.log"),
            "{\"level\":\"ERROR\",\"message\":\"processing failed\"}\n",
        )
        .unwrap();
        let observed = logs(dir.path(), Subject::Vector).unwrap();
        assert_eq!(observed.events, Some(11_001));
        assert_eq!(observed.errors, ["processing failed"]);

        fs::write(
            dir.path().join("vector.stderr.log"),
            "{\"level\":\"ERROR\",\"message\":\"final failure\"}",
        )
        .unwrap();
        assert!(logs(dir.path(), Subject::Vector).unwrap().errors.is_empty());
        assert_eq!(
            logs_final(dir.path(), Subject::Vector).unwrap().errors,
            ["final failure"]
        );
        fs::write(dir.path().join("vector.stderr.log"), "{\"level\":").unwrap();
        assert!(logs_final(dir.path(), Subject::Vector).is_err());

        fs::write(
            dir.path().join("vector.stdout.log"),
            counter(json!("invalid")),
        )
        .unwrap();
        assert!(logs(dir.path(), Subject::Vector).is_err());
        fs::write(
            dir.path().join("vector.stdout.log"),
            counter(json!(2)) + &counter(json!(1)),
        )
        .unwrap();
        assert!(logs(dir.path(), Subject::Vector).is_err());
        fs::write(
            dir.path().join("fluent-bit.stdout.log"),
            "[2026/11/13 17:00:00] [ info] ready\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("fluent-bit.stderr.log"),
            "[2026/11/13 17:00:00] [error] failed to flush",
        )
        .unwrap();
        assert_eq!(
            logs(dir.path(), Subject::FluentBit).unwrap().errors,
            ["failed to flush"]
        );
    }
}
