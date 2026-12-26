//! OpenTelemetry metrics and events, the way Claude Code exports them.
//!
//! Off unless `DOCENT_ENABLE_TELEMETRY=1`; everything else is the standard
//! `OTEL_*` variables, read by the OTel SDK: exporters, protocol
//! (`http/protobuf` by default, or `http/json`), endpoint, headers, timeout,
//! export intervals and metric temporality (delta by default, as Claude's).
//! Every signal carries `session.id`; the resource names the service
//! `docent`, with its version and process id.
//!
//! Export is best effort: an unreachable collector costs a failed request
//! on the exporter's own thread, never the UI's, and shutdown waits only a
//! moment for the last batch.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use opentelemetry::KeyValue;
use opentelemetry::logs::{AnyValue, LogRecord as _, Logger as _, LoggerProvider as _};
use opentelemetry::metrics::{Counter, MeterProvider as _};
use opentelemetry_otlp::{Protocol, WithExportConfig};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::logs::{BatchConfigBuilder, BatchLogProcessor, SdkLogger, SdkLoggerProvider};
use opentelemetry_sdk::metrics::{PeriodicReader, SdkMeterProvider, Temporality};

/// The switch: telemetry is opt-in, like Claude Code's
/// `CLAUDE_CODE_ENABLE_TELEMETRY`.
pub const ENABLE: &str = "DOCENT_ENABLE_TELEMETRY";
/// The instrumentation scope every signal is reported under.
const SCOPE: &str = "docent";
/// How long shutdown waits for the last export.
const SHUTDOWN_WAIT: Duration = Duration::from_secs(2);

/// What the environment asks for.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub metrics: Option<Signal>,
    pub logs: Option<Signal>,
    /// `OTEL_LOG_USER_PROMPTS=1`: events carry the prompt text itself.
    pub log_prompts: bool,
    /// `OTEL_LOG_TOOL_DETAILS=1`: `tool_result` events carry the call's
    /// arguments, such as a search's pattern and paths, and its errors whole.
    pub log_tool_details: bool,
    /// `OTEL_LOGS_EXPORT_INTERVAL`, in place of the SDK's batch delay.
    pub logs_interval: Option<Duration>,
    /// Metrics carry `session.id` unless `OTEL_METRICS_INCLUDE_SESSION_ID`
    /// is false: each session is then a series of its own, which a
    /// cumulative backend keeps. Events always carry it.
    pub metrics_session_id: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            metrics: None,
            logs: None,
            log_prompts: false,
            log_tool_details: false,
            logs_interval: None,
            metrics_session_id: true,
        }
    }
}

/// One signal's exporter settings beyond what the SDK reads itself.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Signal {
    /// Set when no `OTEL_*_PROTOCOL` names one: the spec's default,
    /// `http/protobuf`, rather than the SDK's pick by feature.
    pub protocol: Option<Protocol>,
}

impl Config {
    /// The config `var` describes, or none when telemetry is off, with a
    /// note for each setting that can't be honoured.
    pub fn from_env(var: impl Fn(&str) -> Option<String>) -> (Option<Config>, Vec<String>) {
        let mut notes = Vec::new();
        let on = |name: &str| var(name).is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "True"));
        if !on(ENABLE) {
            return (None, notes);
        }
        let mut signal = |exporter: &str, protocol: &str| -> Option<Signal> {
            // The spec's default exporter is `otlp`.
            let exporters = var(exporter).unwrap_or_else(|| "otlp".to_string());
            let exporters: Vec<&str> = exporters.split(',').map(str::trim).filter(|e| !e.is_empty()).collect();
            if !exporters.contains(&"otlp") {
                if let Some(other) = exporters.iter().find(|e| **e != "none") {
                    notes.push(format!("{exporter}={other} isn't supported; only otlp is"));
                }
                return None;
            }
            match var(protocol).or_else(|| var("OTEL_EXPORTER_OTLP_PROTOCOL")).map(|p| p.trim().to_ascii_lowercase()) {
                None => Some(Signal { protocol: Some(Protocol::HttpBinary) }),
                Some(p) if p == "http/protobuf" || p == "http/json" => Some(Signal::default()),
                Some(p) => {
                    notes.push(format!("OTLP protocol {p} isn't supported; use http/protobuf or http/json"));
                    None
                }
            }
        };
        let metrics = signal("OTEL_METRICS_EXPORTER", "OTEL_EXPORTER_OTLP_METRICS_PROTOCOL");
        let logs = signal("OTEL_LOGS_EXPORTER", "OTEL_EXPORTER_OTLP_LOGS_PROTOCOL");
        let logs_interval =
            var("OTEL_LOGS_EXPORT_INTERVAL").and_then(|ms| ms.trim().parse().ok()).map(Duration::from_millis);
        let off = |name: &str| var(name).is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false"));
        let config = Config {
            metrics,
            logs,
            log_prompts: on("OTEL_LOG_USER_PROMPTS"),
            log_tool_details: on("OTEL_LOG_TOOL_DETAILS"),
            logs_interval,
            metrics_session_id: !off("OTEL_METRICS_INCLUDE_SESSION_ID"),
        };
        (Some(config), notes)
    }
}

