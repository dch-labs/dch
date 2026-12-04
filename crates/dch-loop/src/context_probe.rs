//! Best-effort discovery of a server's per-request context window.
//!
//! The questions are asked in order and the first answer wins. The
//! llama.cpp family's `/props` document states the server's whole
//! budget (`n_ctx`) while each request actually gets the share over
//! `total_slots` — a `--parallel N` server advertises the whole and
//! serves the slice — so that document comes first. Ollama answers
//! neither it nor the model listing with a window, so its own routes
//! are asked next: the model's `/api/show` document when the model
//! pins its context (`num_ctx` among its parameters), then the
//! running-models listing (`/api/ps`), whose entry carries the context
//! the loaded runner serves. The servers without either publish each
//! model's window on the OpenAI-compatible model listing instead:
//! vLLM and its kin spell it `max_model_len`, llama.cpp-style servers
//! repeat it under `meta.n_ctx`, and the session's model is matched by
//! its listing id. When none of them answers, the `/api/show`
//! document's training ceiling bounds the caller's own window from
//! above. The probe is deliberately quiet about failure — a refused
//! connection or an unexpected shape means "no answer", and the caller
//! falls back to the configured window, the table of documented
//! cloud-model windows, or the default. Only loopback endpoints are
//! asked at all — every route is the local server's own — and the
//! requests carry no credential: the session's key is for the
//! provider's API, not for this probe.

use std::time::Duration;
use std::time::Instant;

use dch_config::ApiConfig;
use dch_config::ApiType;
use dch_config::FALLBACK_CONTEXT_WINDOW;
use loopctl::api::ApiClient;

use crate::model_events::AuxOutcome;

/// How long discovery may wait for its answers.
///
/// Discovery rides the runner's construction; a server slow to
/// answer must not hold a session hostage, so the wait stays short
/// and a timeout reads as no answer. The bound is on the questions as
/// a whole — an endpoint that accepts and never answers (a dead
/// tunnel) costs one wait, not one per question.
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// Ask the server this session's client resolved for the window one
/// request may carry, and the table where the server has none.
///
/// The endpoint comes from `client` rather than from the configuration:
/// the profiled providers take theirs from a provider profile or an
/// environment variable the config never carries, so only the built
/// client knows where the session actually goes — and the probe has to
/// ask that same server, the one the conversation talks to. The model
/// name rides along the same way: the listing route keys its entries
/// by model id, and the wrong entry's window would mis-size the
/// session. When the server has no answer, the built-in table of
/// documented cloud-model windows is consulted next — the cloud
/// providers publish nothing on the wire, so their own pages are the
/// only source left. Returns `None` when neither has an answer,
/// leaving the caller on its configured window. Every answer rides
/// whole, whatever family served it and whichever witness gave it:
/// the window is the server's own tokenization and is honest as it
/// stands. The heuristic counter compared against it may run light
/// of the real count until a usage report trues it up, but that bias
/// belongs to the counter, not to the window — shaving the server's
/// answer to fit an estimate's error would tax every family alike,
/// so the number passes through untouched, and an operator who
/// wants an earlier trigger sets `compact_threshold` themselves.
pub(crate) async fn discover_window(config: &ApiConfig, client: &dyn ApiClient) -> Option<u64> {
    let model = client.model();
    probe_context_window(config, &client.base_url(), &model)
        .await
        .or_else(|| crate::known_windows::known_model_window(&model))
}

/// Ask `config`'s server for the window one request may carry.
///
/// The questions run as one bounded sequence under
/// [`PROBE_TIMEOUT`]: a server that accepts connections and never
/// answers — a dead tunnel — costs one wait, not one per question.
/// Returns `None` when no question has an answer or the wait runs out.
pub(crate) async fn probe_context_window(
    config: &ApiConfig,
    base_url: &str,
    model: &str,
) -> Option<u64> {
    let started = Instant::now();
    let answer = probe_within(config, base_url, model, PROBE_TIMEOUT).await;
    let outcome = answer.map_or(AuxOutcome::Unprobed, |(window, source)| {
        AuxOutcome::Probed(window, source)
    });
    crate::model_events::aux_request("probe", model, started, outcome);
    answer.map(|(window, _)| window)
}

/// [`probe_context_window`] under a deadline the caller states.
///
/// The production wait is [`PROBE_TIMEOUT`]; a test states a short one
/// where the production wait would be the test's whole runtime. The answer
/// names the route that gave it.
async fn probe_within(
    config: &ApiConfig,
    base_url: &str,
    model: &str,
    deadline: Duration,
) -> Option<(u64, &'static str)> {
    tokio::time::timeout(deadline, ask_in_order(config, base_url, model))
        .await
        .ok()
        .flatten()
}

/// The discovery questions in the module's order; the first answer wins.
///
/// Only the OpenAI-compatible families route here — every discovery
/// question is the local-server shape — and `base_url` is the
/// effective endpoint root, whose trailing `/v1` is stripped to reach
/// the server itself. The order: the capability document, the model's
/// pinned context, the running models' served context, the model
/// listing, and last the model's training ceiling, which bounds from
/// above the window `config` would otherwise assume —
/// [`FALLBACK_CONTEXT_WINDOW`] when it states none. A ceiling below
/// that window is the answer; one at or above it is no answer, since it
/// narrows nothing and a discovery would claim a number the caller
/// supplied itself. Returns the first answer with the route that gave it, or
/// `None` when no question has an answer.
async fn ask_in_order(
    config: &ApiConfig,
    base_url: &str,
    model: &str,
) -> Option<(u64, &'static str)> {
    if !matches!(
        config.api_type,
        ApiType::OpenAi | ApiType::Ollama | ApiType::SelfHosted
    ) {
        return None;
    }
    let trimmed = base_url.trim_end_matches('/');
    let root = trimmed.strip_suffix("/v1").unwrap_or(trimmed);
    if let Some(window) = props_window(root).await {
        return Some((window, "capability"));
    }
    let shown = ollama_model_document(root, model).await;
    if let Some(window) = shown.as_ref().and_then(ollama_pinned_window) {
        return Some((window, "pinned"));
    }
    if let Some(window) = ollama_loaded_window(root, model).await {
        return Some((window, "served"));
    }
    if let Some(window) = listing_window(trimmed, model).await {
        return Some((window, "listing"));
    }
    let ceiling = shown.as_ref().and_then(ollama_model_ceiling)?;
    let assumed = config.context_window.unwrap_or(FALLBACK_CONTEXT_WINDOW);
    (ceiling < assumed).then_some((ceiling, "ceiling"))
}

