//! The model's out-of-band facts as `tracing` events for the telemetry
//! relay: what a runner's requests will look like, and the requests dch
//! makes beside the run — a session title, a context-window probe.

use std::sync::Arc;
use std::time::Instant;

use loopctl::tool::ToolRegistry;

/// The outcome of an auxiliary request, as its event reports it.
///
/// Only lengths, figures and a route's name ride; the reply's words and
/// the error's stay on the logs that already carry them.
#[derive(Clone, Copy)]
pub(crate) enum AuxOutcome {
    /// A title came back.
    ///
    /// The event carries the title's length, never its words.
    Titled(usize),

    /// The call answered and named nothing.
    ///
    /// A blank reply is no title: the session stays unnamed, and the event
    /// says so as `none`.
    Untitled,

    /// The call failed.
    ///
    /// The error stays on the debug log the caller already writes; the event
    /// says `error` and carries no words.
    Failed,

    /// A route answered with the window.
    ///
    /// The second field names the route, so a reader sees where the number
    /// came from.
    Probed(u64, &'static str),

    /// No route answered before the deadline.
    ///
    /// The caller keeps the window it assumed; the event says `none`.
    Unprobed,
}

/// Say what the runner's requests will look like, once per build.
///
/// `model` and `base_url` are the built client's: where the configuration
/// named none, the profile's default applies, and the requests use that —
/// so the event names them, never the empty configured values, and the host
/// is the endpoint the requests will reach, a stock profile's included.
///
/// A host's sink for the system prompt a build composes.
///
/// The one road the prompt takes to the host's telemetry: an event and a
/// span are shown to every `tracing` layer, and a `DEBUG` log prints an
/// event's fields and, in its span context, a span's, so the prompt rides
/// neither. [`request_shape`] calls the sink on the emitting thread just
/// before the shape's event, with the prompt or with `None`.
pub type RequestPromptSink = Arc<dyn Fn(Option<&str>) + Send + Sync>;

/// A `tracing` event the telemetry relay lifts into `model.request_shape`:
/// the model, the provider family, the base URL's host — never its path or
/// a key — the tools advertised as a comma-joined list, the turn ceiling,
/// the resolved context window and the system prompt's length. The prompt
/// itself rides no event and no span, both shown to every `tracing` layer;
/// it goes to the host's `sink` just before the event, on the same thread
/// — the host's relay holds it for the record and gates it by its own
/// policy — and only while the process-wide prompt switch
/// ([`loopctl::tracing_spans::prompt_capture`], which the host sets from
/// what its destinations serve) is on; `None` to the sink otherwise, so
/// nothing an earlier build held can stand in for this one's.
/// The list and the host are built only when something listens for the
/// target: with telemetry installed the relay answers `sometimes` for every
/// callsite, so the fields are built and the relay's own admission decides
/// whether the record is written; a run with nothing listening pays the
/// check and nothing else.
pub(crate) fn request_shape(
    model: &str,
    base_url: &str,
    config: &dch_config::DchConfig,
    registry: &ToolRegistry,
    context_window: u64,
    system_prompt: Option<&str>,
    sink: Option<&RequestPromptSink>,
) {
    if !tracing::enabled!(target: "dch::model", tracing::Level::DEBUG) {
        return;
    }
    let host = base_url_host(base_url);
    let prompt = system_prompt.filter(|_| loopctl::tracing_spans::prompt_capture());
    if let Some(sink) = sink {
        sink(prompt);
    }
    let tools = registry.tool_names().join(",");
    let provider = serde_json::to_value(config.api.api_type)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string));
    tracing::debug!(
        target: "dch::model",
        kind = "model.request_shape",
        model,
        provider = provider.as_deref().unwrap_or(""),
        base_url_host = host.as_deref().unwrap_or(""),
        tools = %tools,
        max_turns = config.runner.max_turns,
        context_window,
        system_prompt_chars = system_prompt.map_or(0, |prompt| prompt.chars().count()),
    );
}