/// The exporters and the instruments recorded through them.
pub struct Telemetry {
    meters: Option<SdkMeterProvider>,
    loggers: Option<SdkLoggerProvider>,
    logger: Option<SdkLogger>,
    log_prompts: bool,
    log_tool_details: bool,
    metrics_session_id: bool,
    session: Mutex<String>,
    /// Orders events, which can share a timestamp.
    sequence: AtomicU64,
    sessions: Counter<u64>,
    tokens: Counter<u64>,
    lines: Counter<u64>,
    commits: Counter<u64>,
    active: Counter<f64>,
}

static TELEMETRY: OnceLock<Telemetry> = OnceLock::new();

/// Start exporting as the environment asks, returning a note for each
/// setting that can't be honoured or exporter that couldn't be built.
/// Call once, before any thread or async runtime starts.
pub fn init() -> Vec<String> {
    let (config, mut notes) = Config::from_env(|name| std::env::var(name).ok());
    if let Some(config) = config {
        match Telemetry::new(&config) {
            Ok(telemetry) => {
                let _ = TELEMETRY.set(telemetry);
            }
            Err(e) => notes.push(format!("telemetry is off: {e}")),
        }
    }
    notes
}

/// Export what's left and stop, waiting at most a moment.
pub fn shutdown() {
    if let Some(telemetry) = TELEMETRY.get() {
        telemetry.shutdown(SHUTDOWN_WAIT);
    }
}

/// A model call answered: its tokens by type, and an `api_request` event.
/// `model` names the model when the agent reported no usage.
pub fn api_request(model: &str, usage: Option<&crate::chat::Usage>, duration: Duration) {
    if let Some(telemetry) = TELEMETRY.get() {
        telemetry.api_request(model, usage, duration);
    }
}

/// A model call failed: an `api_error` event, carrying the tokens it
/// reported using before it did, which also count in `docent.token.usage`:
/// spent all the same, and wasted.
pub fn api_error(
    model: &str,
    usage: Option<&crate::chat::Usage>,
    error: &str,
    status: Option<u16>,
    attempt: u32,
    duration: Duration,
) {
    if let Some(telemetry) = TELEMETRY.get() {
        telemetry.api_error(model, usage, error, status, attempt, duration);
    }
}

/// The user sent `prompt`: a `user_prompt` event with its length, and its
/// text only with `OTEL_LOG_USER_PROMPTS=1`.
pub fn user_prompt(prompt: &str) {
    if let Some(telemetry) = TELEMETRY.get() {
        telemetry.user_prompt(prompt);
    }
}

/// Whether `tool` may run, and who said so: `config` (auto-approve),
/// `user_temporary`, `user_permanent` or `user_reject`.
pub fn tool_decision(tool: &str, accepted: bool, source: &'static str) {
    if let Some(telemetry) = TELEMETRY.get() {
        telemetry.tool_decision(tool, accepted, source);
    }
}

/// `tool` finished: a `tool_result` event, with why it failed.
pub fn tool_result(tool: &str, error: Option<&str>, duration: Duration) {
    if let Some(telemetry) = TELEMETRY.get() {
        telemetry.tool_result(tool, error, duration);
    }
}

/// What a tool call did, beyond whether it worked: how much it found or
/// read, and how it was asked. Counts and flags only, never what the
/// project holds.
#[derive(Debug, Clone, PartialEq)]
pub enum Detail {
    Count(usize),
    Flag(bool),
}