/// The probe's HTTP client: bounded by [`PROBE_TIMEOUT`] and following no
/// redirect.
///
/// The loopback gate admits the local server's own address; a redirect
/// from it names another host, which the gate never admitted, so the
/// client takes the first answer as it stands and lets the caller read
/// a 3xx as no document.
fn probe_client() -> Option<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(PROBE_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .ok()
}

/// Read the llama.cpp family's `/props` document for the per-request
/// share of the server's context.
///
/// `n_ctx` is the server's whole budget; under `--parallel` it is
/// split across `total_slots` slots, and the share is what any single
/// request may carry. A non-loopback root, a refused connection, or a
/// document without the fields is no answer.
async fn props_window(root: &str) -> Option<u64> {
    if !loopback_probe_reachable(root) {
        tracing::debug!(root, "endpoint is not loopback; skipping the /props probe");
        return None;
    }
    let client = probe_client()?;
    let response = client.get(format!("{root}/props")).send().await.ok()?;
    if !response.status().is_success() {
        tracing::debug!(status = %response.status(), "no capability document; keeping the configured window");
        return None;
    }
    let props: serde_json::Value = response.json().await.ok()?;
    let advertised = props.get("n_ctx")?.as_u64()?;
    if advertised == 0 {
        return None;
    }
    let slots = props
        .get("total_slots")
        .and_then(serde_json::Value::as_u64)
        .filter(|slots| *slots > 0)
        .unwrap_or(1);
    let window = advertised.checked_div(slots)?;
    (window > 0).then_some(window)
}

/// Read the OpenAI-compatible model listing for the session model's
/// advertised window.
///
/// The servers without a capability document still publish each
/// model's window on the listing route: vLLM and its kin spell it
/// `max_model_len`, llama.cpp-style servers repeat it under
/// `meta.n_ctx`, and the first spelling present wins. The listing
/// keys its entries by model id, so the session's own entry is
/// matched by name — a listing that names one model only is that
/// server's answer whatever it calls it. Like every probe here the
/// request carries no credential, and any failure is no answer.
///
/// The listing's number is taken as already per-request, where the
/// capability document's `n_ctx` is the server's whole budget and is
/// divided by its `total_slots` — an asymmetry the two routes' shapes
/// force: the listing publishes no slot count, so there is nothing to
/// divide by and no way to tell a `--parallel` llama.cpp serving the
/// whole budget under `meta.n_ctx` from one serving its per-request
/// share. A slots-sharing server that answers only the listing can
/// therefore over-report the window by the slot factor — the compaction
/// threshold sits later than the honest budget, and nothing shaves the
/// answer back. The per-request assumption is the right default (vLLM
/// and Ollama mean it exactly that way); the `--parallel` listing-only
/// shape is the one configuration it can misread, and naming that here
/// is the honest record of the bound.
async fn listing_window(base: &str, model: &str) -> Option<u64> {
    let base = base.trim_end_matches('/');
    let listing = if base.ends_with("/v1") {
        format!("{base}/models")
    } else {
        format!("{base}/v1/models")
    };
    if !loopback_probe_reachable(&listing) {
        tracing::debug!(
            listing,
            "endpoint is not loopback; skipping the model-listing probe"
        );
        return None;
    }
    let client = probe_client()?;
    let response = client.get(&listing).send().await.ok()?;
    if !response.status().is_success() {
        tracing::debug!(status = %response.status(), "no model listing; keeping the configured window");
        return None;
    }
    let document: serde_json::Value = response.json().await.ok()?;
    let entries = document.get("data")?.as_array()?;
    let (sole, siblings) = entries.split_first()?;
    let entry = entries
        .iter()
        .find(|entry| {
            entry
                .get("id")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|id| id == model)
        })
        .or_else(|| siblings.is_empty().then_some(sole))?;
    let advertised = entry
        .get("max_model_len")
        .and_then(serde_json::Value::as_u64)
        .or_else(|| {
            entry
                .pointer("/meta/n_ctx")
                .and_then(serde_json::Value::as_u64)
        })?;
    (advertised > 0).then_some(advertised)
}

/// Fetch Ollama's `/api/show` document for `model`.
///
/// The route is a POST carrying the model's name and answers whether or
/// not the model is loaded, which is what makes the model's own facts —
/// a pinned context, a training ceiling — knowable before the first
/// request. A refused connection, a non-loopback root, a non-success
/// status, or a body that is not JSON is no document.
async fn ollama_model_document(root: &str, model: &str) -> Option<serde_json::Value> {
    if !loopback_probe_reachable(root) {
        tracing::debug!(
            root,
            "endpoint is not loopback; skipping the /api/show probe"
        );
        return None;
    }
    let client = probe_client()?;
    let response = client
        .post(format!("{root}/api/show"))
        .json(&serde_json::json!({ "model": model }))
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        tracing::debug!(
            status = %response.status(),
            "no model document; the next question is asked"
        );
        return None;
    }
    response.json().await.ok()
}

/// The context a model pins for itself, read from its `/api/show` document.
///
/// Ollama lists a model's parameters one `key value` to a line; a
/// `num_ctx` line is the context every request for the model is served
/// with unless the request carries its own, and this session's requests
/// never do — so the pin is the answer whatever the model's load state.
/// A document without the parameter, or with a value that is not a
/// positive whole number, pins nothing.
fn ollama_pinned_window(document: &serde_json::Value) -> Option<u64> {
    let parameters = document.get("parameters")?.as_str()?;
    parameters
        .lines()
        .filter_map(|line| line.split_once(char::is_whitespace))
        .find(|(key, _)| *key == "num_ctx")
        .and_then(|(_, value)| value.trim().parse::<u64>().ok())
        .filter(|window| *window > 0)
}