/// The host of a base URL: the scheme, any credentials, the path and the
/// query dropped, the port kept.
///
/// Spelled from the string rather than parsed: the endpoints dch configures
/// are URLs with an authority, and a reader of the record wants the host
/// as the operator would recognise it.
#[must_use]
pub fn base_url_host(url: &str) -> Option<String> {
    let after_scheme = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = after_scheme
        .split(['/', '\\', '?', '#'])
        .next()
        .unwrap_or_default();
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    (!host.is_empty()).then(|| host.to_string())
}

/// Report an auxiliary request once it has answered or failed.
///
/// A `tracing` event the relay lifts into `model.aux`: the purpose, the
/// model asked, how long it took, and the outcome — a title's length, or
/// the window a route named and the route that named it. Never a word of
/// the prompt or the reply.
pub(crate) fn aux_request(purpose: &str, model: &str, started: Instant, outcome: AuxOutcome) {
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    match outcome {
        AuxOutcome::Titled(chars) => tracing::debug!(
            target: "dch::model",
            kind = "model.aux",
            purpose,
            model,
            duration_ms,
            outcome = "ok",
            chars,
        ),
        AuxOutcome::Untitled | AuxOutcome::Unprobed => tracing::debug!(
            target: "dch::model",
            kind = "model.aux",
            purpose,
            model,
            duration_ms,
            outcome = "none",
        ),
        AuxOutcome::Failed => tracing::debug!(
            target: "dch::model",
            kind = "model.aux",
            purpose,
            model,
            duration_ms,
            outcome = "error",
        ),
        AuxOutcome::Probed(window, source) => tracing::debug!(
            target: "dch::model",
            kind = "model.aux",
            purpose,
            model,
            duration_ms,
            outcome = "ok",
            window,
            source,
        ),
    }
}

#[cfg(test)]
mod tests {
    use crate::event_capture::{Captured, capture};

    use super::*;

    /// Held by every test that emits the request shape: the prompt switch
    /// is process-wide, so a test that turns it off would silence another's
    /// prompt mid-build.
    static SWITCH: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// What a test's request-prompt sink was handed, in order.
    ///
    /// One entry per build the sink was called for: the prompt the build
    /// composed, or `None` where the prompt switch was off.
    type Handed = Arc<std::sync::Mutex<Vec<Option<String>>>>;

    /// A sink for the request prompt that keeps what it is handed, and the
    /// record it keeps it in.
    ///
    /// The builder owns the sink while the test reads the record back, so
    /// the two come apart here: the harness every emitter pin drives.
    fn prompt_sink() -> (RequestPromptSink, Handed) {
        let held = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = {
            let held = Arc::clone(&held);
            move |prompt: Option<&str>| {
                held.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(prompt.map(str::to_owned));
            }
        };
        (Arc::new(sink), held)
    }

    /// Whether anything the bare subscriber kept — an event's field or a
    /// span's — holds `text`.
    ///
    /// The search the pins make over a subscriber that hides nothing: the
    /// shape's event and every span opened while it was recorded, scanned
    /// for a line of the prompt the sink was handed.
    fn anything_holds(recorder: &crate::event_capture::Recorder, text: &str) -> bool {
        recorder
            .events()
            .iter()
            .chain(recorder.spans().iter())
            .flat_map(Captured::values)
            .any(|value| value.contains(text))
    }

    /// A configuration whose endpoint names no real server and whose family
    /// is named, with the window stated so the builder asks nothing.
    fn config_with(endpoint: &str) -> dch_config::DchConfig {
        dch_config::DchConfig::from_toml_str(&format!(
            "[api]\nmodel = \"test-model\"\napi_type = \"openai\"\napi_key = \"dummy\"\nbase_url = \"{endpoint}\"\ncontext_window = 90_000\n[skills]\nuser = false\n"
        ))
        .expect("the configuration parses")
    }

    #[test]
    fn the_event_test_config_keeps_the_user_skill_roots_off() {
        assert!(
            !config_with("http://example.invalid").skills.user,
            "config_with must keep the user-level skill roots off: a runner built over this config discovers skills and must never read the developer's user-level roots"
        );
    }

