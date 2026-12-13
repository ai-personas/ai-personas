use ai_personas::{
    neural::{
        context::{request_for_mode, Snapshot},
        store::{self, Store as NeuralStore},
        tools as neural_tools,
    },
    persona_model::FeatureContract,
    provider::{
        AccessMode, AccountBindingReference, CapabilityEvidence, Cancellation,
        ColabCliCredentialSource, CompletionDisposition, Credential, CredentialBundle,
        CredentialReference, CredentialSource, DirectProvider, DirectSettings, Failure, HttpBody,
        HttpRequest, HttpResponse, HttpTransport, LocalLlmCredentialSource, ModelProvider,
        ProviderRequest, Secret, SecretReference, SystemClock, json_object_schema,
    },
};
use futures_util::future::BoxFuture;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex},
};

#[derive(Clone, Debug)]
struct ChunkReplyObservation {
    /// Number of SSE chunks already consumed by `DirectProvider` before this `HttpBody::read` call.
    chunks_consumed: usize,
    /// True when the final SSE frame in `chunks` has NOT yet been yielded by `HttpBody::read`.
    before_final_sse_event: bool,
    /// Bytes recorded on `Cancellation::stream_bytes()` at this read boundary.
    stream_bytes: u64,
    /// Snapshot of `cancel.public_reply_since(0)` sampled mid-stream inside `HttpBody::read`.
    reply_snapshot: Option<(u64, Option<(String, bool)>)>,
}

struct ObservingStreamBody {
    chunks: Arc<Vec<Vec<u8>>>,
    idx: usize,
    cancel: Cancellation,
    observations: Arc<Mutex<Vec<ChunkReplyObservation>>>,
}

impl HttpBody for ObservingStreamBody {
    fn read(&mut self) -> BoxFuture<'_, Result<Option<Vec<u8>>, Failure>> {
        let total_chunks = self.chunks.len();
        let snapshot = ChunkReplyObservation {
            chunks_consumed: self.idx,
            before_final_sse_event: self.idx < total_chunks,
            stream_bytes: self.cancel.stream_bytes(),
            reply_snapshot: self.cancel.public_reply_since(0),
        };
        self.observations
            .lock()
            .expect("observations mutex")
            .push(snapshot);

        let next = if self.idx < total_chunks {
            let bytes = self.chunks[self.idx].clone();
            self.idx += 1;
            Some(bytes)
        } else {
            None
        };
        Box::pin(async move { Ok(next) })
    }
}

struct ObservingStreamTransport {
    chunks: Arc<Vec<Vec<u8>>>,
    cancel: Cancellation,
    observations: Arc<Mutex<Vec<ChunkReplyObservation>>>,
    captured_requests: Mutex<Vec<(AccessMode, Vec<u8>, Option<String>)>>,
}

impl ObservingStreamTransport {
    fn new(chunks: Vec<Vec<u8>>, cancel: Cancellation) -> (Arc<Self>, Arc<Mutex<Vec<ChunkReplyObservation>>>) {
        let observations = Arc::new(Mutex::new(Vec::new()));
        let transport = Arc::new(Self {
            chunks: Arc::new(chunks),
            cancel,
            observations: Arc::clone(&observations),
            captured_requests: Mutex::new(Vec::new()),
        });
        (transport, observations)
    }

    fn take_single_request(&self) -> (AccessMode, Vec<u8>, Option<String>) {
        let mut reqs = self.captured_requests.lock().expect("requests mutex");
        assert_eq!(reqs.len(), 1, "expected exactly one HTTP POST dispatch");
        reqs.remove(0)
    }
}

impl HttpTransport for ObservingStreamTransport {
    fn post(&self, request: HttpRequest) -> BoxFuture<'_, Result<HttpResponse, Failure>> {
        self.captured_requests
            .lock()
            .expect("requests mutex")
            .push((request.mode, request.body, request.endpoint_override));
        let chunks = Arc::clone(&self.chunks);
        let cancel = self.cancel.clone();
        let observations = Arc::clone(&self.observations);
        Box::pin(async move {
            Ok(HttpResponse {
                status: 200,
                is_unencoded_sse: true,
                rate_limit: None,
                body: Box::new(ObservingStreamBody {
                    chunks,
                    idx: 0,
                    cancel,
                    observations,
                }),
            })
        })
    }
}

struct StaticApiKeyCredentialSource {
    expected_key_env: &'static str,
    expected_account_env: &'static str,
    api_key: &'static str,
    account_binding: &'static str,
}