/// The largest context the model's `/api/show` document claims.
///
/// The training context is keyed by architecture (`qwen35.context_length`),
/// so the value is matched by the key's last segment, and the largest
/// such value is taken: a vision model's document keys a projector's
/// context beside the language model's (`clip.context_length`), and the
/// model's ceiling is the greater, whichever key sorts first. The
/// ceiling is read
/// only when the document states no `num_ctx` and no listing named a
/// served window, so it is the model's one stated number — a training
/// limit rather than a served one — and it only ever bounds the window
/// the caller would otherwise assume, from above.
fn ollama_model_ceiling(document: &serde_json::Value) -> Option<u64> {
    let info = document.get("model_info")?.as_object()?;
    info.iter()
        .filter(|(key, _)| key.rsplit('.').next() == Some("context_length"))
        .filter_map(|(_, entry)| entry.as_u64())
        .filter(|length| *length > 0)
        .max()
}

/// Read Ollama's running-models listing for the context `model` is served with.
///
/// `/api/ps` names each loaded model beside the context its runner was
/// given — the figure the session's next request is served with
/// whenever that runner was loaded by a request shaped like this
/// session's, one without a context of its own. The entry is matched by
/// `name` or `model`, an omitted tag reading as `:latest` on both sides
/// ([`with_implicit_tag`]); an unloaded model, a listing without the
/// figure, or any failure is no answer, and the later questions are
/// asked.
async fn ollama_loaded_window(root: &str, model: &str) -> Option<u64> {
    if !loopback_probe_reachable(root) {
        tracing::debug!(
            root,
            "endpoint is not loopback; skipping the running-models probe"
        );
        return None;
    }
    let client = probe_client()?;
    let response = client.get(format!("{root}/api/ps")).send().await.ok()?;
    if !response.status().is_success() {
        tracing::debug!(
            status = %response.status(),
            "no running-models listing; the next question is asked"
        );
        return None;
    }
    let listing: serde_json::Value = response.json().await.ok()?;
    let wanted = with_implicit_tag(model);
    listing
        .get("models")?
        .as_array()?
        .iter()
        .find(|entry| {
            ["name", "model"].iter().any(|key| {
                entry
                    .get(*key)
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|name| with_implicit_tag(name) == wanted)
            })
        })
        .and_then(|entry| entry.get("context_length"))
        .and_then(serde_json::Value::as_u64)
        .filter(|window| *window > 0)
}

/// `name` with Ollama's implicit tag made explicit.
///
/// Ollama reads a name without a tag as `:latest`, and its
/// running-models listing spells the entry the tagged way — a
/// configured `mistral` is the `mistral:latest` it reports. Only the
/// last path segment carries a tag: a `host:port` prefix is an address,
/// not a tag.
fn with_implicit_tag(name: &str) -> String {
    let tagged = name.rsplit('/').next().unwrap_or(name).contains(':');
    if tagged {
        name.to_string()
    } else {
        format!("{name}:latest")
    }
}