    #[test]
    fn the_host_of_a_base_url_drops_its_scheme_credentials_and_path() {
        assert_eq!(
            base_url_host("https://user:swordfish@api.example.test/v1?x=1").as_deref(),
            Some("api.example.test"),
            "the host alone: no scheme, no credentials, no path, no query"
        );
        assert_eq!(
            base_url_host("http://127.0.0.1:8080/v1").as_deref(),
            Some("127.0.0.1:8080"),
            "the port stays"
        );
        assert_eq!(
            base_url_host("https://").as_deref(),
            None,
            "no host, no answer"
        );
        assert_eq!(
            base_url_host("https://example.com\\tenant-private/v1").as_deref(),
            Some("example.com"),
            "a backslash is a path boundary to a URL parser, and to the host here: nothing past it"
        );
    }

    #[tokio::test]
    async fn the_request_shape_names_the_model_the_requests_use() {
        // A DeepSeek profile with no model named: the profile's default
        // applies, and the requests use it. The event names that model —
        // the built client's — rather than the empty configured name.
        let _held = SWITCH.lock().await;
        let env = loopctl::testing::EnvGuard::acquire(&["DEEPSEEK_API_KEY", "DEEPSEEK_MODEL"]);
        env.set("DEEPSEEK_API_KEY", "env-key");
        env.remove("DEEPSEEK_MODEL");
        let (recorder, _guard) = capture();
        let dir = tempfile::tempdir().expect("tempdir");
        let config = dch_config::DchConfig::from_toml_str(
            "[api]\nmodel = \"\"\napi_type = \"deepseek\"\napi_key = \"dummy\"\nbase_url = \"http://127.0.0.1:1/v1\"\n",
        )
        .expect("the configuration parses");
        let _runner = crate::Runner::builder(&config, dir.path())
            .build()
            .await
            .expect("the runner constructs");
        let events = recorder.of_kind("model.request_shape");
        assert_eq!(events.len(), 1, "one request shape per build: {events:?}");
        assert_eq!(
            events[0].field("model"),
            Some("deepseek-chat"),
            "the profile's default, which the requests use: {:?}",
            events[0]
        );
    }

    #[tokio::test]
    async fn the_request_shape_names_the_model_the_host_and_the_tools() {
        // One event per runner build: the model and the provider family, the
        // endpoint's host without its path, every advertised tool, the turn
        // ceiling, the window the builder resolved, and the system prompt's
        // length — the prompt itself to the host's sink, for the relay to
        // gate, and on no event and no span a bare subscriber can read.
        let _held = SWITCH.lock().await;
        let (recorder, _guard) = capture();
        let (sink, handed) = prompt_sink();
        let dir = tempfile::tempdir().expect("tempdir");
        let config = config_with("http://127.0.0.1:1/v1");
        let _runner = crate::Runner::builder(&config, dir.path())
            .with_request_prompt_sink(move |prompt| sink(prompt))
            .build()
            .await
            .expect("the runner constructs");
        let events = recorder.of_kind("model.request_shape");
        assert_eq!(events.len(), 1, "one request shape per build: {events:?}");
        let shape = &events[0];
        assert_eq!(shape.target(), "dch::model", "the model's target");
        assert_eq!(shape.field("model"), Some("test-model"), "{shape:?}");
        assert_eq!(shape.field("provider"), Some("openai"), "{shape:?}");
        assert_eq!(
            shape.field("base_url_host"),
            Some("127.0.0.1:1"),
            "the host, never the path: {shape:?}"
        );
        let tools = shape.field("tools").expect("the tools are listed");
        for tool in ["Bash", "ReadFiles", "Write"] {
            assert!(
                tools.split(',').any(|name| name == tool),
                "{tool} advertised: {shape:?}"
            );
        }
        assert_eq!(shape.field("max_turns"), Some("200"), "{shape:?}");
        assert_eq!(shape.field("context_window"), Some("90000"), "{shape:?}");
        assert!(
            shape.field("system_prompt").is_none(),
            "the event carries no prompt: {shape:?}"
        );
        assert!(
            !recorder
                .spans()
                .iter()
                .any(|span| span.target() == "dch::model"),
            "and no span on the model's target came of it: {:?}",
            recorder.spans()
        );
        let handed = handed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert_eq!(
            handed.len(),
            1,
            "the sink is called once per build: {handed:?}"
        );
        let prompt = handed[0]
            .as_deref()
            .filter(|prompt| !prompt.is_empty())
            .expect("the prompt goes to the host's sink");
        let chars: usize = shape
            .field("system_prompt_chars")
            .expect("its length")
            .parse()
            .expect("a number");
        assert_eq!(
            chars,
            prompt.chars().count(),
            "the length the event names is the sink's prompt: {shape:?}"
        );
        let line = prompt
            .lines()
            .find(|line| !line.is_empty())
            .expect("the prompt has a line");
        assert!(
            !anything_holds(&recorder, line),
            "and a bare subscriber holds none of it: {:?} {:?}",
            recorder.events(),
            recorder.spans()
        );
    }