/// `tool` finished, as `tool_result` does, with `details` of what it did.
/// The call's `arguments`, and `error` whole rather than its `kind`, go
/// only with `OTEL_LOG_TOOL_DETAILS=1`: they can hold the project's names
/// and paths.
pub fn tool_result_with(
    tool: &str,
    error: Option<(&'static str, &str)>,
    duration: Duration,
    details: Vec<(&'static str, Detail)>,
    arguments: &str,
) {
    if let Some(telemetry) = TELEMETRY.get() {
        telemetry.tool_result_with(tool, error, duration, details, arguments);
    }
}

/// A reply changed files by `added` and `removed` lines.
pub fn lines_changed(added: usize, removed: usize) {
    if let Some(telemetry) = TELEMETRY.get() {
        telemetry.lines_changed(added, removed);
    }
}

/// A command made `count` git commits.
pub fn commits(count: usize) {
    if let Some(telemetry) = TELEMETRY.get() {
        telemetry.commits(count);
    }
}

/// The agent spent `duration` answering a turn.
pub fn active(duration: Duration) {
    if let Some(telemetry) = TELEMETRY.get() {
        telemetry.active(duration);
    }
}

/// Prompt tokens no cache supplied or took. smartloop's `prompt_tokens`
/// includes cached ones, the OpenAI way. Claude Code's `input` doesn't, so
/// its four token types are disjoint and sum to what a turn processed.
/// Docent reports the same way, or a summing collector counts cache twice.
fn uncached_input(usage: &crate::chat::Usage) -> u64 {
    usage.input.saturating_sub(usage.cache_read).saturating_sub(usage.cache_creation)
}

/// A new conversation started under `id`: later signals carry it.
pub fn session_started(id: &str) {
    if let Some(telemetry) = TELEMETRY.get() {
        telemetry.session_started(id);
    }
}

/// What docent is doing now: an `agent_state` event with `state` (`working`,
/// `blocked`, `idle` or `error`), what it's about in `reason` (`approval`,
/// `tool:bash`, `streaming`, …), and the tool when there is one. Monitors
/// such as hivemon take it as docent's own word on its state, so it's sent
/// on every change and repeated while the state holds.
pub fn agent_state(state: &'static str, reason: &str, tool: Option<&str>) {
    if let Some(telemetry) = TELEMETRY.get() {
        telemetry.agent_state(state, reason, tool);
    }
}

/// Docent is exiting: a `session_end` event, sent before `shutdown`, with
/// why (`quit` or `panic`). A session that another replaces in the same
/// process ends too, as `switch`.
pub fn session_end(reason: &'static str) {
    if let Some(telemetry) = TELEMETRY.get() {
        telemetry.session_end(reason);
    }
}

impl Telemetry {
    /// Exporters as `config` and the `OTEL_*` variables say.
    pub fn new(config: &Config) -> Result<Telemetry, String> {
        Telemetry::build(config, None)
    }

    /// [`Telemetry::new`], sending to the collector at `endpoint` rather
    /// than where `OTEL_EXPORTER_OTLP_ENDPOINT` says.
    fn build(config: &Config, endpoint: Option<&str>) -> Result<Telemetry, String> {
        let resource = Resource::builder()
            .with_service_name(SCOPE)
            .with_attributes([
                KeyValue::new("service.version", env!("CARGO_PKG_VERSION")),
                KeyValue::new("process.pid", i64::from(std::process::id())),
                KeyValue::new("os.type", std::env::consts::OS),
                KeyValue::new("host.arch", std::env::consts::ARCH),
            ])
            .build();
        let meters = match &config.metrics {
            None => None,
            Some(signal) => {
                let mut exporter = opentelemetry_otlp::MetricExporter::builder().with_http();
                if let Some(protocol) = signal.protocol {
                    exporter = exporter.with_protocol(protocol);
                }
                if let Some(endpoint) = endpoint {
                    exporter = exporter.with_endpoint(format!("{endpoint}/v1/metrics"));
                }
                // Delta, as Claude Code's are, unless the environment asks
                // for another.
                if std::env::var_os("OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE").is_none() {
                    exporter = exporter.with_temporality(Temporality::Delta);
                }
                let exporter = exporter.build().map_err(|e| e.to_string())?;
                let reader = PeriodicReader::builder(exporter).build();
                Some(SdkMeterProvider::builder().with_resource(resource.clone()).with_reader(reader).build())
            }
        };
        let loggers = match &config.logs {
            None => None,
            Some(signal) => {
                let mut exporter = opentelemetry_otlp::LogExporter::builder().with_http();
                if let Some(protocol) = signal.protocol {
                    exporter = exporter.with_protocol(protocol);
                }
                if let Some(endpoint) = endpoint {
                    exporter = exporter.with_endpoint(format!("{endpoint}/v1/logs"));
                }
                let exporter = exporter.build().map_err(|e| e.to_string())?;
                let mut batch = BatchConfigBuilder::default();
                if let Some(interval) = config.logs_interval {
                    batch = batch.with_scheduled_delay(interval);
                }
                let processor = BatchLogProcessor::builder(exporter).with_batch_config(batch.build()).build();
                Some(SdkLoggerProvider::builder().with_resource(resource).with_log_processor(processor).build())
            }
        };
        let logger = loggers.as_ref().map(|provider| provider.logger(SCOPE));
        let meter = match &meters {
            Some(provider) => provider.meter(SCOPE),
            None => opentelemetry::global::meter_provider().meter(SCOPE),
        };
        Ok(Telemetry {
            sessions: meter.u64_counter("docent.session.count").with_description("Sessions started").build(),
            tokens: meter
                .u64_counter("docent.token.usage")
                .with_description("Tokens used, by type")
                .with_unit("tokens")
                .build(),
            lines: meter
                .u64_counter("docent.lines_of_code.count")
                .with_description("Lines of code added and removed")
                .build(),
            commits: meter.u64_counter("docent.commit.count").with_description("Git commits made").build(),
            active: meter
                .f64_counter("docent.active_time.total")
                .with_description("Time spent answering")
                .with_unit("s")
                .build(),
            meters,
            loggers,
            logger,
            log_prompts: config.log_prompts,
            log_tool_details: config.log_tool_details,
            metrics_session_id: config.metrics_session_id,
            session: Mutex::new(String::new()),
            sequence: AtomicU64::new(0),
        })
    }

    /// A metric point's attributes: `session.id` unless turned off, then
    /// `extra`.
    fn attributes(&self, extra: impl IntoIterator<Item = KeyValue>) -> Vec<KeyValue> {
        let mut attributes = Vec::new();
        if self.metrics_session_id {
            attributes.push(KeyValue::new("session.id", self.session.lock().map(|s| s.clone()).unwrap_or_default()));
        }
        attributes.extend(extra);
        attributes
    }

    /// Emit the event `name`: `docent.<name>` in the body and the bare name
    /// in `event.name`, as Claude Code does, with `attributes`.
    fn event(&self, name: &'static str, attributes: Vec<(&'static str, AnyValue)>) {
        let Some(logger) = &self.logger else { return };
        let mut record = logger.create_log_record();
        let now = SystemTime::now();
        record.set_event_name(name);
        record.set_timestamp(now);
        record.set_observed_timestamp(now);
        record.set_body(AnyValue::from(format!("docent.{name}")));
        record.add_attribute("event.name", name);
        record.add_attribute("event.sequence", self.sequence.fetch_add(1, Ordering::Relaxed) as i64);
        record.add_attribute("session.id", self.session.lock().map(|s| s.clone()).unwrap_or_default());
        record.add_attributes(attributes);
        logger.emit(record);
    }

    /// Add `usage` to `docent.token.usage`, by type, under its model or,
    /// when it names none, `model`.
    fn count_tokens(&self, model: &str, usage: &crate::chat::Usage) {
        let model = if usage.model.is_empty() { model } else { usage.model.as_str() };
        for (kind, count) in [
            ("input", uncached_input(usage)),
            ("output", usage.output),
            ("cacheRead", usage.cache_read),
            ("cacheCreation", usage.cache_creation),
        ] {
            if count > 0 {
                let attributes = self.attributes([KeyValue::new("type", kind), KeyValue::new("model", model.to_string())]);
                self.tokens.add(count, &attributes);
            }
        }
    }

    pub fn api_request(&self, model: &str, usage: Option<&crate::chat::Usage>, duration: Duration) {
        let usage = usage.cloned().unwrap_or_default();
        self.count_tokens(model, &usage);
        let model = if usage.model.is_empty() { model.to_string() } else { usage.model.clone() };
        self.event(
            "api_request",
            vec![
                ("model", model.into()),
                ("duration_ms", (duration.as_millis() as i64).into()),
                ("input_tokens", (uncached_input(&usage) as i64).into()),
                ("output_tokens", (usage.output as i64).into()),
                ("cache_read_tokens", (usage.cache_read as i64).into()),
                ("cache_creation_tokens", (usage.cache_creation as i64).into()),
            ],
        );
    }

    pub fn api_error(
        &self,
        model: &str,
        usage: Option<&crate::chat::Usage>,
        error: &str,
        status: Option<u16>,
        attempt: u32,
        duration: Duration,
    ) {
        let model = usage.map(|u| u.model.as_str()).filter(|m| !m.is_empty()).unwrap_or(model);
        let mut attributes = vec![
            ("model", model.to_string().into()),
            ("error", error.to_string().into()),
            ("attempt", i64::from(attempt).into()),
            ("duration_ms", (duration.as_millis() as i64).into()),
        ];
        if let Some(status) = status {
            attributes.push(("status_code", i64::from(status).into()));
        }
        if let Some(usage) = usage {
            self.count_tokens(model, usage);
            attributes.extend([
                ("input_tokens", (uncached_input(usage) as i64).into()),
                ("output_tokens", (usage.output as i64).into()),
                ("cache_read_tokens", (usage.cache_read as i64).into()),
                ("cache_creation_tokens", (usage.cache_creation as i64).into()),
            ]);
        }
        self.event("api_error", attributes);
    }

    pub fn user_prompt(&self, prompt: &str) {
        let mut attributes = vec![("prompt_length", (prompt.chars().count() as i64).into())];
        if self.log_prompts {
            attributes.push(("prompt", prompt.to_string().into()));
        }
        self.event("user_prompt", attributes);
    }

    pub fn tool_decision(&self, tool: &str, accepted: bool, source: &'static str) {
        let decision = if accepted { "accept" } else { "reject" };
        self.event(
            "tool_decision",
            vec![("tool_name", tool.to_string().into()), ("decision", decision.into()), ("source", source.into())],
        );
    }

    pub fn tool_result(&self, tool: &str, error: Option<&str>, duration: Duration) {
        let mut attributes = vec![
            ("tool_name", tool.to_string().into()),
            ("success", AnyValue::from(error.is_none())),
            ("duration_ms", (duration.as_millis() as i64).into()),
        ];
        if let Some(error) = error {
            attributes.push(("error", error.to_string().into()));
        }
        self.event("tool_result", attributes);
    }

    pub fn tool_result_with(
        &self,
        tool: &str,
        error: Option<(&'static str, &str)>,
        duration: Duration,
        details: Vec<(&'static str, Detail)>,
        arguments: &str,
    ) {
        let mut attributes = vec![
            ("tool_name", tool.to_string().into()),
            ("success", AnyValue::from(error.is_none())),
            ("duration_ms", (duration.as_millis() as i64).into()),
        ];
        if let Some((kind, whole)) = error {
            let said = if self.log_tool_details { whole } else { kind };
            attributes.push(("error", said.to_string().into()));
        }
        for (name, detail) in details {
            attributes.push((
                name,
                match detail {
                    Detail::Count(n) => (n as i64).into(),
                    Detail::Flag(on) => on.into(),
                },
            ));
        }
        if self.log_tool_details {
            attributes.push(("tool_parameters", arguments.to_string().into()));
        }
        self.event("tool_result", attributes);
    }

    pub fn lines_changed(&self, added: usize, removed: usize) {
        for (kind, count) in [("added", added), ("removed", removed)] {
            if count > 0 {
                self.lines.add(count as u64, &self.attributes([KeyValue::new("type", kind)]));
            }
        }
    }

    pub fn commits(&self, count: usize) {
        if count > 0 {
            self.commits.add(count as u64, &self.attributes([]));
        }
    }

    pub fn active(&self, duration: Duration) {
        self.active.add(duration.as_secs_f64(), &self.attributes([KeyValue::new("type", "cli")]));
    }

    pub fn session_started(&self, id: &str) {
        // The session before it, in the same process, is over.
        let before = self.session.lock().map(|s| s.clone()).unwrap_or_default();
        if !before.is_empty() && before != id {
            self.session_end("switch");
        }
        if let Ok(mut session) = self.session.lock() {
            *session = id.to_string();
        }
        self.sessions.add(1, &self.attributes([]));
    }

    pub fn agent_state(&self, state: &'static str, reason: &str, tool: Option<&str>) {
        let mut attributes = vec![("state", state.into()), ("reason", reason.to_string().into())];
        if let Some(tool) = tool {
            attributes.push(("tool_name", tool.to_string().into()));
        }
        self.event("agent_state", attributes);
    }

    pub fn session_end(&self, reason: &'static str) {
        self.event("session_end", vec![("reason", reason.into())]);
    }

    /// Export what's left and stop, on a thread of its own: the exporter's
    /// HTTP client blocks, and the SDK's metric shutdown takes no deadline.
    pub fn shutdown(&self, wait: Duration) {
        let (meters, loggers) = (self.meters.clone(), self.loggers.clone());
        let (done, finished) = mpsc::channel();
        let spawned = std::thread::Builder::new().name("telemetry-shutdown".into()).spawn(move || {
            if let Some(meters) = meters {
                let _ = meters.shutdown();
            }
            if let Some(loggers) = loggers {
                let _ = loggers.shutdown();
            }
            let _ = done.send(());
        });
        if spawned.is_ok() {
            let _ = finished.recv_timeout(wait);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::Value;
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        move |name| map.get(name).cloned()
    }

    #[test]
    fn telemetry_is_off_unless_asked_for() {
        assert_eq!(Config::from_env(env(&[])), (None, vec![]));
        assert_eq!(Config::from_env(env(&[(ENABLE, "0"), ("OTEL_METRICS_EXPORTER", "otlp")])).0, None);
    }

    #[test]
    fn both_signals_default_to_otlp_over_http_protobuf() {
        let (config, notes) = Config::from_env(env(&[(ENABLE, "1")]));
        let config = config.unwrap();
        let protobuf = Some(Signal { protocol: Some(Protocol::HttpBinary) });
        assert_eq!((config.metrics, config.logs), (protobuf.clone(), protobuf));
        assert!(!config.log_prompts);
        assert!(config.metrics_session_id);
        assert!(notes.is_empty());
    }

    #[test]
    fn a_protocol_named_is_left_to_the_sdk() {
        let (config, _) = Config::from_env(env(&[(ENABLE, "1"), ("OTEL_EXPORTER_OTLP_PROTOCOL", "http/json")]));
        assert_eq!(config.unwrap().metrics, Some(Signal::default()));
    }

    #[test]
    fn a_signal_can_be_turned_off_or_given_an_unsupported_setting() {
        let (config, notes) = Config::from_env(env(&[
            (ENABLE, "1"),
            ("OTEL_LOGS_EXPORTER", "none"),
            ("OTEL_EXPORTER_OTLP_METRICS_PROTOCOL", "grpc"),
        ]));
        let config = config.unwrap();
        assert_eq!((config.metrics, config.logs), (None, None));
        assert_eq!(notes, vec!["OTLP protocol grpc isn't supported; use http/protobuf or http/json".to_string()]);

        let (_, notes) = Config::from_env(env(&[(ENABLE, "1"), ("OTEL_METRICS_EXPORTER", "console")]));
        assert_eq!(notes, vec!["OTEL_METRICS_EXPORTER=console isn't supported; only otlp is".to_string()]);
    }

    #[test]
    fn prompts_and_the_logs_interval_come_from_the_environment() {
        let (config, _) =
            Config::from_env(env(&[(ENABLE, "1"), ("OTEL_LOG_USER_PROMPTS", "1"), ("OTEL_LOGS_EXPORT_INTERVAL", "250")]));
        let config = config.unwrap();
        assert!(config.log_prompts);
        assert!(!config.log_tool_details);
        assert_eq!(config.logs_interval, Some(Duration::from_millis(250)));
        let (config, _) = Config::from_env(env(&[(ENABLE, "1"), ("OTEL_LOG_TOOL_DETAILS", "1")]));
        assert!(config.unwrap().log_tool_details);
    }

    #[test]
    fn a_tools_details_go_and_its_arguments_only_when_asked() {
        let collector = Collector::start();
        let quiet = collector.telemetry(collector.config());
        quiet.session_started("cli-8");
        let details = || vec![("matches", Detail::Count(3)), ("files_only", Detail::Flag(false))];
        let arguments = r#"{"pattern": "hunter2"}"#;
        quiet.tool_result_with("grep", None, Duration::from_millis(4), details(), arguments);
        quiet.tool_result_with("grep", Some(("invalid_regex", "`hunter2(` isn't a valid regex")), Duration::ZERO, details(), arguments);
        quiet.shutdown(Duration::from_secs(5));
        let telling = Collector::start();
        let loud = telling.telemetry(Config { log_tool_details: true, ..telling.config() });
        loud.session_started("cli-9");
        loud.tool_result_with("grep", Some(("invalid_regex", "`hunter2(` isn't a valid regex")), Duration::ZERO, details(), arguments);
        loud.shutdown(Duration::from_secs(5));

        let events = collector.events();
        assert_eq!(events.len(), 2, "{events:?}");
        let (_, found) = &events[0];
        assert_eq!((&found["tool_name"], &found["success"]), (&"grep".into(), &true.into()));
        assert_eq!((&found["matches"], &found["files_only"]), (&"3".into(), &false.into()));
        // The pattern stays out, in the arguments and in the error.
        assert!(!format!("{events:?}").contains("hunter2"), "{events:?}");
        assert_eq!(events[1].1["error"], "invalid_regex");
        let events = telling.events();
        assert_eq!(events[0].1["tool_parameters"], arguments);
        assert_eq!(events[0].1["error"], "`hunter2(` isn't a valid regex");
    }

    /// A collector on a loopback port: each POST's path and JSON body.
    pub(crate) struct Collector {
        pub endpoint: String,
        pub received: Arc<Mutex<Vec<(String, Value)>>>,
    }

    impl Collector {
        pub fn start() -> Collector {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let endpoint = format!("http://{}", listener.local_addr().unwrap());
            let received: Arc<Mutex<Vec<(String, Value)>>> = Arc::default();
            let store = received.clone();
            std::thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    let store = store.clone();
                    std::thread::spawn(move || {
                        let mut reader = BufReader::new(stream.try_clone().unwrap());
                        let mut stream = stream;
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                                return;
                            }
                            let path = line.split_whitespace().nth(1).unwrap_or_default().to_string();
                            let mut length = 0;
                            loop {
                                let mut header = String::new();
                                reader.read_line(&mut header).unwrap();
                                let header = header.trim();
                                if header.is_empty() {
                                    break;
                                }
                                if let Some((name, value)) = header.split_once(':')
                                    && name.eq_ignore_ascii_case("content-length")
                                {
                                    length = value.trim().parse().unwrap();
                                }
                            }
                            let mut body = vec![0; length];
                            reader.read_exact(&mut body).unwrap();
                            store.lock().unwrap().push((path, serde_json::from_slice(&body).unwrap_or(Value::Null)));
                            let reply = "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 2\r\n\r\n{}";
                            stream.write_all(reply.as_bytes()).unwrap();
                        }
                    });
                }
            });
            Collector { endpoint, received }
        }

        /// Both signals over `http/json`, which these tests read.
        pub fn config(&self) -> Config {
            let signal = Some(Signal { protocol: Some(Protocol::HttpJson) });
            Config { metrics: signal.clone(), logs: signal, ..Config::default() }
        }

        /// Telemetry as `config` says, sending here.
        pub fn telemetry(&self, config: Config) -> Telemetry {
            Telemetry::build(&config, Some(&self.endpoint)).unwrap()
        }

        /// Every metric data point received: name, value and attributes.
        pub fn points(&self) -> Vec<(String, f64, HashMap<String, Value>)> {
            let mut points = Vec::new();
            for (path, body) in self.received.lock().unwrap().iter() {
                if path != "/v1/metrics" {
                    continue;
                }
                for metric in pointers(body, "/resourceMetrics", "/scopeMetrics", "/metrics") {
                    let name = metric["name"].as_str().unwrap_or_default().to_string();
                    for point in metric.pointer("/sum/dataPoints").and_then(Value::as_array).into_iter().flatten() {
                        let value = point["asDouble"]
                            .as_f64()
                            .or_else(|| point["asInt"].as_str().and_then(|v| v.parse().ok()))
                            .or_else(|| point["asInt"].as_f64())
                            .unwrap_or_default();
                        points.push((name.clone(), value, attributes(&point["attributes"])));
                    }
                }
            }
            points
        }

        /// Every log record received: body, `event.name` and attributes.
        pub fn events(&self) -> Vec<(String, HashMap<String, Value>)> {
            let mut events = Vec::new();
            for (path, body) in self.received.lock().unwrap().iter() {
                if path != "/v1/logs" {
                    continue;
                }
                for record in pointers(body, "/resourceLogs", "/scopeLogs", "/logRecords") {
                    let text = record.pointer("/body/stringValue").and_then(Value::as_str).unwrap_or_default();
                    events.push((text.to_string(), attributes(&record["attributes"])));
                }
            }
            events
        }

        /// The resource attributes of the first export.
        pub fn resource(&self) -> HashMap<String, Value> {
            let received = self.received.lock().unwrap();
            let (_, body) = received.first().expect("an export");
            let resource = body.pointer("/resourceMetrics/0/resource").or_else(|| body.pointer("/resourceLogs/0/resource"));
            attributes(&resource.unwrap()["attributes"])
        }
    }

    /// The objects under each `paths` array in turn, flattened.
    pub(crate) fn pointers<'a>(body: &'a Value, outer: &str, middle: &str, inner: &str) -> Vec<&'a Value> {
        let list = |v: &'a Value, p: &str| v.pointer(p).and_then(Value::as_array).map(|a| a.iter().collect::<Vec<_>>()).unwrap_or_default();
        list(body, outer).into_iter().flat_map(|o| list(o, middle)).flat_map(|m| list(m, inner)).collect()
    }

    /// OTLP JSON attributes as a map of plain values.
    pub(crate) fn attributes(list: &Value) -> HashMap<String, Value> {
        list.as_array()
            .into_iter()
            .flatten()
            .filter_map(|kv| {
                let value = kv["value"].as_object()?.values().next()?.clone();
                Some((kv["key"].as_str()?.to_string(), value))
            })
            .collect()
    }

    #[test]
    fn a_session_is_counted_with_its_id_and_the_service() {
        let collector = Collector::start();
        let telemetry = collector.telemetry(collector.config());

        telemetry.session_started("cli-1");
        telemetry.shutdown(Duration::from_secs(5));

        let points = collector.points();
        assert_eq!(points.len(), 1, "{points:?}");
        let (name, value, attributes) = &points[0];
        assert_eq!((name.as_str(), *value), ("docent.session.count", 1.0));
        assert_eq!(attributes["session.id"], "cli-1");
        let resource = collector.resource();
        assert_eq!(resource["service.name"], "docent");
        assert_eq!(resource["service.version"], env!("CARGO_PKG_VERSION"));
        assert!(resource.contains_key("process.pid"));
    }

    #[test]
    fn the_agent_state_and_session_end_are_events() {
        let collector = Collector::start();
        let telemetry = collector.telemetry(collector.config());
        telemetry.session_started("cli-5");

        telemetry.agent_state("blocked", "approval", Some("bash"));
        telemetry.agent_state("idle", "turn_done", None);
        telemetry.session_end("quit");
        telemetry.shutdown(Duration::from_secs(5));

        let events = collector.events();
        assert_eq!(events.len(), 3, "{events:?}");
        let (body, attributes) = &events[0];
        assert_eq!(body, "docent.agent_state");
        assert_eq!(attributes["event.name"], "agent_state");
        assert_eq!(attributes["session.id"], "cli-5");
        assert_eq!((&attributes["state"], &attributes["reason"]), (&"blocked".into(), &"approval".into()));
        assert_eq!(attributes["tool_name"], "bash");
        assert_eq!(events[1].1["state"], "idle");
        assert!(!events[1].1.contains_key("tool_name"));
        assert_eq!(events[2].0, "docent.session_end");
        assert_eq!(events[2].1["reason"], "quit");
    }

    #[test]
    fn a_new_session_ends_the_one_before() {
        let collector = Collector::start();
        let telemetry = collector.telemetry(collector.config());
        telemetry.session_started("cli-6");
        telemetry.session_started("cli-6");
        telemetry.session_started("cli-7");
        telemetry.shutdown(Duration::from_secs(5));

        let events = collector.events();
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].0, "docent.session_end");
        assert_eq!((&events[0].1["session.id"], &events[0].1["reason"]), (&"cli-6".into(), &"switch".into()));
    }

    #[test]
    fn a_model_call_reports_its_tokens_by_type_and_an_event() {
        let collector = Collector::start();
        let telemetry = collector.telemetry(collector.config());
        telemetry.session_started("cli-3");
        let usage = crate::chat::Usage { model: "kimi-k2".into(), input: 900, output: 12, cache_read: 800, cache_creation: 0 };

        telemetry.api_request("ignored", Some(&usage), Duration::from_millis(1500));
        telemetry.shutdown(Duration::from_secs(5));

        let tokens: HashMap<String, f64> = collector
            .points()
            .into_iter()
            .filter(|(name, _, _)| name == "docent.token.usage")
            .map(|(_, value, attributes)| {
                assert_eq!(attributes["model"], "kimi-k2");
                assert_eq!(attributes["session.id"], "cli-3");
                (attributes["type"].as_str().unwrap().to_string(), value)
            })
            .collect();
        // input leaves out the 800 cached tokens it includes, so the types sum
        // to the 912 the turn processed
        assert_eq!(tokens, HashMap::from([("input".into(), 100.0), ("output".into(), 12.0), ("cacheRead".into(), 800.0)]));

        let events = collector.events();
        assert_eq!(events.len(), 1, "{events:?}");
        let (body, attributes) = &events[0];
        assert_eq!(body, "docent.api_request");
        assert_eq!(attributes["event.name"], "api_request");
        assert_eq!(attributes["session.id"], "cli-3");
        assert_eq!(attributes["model"], "kimi-k2");
        assert_eq!(attributes["duration_ms"], "1500");
        assert_eq!(attributes["cache_read_tokens"], "800");
        assert_eq!(attributes["input_tokens"], "100");
    }

    #[test]
    fn input_leaves_out_cached_prompt_tokens() {
        let usage = |input, cache_read, cache_creation| crate::chat::Usage { input, cache_read, cache_creation, ..Default::default() };
        assert_eq!(uncached_input(&usage(900, 800, 0)), 100);
        assert_eq!(uncached_input(&usage(900, 600, 200)), 100);
        assert_eq!(uncached_input(&usage(300, 0, 0)), 300);
        // a provider that already leaves cache out of its input never goes below zero
        assert_eq!(uncached_input(&usage(50, 800, 0)), 0);
    }

    #[test]
    fn a_failed_call_is_an_api_error_event() {
        let collector = Collector::start();
        let telemetry = collector.telemetry(collector.config());

        telemetry.api_error("kimi-k2", None, "Failed to run: 503", Some(503), 2, Duration::from_millis(40));
        telemetry.shutdown(Duration::from_secs(5));

        let events = collector.events();
        let (body, attributes) = &events[0];
        assert_eq!(body, "docent.api_error");
        assert_eq!(attributes["event.name"], "api_error");
        assert_eq!(attributes["status_code"], "503");
        assert_eq!(attributes["attempt"], "2");
        assert_eq!(attributes["error"], "Failed to run: 503");
        assert!(!attributes.contains_key("input_tokens"), "no usage, no token counts");
        assert!(collector.points().iter().all(|(name, _, _)| name != "docent.token.usage"));
    }

    #[test]
    fn a_prompt_is_reported_by_its_length_unless_its_text_is_asked_for() {
        let collector = Collector::start();
        let telemetry = collector.telemetry(collector.config());
        telemetry.user_prompt("list the files");
        let telling = collector.telemetry(Config { log_prompts: true, ..collector.config() });
        telling.user_prompt("list the files");
        telemetry.shutdown(Duration::from_secs(5));
        telling.shutdown(Duration::from_secs(5));

        let events = collector.events();
        assert_eq!(events.len(), 2, "{events:?}");
        let quiet = events.iter().find(|(_, a)| !a.contains_key("prompt")).expect("a prompt without its text");
        assert_eq!(quiet.0, "docent.user_prompt");
        assert_eq!(quiet.1["prompt_length"], "14");
        assert!(events.iter().any(|(_, a)| a.get("prompt").is_some_and(|p| p == "list the files")));
    }

    #[test]
    fn tool_decisions_and_results_are_events() {
        let collector = Collector::start();
        let telemetry = collector.telemetry(collector.config());
        telemetry.tool_decision("bash", false, "user_reject");
        telemetry.tool_result("bash", Some("exited with 2"), Duration::from_millis(30));
        telemetry.shutdown(Duration::from_secs(5));

        let events = collector.events();
        let decision = &events.iter().find(|(b, _)| b == "docent.tool_decision").unwrap().1;
        assert_eq!((&decision["decision"], &decision["source"]), (&Value::from("reject"), &Value::from("user_reject")));
        let result = &events.iter().find(|(b, _)| b == "docent.tool_result").unwrap().1;
        assert_eq!(result["tool_name"], "bash");
        assert_eq!(result["success"], false);
        assert_eq!(result["error"], "exited with 2");
    }

    #[test]
    fn lines_commits_and_active_time_are_counted() {
        let collector = Collector::start();
        let telemetry = collector.telemetry(collector.config());
        telemetry.session_started("cli-4");
        telemetry.lines_changed(12, 0);
        telemetry.commits(1);
        telemetry.active(Duration::from_millis(2500));
        telemetry.shutdown(Duration::from_secs(5));

        let points = collector.points();
        let point = |name: &str| points.iter().find(|(n, _, _)| n == name).unwrap_or_else(|| panic!("{name}: {points:?}"));
        let lines = point("docent.lines_of_code.count");
        assert_eq!((lines.1, &lines.2["type"]), (12.0, &Value::from("added")));
        assert!(!points.iter().any(|(n, _, a)| n == "docent.lines_of_code.count" && a["type"] == "removed"));
        assert_eq!(point("docent.commit.count").1, 1.0);
        let active = point("docent.active_time.total");
        assert_eq!((active.1, &active.2["type"]), (2.5, &Value::from("cli")));
        assert!(points.iter().all(|(_, _, a)| a["session.id"] == "cli-4"));
    }

    #[test]
    fn metrics_can_leave_the_session_out_while_events_keep_it() {
        let (config, _) = Config::from_env(env(&[(ENABLE, "1"), ("OTEL_METRICS_INCLUDE_SESSION_ID", "false")]));
        assert!(!config.unwrap().metrics_session_id);

        let collector = Collector::start();
        let telemetry = collector.telemetry(Config { metrics_session_id: false, ..collector.config() });
        telemetry.session_started("cli-5");
        telemetry.user_prompt("hi");
        telemetry.shutdown(Duration::from_secs(5));

        let points = collector.points();
        assert!(!points.is_empty());
        assert!(points.iter().all(|(_, _, a)| !a.contains_key("session.id")), "{points:?}");
        assert_eq!(collector.events()[0].1["session.id"], "cli-5");
    }

    #[test]
    fn tokens_a_failed_call_used_are_still_counted() {
        let collector = Collector::start();
        let telemetry = collector.telemetry(collector.config());
        let usage = crate::chat::Usage { model: "kimi-k2".into(), input: 300, output: 40, ..Default::default() };
        telemetry.api_error("", Some(&usage), "The model stopped answering.", None, 1, Duration::from_millis(900));
        telemetry.shutdown(Duration::from_secs(5));

        let tokens: f64 = collector.points().iter().filter(|(n, _, _)| n == "docent.token.usage").map(|(_, v, _)| v).sum();
        assert_eq!(tokens, 340.0);
        // And on the event, so what failures wasted sums from api_error alone.
        let (body, attributes) = &collector.events()[0];
        assert_eq!(body, "docent.api_error");
        assert_eq!((&attributes["input_tokens"], &attributes["output_tokens"]), (&Value::from("300"), &Value::from("40")));
        assert_eq!(attributes["model"], "kimi-k2");
    }

    #[test]
    fn an_unreachable_collector_never_holds_up_shutdown() {
        // A port nothing listens on.
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let signal = Some(Signal { protocol: Some(Protocol::HttpJson) });
        let config = Config { metrics: signal.clone(), logs: signal, ..Config::default() };
        let telemetry = Telemetry::build(&config, Some(&format!("http://127.0.0.1:{port}"))).unwrap();
        telemetry.session_started("cli-2");

        let started = std::time::Instant::now();
        telemetry.shutdown(Duration::from_millis(500));
        assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
    }
}