/// Whether a discovery probe may dial `root` at all.
///
/// Every discovery route — the capability document, the model
/// listing, and Ollama's model document and running models — is the
/// local server's own; a cloud endpoint serves none, and probing
/// there would spend an extra request on a host
/// that never asked. The gate parses
/// `root` with the same URL parser the dialing client uses, so it
/// judges the host the request would actually reach: in an authority
/// like `localhost:@remote.example`, `remote.example` is the host and
/// the loopback-looking prefix is mere userinfo. A parsed host of
/// `localhost` or a loopback address — `127/8`, or `::1` in its
/// bracketed URL spelling — qualifies; a DNS label may begin with
/// `127.` and resolve anywhere, so names are never probeable on the
/// strength of spelling. A root that will not parse has no host to
/// vouch for it, and is never dialed.
fn loopback_probe_reachable(root: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(root) else {
        return false;
    };
    let Some(bracketed) = url.host_str() else {
        return false;
    };
    let host = bracketed
        .strip_prefix('[')
        .and_then(|inner| inner.strip_suffix(']'))
        .unwrap_or(bracketed);
    host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

#[cfg(test)]
mod tests {
    use super::*;
    use loopctl::api::NonStreamingResponse;
    use loopctl::api::StreamRequest;
    use loopctl::api::error::ApiError;
    use loopctl::stream::StreamEvent;
    use std::future::Future;
    use std::io::Write as _;
    use std::pin::Pin;

    #[tokio::test]
    async fn every_family_rides_its_discovered_window_whole() {
        // The window is the server's own tokenization, honest as it
        // stands whatever family asked; the estimate compared against
        // it is the instrument with the bias, and an instrument's
        // error is never paid for by shaving the number it measures
        // against. Every family's answer rides whole.
        let (port, _) = serve_bodies(vec![
            miss(),
            miss(),
            miss(),
            r#"{"object":"list","data":[{"id":"endpoint-only","max_model_len":16384}]}"#
                .to_string(),
        ]);
        let ollama = probe_config(ApiType::Ollama);
        let client = EndpointOnlyClient {
            url: format!("http://127.0.0.1:{port}/v1"),
            model: "endpoint-only".to_string(),
        };
        assert_eq!(
            discover_window(&ollama, &client).await,
            Some(16_384),
            "ollama's answer rides whole — the server's own number, unscaled"
        );
        let port = serve_once(r#"{"n_ctx": 16384}"#.to_string());
        let selfhosted = probe_config(ApiType::SelfHosted);
        let client = EndpointOnlyClient {
            url: format!("http://127.0.0.1:{port}/v1"),
            model: "endpoint-only".to_string(),
        };
        assert_eq!(
            discover_window(&selfhosted, &client).await,
            Some(16_384),
            "a self-hosted endpoint's answer rides whole — calibrated or \
             not, the window is the server's own number"
        );
        // A third server for the reporting family's question.
        let port = serve_once(r#"{"n_ctx": 16384}"#.to_string());
        let openai = probe_config(ApiType::OpenAi);
        let client = EndpointOnlyClient {
            url: format!("http://127.0.0.1:{port}/v1"),
            model: "endpoint-only".to_string(),
        };
        assert_eq!(
            discover_window(&openai, &client).await,
            Some(16_384),
            "the reporting family rides its reported window unscaled"
        );
    }

    /// Serve one JSON body on an ephemeral port, once.
    ///
    /// Answers a single connection with `body` and exits — the whole
    /// conversation the probe needs.
    fn serve_once(body: String) -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("ephemeral bind");
        let port = listener
            .local_addr()
            .expect("bound socket has an address")
            .port();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buffer = [0u8; 1024];
                drop(std::io::Read::read(&mut stream, &mut buffer));
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                drop(stream.write_all(head.as_bytes()));
                drop(stream.write_all(body.as_bytes()));
            }
        });
        port
    }

    /// Serve one JSON body on an ephemeral port, once, keeping the
    /// request bytes.
    ///
    /// The capturing twin of [`serve_once`]: the probe's outbound
    /// request — headers included — is the pin's subject, so the
    /// helper hands back what it read instead of discarding it.
    fn serve_once_capturing(body: String) -> (u16, std::sync::Arc<std::sync::Mutex<String>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("ephemeral bind");
        let port = listener
            .local_addr()
            .expect("bound socket has an address")
            .port();
        let captured = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let sink = std::sync::Arc::clone(&captured);
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buffer = [0u8; 4096];
                if let Ok(read) = std::io::Read::read(&mut stream, &mut buffer)
                    && let Ok(mut sink) = sink.lock()
                    && let Some(received) = buffer.get(..read)
                {
                    sink.push_str(&String::from_utf8_lossy(received));
                }
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                drop(stream.write_all(head.as_bytes()));
                drop(stream.write_all(body.as_bytes()));
            }
        });
        (port, captured)
    }

    /// Serve each body on its own connection, in order, recording
    /// every request line, then stop.
    ///
    /// The multi-question twin of [`serve_once`]: a probe that asks a
    /// server two routes — a miss followed by a hit — needs a listener
    /// that answers more than once, and the recorded request lines pin
    /// which route each answer served.
    fn serve_bodies(bodies: Vec<String>) -> (u16, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("ephemeral bind");
        let port = listener
            .local_addr()
            .expect("bound socket has an address")
            .port();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = std::sync::Arc::clone(&seen);
        std::thread::spawn(move || {
            for body in bodies {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut buffer = [0u8; 4096];
                    if let Ok(read) = std::io::Read::read(&mut stream, &mut buffer)
                        && let Ok(mut sink) = sink.lock()
                        && let Some(received) = buffer.get(..read)
                    {
                        let request = String::from_utf8_lossy(received);
                        if let Some(line) = request.lines().next() {
                            sink.push(line.to_string());
                        }
                    }
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    drop(stream.write_all(head.as_bytes()));
                    drop(stream.write_all(body.as_bytes()));
                }
            }
        });
        (port, seen)
    }

    fn probe_config(api_type: ApiType) -> ApiConfig {
        ApiConfig {
            api_type,
            ..ApiConfig::default()
        }
    }

    /// A route's body when it has no window to answer with.
    fn miss() -> String {
        r#"{"unrelated": true}"#.to_string()
    }

    /// A client whose only interesting answer is the endpoint it resolved.
    ///
    /// [`discover_window`] asks the built client where the session actually
    /// goes, because a profiled provider takes its endpoint from a profile or
    /// an environment variable the configuration never carries. This stub
    /// exists to carry exactly that address; neither request path is ever
    /// reached, and both answer as nothing-to-serve so a mistaken call fails
    /// an assertion instead of ending the run.
    struct EndpointOnlyClient {
        /// The endpoint the session's client settled on, profile or
        /// environment included — the one value the probe must read.
        url: String,

        /// The model the session's client settled on — the listing
        /// route and the documented-model table both key by it.
        model: String,
    }

    impl ApiClient for EndpointOnlyClient {
        fn model(&self) -> String {
            self.model.clone()
        }

        fn base_url(&self) -> String {
            self.url.clone()
        }

        fn stream_messages(
            &self,
            _request: &StreamRequest,
        ) -> Pin<Box<dyn futures::Stream<Item = Result<StreamEvent, ApiError>> + Send + 'static>>
        {
            Box::pin(futures::stream::empty())
        }

        fn create_message(
            &self,
            _request: &StreamRequest,
        ) -> Pin<Box<dyn Future<Output = Result<NonStreamingResponse, ApiError>> + Send + '_>>
        {
            Box::pin(async { Err(ApiError::api("this client only carries an endpoint")) })
        }
    }

    #[tokio::test]
    async fn a_probe_reports_its_window_and_its_source() {
        // One `model.aux` per probe: the purpose, the model, how long the
        // routes took, the window the first answering route gave and that
        // route's name — and `none` when no route answered.
        let (recorder, _guard) = crate::event_capture::capture();
        let port = serve_once(r#"{"n_ctx": 262144, "total_slots": 4}"#.to_string());
        let config = probe_config(ApiType::Ollama);
        assert_eq!(
            probe_context_window(
                &config,
                &format!("http://127.0.0.1:{port}/v1"),
                "test-model"
            )
            .await,
            Some(65_536),
            "the capability document answers first"
        );
        assert_eq!(
            probe_context_window(&config, "http://127.0.0.1:1/v1", "test-model").await,
            None,
            "a refused connection answers nothing"
        );
        let events = recorder.of_kind("model.aux");
        assert_eq!(events.len(), 2, "one per probe: {events:?}");
        assert_eq!(events[0].target(), "dch::model", "{events:?}");
        assert_eq!(events[0].field("purpose"), Some("probe"), "{events:?}");
        assert_eq!(events[0].field("model"), Some("test-model"), "{events:?}");
        assert_eq!(events[0].field("outcome"), Some("ok"), "{events:?}");
        assert_eq!(events[0].field("window"), Some("65536"), "{events:?}");
        assert_eq!(
            events[0].field("source"),
            Some("capability"),
            "the route that answered: {events:?}"
        );
        assert_eq!(events[1].field("outcome"), Some("none"), "{events:?}");
    }

    #[tokio::test]
    async fn the_probe_divides_the_advertised_total_by_the_slots() {
        let port = serve_once(r#"{"n_ctx": 262144, "total_slots": 4}"#.to_string());
        let config = probe_config(ApiType::Ollama);
        assert_eq!(
            probe_context_window(
                &config,
                &format!("http://127.0.0.1:{port}/v1"),
                "test-model"
            )
            .await,
            Some(65_536),
            "the per-request share is the advertised total over the slots"
        );
    }

    #[tokio::test]
    async fn a_missing_slot_count_reads_as_one_slot() {
        let port = serve_once(r#"{"n_ctx": 8192}"#.to_string());
        let config = probe_config(ApiType::OpenAi);
        assert_eq!(
            probe_context_window(&config, &format!("http://127.0.0.1:{port}"), "test-model").await,
            Some(8_192)
        );
    }

    #[tokio::test]
    async fn a_failed_probe_yields_nothing() {
        let config = probe_config(ApiType::Ollama);
        assert_eq!(
            probe_context_window(&config, "http://127.0.0.1:1/v1", "test-model").await,
            None,
            "a refused connection is no answer"
        );
        let port = serve_once(r#"{"unrelated": true}"#.to_string());
        assert_eq!(
            probe_context_window(&config, &format!("http://127.0.0.1:{port}"), "test-model").await,
            None,
            "a document without the fields is no answer"
        );
    }

    #[tokio::test]
    async fn a_non_openai_compatible_family_never_probes() {
        let config = probe_config(ApiType::Anthropic);
        assert_eq!(
            probe_context_window(&config, "http://127.0.0.1:1/v1", "test-model").await,
            None,
            "families without the route skip discovery entirely"
        );
    }

    #[tokio::test]
    async fn the_props_probe_never_sends_the_api_key() {
        // `/props` is the local-server route; the probe dials it with
        // no credential at all — an authenticated request to a route
        // the provider does not serve would leak the key to a host
        // that never asked for it.
        let (port, captured) = serve_once_capturing(r#"{"n_ctx": 4096}"#.to_string());
        let mut config = probe_config(ApiType::OpenAi);
        config.api_key = Some("sk-probe-secret".to_string());
        assert_eq!(
            probe_context_window(
                &config,
                &format!("http://127.0.0.1:{port}/v1"),
                "test-model"
            )
            .await,
            Some(4_096),
            "the unauthenticated probe still reads the document"
        );
        let request = captured.lock().expect("capture lock").clone();
        assert!(
            request.contains("GET /props"),
            "the capture holds the request line, so the negatives below read a whole request: {request}"
        );
        assert!(
            request.to_ascii_lowercase().contains("host:"),
            "the capture holds the headers the negatives below are about: {request}"
        );
        assert!(
            !request.to_ascii_lowercase().contains("authorization"),
            "the probe request carries no credential: {request}"
        );
        assert!(
            !request.contains("sk-probe-secret"),
            "the configured key never leaves the process: {request}"
        );
    }

    #[test]
    fn discovery_gates_on_loopback_roots() {
        for root in [
            "http://localhost:8080",
            "http://localhost:8080/v1",
            "http://127.0.0.1:8080",
            "http://127.42.0.9",
            "http://[::1]:9000",
            // The URL parser case-folds domain hosts, so the gate
            // judges the same host the dialing client would reach.
            "http://LOCALHOST:8080",
        ] {
            assert!(
                loopback_probe_reachable(root),
                "a loopback root is probeable: {root}"
            );
        }
        for root in [
            "http://api.openai.com/v1",
            "https://example.com",
            "http://10.1.2.3:8080",
            "http://llama.internal.lan",
            // Lookalike names: a DNS label may begin with `127.` and
            // still resolve anywhere — the gate admits addresses, not
            // names, so none of these is ever probed.
            "http://127.evil.example.com",
            "http://127.0.1.1.evil.com",
            // Userinfo disguises: the parser puts `remote.example`
            // behind the `@`, and it is the host the client would
            // dial — a loopback-looking userinfo must not vouch for
            // a remote host.
            "http://localhost:@remote.example",
            "http://[::1]@remote.example",
        ] {
            assert!(
                !loopback_probe_reachable(root),
                "a non-loopback root is never probed: {root}"
            );
        }
    }

    #[tokio::test]
    async fn a_remote_root_returns_no_answer_without_dialing() {
        // The gate runs before any request is built: a remote root is
        // no answer without a connection attempt, deterministically —
        // no test may depend on a real network refusing it.
        let config = probe_config(ApiType::OpenAi);
        assert_eq!(
            probe_context_window(&config, "https://api.openai.com/v1", "test-model").await,
            None,
            "a remote endpoint is never asked for /props"
        );
    }

    #[tokio::test]
    async fn discovery_asks_the_endpoint_the_client_resolved() {
        // The stock local install keeps its endpoint out of the
        // configuration — a probe that read `config.base_url` here would
        // have nothing to ask and would report no answer for a server that
        // is plainly there.
        let port = serve_once(r#"{"n_ctx": 16384}"#.to_string());
        let config = probe_config(ApiType::Ollama);
        assert!(
            config.base_url.is_empty(),
            "the stock shape carries no configured endpoint"
        );

        let client = EndpointOnlyClient {
            url: format!("http://127.0.0.1:{port}/v1"),
            model: "endpoint-only".to_string(),
        };
        assert_eq!(
            discover_window(&config, &client).await,
            Some(16_384),
            "discovery follows the client's endpoint, not the empty config \
             field — and the answer rides whole, like every window it \
             discovers"
        );
    }

    #[tokio::test]
    async fn the_listing_rides_its_number_whole_where_props_divides() {
        // The asymmetry the two routes' shapes force: the capability
        // document carries the server's whole budget and its slot
        // count, so the share is budget over slots; the listing
        // publishes no slot count, so its number is taken as already
        // per-request — the honest default for vLLM and Ollama, and
        // the one shape it can misread (a `--parallel` llama.cpp
        // answering only the listing) is named in the route's doc.
        // This pin holds the intended half: a listing that repeats a
        // slots-shared `n_ctx` under `meta.n_ctx` rides whole — no
        // phantom division, no silent scaling.
        let (port, _) = serve_bodies(vec![
            miss(),
            miss(),
            miss(),
            r#"{"object":"list","data":[{"id":"m","meta":{"n_ctx":65536}}]}"#.to_string(),
        ]);
        let config = probe_config(ApiType::Ollama);
        assert_eq!(
            probe_context_window(&config, &format!("http://127.0.0.1:{port}/v1"), "m").await,
            Some(65_536),
            "the listing's number is per-request already — nothing \
             divides it, whatever the capability route would have done"
        );
    }

    #[tokio::test]
    async fn the_model_listing_answers_when_props_does_not() {
        // The vLLM-shaped server has no /props document at all; its
        // model listing is the only place the window is published.
        let (port, _) = serve_bodies(vec![
            miss(),
            miss(),
            miss(),
            r#"{"object":"list","data":[{"id":"test-model","max_model_len":262144,"meta":{"n_ctx":262144}}]}"#
                .to_string(),
        ]);
        let config = probe_config(ApiType::Ollama);
        let (recorder, _guard) = crate::event_capture::capture();
        assert_eq!(
            probe_context_window(
                &config,
                &format!("http://127.0.0.1:{port}/v1"),
                "test-model"
            )
            .await,
            Some(262_144),
            "the listing answers where the capability document does not"
        );
        let events = recorder.of_kind("model.aux");
        let sources: Vec<&str> = events
            .iter()
            .filter_map(|event| event.field("source"))
            .collect();
        assert_eq!(sources, ["listing"], "the route that answered, by name");
    }

    #[tokio::test]
    async fn the_listing_prefers_max_model_len_and_falls_back_to_meta_n_ctx() {
        let (port, _) = serve_bodies(vec![
            miss(),
            miss(),
            miss(),
            r#"{"object":"list","data":[{"id":"m","max_model_len":131072,"meta":{"n_ctx":262144}}]}"#
                .to_string(),
        ]);
        let config = probe_config(ApiType::OpenAi);
        assert_eq!(
            probe_context_window(&config, &format!("http://127.0.0.1:{port}/v1"), "m").await,
            Some(131_072),
            "max_model_len is the listing's own spelling of the window"
        );

        let (port, _) = serve_bodies(vec![
            miss(),
            miss(),
            miss(),
            r#"{"object":"list","data":[{"id":"m","meta":{"n_ctx":4096}}]}"#.to_string(),
        ]);
        let config = probe_config(ApiType::OpenAi);
        assert_eq!(
            probe_context_window(&config, &format!("http://127.0.0.1:{port}/v1"), "m").await,
            Some(4_096),
            "a llama.cpp-style meta.n_ctx still answers"
        );
    }

    #[tokio::test]
    async fn the_listing_matches_the_session_model_by_id() {
        let listing = r#"{"object":"list","data":[
            {"id":"other-model","max_model_len":111},
            {"id":"test-model","max_model_len":222}
        ]}"#
        .to_string();
        let (port, _) = serve_bodies(vec![miss(), miss(), miss(), listing]);
        let config = probe_config(ApiType::OpenAi);
        assert_eq!(
            probe_context_window(
                &config,
                &format!("http://127.0.0.1:{port}/v1"),
                "test-model"
            )
            .await,
            Some(222),
            "the session's own entry answers, not the first listed"
        );

        let listing = r#"{"object":"list","data":[
            {"id":"other-model","max_model_len":111},
            {"id":"another-model","max_model_len":222}
        ]}"#
        .to_string();
        let (port, _) = serve_bodies(vec![miss(), miss(), miss(), listing]);
        let config = probe_config(ApiType::OpenAi);
        assert_eq!(
            probe_context_window(
                &config,
                &format!("http://127.0.0.1:{port}/v1"),
                "test-model"
            )
            .await,
            None,
            "an unlisted model with siblings to choose from is no answer"
        );
    }

    #[tokio::test]
    async fn a_sole_listing_entry_answers_for_any_model_name() {
        let (port, _) = serve_bodies(vec![
            miss(),
            miss(),
            miss(),
            r#"{"object":"list","data":[{"id":"whatever","max_model_len":8192}]}"#.to_string(),
        ]);
        let config = probe_config(ApiType::Ollama);
        assert_eq!(
            probe_context_window(
                &config,
                &format!("http://127.0.0.1:{port}/v1"),
                "test-model"
            )
            .await,
            Some(8_192),
            "a one-model server is serving that model under any name"
        );
    }

    #[tokio::test]
    async fn the_listing_is_asked_at_the_v1_route_when_the_base_has_none() {
        let (port, seen) = serve_bodies(vec![
            miss(),
            miss(),
            miss(),
            r#"{"object":"list","data":[{"id":"test-model","max_model_len":16384}]}"#.to_string(),
        ]);
        let config = probe_config(ApiType::OpenAi);
        assert_eq!(
            probe_context_window(&config, &format!("http://127.0.0.1:{port}"), "test-model").await,
            Some(16_384),
            "the listing route is derived from the base, /v1 and all"
        );
        let requests = seen.lock().expect("capture lock").clone();
        assert!(
            requests.iter().any(|line| line.contains("/v1/models")),
            "the listing is asked at the versioned route: {requests:?}"
        );
    }

    #[tokio::test]
    async fn a_known_cloud_model_answers_when_no_server_does() {
        // The cloud providers publish no window on the wire; the
        // documented-model table answers for them where the probe
        // cannot — even for a family the live questions never serve.
        let config = probe_config(ApiType::Anthropic);
        let client = EndpointOnlyClient {
            url: "https://api.z.ai/api/anthropic".to_string(),
            model: "glm-5.3".to_string(),
        };
        assert_eq!(
            discover_window(&config, &client).await,
            Some(1_000_000),
            "the table answers whole for a provider that publishes nothing"
        );
        // The table's answer rides whole for the usage-less family
        // too: the figure is the model's documented window, honest as
        // it stands, and no family's estimate error is paid for by
        // shaving whichever witness sized the session. The endpoint
        // here is remote, so the probe answers nothing and the table
        // is the only witness — deterministically, by the loopback
        // gate, without a dial.
        let config = probe_config(ApiType::Ollama);
        let client = EndpointOnlyClient {
            url: "https://ollama.internal.example".to_string(),
            model: "glm-5.3".to_string(),
        };
        assert_eq!(
            discover_window(&config, &client).await,
            Some(1_000_000),
            "the table's answer rides whole whatever the family asks for it"
        );
    }

    #[tokio::test]
    async fn a_live_answer_beats_the_known_model_table() {
        // A server that publishes the session model's window is the
        // better witness — a local deployment may size the same model
        // differently than its cloud parent — so the probe's answer
        // outranks the table's.
        let port = serve_once(r#"{"n_ctx": 16384}"#.to_string());
        let config = probe_config(ApiType::OpenAi);
        let client = EndpointOnlyClient {
            url: format!("http://127.0.0.1:{port}/v1"),
            model: "glm-5.3".to_string(),
        };
        assert_eq!(
            discover_window(&config, &client).await,
            Some(16_384),
            "the live server's answer outranks the table's, and rides whole"
        );
    }

    #[tokio::test]
    async fn a_model_pinned_context_answers_before_the_running_models_are_asked() {
        // A model whose parameters carry `num_ctx` is served that
        // context by every request without one of its own, loaded or
        // not, so the pin outranks whatever the running models would
        // say. The Ollama-shaped questions serve the whole
        // OpenAI-compatible family: a profile typed `openai` at the
        // same local server is asked them too.
        let (port, seen) = serve_bodies(vec![
            miss(),
            r#"{"parameters":"repeat_penalty 1\nnum_ctx 32768\n","model_info":{"qwen35.context_length":262144}}"#
                .to_string(),
        ]);
        let config = probe_config(ApiType::OpenAi);
        let (recorder, _guard) = crate::event_capture::capture();
        assert_eq!(
            probe_context_window(
                &config,
                &format!("http://127.0.0.1:{port}/v1"),
                "test-model"
            )
            .await,
            Some(32_768),
            "the model's own num_ctx is the context every request of this session is served"
        );
        let events = recorder.of_kind("model.aux");
        let sources: Vec<&str> = events
            .iter()
            .filter_map(|event| event.field("source"))
            .collect();
        assert_eq!(sources, ["pinned"], "the route that answered, by name");
        let requests = seen.lock().expect("capture lock").clone();
        assert!(
            requests.iter().any(|line| line.contains("POST /api/show")),
            "the model document is asked on Ollama's own route: {requests:?}"
        );
        assert!(
            !requests.iter().any(|line| line.contains("/api/ps")),
            "a pinned context leaves the running models unasked: {requests:?}"
        );
    }

    #[tokio::test]
    async fn a_loaded_model_answers_with_the_context_it_is_served_at() {
        // `/api/ps` carries the loaded runner's context beside each
        // model's name; the session's own entry answers, a neighbour's
        // never does, and the model listing is not asked once it has.
        let (port, seen) = serve_bodies(vec![
            miss(),
            miss(),
            r#"{"models":[{"name":"other:latest","context_length":65536},{"name":"test-model","model":"test-model:latest","context_length":4096}]}"#
                .to_string(),
        ]);
        let config = probe_config(ApiType::Ollama);
        let (recorder, _guard) = crate::event_capture::capture();
        assert_eq!(
            probe_context_window(
                &config,
                &format!("http://127.0.0.1:{port}/v1"),
                "test-model"
            )
            .await,
            Some(4_096),
            "the loaded session model's served context answers, not its neighbour's"
        );
        let events = recorder.of_kind("model.aux");
        let sources: Vec<&str> = events
            .iter()
            .filter_map(|event| event.field("source"))
            .collect();
        assert_eq!(sources, ["served"], "the route that answered, by name");
        let requests = seen.lock().expect("capture lock").clone();
        assert!(
            requests.iter().any(|line| line.contains("GET /api/ps")),
            "the running models are asked for the served context: {requests:?}"
        );
        assert!(
            !requests.iter().any(|line| line.contains("/v1/models")),
            "the model listing is not asked once the running models answer: {requests:?}"
        );

        let (port, _) = serve_bodies(vec![
            miss(),
            miss(),
            r#"{"models":[{"model":"test-model","context_length":16384}]}"#.to_string(),
        ]);
        let config = probe_config(ApiType::SelfHosted);
        assert_eq!(
            probe_context_window(&config, &format!("http://127.0.0.1:{port}"), "test-model").await,
            Some(16_384),
            "an entry keyed by `model` alone is still the session model's"
        );
    }

    #[tokio::test]
    async fn an_untagged_model_matches_its_latest_entry_in_the_running_models() {
        // Ollama treats an omitted tag as `latest` and spells the loaded
        // entry the tagged way, so a configured `mistral` must meet the
        // `mistral:latest` the listing reports, and a configured
        // `mistral:latest` the bare `mistral` — an exact-string match
        // would miss either and let the session outgrow the loaded
        // context.
        for (configured, loaded) in [("mistral", "mistral:latest"), ("mistral:latest", "mistral")] {
            let (port, _) = serve_bodies(vec![
                miss(),
                miss(),
                format!(r#"{{"models":[{{"name":"{loaded}","context_length":32768}}]}}"#),
            ]);
            let config = probe_config(ApiType::Ollama);
            let (recorder, _guard) = crate::event_capture::capture();
            assert_eq!(
                probe_context_window(&config, &format!("http://127.0.0.1:{port}/v1"), configured)
                    .await,
                Some(32_768),
                "a configured {configured:?} meets the loaded {loaded:?}"
            );
            let events = recorder.of_kind("model.aux");
            let sources: Vec<&str> = events
                .iter()
                .filter_map(|event| event.field("source"))
                .collect();
            assert_eq!(
                sources,
                ["served"],
                "the running models answer for a configured {configured:?}: the route, by name"
            );
        }
    }

    #[tokio::test]
    async fn a_loopback_redirect_to_another_port_is_not_followed() {
        // The gate holds for every hop: a loopback server answering
        // `/props` with a 302 to another port must not have that port
        // asked on the probe's behalf. The second listener watches for
        // any connection until the probe has answered and a grace period
        // has passed — never for a span the probe could outlast.
        let second = std::net::TcpListener::bind("127.0.0.1:0").expect("ephemeral bind");
        let second_port = second
            .local_addr()
            .expect("bound socket has an address")
            .port();
        let reached = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&reached);
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop = std::sync::Arc::clone(&done);
        std::thread::spawn(move || {
            second.set_nonblocking(true).expect("nonblocking");
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while std::time::Instant::now() < deadline {
                if second.accept().is_ok() {
                    flag.store(true, std::sync::atomic::Ordering::SeqCst);
                    return;
                }
                if stop.load(std::sync::atomic::Ordering::SeqCst) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        });
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("ephemeral bind");
        let port = listener
            .local_addr()
            .expect("bound socket has an address")
            .port();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buffer = [0u8; 1024];
                drop(std::io::Read::read(&mut stream, &mut buffer));
                let head = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{second_port}/props\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                drop(stream.write_all(head.as_bytes()));
            }
        });
        assert_eq!(
            props_window(&format!("http://127.0.0.1:{port}")).await,
            None,
            "a redirect is no capability document"
        );
        // A grace period for a redirect that was followed to connect,
        // then the watcher may stop.
        std::thread::sleep(std::time::Duration::from_millis(300));
        done.store(true, std::sync::atomic::Ordering::SeqCst);
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(
            !reached.load(std::sync::atomic::Ordering::SeqCst),
            "the redirected-to port was never asked"
        );
    }

    #[test]
    fn the_model_ceiling_is_the_largest_context_the_document_claims() {
        // A vision model's document keys a projector's context beside the
        // language model's; the ceiling is the greater, whichever key sorts
        // first. A zero claims nothing.
        for document in [
            r#"{"model_info":{"clip.context_length":4096,"qwen35.context_length":262144}}"#,
            r#"{"model_info":{"qwen35.context_length":262144,"clip.context_length":4096}}"#,
        ] {
            let parsed: serde_json::Value = serde_json::from_str(document).expect("document");
            assert_eq!(ollama_model_ceiling(&parsed), Some(262_144), "{document}");
        }
        let lone: serde_json::Value =
            serde_json::from_str(r#"{"model_info":{"clip.context_length":4096}}"#)
                .expect("document");
        assert_eq!(
            ollama_model_ceiling(&lone),
            Some(4_096),
            "a lone projector context is still the document's one claim"
        );
        let zero: serde_json::Value =
            serde_json::from_str(r#"{"model_info":{"qwen35.context_length":0}}"#)
                .expect("document");
        assert_eq!(
            ollama_model_ceiling(&zero),
            None,
            "a zero claims no ceiling"
        );
    }

    #[tokio::test]
    async fn the_model_ceiling_bounds_the_window_the_caller_would_assume() {
        // No pin, no loaded entry, no listing figure: the `/api/show`
        // document's training ceiling is all the server states. A
        // ceiling below the caller's assumption narrows it; one at or
        // above it is no answer — the caller's own window stands, and
        // no discovery is logged for a number the probe did not find.
        for (ceiling, stated, expected, route) in [
            (8_192_u64, None, Some(8_192_u64), Some("ceiling")),
            (262_144, None, None, None),
            (262_144, Some(50_000), None, None),
        ] {
            let shown = format!(
                r#"{{"parameters":"repeat_penalty 1","model_info":{{"qwen35.context_length":{ceiling}}}}}"#
            );
            let (port, _) = serve_bodies(vec![
                miss(),
                shown,
                miss(),
                r#"{"object":"list","data":[]}"#.to_string(),
            ]);
            let mut config = probe_config(ApiType::Ollama);
            config.context_window = stated;
            let (recorder, _guard) = crate::event_capture::capture();
            assert_eq!(
                probe_context_window(
                    &config,
                    &format!("http://127.0.0.1:{port}/v1"),
                    "test-model"
                )
                .await,
                expected,
                "the ceiling bounds the assumed window from above, or is no answer: ceiling {ceiling}, stated {stated:?}"
            );
            let events = recorder.of_kind("model.aux");
            let sources: Vec<&str> = events
                .iter()
                .filter_map(|event| event.field("source"))
                .collect();
            assert_eq!(
                sources,
                route.iter().copied().collect::<Vec<_>>(),
                "the ceiling is the route only when it narrows the assumed window: ceiling {ceiling}, stated {stated:?}"
            );
            let outcomes: Vec<&str> = events
                .iter()
                .filter_map(|event| event.field("outcome"))
                .collect();
            assert_eq!(
                outcomes,
                [if route.is_some() { "ok" } else { "none" }],
                "an answer is a discovery; a ceiling that bounds nothing is none: ceiling {ceiling}, stated {stated:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_pinned_context_that_is_not_a_positive_whole_number_pins_nothing() {
        // `num_ctx abc` is no context, and neither is `num_ctx 0`; with
        // no loaded entry and no listing figure left to ask, the server
        // has no answer.
        for parameters in [
            r#"{"parameters":"num_predict 5\nnum_ctx abc\n"}"#,
            r#"{"parameters":"num_ctx 0\n"}"#,
        ] {
            let (port, _) = serve_bodies(vec![miss(), parameters.to_string(), miss(), miss()]);
            let config = probe_config(ApiType::Ollama);
            assert_eq!(
                probe_context_window(
                    &config,
                    &format!("http://127.0.0.1:{port}/v1"),
                    "test-model"
                )
                .await,
                None,
                "an unreadable pin is no pin; the questions after it decide: {parameters}"
            );
        }
    }
    /// Bind an ephemeral port and never accept a connection on it: the
    /// dead-tunnel shape, where every question connects and then waits.
    /// The listener is the caller's to keep alive for the probe's run.
    fn bind_silent() -> std::net::TcpListener {
        std::net::TcpListener::bind("127.0.0.1:0").expect("ephemeral bind")
    }

    #[tokio::test]
    async fn a_server_that_accepts_and_never_answers_costs_one_wait_not_four() {
        // Four questions to an endpoint that connects and never
        // answers: the deadline bounds the sequence as a whole, so the
        // probe is back within one wait with no answer — a bound per
        // question would spend four, and runner construction pays it.
        let listener = bind_silent();
        let port = listener
            .local_addr()
            .expect("bound socket has an address")
            .port();
        let config = probe_config(ApiType::Ollama);
        let root = format!("http://127.0.0.1:{port}");
        let deadline = Duration::from_millis(300);
        let started = std::time::Instant::now();
        let answer = probe_within(&config, &root, "endpoint-only", deadline).await;
        let elapsed = started.elapsed();
        assert_eq!(
            answer, None,
            "an endpoint with no answers leaves the window to the caller"
        );
        assert!(
            elapsed < deadline * 3,
            "the sequence costs one wait, not one per question: took {elapsed:?} under a \
             {deadline:?} deadline"
        );
    }
}