    #[tokio::test]
    async fn the_request_shape_names_the_stock_profiles_host_as_the_client_resolved_it() {
        // A profiled provider with no configured endpoint takes it from its
        // stock profile inside loopctl. The event's host is the built
        // client's own endpoint — read back from a client built the same
        // way — rather than the empty configured value, which no host
        // reading of the configuration could name.
        let _held = SWITCH.lock().await;
        let (recorder, _guard) = capture();
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config = config_with("");
        config.api.api_type = dch_config::ApiType::Moonshot;
        let _runner = crate::Runner::builder(&config, dir.path())
            .build()
            .await
            .expect("the runner constructs on the stock profile");
        let client = crate::create_client_with(&config.api, None).expect("a client on the profile");
        let events = recorder.of_kind("model.request_shape");
        assert_eq!(events.len(), 1, "one request shape per build: {events:?}");
        assert_eq!(events[0].field("provider"), Some("moonshot"), "{events:?}");
        let resolved = base_url_host(&loopctl::api::ApiClient::base_url(&client))
            .expect("the profile names a host");
        assert!(
            !resolved.is_empty(),
            "the stock profile's host, not dch's empty setting: {resolved}"
        );
        assert_eq!(
            events[0].field("base_url_host"),
            Some(resolved.as_str()),
            "the host the requests will reach: {events:?}"
        );
    }

    #[tokio::test]
    async fn the_request_shape_hands_the_prompt_to_the_sink_only_while_the_prompt_switch_is_on() {
        // Every `tracing` layer is shown an event and a span, a `DEBUG` log
        // among them, so the prompt rides neither: it goes to the host's
        // sink, and only while the process-wide switch — the host sets it
        // from what its destinations serve — is on, `None` to the sink
        // otherwise; its length is metadata and rides on the event either
        // way. The switch is process-wide: the lock every shape test holds
        // serializes this one, and the switch is put back as the test found
        // it.
        let _held = SWITCH.lock().await;
        let before = loopctl::tracing_spans::prompt_capture();
        let dir = tempfile::tempdir().expect("tempdir");
        let config = config_with("http://127.0.0.1:1/v1");
        for (on, carries) in [(false, false), (true, true)] {
            loopctl::tracing_spans::set_prompt_capture(on);
            let (recorder, _guard) = capture();
            let (sink, handed) = prompt_sink();
            let _runner = crate::Runner::builder(&config, dir.path())
                .with_request_prompt_sink(move |prompt| sink(prompt))
                .build()
                .await
                .expect("the runner constructs");
            let events = recorder.of_kind("model.request_shape");
            assert_eq!(events.len(), 1, "one request shape per build: {events:?}");
            assert!(
                events[0].field("system_prompt").is_none(),
                "the event carries no prompt with the switch {on}: {events:?}"
            );
            assert!(
                !recorder
                    .spans()
                    .iter()
                    .any(|span| span.target() == "dch::model"),
                "and no span on the model's target: {:?}",
                recorder.spans()
            );
            let handed = handed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            assert_eq!(handed.len(), 1, "the sink is called once: {handed:?}");
            assert_eq!(
                handed[0]
                    .as_deref()
                    .is_some_and(|prompt| !prompt.is_empty()),
                carries,
                "the prompt {} the sink with the switch {on}: {handed:?}",
                if carries { "reaches" } else { "stays off" }
            );
            let chars: usize = events[0]
                .field("system_prompt_chars")
                .expect("its length")
                .parse()
                .expect("a number");
            assert!(chars > 0, "the length is metadata, and rides either way");
        }
        loopctl::tracing_spans::set_prompt_capture(before);
    }
}