impl CredentialSource for StaticApiKeyCredentialSource {
    fn load(
        &self,
        reference: &CredentialReference,
        evidence_account: &SecretReference,
    ) -> Result<CredentialBundle, Failure> {
        match reference {
            CredentialReference::ApiKey {
                key_env,
                account_env,
            } if key_env.env == self.expected_key_env
                && account_env.env == self.expected_account_env
                && evidence_account.env == self.expected_account_env =>
            {
                Ok(CredentialBundle {
                    credential: Credential::ApiKey {
                        key: Secret::new(self.api_key.to_owned()),
                        account: Secret::new(self.account_binding.to_owned()),
                    },
                    evidence_account: Secret::new(self.account_binding.to_owned()),
                })
            }
            _ => Err(Failure::Configuration),
        }
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn build_local_or_colab_provider(
    mode: AccessMode,
    transport: Arc<dyn HttpTransport>,
) -> (DirectSettings, DirectProvider) {
    match mode {
        AccessMode::ColabCli => {
            let endpoint = "http://127.0.0.1:18081/v1";
            let settings =
                DirectSettings::colab_cli(endpoint, "Qwen/Qwen3-14B-AWQ", "medium")
                    .expect("valid colab_cli DirectSettings");
            let provider = DirectProvider::new(
                settings.clone(),
                Arc::new(ColabCliCredentialSource::new(endpoint)),
                transport,
                Arc::new(SystemClock),
            )
            .expect("valid colab_cli DirectProvider");
            (settings, provider)
        }
        AccessMode::LocalLlm => {
            let endpoint = "http://127.0.0.1:18080/v1";
            let settings =
                DirectSettings::local_llm(endpoint, "Qwen3-14B-Q4_K_M.gguf", "medium")
                    .expect("valid local_llm DirectSettings");
            let provider = DirectProvider::new(
                settings.clone(),
                Arc::new(LocalLlmCredentialSource::new(endpoint)),
                transport,
                Arc::new(SystemClock),
            )
            .expect("valid local_llm DirectProvider");
            (settings, provider)
        }
        other => panic!("unexpected chat completions mode: {other:?}"),
    }
}

fn build_chat_completions_sse_frames(
    model: &str,
    reasoning_deltas: &[&str],
    content_pieces: &[String],
) -> Vec<Vec<u8>> {
    let mut frames = Vec::with_capacity(reasoning_deltas.len() + content_pieces.len() + 2);
    for r_piece in reasoning_deltas {
        let ev = json!({
            "id": "chatcmpl-live-audit-01",
            "object": "chat.completion.chunk",
            "model": model,
            "choices": [{
                "index": 0,
                "delta": { "reasoning_content": r_piece },
                "finish_reason": Value::Null
            }]
        });
        frames.push(format!("data: {ev}\n\n").into_bytes());
    }

    for piece in content_pieces {
        let ev = json!({
            "id": "chatcmpl-live-audit-01",
            "object": "chat.completion.chunk",
            "model": model,
            "choices": [{
                "index": 0,
                "delta": { "content": piece },
                "finish_reason": Value::Null
            }]
        });
        frames.push(format!("data: {ev}\n\n").into_bytes());
    }

    let completion_tokens = (reasoning_deltas.len() + content_pieces.len()) as u64;
    let stop_ev = json!({
        "id": "chatcmpl-live-audit-01",
        "object": "chat.completion.chunk",
        "model": model,
        "choices": [{
            "index": 0,
            "delta": {},
            "finish_reason": "stop"
        }],
        "usage": {
            "prompt_tokens": 512,
            "completion_tokens": completion_tokens,
            "total_tokens": 512 + completion_tokens
        }
    });
    frames.push(format!("data: {stop_ev}\n\n").into_bytes());
    frames.push(b"data: [DONE]\n\n".to_vec());
    frames
}

fn make_snapshot_for_live_test(contract_digest: &str, invocation_id: &str) -> Snapshot {
    let tool_names: Vec<String> = neural_tools::NAMES
        .iter()
        .take(6)
        .map(|(name, _)| (*name).to_owned())
        .collect();
    let tool_descs: Vec<Value> = tool_names
        .iter()
        .filter_map(|name| neural_tools::describe(name).ok())
        .collect();
    let data = json!({
        "work": {
            "reference": "work:live-stream-audit@1",
            "phase": "open",
            "title": "Live Reply Streaming Verification",
            "brief": "Verify causal schema property ordering and incremental mid-stream PublicReply projection."
        },
        "participation": {
            "reference": "participation:persona-live@1",
            "accepted": true
        },
        "baseline_character": {
            "contract": FeatureContract::standard().digest().expect("feature contract digest"),
            "axes": [
                {"axis": "axis_0", "weight": 0.5, "notes": "precise verification"}
            ]
        },
        "available_tools": tool_descs,
        "peers": [],
        "outcomes": [],
        "new_events": [
            {
                "seq": 2,
                "kind": "user_message",
                "actor": "user",
                "experience": "experience:event-2@1",
                "text": "Run the multi-rail sweep and send a live status update."
            }
        ],
        "now_unix": 1_765_560_100_i64,
        "invocation": invocation_id
    });
    let data_order: Vec<String> = data
        .as_object()
        .expect("snapshot data object")
        .keys()
        .cloned()
        .collect();

    Snapshot {
        contract_object: contract_digest.to_owned(),
        invocation: invocation_id.to_owned(),
        persona_revision: 1,
        participation_revision: 1,
        work: "live-stream-audit".into(),
        actor: "persona-live".into(),
        epoch: 1,
        model: Some("model-pkg-live-001".into()),
        cursor: 1,
        observation_through: Some(2),
        data,
        data_order,
        development_version: 20,
        supplied_references: vec![
            "work:live-stream-audit@1".into(),
            "experience:event-2@1".into(),
        ],
        tool_names,
        image_blobs: Vec::new(),
    }
}

fn plain_prompt_request(invocation_id: &str) -> ProviderRequest {
    let prefix = "Return exactly one DecisionV4 JSON object matching the invocation.\n";
    let prompt = format!(
        "{prefix}Invocation: {invocation_id}\nUser message: Report live verification status."
    );
    ProviderRequest {
        prompt,
        reusable_prefix_bytes: Some(prefix.len()),
        stable_user_prefix_bytes: None,
        input_history: None,
        images: Vec::new(),
        output_schema: json_object_schema(),
        invocation_id: invocation_id.to_owned(),
    }
}

#[tokio::test]
async fn colab_and_local_llm_plain_json_streams_early_reply_before_500_operation_tokens() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let nstore = NeuralStore::create(tmp.path(), |tx| {
        let contract = "You are an autonomous persona. Emit one DecisionV4 JSON object.\n";
        let digest = store::put_bytes(tx, "text/plain", contract.as_bytes())?;
        tx.execute("INSERT INTO metadata VALUES('live_contract', ?1)", [digest])?;
        Ok(())
    })
    .expect("create neural store");
    let contract_digest: String = nstore
        .db
        .query_row(
            "SELECT value FROM metadata WHERE key='live_contract'",
            [],
            |row| row.get(0),
        )
        .expect("contract digest");

    for mode in [AccessMode::ColabCli, AccessMode::LocalLlm] {
        let invocation_id = match mode {
            AccessMode::ColabCli => "inv-plain-colab-500ops",
            AccessMode::LocalLlm => "inv-plain-localllm-500ops",
            _ => unreachable!(),
        };
        let snapshot = make_snapshot_for_live_test(&contract_digest, invocation_id);
        let request =
            request_for_mode(&nstore.db, &snapshot, Some(mode)).expect("request_for_mode");

        let expected_reply = "Early live reply visible before 500 operation tokens finish!";
        let mut pieces: Vec<String> = vec![
            format!("{{\"version\":4,\"invocation\":\"{invocation_id}\","),
            "\"work\":{\"status\":\"continuing\",\"reason\":\"running 500-token op plan\"},".into(),
            "\"reply\":\"Early live reply ".into(),
            "visible before 500 ".into(),
            "operation tokens finish!\",".into(),
            "\"operations\":[{\"tool\":\"workspace_write\",\"args\":{\"path\":\"notes.md\",\"body\":\""
                .into(),
        ];
        let reply_complete_after_chunk = pieces.len() - 1;
        for tok_idx in 0..520 {
            pieces.push(format!("op_tok_{tok_idx:04} "));
        }
        pieces.push(
            "\"}}],\"next_context\":{\"references\":[],\"reason\":\"keep\"},\"continuation\":{\"kind\":\"wait\",\"on_events\":[\"user_message\"],\"wake_at_unix\":null}}"
                .into(),
        );

        let model_name = match mode {
            AccessMode::ColabCli => "Qwen/Qwen3-14B-AWQ",
            AccessMode::LocalLlm => "Qwen3-14B-Q4_K_M.gguf",
            _ => unreachable!(),
        };
        let frames = build_chat_completions_sse_frames(model_name, &[], &pieces);
        let total_frames = frames.len();
        assert!(
            total_frames > 525,
            "expected >525 SSE frames, got {total_frames}"
        );

        let cancel = Cancellation::with_public_reply(invocation_id);
        let (transport, observations) = ObservingStreamTransport::new(frames, cancel.clone());
        let (settings, provider) = build_local_or_colab_provider(mode, transport.clone());

        let prepared = provider.prepare(request).expect("prepare");
        let audit = prepared.audit().clone();
        let output = prepared
            .dispatch(cancel)
            .await
            .expect("dispatch should succeed")
            .bound_to(&audit, &provider.intent())
            .expect("bound_to should verify");

        assert_eq!(output.disposition, CompletionDisposition::Ready);
        assert!(output.attempt.response_completed);
        assert!(output.attempt.stream_eof);

        // Verify the causal GBNF schema serialized in the wire body orders `"reply"` before `"operations"`.
        let (wire_mode, wire_body, wire_override) = transport.take_single_request();
        assert_eq!(wire_mode, mode);
        assert_eq!(wire_override, settings.endpoint_url);
        assert_eq!(sha256_hex(&wire_body), audit.request_sha256);
        let wire_str = std::str::from_utf8(&wire_body).expect("utf-8 wire body");
        let schema_idx = wire_str
            .find("\"json_schema\"")
            .expect("wire body contains json_schema");
        let schema_tail = &wire_str[schema_idx..];
        let reply_prop_pos = schema_tail
            .find("\"reply\":{")
            .expect("schema contains reply property");
        let operations_prop_pos = schema_tail
            .find("\"operations\":{")
            .expect("schema contains operations property");
        assert!(
            reply_prop_pos < operations_prop_pos,
            "causal GBNF schema must serialize `reply` before `operations` ({reply_prop_pos} vs {operations_prop_pos})"
        );

        let recorded = observations.lock().expect("observations").clone();
        // Partial prefix must appear mid-string even before `"reply"` closes.
        let partial_obs = recorded
            .iter()
            .find(|obs| {
                obs.before_final_sse_event
                    && obs
                        .reply_snapshot
                        .as_ref()
                        .and_then(|(_, r)| r.as_ref())
                        .is_some_and(|(text, _)| text == "Early live reply ")
            })
            .expect("must observe partial live reply mid-string inside HttpBody::read");
        assert!(partial_obs.chunks_consumed < reply_complete_after_chunk);
        assert!(partial_obs.stream_bytes > 0);

        // Full `"reply"` must be visible mid-stream with >500 operation chunks still remaining before `[DONE]`.
        let full_early_obs = recorded
            .iter()
            .find(|obs| {
                obs.before_final_sse_event
                    && obs
                        .reply_snapshot
                        .as_ref()
                        .and_then(|(_, r)| r.as_ref())
                        .is_some_and(|(text, truncated)| text == expected_reply && !truncated)
            })
            .expect("must observe full live reply mid-stream inside HttpBody::read");
        let remaining_frames = total_frames - full_early_obs.chunks_consumed;
        assert!(
            remaining_frames > 500,
            "full live reply should appear with >500 SSE frames still in flight, but only {remaining_frames} remained"
        );

        let parsed: Value =
            serde_json::from_str(&output.response).expect("normalized valid JSON output");
        assert_eq!(parsed["version"], 4);
        assert_eq!(parsed["invocation"], invocation_id);
        assert_eq!(parsed["reply"], expected_reply);
    }
}

#[tokio::test]
async fn colab_and_local_llm_think_prefix_never_leaks_and_streams_visible_reply_mid_stream() {
    for mode in [AccessMode::ColabCli, AccessMode::LocalLlm] {
        let invocation_id = match mode {
            AccessMode::ColabCli => "inv-think-colab-01",
            AccessMode::LocalLlm => "inv-think-localllm-01",
            _ => unreachable!(),
        };
        let model_name = match mode {
            AccessMode::ColabCli => "Qwen/Qwen3-14B-AWQ",
            AccessMode::LocalLlm => "Qwen3-14B-Q4_K_M.gguf",
            _ => unreachable!(),
        };

        // Split `<think>` and `</think>` across chunk boundaries and embed a decoy JSON inside `<think>`
        // to prove unclosed/closed reasoning NEVER leaks into `public_reply_since`.
        let pieces: Vec<String> = vec![
            "<thi".into(),
            "nk>hidden internal reasoning".into(),
            " SECRET_THINK_MARKER_991 {\"version\":4,\"invocation\":\"".into(),
            format!("{invocation_id}\",\"reply\":\"DECOY_HIDDEN_REPLY\"}}"),
            "</thi".into(),
            "nk>\n".into(),
            format!("{{\"version\":4,\"invocation\":\"{invocation_id}\","),
            "\"reply\":\"Visible ".into(),
            "live reply!\",".into(),
            "\"work\":{\"status\":\"continuing\",\"reason\":\"post-think execution\"},".into(),
            "\"operations\":[{\"tool\":\"workspace_read\",\"args\":{\"path\":\"spec.toml\"}}],".into(),
            "\"next_context\":{\"references\":[],\"reason\":\"keep\"},".into(),
            "\"continuation\":{\"kind\":\"wait\",\"on_events\":[\"user_message\"],\"wake_at_unix\":null}}"
                .into(),
        ];
        let reasoning_deltas = ["PRIVATE_REASONING_CHANNEL_777"];
        let frames = build_chat_completions_sse_frames(model_name, &reasoning_deltas, &pieces);
        let stop_frame_index = frames.len() - 2; // index of `finish_reason: "stop"`, before `[DONE]`

        let cancel = Cancellation::with_public_reply(invocation_id);
        let (transport, observations) = ObservingStreamTransport::new(frames, cancel.clone());
        let (_settings, provider) = build_local_or_colab_provider(mode, transport);

        let prepared = provider
            .prepare(plain_prompt_request(invocation_id))
            .expect("prepare");
        let audit = prepared.audit().clone();
        let output = prepared
            .dispatch(cancel)
            .await
            .expect("dispatch should succeed")
            .bound_to(&audit, &provider.intent())
            .expect("bound_to should verify");

        assert_eq!(output.disposition, CompletionDisposition::Ready);

        let recorded = observations.lock().expect("observations").clone();
        let mut saw_partial_visible = false;
        let mut earliest_full_visible_chunk = None;

        for obs in &recorded {
            // 1 reasoning chunk + 6 `<think>...</think>\n` chunks = 7 chunks before `{` arrives.
            if obs.chunks_consumed <= 7 {
                assert!(
                    obs.reply_snapshot.is_none(),
                    "public_reply_since(0) must remain None while inside <think> block (chunk {}): {:?}",
                    obs.chunks_consumed,
                    obs.reply_snapshot
                );
            }
            if let Some((rev, Some((ref text, truncated)))) = obs.reply_snapshot {
                assert!(rev > 0);
                assert!(!truncated);
                for forbidden in [
                    "hidden internal reasoning",
                    "SECRET_THINK_MARKER_991",
                    "DECOY_HIDDEN_REPLY",
                    "PRIVATE_REASONING_CHANNEL_777",
                    "<think",
                    "</think",
                ] {
                    assert!(
                        !text.contains(forbidden),
                        "hidden reasoning token `{forbidden}` leaked into public_reply_since: {text:?}"
                    );
                }
                if text == "Visible " && obs.chunks_consumed < stop_frame_index {
                    saw_partial_visible = true;
                }
                if text == "Visible live reply!" && earliest_full_visible_chunk.is_none() {
                    earliest_full_visible_chunk = Some(obs.chunks_consumed);
                }
            }
        }

        assert!(
            saw_partial_visible,
            "expected partial mid-stream `Visible ` excerpt before final SSE frames"
        );
        let full_chunk =
            earliest_full_visible_chunk.expect("expected `Visible live reply!` mid-stream");
        assert!(
            full_chunk < stop_frame_index,
            "`Visible live reply!` must appear mid-stream before finish_reason=stop (observed at chunk {full_chunk}, stop frame at {stop_frame_index})"
        );

        assert!(
            output.response.starts_with('{') && output.response.ends_with('}'),
            "completed response must strip <think>...</think>, got: {}",
            output.response
        );
        assert!(!output.response.contains("hidden internal reasoning"));
        let parsed: Value = serde_json::from_str(&output.response).expect("clean JSON response");
        assert_eq!(parsed["reply"], "Visible live reply!");
    }
}

#[tokio::test]
async fn colab_and_local_llm_fenced_json_streams_live_reply_and_survives_closing_fence() {
    for mode in [AccessMode::ColabCli, AccessMode::LocalLlm] {
        let invocation_id = match mode {
            AccessMode::ColabCli => "inv-fenced-colab-01",
            AccessMode::LocalLlm => "inv-fenced-localllm-01",
            _ => unreachable!(),
        };
        let model_name = match mode {
            AccessMode::ColabCli => "Qwen/Qwen3-14B-AWQ",
            AccessMode::LocalLlm => "Qwen3-14B-Q4_K_M.gguf",
            _ => unreachable!(),
        };

        let pieces: Vec<String> = vec![
            "```".into(),
            "json\n".into(),
            format!("{{\"version\":4,\"invocation\":\"{invocation_id}\","),
            "\"reply\":\"Fenced ".into(),
            "live reply!\",".into(),
            "\"work\":{\"status\":\"continuing\",\"reason\":\"markdown fenced carrier\"},".into(),
            "\"operations\":[{\"tool\":\"workspace_list\",\"args\":{}}],".into(),
            "\"next_context\":{\"references\":[],\"reason\":\"keep\"},".into(),
            "\"continuation\":{\"kind\":\"wait\",\"on_events\":[\"user_message\"],\"wake_at_unix\":null}}"
                .into(),
            "\n```".into(),
        ];
        let closing_fence_chunk_consumed = pieces.len(); // after `\n```` is pushed, before `finish_reason: "stop"` and `[DONE]`
        let stop_frame_index = pieces.len(); // `frames[pieces.len()]` is `finish_reason: "stop"`, `frames[pieces.len() + 1]` is `[DONE]`
        let frames = build_chat_completions_sse_frames(model_name, &[], &pieces);

        let cancel = Cancellation::with_public_reply(invocation_id);
        let (transport, observations) = ObservingStreamTransport::new(frames, cancel.clone());
        let (_settings, provider) = build_local_or_colab_provider(mode, transport);

        let prepared = provider
            .prepare(plain_prompt_request(invocation_id))
            .expect("prepare");
        let audit = prepared.audit().clone();
        let output = prepared
            .dispatch(cancel)
            .await
            .expect("dispatch should succeed")
            .bound_to(&audit, &provider.intent())
            .expect("bound_to should verify");

        assert_eq!(output.disposition, CompletionDisposition::Ready);

        let recorded = observations.lock().expect("observations").clone();
        let mid_stream_obs = recorded
            .iter()
            .find(|obs| {
                obs.chunks_consumed < stop_frame_index
                    && obs
                        .reply_snapshot
                        .as_ref()
                        .and_then(|(_, r)| r.as_ref())
                        .is_some_and(|(text, truncated)| text == "Fenced live reply!" && !truncated)
            })
            .expect("must observe `Fenced live reply!` mid-stream before closing fence and stop frame");
        assert!(
            mid_stream_obs.chunks_consumed <= 5,
            "expected live reply right after chunk 5, got {}",
            mid_stream_obs.chunks_consumed
        );

        // Verify trailing `\n```` closing fence does NOT invalidate/withdraw the live reply prior to `[DONE]`.
        let after_closing_fence = recorded
            .iter()
            .find(|obs| obs.chunks_consumed == closing_fence_chunk_consumed)
            .expect("observation immediately after closing markdown fence");
        assert!(after_closing_fence.before_final_sse_event);
        assert_eq!(
            after_closing_fence
                .reply_snapshot
                .as_ref()
                .and_then(|(_, r)| r.as_ref())
                .map(|(t, trunc)| (t.as_str(), *trunc)),
            Some(("Fenced live reply!", false)),
            "closing ``` fence must not withdraw or invalidate live PublicReply"
        );

        assert!(
            output.response.starts_with('{') && output.response.ends_with('}'),
            "fenced response must normalize to raw JSON object, got: {}",
            output.response
        );
        let parsed: Value = serde_json::from_str(&output.response).expect("valid JSON");
        assert_eq!(parsed["reply"], "Fenced live reply!");
    }
}

#[tokio::test]
async fn anthropic_messages_tool_use_submit_decision_streams_live_reply_mid_stream() {
    let invocation_id = "inv-anthropic-submit-decision-01";
    let model = "claude-sonnet-4-6";
    let account_binding = "acct-anthropic-live-audit";

    let settings = DirectSettings {
        mode: AccessMode::AnthropicApiKey,
        model: model.into(),
        effort: "medium".into(),
        max_output_tokens: Some(4096),
        endpoint_url: None,
        credentials: CredentialReference::ApiKey {
            key_env: SecretReference {
                env: "PERSONAS_ANTHROPIC_API_KEY".into(),
            },
            account_env: SecretReference {
                env: "PERSONAS_ANTHROPIC_BINDING".into(),
            },
        },
        evidence: CapabilityEvidence {
            mode: AccessMode::AnthropicApiKey,
            model: model.into(),
            efforts: BTreeSet::from(["medium".to_owned()]),
            account_env: AccountBindingReference::Environment(SecretReference {
                env: "PERSONAS_ANTHROPIC_BINDING".into(),
            }),
            account_sha256: sha256_hex(account_binding.as_bytes()),
            transport_profile: AccessMode::AnthropicApiKey.profile().into(),
            catalog_evidence_sha256: None,
            structured_output_evidence_sha256: None,
        },
    };
    settings.validate().expect("valid Anthropic DirectSettings");

    let sse_event = |event_name: &str, payload: Value| -> Vec<u8> {
        format!("event: {event_name}\ndata: {payload}\n\n").into_bytes()
    };

    let json_deltas = [
        format!("{{\"version\":4,\"invocation\":\"{invocation_id}\","),
        "\"reply\":\"Anthropic ".to_owned(),
        "mid-stream tool reply!\",".to_owned(),
        "\"work\":{\"status\":\"continuing\",\"reason\":\"streaming input_json_delta\"},".to_owned(),
        "\"operations\":[{\"tool\":\"workspace_read\",\"args\":{\"path\":\"Cargo.toml\"}}],".to_owned(),
        "\"next_context\":{\"references\":[],\"reason\":\"keep\"},".to_owned(),
        "\"continuation\":{\"kind\":\"wait\",\"on_events\":[\"user_message\"],\"wake_at_unix\":null}}"
            .to_owned(),
    ];

    let mut frames: Vec<Vec<u8>> = Vec::new();
    frames.push(sse_event(
        "message_start",
        json!({
            "type": "message_start",
            "message": {
                "id": "msg_01LiveAuditAnthropic",
                "type": "message",
                "role": "assistant",
                "model": model,
                "content": [],
                "stop_reason": Value::Null,
                "stop_sequence": Value::Null,
                "usage": {
                    "input_tokens": 180,
                    "cache_read_input_tokens": 20,
                    "output_tokens": 1
                }
            }
        }),
    ));
    // Index 0: Anthropic thinking block (must never leak into `public_reply_since`).
    frames.push(sse_event(
        "content_block_start",
        json!({
            "type": "content_block_start",
            "index": 0,
            "content_block": {
                "type": "thinking",
                "thinking": ""
            }
        }),
    ));
    frames.push(sse_event(
        "content_block_delta",
        json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": {
                "type": "thinking_delta",
                "thinking": "HIDDEN_ANTHROPIC_THINKING_BLOCK_314"
            }
        }),
    ));
    frames.push(sse_event(
        "content_block_delta",
        json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": {
                "type": "signature_delta",
                "signature": "sig_live_audit_01"
            }
        }),
    ));
    frames.push(sse_event(
        "content_block_stop",
        json!({
            "type": "content_block_stop",
            "index": 0
        }),
    ));
    // Index 1: `submit_decision` tool_use carrier with chunked `input_json_delta`.
    frames.push(sse_event(
        "content_block_start",
        json!({
            "type": "content_block_start",
            "index": 1,
            "content_block": {
                "type": "tool_use",
                "id": "toolu_01SubmitDecisionLive",
                "name": "submit_decision",
                "input": {}
            }
        }),
    ));
    for piece in &json_deltas {
        frames.push(sse_event(
            "content_block_delta",
            json!({
                "type": "content_block_delta",
                "index": 1,
                "delta": {
                    "type": "input_json_delta",
                    "partial_json": piece
                }
            }),
        ));
    }
    let tool_block_stop_frame_idx = frames.len();
    frames.push(sse_event(
        "content_block_stop",
        json!({
            "type": "content_block_stop",
            "index": 1
        }),
    ));
    frames.push(sse_event(
        "message_delta",
        json!({
            "type": "message_delta",
            "delta": {
                "stop_reason": "tool_use",
                "stop_sequence": Value::Null
            },
            "usage": {
                "output_tokens": 94
            }
        }),
    ));
    frames.push(sse_event(
        "message_stop",
        json!({
            "type": "message_stop"
        }),
    ));

    let cancel = Cancellation::with_public_reply(invocation_id);
    let (transport, observations) = ObservingStreamTransport::new(frames, cancel.clone());
    let cred_source = Arc::new(StaticApiKeyCredentialSource {
        expected_key_env: "PERSONAS_ANTHROPIC_API_KEY",
        expected_account_env: "PERSONAS_ANTHROPIC_BINDING",
        api_key: "sk-ant-api03-live-audit-key-0123456789",
        account_binding,
    });
    let provider = DirectProvider::new(settings, cred_source, transport.clone(), Arc::new(SystemClock))
        .expect("Anthropic DirectProvider");

    let prepared = provider
        .prepare(plain_prompt_request(invocation_id))
        .expect("prepare Anthropic call");
    let audit = prepared.audit().clone();
    let output = prepared
        .dispatch(cancel)
        .await
        .expect("Anthropic dispatch should succeed")
        .bound_to(&audit, &provider.intent())
        .expect("Anthropic bound_to should verify");

    assert_eq!(output.disposition, CompletionDisposition::Ready);
    assert_eq!(output.usage.input_tokens, Some(200));
    assert_eq!(output.usage.cached_input_tokens, Some(20));
    assert_eq!(output.usage.output_tokens, Some(94));
    assert_eq!(output.usage.total_tokens, Some(294));

    let (wire_mode, wire_body, wire_override) = transport.take_single_request();
    assert_eq!(wire_mode, AccessMode::AnthropicApiKey);
    assert!(wire_override.is_none());
    let wire_json: Value = serde_json::from_slice(&wire_body).expect("Anthropic request JSON");
    assert_eq!(wire_json["tool_choice"]["name"], "submit_decision");

    let recorded = observations.lock().expect("observations").clone();
    let mut saw_partial = false;
    let mut earliest_full_chunk = None;
    for obs in &recorded {
        if let Some((rev, Some((ref text, truncated)))) = obs.reply_snapshot {
            assert!(rev > 0);
            assert!(!truncated);
            assert!(
                !text.contains("HIDDEN_ANTHROPIC_THINKING_BLOCK_314"),
                "thinking block leaked into Anthropic live reply: {text:?}"
            );
            if text == "Anthropic " && obs.chunks_consumed < tool_block_stop_frame_idx {
                saw_partial = true;
            }
            if text == "Anthropic mid-stream tool reply!" && earliest_full_chunk.is_none() {
                earliest_full_chunk = Some(obs.chunks_consumed);
            }
        }
    }

    assert!(
        saw_partial,
        "must observe partial `Anthropic ` reply during input_json_delta before content_block_stop"
    );
    let full_at = earliest_full_chunk.expect("must observe full Anthropic live reply mid-stream");
    assert!(
        full_at < tool_block_stop_frame_idx,
        "full Anthropic live reply must appear before content_block_stop/message_delta/message_stop ({full_at} vs {tool_block_stop_frame_idx})"
    );

    let parsed: Value = serde_json::from_str(&output.response).expect("Anthropic tool input JSON");
    assert_eq!(parsed["version"], 4);
    assert_eq!(parsed["invocation"], invocation_id);
    assert_eq!(parsed["reply"], "Anthropic mid-stream tool reply!");
}

