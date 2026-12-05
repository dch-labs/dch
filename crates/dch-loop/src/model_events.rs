//! The model's out-of-band facts as `tracing` events for the telemetry
//! relay: what a runner's requests will look like, and the requests dch
//! makes beside the run — a session title, a context-window probe.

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
/// `model` is the built client's: where the configuration named none, the
/// profile's default applies, and the requests use that — so the event
/// names it, never the empty configured name.
///
/// A `tracing` event the telemetry relay lifts into `model.request_shape`:
/// the model, the provider family, the base URL's host — never its path or
/// a key — the tools advertised as a comma-joined list, the turn ceiling,
/// the resolved context window and the system prompt's length. The prompt
/// itself rides beside for a relay whose policy captures `prompts`, and is
/// dropped by one whose does not. The list and the host are built only when
/// something listens for the target: with telemetry installed the relay
/// answers `sometimes` for every callsite, so the fields are built and the
/// relay's own admission decides whether the record is written; a run with
/// nothing listening pays the check and nothing else.
pub(crate) fn request_shape(
    model: &str,
    config: &dch_config::DchConfig,
    registry: &ToolRegistry,
    context_window: u64,
    system_prompt: Option<&str>,
) {
    if !tracing::enabled!(target: "dch::model", tracing::Level::DEBUG) {
        return;
    }
    let host = crate::provider::effective_base_url(&config.api)
        .ok()
        .and_then(|url| base_url_host(&url));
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
        system_prompt = system_prompt.unwrap_or(""),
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
        .split(['/', '?', '#'])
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
    use crate::event_capture::capture;

    use super::*;

    /// A configuration whose endpoint names no real server and whose family
    /// is named, with the window stated so the builder asks nothing.
    fn config_with(endpoint: &str) -> dch_config::DchConfig {
        dch_config::DchConfig::from_toml_str(&format!(
            "[api]\nmodel = \"test-model\"\napi_type = \"openai\"\napi_key = \"dummy\"\nbase_url = \"{endpoint}\"\ncontext_window = 90_000\n"
        ))
        .expect("the configuration parses")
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
    }

    #[tokio::test]
    async fn the_request_shape_names_the_model_the_requests_use() {
        // A DeepSeek profile with no model named: the profile's default
        // applies, and the requests use it. The event names that model —
        // the built client's — rather than the empty configured name.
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
        // length — the prompt itself beside, for the relay to gate.
        let (recorder, _guard) = capture();
        let dir = tempfile::tempdir().expect("tempdir");
        let config = config_with("http://127.0.0.1:1/v1");
        let _runner = crate::Runner::builder(&config, dir.path())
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
        let prompt = shape
            .field("system_prompt")
            .expect("the prompt rides beside");
        assert!(
            !prompt.is_empty(),
            "the prompt is there for the relay to gate: {shape:?}"
        );
        let chars: usize = shape
            .field("system_prompt_chars")
            .expect("its length")
            .parse()
            .expect("a number");
        assert_eq!(
            chars,
            prompt.chars().count(),
            "the length matches the prompt: {shape:?}"
        );
    }

    #[tokio::test]
    async fn the_request_shape_leaves_the_host_empty_when_the_stock_profile_names_it() {
        // A profiled provider with no configured endpoint takes it from its
        // stock profile inside loopctl, which dch never sees — so the record
        // carries an empty host rather than a guess, and the runner still
        // builds on that profile.
        let (recorder, _guard) = capture();
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config = config_with("");
        config.api.api_type = dch_config::ApiType::Moonshot;
        let _runner = crate::Runner::builder(&config, dir.path())
            .build()
            .await
            .expect("the runner constructs on the stock profile");
        let events = recorder.of_kind("model.request_shape");
        assert_eq!(events.len(), 1, "one request shape per build: {events:?}");
        assert_eq!(events[0].field("provider"), Some("moonshot"), "{events:?}");
        assert_eq!(
            events[0].field("base_url_host"),
            Some(""),
            "the host is the profile's, not dch's to name: {events:?}"
        );
    }
}