#[tokio::test]
async fn openrouter_responses_unphased_message_streams_live_reply_mid_stream() {
    let invocation_id = "inv-openrouter-unphased-msg-01";
    let model = "openai/gpt-5.4";
    let account_binding = "acct-openrouter-live-audit";

    let settings = DirectSettings {
        mode: AccessMode::OpenRouterApiKey,
        model: model.into(),
        effort: "medium".into(),
        max_output_tokens: Some(4096),
        endpoint_url: None,
        credentials: CredentialReference::ApiKey {
            key_env: SecretReference {
                env: "PERSONAS_OPENROUTER_API_KEY".into(),
            },
            account_env: SecretReference {
                env: "PERSONAS_OPENROUTER_BINDING".into(),
            },
        },
        evidence: CapabilityEvidence {
            mode: AccessMode::OpenRouterApiKey,
            model: model.into(),
            efforts: BTreeSet::from(["medium".to_owned()]),
            account_env: AccountBindingReference::Environment(SecretReference {
                env: "PERSONAS_OPENROUTER_BINDING".into(),
            }),
            account_sha256: sha256_hex(account_binding.as_bytes()),
            transport_profile: AccessMode::OpenRouterApiKey.profile().into(),
            catalog_evidence_sha256: None,
            structured_output_evidence_sha256: None,
        },
    };
    settings.validate().expect("valid OpenRouter DirectSettings");

    let text_deltas = [
        format!("{{\"version\":4,\"invocation\":\"{invocation_id}\","),
        "\"reply\":\"OpenRouter ".to_owned(),
        "unphased live reply!\",".to_owned(),
        "\"work\":{\"status\":\"continuing\",\"reason\":\"streaming response.output_text.delta\"},"
            .to_owned(),
        "\"operations\":[{\"tool\":\"workspace_list\",\"args\":{}}],".to_owned(),
        "\"next_context\":{\"references\":[],\"reason\":\"keep\"},".to_owned(),
        "\"continuation\":{\"kind\":\"wait\",\"on_events\":[\"user_message\"],\"wake_at_unix\":null}}"
            .to_owned(),
    ];
    let full_text: String = text_deltas.concat();

    let mut seq: u64 = 0;
    let mut push_sse = |frames: &mut Vec<Vec<u8>>, event_name: &str, mut body: Value| {
        body["sequence_number"] = json!(seq);
        seq += 1;
        frames.push(format!("event: {event_name}\ndata: {body}\n\n").into_bytes());
    };

    let mut frames: Vec<Vec<u8>> = Vec::new();
    push_sse(
        &mut frames,
        "response.created",
        json!({
            "type": "response.created",
            "response": {
                "id": "resp_or_live_01",
                "model": model,
                "status": "in_progress",
                "reasoning": { "effort": "medium" },
                "output": []
            }
        }),
    );
    push_sse(
        &mut frames,
        "response.in_progress",
        json!({
            "type": "response.in_progress",
            "response": {
                "id": "resp_or_live_01",
                "model": model,
                "status": "in_progress",
                "reasoning": { "effort": "medium" },
                "output": []
            }
        }),
    );
    // Output index 0: reasoning item (must not prevent or leak into unphased message PublicReply).
    push_sse(
        &mut frames,
        "response.output_item.added",
        json!({
            "type": "response.output_item.added",
            "output_index": 0,
            "item": {
                "id": "rs_or_01",
                "type": "reasoning",
                "status": "in_progress",
                "summary": []
            }
        }),
    );
    push_sse(
        &mut frames,
        "response.reasoning_text.delta",
        json!({
            "type": "response.reasoning_text.delta",
            "output_index": 0,
            "item_id": "rs_or_01",
            "content_index": 0,
            "delta": "HIDDEN_OPENROUTER_REASONING_902"
        }),
    );
    push_sse(
        &mut frames,
        "response.output_item.done",
        json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "id": "rs_or_01",
                "type": "reasoning",
                "status": "completed",
                "summary": []
            }
        }),
    );
    // Output index 1: unphased `message` item (`phase` intentionally omitted).
    push_sse(
        &mut frames,
        "response.output_item.added",
        json!({
            "type": "response.output_item.added",
            "output_index": 1,
            "item": {
                "id": "msg_or_01",
                "type": "message",
                "role": "assistant",
                "status": "in_progress",
                "content": []
            }
        }),
    );
    push_sse(
        &mut frames,
        "response.content_part.added",
        json!({
            "type": "response.content_part.added",
            "output_index": 1,
            "item_id": "msg_or_01",
            "content_index": 0,
            "part": {
                "type": "output_text",
                "text": "",
                "annotations": []
            }
        }),
    );
    for delta in &text_deltas {
        push_sse(
            &mut frames,
            "response.output_text.delta",
            json!({
                "type": "response.output_text.delta",
                "output_index": 1,
                "item_id": "msg_or_01",
                "content_index": 0,
                "delta": delta
            }),
        );
    }
    let output_text_done_frame_idx = frames.len();
    push_sse(
        &mut frames,
        "response.output_text.done",
        json!({
            "type": "response.output_text.done",
            "output_index": 1,
            "item_id": "msg_or_01",
            "content_index": 0,
            "text": full_text
        }),
    );
    push_sse(
        &mut frames,
        "response.content_part.done",
        json!({
            "type": "response.content_part.done",
            "output_index": 1,
            "item_id": "msg_or_01",
            "content_index": 0,
            "part": {
                "type": "output_text",
                "text": full_text,
                "annotations": []
            }
        }),
    );
    push_sse(
        &mut frames,
        "response.output_item.done",
        json!({
            "type": "response.output_item.done",
            "output_index": 1,
            "item": {
                "id": "msg_or_01",
                "type": "message",
                "role": "assistant",
                "status": "completed",
                "content": [{
                    "type": "output_text",
                    "text": full_text,
                    "annotations": []
                }]
            }
        }),
    );
    push_sse(
        &mut frames,
        "response.completed",
        json!({
            "type": "response.completed",
            "response": {
                "id": "resp_or_live_01",
                "model": model,
                "status": "completed",
                "reasoning": { "effort": "medium" },
                "output": [
                    {
                        "id": "rs_or_01",
                        "type": "reasoning",
                        "status": "completed",
                        "summary": []
                    },
                    {
                        "id": "msg_or_01",
                        "type": "message",
                        "role": "assistant",
                        "status": "completed",
                        "content": [{
                            "type": "output_text",
                            "text": full_text,
                            "annotations": []
                        }]
                    }
                ],
                "usage": {
                    "input_tokens": 240,
                    "input_tokens_details": { "cached_tokens": 64 },
                    "output_tokens": 110,
                    "output_tokens_details": { "reasoning_tokens": 28 },
                    "total_tokens": 350,
                    "cost": 0.0025
                }
            }
        }),
    );

    let cancel = Cancellation::with_public_reply(invocation_id);
    let (transport, observations) = ObservingStreamTransport::new(frames, cancel.clone());
    let cred_source = Arc::new(StaticApiKeyCredentialSource {
        expected_key_env: "PERSONAS_OPENROUTER_API_KEY",
        expected_account_env: "PERSONAS_OPENROUTER_BINDING",
        api_key: "sk-or-v1-live-audit-key-0123456789abcdef",
        account_binding,
    });
    let provider = DirectProvider::new(settings, cred_source, transport.clone(), Arc::new(SystemClock))
        .expect("OpenRouter DirectProvider");

    let prepared = provider
        .prepare(plain_prompt_request(invocation_id))
        .expect("prepare OpenRouter call");
    let audit = prepared.audit().clone();
    let output = prepared
        .dispatch(cancel)
        .await
        .expect("OpenRouter dispatch should succeed")
        .bound_to(&audit, &provider.intent())
        .expect("OpenRouter bound_to should verify");

    assert_eq!(output.disposition, CompletionDisposition::Ready);
    assert_eq!(output.usage.input_tokens, Some(240));
    assert_eq!(output.usage.cached_input_tokens, Some(64));
    assert_eq!(output.usage.output_tokens, Some(110));
    assert_eq!(output.usage.reasoning_tokens, Some(28));
    assert_eq!(output.usage.total_tokens, Some(350));
    assert_eq!(output.usage.actual_cost_microusd, Some(2500));

    let (wire_mode, wire_body, wire_override) = transport.take_single_request();
    assert_eq!(wire_mode, AccessMode::OpenRouterApiKey);
    assert!(wire_override.is_none());
    assert_eq!(sha256_hex(&wire_body), audit.request_sha256);

    let recorded = observations.lock().expect("observations").clone();
    let mut saw_partial = false;
    let mut earliest_full_chunk = None;
    for obs in &recorded {
        if let Some((rev, Some((ref text, truncated)))) = obs.reply_snapshot {
            assert!(rev > 0);
            assert!(!truncated);
            assert!(
                !text.contains("HIDDEN_OPENROUTER_REASONING_902"),
                "reasoning delta leaked into OpenRouter live reply: {text:?}"
            );
            if text == "OpenRouter " && obs.chunks_consumed < output_text_done_frame_idx {
                saw_partial = true;
            }
            if text == "OpenRouter unphased live reply!" && earliest_full_chunk.is_none() {
                earliest_full_chunk = Some(obs.chunks_consumed);
            }
        }
    }

    assert!(
        saw_partial,
        "must observe partial `OpenRouter ` reply during response.output_text.delta before response.output_text.done"
    );
    let full_at =
        earliest_full_chunk.expect("must observe full OpenRouter unphased live reply mid-stream");
    assert!(
        full_at < output_text_done_frame_idx,
        "full OpenRouter live reply must appear before response.output_text.done/output_item.done/completed ({full_at} vs {output_text_done_frame_idx})"
    );

    let parsed: Value = serde_json::from_str(&output.response).expect("OpenRouter response JSON");
    assert_eq!(parsed["version"], 4);
    assert_eq!(parsed["invocation"], invocation_id);
    assert_eq!(parsed["reply"], "OpenRouter unphased live reply!");
}
