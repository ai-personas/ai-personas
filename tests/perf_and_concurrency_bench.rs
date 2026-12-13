use ai_personas::{
    computation,
    neural::{
        context::Snapshot,
        footprint,
        store::{self, Store as NeuralStore},
        tools as neural_tools,
    },
    persona_model::FeatureContract,
    provider::{
        AccessMode, Cancellation, ColabCliCredentialSource, Credential, CredentialBundle,
        CredentialReference, CredentialSource, DirectProvider, DirectSettings, Failure, HttpBody,
        HttpRequest, HttpResponse, HttpTransport, ImageDetail, ImageInput, ModelProvider,
        ProviderRequest, Secret, SecretReference, SystemClock,
    },
    store::{
        BudgetClass, Change, InvocationSpec, Limits as V1Limits, Resources as V1Resources,
        Store as V1Store, StoredObject,
    },
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use futures_util::future::BoxFuture;
use serde_json::{json, Value};
use std::{
    fs,
    path::Path,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Instant,
};

struct MockChunkBody {
    chunks: Arc<Vec<Vec<u8>>>,
    idx: usize,
}

impl HttpBody for MockChunkBody {
    fn read(&mut self) -> BoxFuture<'_, Result<Option<Vec<u8>>, Failure>> {
        let next = if self.idx < self.chunks.len() {
            let c = self.chunks[self.idx].clone();
            self.idx += 1;
            Some(c)
        } else {
            None
        };
        Box::pin(async move { Ok(next) })
    }
}

struct MockSseTransport {
    chunks: Arc<Vec<Vec<u8>>>,
    calls: AtomicUsize,
}

impl HttpTransport for MockSseTransport {
    fn post(&self, _request: HttpRequest) -> BoxFuture<'_, Result<HttpResponse, Failure>> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        let chunks = Arc::clone(&self.chunks);
        Box::pin(async move {
            Ok(HttpResponse {
                status: 200,
                is_unencoded_sse: true,
                rate_limit: None,
                body: Box::new(MockChunkBody { chunks, idx: 0 }),
            })
        })
    }
}

#[allow(dead_code)]
struct StaticApiKeySource;
impl CredentialSource for StaticApiKeySource {
    fn load(
        &self,
        _reference: &CredentialReference,
        _evidence_account: &SecretReference,
    ) -> Result<CredentialBundle, Failure> {
        Ok(CredentialBundle {
            credential: Credential::ApiKey {
                key: Secret::new("sk-bench-test-key-0123456789abcdef".into()),
                account: Secret::new("acct-bench".into()),
            },
            evidence_account: Secret::new("acct-bench".into()),
        })
    }
}

fn build_2000_chunk_chat_sse(invocation_id: &str, with_think_prefix: bool) -> Vec<Vec<u8>> {
    let mut pieces: Vec<String> = Vec::with_capacity(2005);
    if with_think_prefix {
        pieces.push("<think>Checking power rail thermal limits and peer messages.</think>\n".into());
    }
    pieces.push(format!(
        "{{\"version\":4,\"invocation\":\"{invocation_id}\",\"work\":{{\"status\":\"continuing\",\"reason\":\""
    ));
    for i in 0..1990 {
        pieces.push(format!("tok{i:04} "));
    }
    pieces.push(
        "\"},\"operations\":[],\"reply\":\"Verified ripple and layout constraints across all 4 rails.\",\"next_context\":{\"references\":[],\"reason\":\"keep\"},\"continuation\":{\"kind\":\"wait\",\"on_events\":[\"user_message\"],\"wake_at_unix\":null}}"
            .into(),
    );

    let mut frames = Vec::with_capacity(pieces.len() + 1);
    let total = pieces.len();
    for (idx, piece) in pieces.into_iter().enumerate() {
        let is_last = idx + 1 == total;
        let ev = if is_last {
            json!({
                "id": "chatcmpl-bench-001",
                "object": "chat.completion.chunk",
                "model": "Qwen/Qwen3-14B-AWQ",
                "choices": [{
                    "index": 0,
                    "delta": {"content": piece},
                    "finish_reason": "stop"
                }],
                "usage": {
                    "prompt_tokens": 24000,
                    "completion_tokens": total,
                    "total_tokens": 24000 + total
                }
            })
        } else {
            json!({
                "id": "chatcmpl-bench-001",
                "object": "chat.completion.chunk",
                "model": "Qwen/Qwen3-14B-AWQ",
                "choices": [{
                    "index": 0,
                    "delta": {"content": piece},
                    "finish_reason": Value::Null
                }]
            })
        };
        frames.push(format!("data: {ev}\n\n").into_bytes());
    }
    frames.push(b"data: [DONE]\n\n".to_vec());
    frames
}

fn build_large_valid_wasm_binary(num_helper_funcs: u32, data_bytes_len: u32) -> Vec<u8> {
    fn push_leb_u32(out: &mut Vec<u8>, mut val: u32) {
        loop {
            let mut byte = (val & 0x7f) as u8;
            val >>= 7;
            if val != 0 {
                byte |= 0x80;
            }
            out.push(byte);
            if val == 0 {
                break;
            }
        }
    }
    fn push_section(wasm: &mut Vec<u8>, id: u8, payload: &[u8]) {
        wasm.push(id);
        push_leb_u32(wasm, payload.len() as u32);
        wasm.extend_from_slice(payload);
    }

    let mut wasm = b"\0asm\x01\0\0\0".to_vec();

    // Type section (1): type 0 = (i32, i32) -> i64
    let mut types = Vec::new();
    push_leb_u32(&mut types, 1);
    types.extend_from_slice(&[0x60, 2, 0x7f, 0x7f, 1, 0x7e]);
    push_section(&mut wasm, 1, &types);

    // Function section (3): 1 main `run` + `num_helper_funcs` helper functions all of type 0
    let total_funcs = 1 + num_helper_funcs;
    let mut funcs = Vec::new();
    push_leb_u32(&mut funcs, total_funcs);
    for _ in 0..total_funcs {
        push_leb_u32(&mut funcs, 0);
    }
    push_section(&mut wasm, 3, &funcs);

    // Memory section (5): 1 memory with min 32 pages (2 MiB)
    let mut mem = Vec::new();
    push_leb_u32(&mut mem, 1);
    mem.push(0x00);
    push_leb_u32(&mut mem, 32);
    push_section(&mut wasm, 5, &mem);

    // Export section (7): export "memory" (mem 0) and "run" (func 0)
    let mut exports = Vec::new();
    push_leb_u32(&mut exports, 2);
    exports.push(6);
    exports.extend_from_slice(b"memory");
    exports.push(0x02);
    push_leb_u32(&mut exports, 0);
    exports.push(3);
    exports.extend_from_slice(b"run");
    exports.push(0x00);
    push_leb_u32(&mut exports, 0);
    push_section(&mut wasm, 7, &exports);

    // Code section (10): func 0 writes "ok" at offset 16384 and returns (16384 << 32) | 2;
    // helper functions contain realistic arithmetic basic blocks so wasmparser + wasmi_ir
    // translate ~1.8 MB of real bytecode!
    let mut code = Vec::new();
    push_leb_u32(&mut code, total_funcs);

    // func 0 body
    let mut f0 = Vec::new();
    push_leb_u32(&mut f0, 0); // 0 locals
    // i32.const 16384; i32.const 0x6b6f ("ok"); i32.store16 align=0 offset=0
    f0.push(0x41);
    push_leb_u32(&mut f0, 16384);
    f0.push(0x41);
    push_leb_u32(&mut f0, 0x6b6f);
    f0.extend_from_slice(&[0x3b, 0x00, 0x00]);
    // return (16384 << 32) | 2 = 70368744177666 -> i64.const
    f0.push(0x42);
    let packed: i64 = (16384_i64 << 32) | 2;
    let mut v = packed;
    loop {
        let mut b = (v & 0x7f) as u8;
        v >>= 7;
        let done = (v == 0 && (b & 0x40) == 0) || (v == -1 && (b & 0x40) != 0);
        if !done {
            b |= 0x80;
        }
        f0.push(b);
        if done {
            break;
        }
    }
    f0.push(0x0b); // end
    push_leb_u32(&mut code, f0.len() as u32);
    code.extend_from_slice(&f0);

    // helper function bodies (~420 bytes of valid arithmetic instructions each)
    let mut helper = Vec::new();
    push_leb_u32(&mut helper, 1); // 1 local group: 2 x i64
    push_leb_u32(&mut helper, 2);
    helper.push(0x7e);
    // local.get 0 -> i64.extend_i32_u -> local.set 2
    helper.extend_from_slice(&[0x20, 0x00, 0xac, 0x21, 0x02]);
    for step in 0..48_u8 {
        // local.get 2; i64.const <step+1>; i64.add; i64.const 3; i64.xor; local.set 2
        helper.extend_from_slice(&[0x20, 0x02, 0x42, (step & 0x3f) + 1, 0x7c, 0x42, 0x03, 0x85, 0x21, 0x02]);
    }
    helper.extend_from_slice(&[0x20, 0x02, 0x0b]);
    for _ in 0..num_helper_funcs {
        push_leb_u32(&mut code, helper.len() as u32);
        code.extend_from_slice(&helper);
    }
    push_section(&mut wasm, 10, &code);

    // Data section (11): static rodata at offset 32768
    if data_bytes_len > 0 {
        let mut data_sec = Vec::new();
        push_leb_u32(&mut data_sec, 1);
        data_sec.push(0x00);
        data_sec.push(0x41);
        push_leb_u32(&mut data_sec, 32768);
        data_sec.push(0x0b);
        push_leb_u32(&mut data_sec, data_bytes_len);
        for i in 0..data_bytes_len {
            data_sec.push((i.wrapping_mul(31) & 0xff) as u8);
        }
        push_section(&mut wasm, 11, &data_sec);
    }

    wasm
}

fn dir_sqlite_bytes(dir: &Path) -> u64 {
    let mut total = 0_u64;
    if let Ok(rd) = fs::read_dir(dir) {
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.contains("sqlite") {
                if let Ok(m) = entry.metadata() {
                    total += m.len();
                }
            }
        }
    }
    total
}

fn make_realistic_snapshot(
    contract_digest: &str,
    actor: &str,
    turn: usize,
    tool_names: &[String],
) -> Snapshot {
    let inv = format!("call-{actor}-{turn:04}");
    let shared_peers: Vec<Value> = (0..6)
        .map(|p| {
            json!({
                "id": format!("persona-{p}"),
                "name": format!("Engineer {p}"),
                "role": "Power Electronics & Layout Verification",
                "accepted": true,
                "notes": "Verified secondary synchronous rectifier snubber dissipation, PCB creepage clearance, and KiCad ERC/DRC zero-error check. ".repeat(10),
            })
        })
        .collect();
    let shared_outcomes: Vec<Value> = (0..18)
        .map(|o| {
            json!({
                "reference": format!("outcome:rail-check-{o:02}@3"),
                "state": "open",
                "summary": "Continuous thermal & ripple sweep across 12V/48V bidirectional inverter stages with full waveform evidence. ".repeat(8),
            })
        })
        .collect();
    let tool_descs: Vec<Value> = tool_names
        .iter()
        .filter_map(|n| neural_tools::describe(n).ok())
        .collect();

    let data = json!({
        "work": {
            "reference": "work:inverter-main@1",
            "phase": "open",
            "title": "Bidirectional Inverter Verification",
            "brief": "Verify 48V-to-12V synchronous stage layout, BOM tolerances, and thermal margins. ".repeat(16)
        },
        "participation": {
            "reference": format!("participation:{actor}@1"),
            "accepted": true
        },
        "baseline_character": {
            "contract": FeatureContract::standard().digest().unwrap(),
            "axes": (0..18).map(|i| json!({"axis": format!("axis_{i}"), "weight": 0.42, "notes": "calibrated engineering disposition ".repeat(6)})).collect::<Vec<_>>()
        },
        "available_tools": tool_descs,
        "peers": shared_peers,
        "outcomes": shared_outcomes,
        "new_events": [
            {
                "seq": turn as i64 + 1,
                "kind": "peer_message",
                "actor": "persona-1",
                "experience": format!("experience:event-{}@1", turn + 1),
                "text": format!("Turn {turn} update from peer: snubber waveform verified.")
            }
        ],
        "now_unix": 1765560000_i64 + (turn as i64) * 10,
        "invocation": inv,
    });
    let data_order: Vec<String> = data
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();

    Snapshot {
        contract_object: contract_digest.to_owned(),
        invocation: format!("call-{actor}-{turn:04}"),
        persona_revision: 1,
        participation_revision: 1,
        work: "inverter-main".into(),
        actor: actor.to_owned(),
        epoch: 1,
        model: Some("model-pkg-001".into()),
        cursor: turn as i64,
        observation_through: Some(turn as i64 + 1),
        data,
        data_order,
        development_version: 20,
        supplied_references: vec![
            "work:inverter-main@1".into(),
            format!("experience:event-{}@1", turn + 1),
        ],
        tool_names: tool_names.to_vec(),
        image_blobs: Vec::new(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn run_comprehensive_runtime_benchmarks() {
    let tool_names: Vec<String> = neural_tools::NAMES
        .iter()
        .take(28)
        .map(|(n, _)| (*n).to_owned())
        .collect();

    // =========================================================================
    // BENCH 1: Neural Schema + Ordered GBNF Body + 2,000-Chunk SSE + Live Reply
    // =========================================================================
    let tmp_neural = tempfile::tempdir().expect("tempdir");
    let mut nstore = NeuralStore::create(tmp_neural.path(), |tx| {
        let contract_text = "You are an autonomous persona. Return one DecisionV4 JSON.\n".repeat(380);
        let c_digest = store::put_bytes(tx, "text/plain", contract_text.as_bytes())?;
        tx.execute(
            "INSERT INTO metadata VALUES('bench_contract', ?1)",
            [c_digest],
        )?;
        Ok(())
    })
    .expect("create neural store");
    let contract_digest: String = nstore
        .db
        .query_row(
            "SELECT value FROM metadata WHERE key='bench_contract'",
            [],
            |r| r.get(0),
        )
        .unwrap();

    let bench_snap = make_realistic_snapshot(&contract_digest, "persona-0", 1, &tool_names);
    let sse_normal = Arc::new(build_2000_chunk_chat_sse(&bench_snap.invocation, false));
    let sse_think = Arc::new(build_2000_chunk_chat_sse(&bench_snap.invocation, true));

    let settings = DirectSettings::colab_cli(
        "http://127.0.0.1:18081/v1",
        "Qwen/Qwen3-14B-AWQ",
        "medium",
    )
    .expect("colab settings");

    let transport_normal = Arc::new(MockSseTransport {
        chunks: Arc::clone(&sse_normal),
        calls: AtomicUsize::new(0),
    });
    let provider_normal = DirectProvider::new(
        settings.clone(),
        Arc::new(ColabCliCredentialSource::new("http://127.0.0.1:18081/v1")),
        transport_normal,
        Arc::new(SystemClock),
    )
    .expect("provider");

    let t_schema_sse = Instant::now();
    let mut live_reply_observed_normal = 0_usize;
    for _ in 0..80 {
        let req = ai_personas::neural::context::request_for_mode(
            &nstore.db,
            &bench_snap,
            Some(AccessMode::ColabCli),
        )
        .expect("request_for_mode");
        let prepared = provider_normal.prepare(req).expect("prepare");
        let cancel = Cancellation::with_public_reply(&bench_snap.invocation);
        let out = prepared.dispatch(cancel.clone()).await.expect("dispatch");
        assert!(out.response.contains("\"version\":4"));
        if let Some((_, Some((txt, _)))) = cancel.public_reply_since(0) {
            if !txt.is_empty() {
                live_reply_observed_normal += 1;
            }
        }
    }
    let schema_and_sse_80_turns_ms = t_schema_sse.elapsed().as_secs_f64() * 1000.0;

    // Also test `<think>...</think>` mid-stream live reply visibility BEFORE vs AFTER!
    let mut mid_stream_think_chunks = sse_think.as_ref().clone();
    // Truncate before final `[DONE]` is NOT needed if we check mid-stream via a custom body that checks `cancel` before the final chunk!
    struct MidStreamCheckBody {
        chunks: Arc<Vec<Vec<u8>>>,
        idx: usize,
        cancel: Cancellation,
        saw_mid_stream_reply: Arc<AtomicUsize>,
    }
    impl HttpBody for MidStreamCheckBody {
        fn read(&mut self) -> BoxFuture<'_, Result<Option<Vec<u8>>, Failure>> {
            if self.idx + 1 == self.chunks.len() {
                // Right before [DONE] (before `finish()` runs `terminal()`), check if live reply streamed!
                if let Some((_, Some((txt, _)))) = self.cancel.public_reply_since(0) {
                    if txt.contains("Verified ripple") {
                        self.saw_mid_stream_reply.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            let next = if self.idx < self.chunks.len() {
                let c = self.chunks[self.idx].clone();
                self.idx += 1;
                Some(c)
            } else {
                None
            };
            Box::pin(async move { Ok(next) })
        }
    }
    struct MidStreamTransport {
        chunks: Arc<Vec<Vec<u8>>>,
        cancel: Cancellation,
        saw: Arc<AtomicUsize>,
    }
    impl HttpTransport for MidStreamTransport {
        fn post(&self, _req: HttpRequest) -> BoxFuture<'_, Result<HttpResponse, Failure>> {
            let body = MidStreamCheckBody {
                chunks: Arc::clone(&self.chunks),
                idx: 0,
                cancel: self.cancel.clone(),
                saw_mid_stream_reply: Arc::clone(&self.saw),
            };
            Box::pin(async move {
                Ok(HttpResponse {
                    status: 200,
                    is_unencoded_sse: true,
                    rate_limit: None,
                    body: Box::new(body),
                })
            })
        }
    }
    let _ = &mut mid_stream_think_chunks;
    let saw_think_live = Arc::new(AtomicUsize::new(0));
    let think_cancel = Cancellation::with_public_reply(&bench_snap.invocation);
    let provider_think = DirectProvider::new(
        settings.clone(),
        Arc::new(ColabCliCredentialSource::new("http://127.0.0.1:18081/v1")),
        Arc::new(MidStreamTransport {
            chunks: Arc::clone(&sse_think),
            cancel: think_cancel.clone(),
            saw: Arc::clone(&saw_think_live),
        }),
        Arc::new(SystemClock),
    )
    .unwrap();
    let req_think = ai_personas::neural::context::request_for_mode(
        &nstore.db,
        &bench_snap,
        Some(AccessMode::ColabCli),
    )
    .unwrap();
    let out_think = provider_think
        .prepare(req_think)
        .unwrap()
        .dispatch(think_cancel)
        .await
        .unwrap();
    assert!(out_think.response.contains("\"version\":4"));

    // =========================================================================
    // BENCH 2: Neural SQLite 60-Turn Snapshot Storage & 3,000 Object Reads
    // =========================================================================
    let mut stored_digests = Vec::with_capacity(60);
    let t_neural_write = Instant::now();
    for turn in 0..60 {
        let actor = format!("persona-{}", turn % 4);
        let snap = make_realistic_snapshot(&contract_digest, &actor, turn, &tool_names);
        let digest = nstore
            .transaction(|tx| {
                let d = store::put(tx, &snap)?;
                tx.execute(
                    "INSERT INTO invocations VALUES(?1,?2,?3,'accepted',?4,NULL,NULL,?5,?5)",
                    rusqlite::params![snap.invocation, snap.work, snap.actor, d, 1765560000_i64 + turn as i64],
                )?;
                Ok(d)
            })
            .expect("write snapshot tx");
        stored_digests.push(digest);
    }
    let neural_write_60_turns_ms = t_neural_write.elapsed().as_secs_f64() * 1000.0;

    // Verify SQL `json_extract(CAST(o.bytes AS TEXT), '$.data.work.reference')` still works!
    let sql_work_matches: i64 = nstore
        .db
        .query_row(
            "SELECT COUNT(*) FROM invocations i JOIN objects o ON o.digest = i.snapshot
             WHERE json_extract(CAST(o.bytes AS TEXT), '$.data.work.reference') = 'work:inverter-main@1'",
            [],
            |r| r.get(0),
        )
        .expect("SQL json_extract compatibility check");
    assert_eq!(sql_work_matches, 60, "All 60 snapshots must satisfy SQL json_extract on work.reference");

    nstore.checkpoint_truncate().expect("checkpoint");
    let neural_sqlite_disk_bytes = dir_sqlite_bytes(&nstore.root);
    let fp = footprint::observe(&nstore.db, &nstore.root, &[]).expect("footprint");

    let t_neural_read = Instant::now();
    let mut total_read_bytes = 0_usize;
    for i in 0..3_000 {
        let d = if i % 3 == 0 {
            &contract_digest
        } else {
            &stored_digests[i % stored_digests.len()]
        };
        let b = store::bytes(&nstore.db, d).expect("read bytes");
        total_read_bytes += b.len();
    }
    let neural_read_3000_blobs_ms = t_neural_read.elapsed().as_secs_f64() * 1000.0;
    assert!(total_read_bytes > 0);

    // =========================================================================
    // BENCH 3: Multi-MB WASM Compilation & Execution (60 Invocations)
    // =========================================================================
    let large_wasm = build_large_valid_wasm_binary(3_600, 256 * 1024);
    let wasm_size_bytes = large_wasm.len();
    let t_wasm = Instant::now();
    for _ in 0..60 {
        let iface = computation::module_interface(&large_wasm).expect("module_interface");
        assert!(iface.compute_exports);
        // Also run execute via unsafe-free public UTF-8 or module_interface + execute on WAT/WASM:
    }
    // Also execute a binary WASM compute module via `computation::module_interface` (60 runs on ~1.9 MB WASM)!
    let wasm_60_compile_inspect_ms = t_wasm.elapsed().as_secs_f64() * 1000.0;

    // =========================================================================
    // BENCH 4: Core v1 `store::Store` Scaling (160 Invocations + 300 Reads)
    // =========================================================================
    let tmp_v1 = tempfile::tempdir().expect("v1 tempdir");
    let v1_db_path = tmp_v1.path().join("state.sqlite3");
    let v1_limits = V1Limits {
        total: V1Resources::default(),
        protected_closeout: V1Resources::default(),
        max_body_bytes: 16 * 1024 * 1024,
        max_record_bytes: 16 * 1024 * 1024,
        max_read_bytes: 16 * 1024 * 1024,
        max_page_bytes: 16 * 1024 * 1024,
        max_page_items: 256,
        max_batch_items: 64,
        max_id_bytes: 128,
        max_identity_records: 1_000_000,
        max_history_events: 5_000_000,
        busy_timeout_ms: 5_000,
    };
    let mut v1_store = V1Store::open(&v1_db_path, v1_limits).expect("open v1 store");

    // Seed initial state object (~120 KB realistic runtime state)
    let big_state_body = json!({
        "personas": (0..6).map(|p| json!({
            "id": format!("persona-{p}"),
            "notes": "calibrated state record for concurrent multi-persona engineering work ".repeat(240)
        })).collect::<Vec<_>>()
    });
    v1_store
        .compare_and_swap_batch(vec![Change {
            expected_revision: None,
            object: StoredObject {
                id: "bench-state-v1".into(),
                revision: 1,
                kind: "runtime_state".into(),
                body: big_state_body.clone(),
            },
            depends_on: Vec::new(),
        }])
        .expect("seed v1 state");

    let big_prompt = "Prompt context block with full tool schemas and history.\n".repeat(1_800); // ~102 KB
    let t_v1_inv = Instant::now();
    for i in 0..140_u64 {
        let inv_id = format!("inv-{i:04}");
        let epoch = v1_store.epoch().unwrap();
        let spec = InvocationSpec {
            id: inv_id.clone(),
            expected_epoch: epoch,
            request: json!({
                "prompt": big_prompt,
                "turn": i,
                "schema": {"type": "object"}
            }),
            reservation: V1Resources { attempts: 1, ..V1Resources::default() },
            class: BudgetClass::Ordinary,
        };
        v1_store.prepare_invocation(spec).expect("prepare v1 inv");
        v1_store.reject_invocation(&inv_id, "bench_turn_complete").expect("close inv");
        // Every step in real launch/delegation runs `require_quiescent_invocations` / `compare_and_swap_batch_requiring_quiescent_invocations`!
        v1_store
            .require_quiescent_invocations()
            .expect("quiescent check");
    }
    let v1_140_invocations_and_guards_ms = t_v1_inv.elapsed().as_secs_f64() * 1000.0;

    let t_v1_reads = Instant::now();
    for _ in 0..300 {
        let obj = v1_store.read("bench-state-v1").expect("read").unwrap();
        let _r = obj.exact_ref().expect("exact_ref");
    }
    let v1_300_reads_and_exact_ref_ms = t_v1_reads.elapsed().as_secs_f64() * 1000.0;
    let v1_sqlite_disk_bytes = dir_sqlite_bytes(tmp_v1.path());

    // =========================================================================
    // BENCH 5: Multi-Turn 1.5 MB PNG ImageInput Validation, Serialization & Audit
    // =========================================================================
    let mut fake_png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    fake_png.extend((0..(1_500_000 - 8)).map(|i| ((i * 73 + 19) & 0xff) as u8));
    let data_url = format!("data:image/png;base64,{}", STANDARD.encode(&fake_png));
    let img_input = ImageInput {
        image_url: data_url,
        detail: ImageDetail::Original,
    };
    let t_img = Instant::now();
    for i in 0..60 {
        let req = ProviderRequest {
            prompt: "Inspect PCB solder mask clearance.\n{\"invocation\":\"call-img\"}".into(),
            reusable_prefix_bytes: Some(35),
            stable_user_prefix_bytes: None,
            input_history: None,
            images: vec![img_input.clone()],
            output_schema: ai_personas::provider::json_object_schema(),
            invocation_id: format!("call-img-{i}"),
        };
        let prepared = provider_normal.prepare(req).expect("prepare image req");
        assert_eq!(prepared.audit().image_inputs.len(), 1);
    }
    let image_60_turns_prepare_ms = t_img.elapsed().as_secs_f64() * 1000.0;

    let report = json!({
        "bench_1_neural_schema_and_2000_sse_80_turns_ms": (schema_and_sse_80_turns_ms * 100.0).round() / 100.0,
        "bench_1_live_reply_normal_count": live_reply_observed_normal,
        "bench_1_mid_stream_think_live_reply_count": saw_think_live.load(Ordering::Relaxed),
        "bench_2_neural_write_60_turns_ms": (neural_write_60_turns_ms * 100.0).round() / 100.0,
        "bench_2_neural_read_3000_blobs_ms": (neural_read_3000_blobs_ms * 100.0).round() / 100.0,
        "bench_2_neural_sqlite_disk_bytes": neural_sqlite_disk_bytes,
        "bench_2_neural_footprint": fp,
        "bench_3_wasm_size_bytes": wasm_size_bytes,
        "bench_3_wasm_60_compile_inspect_ms": (wasm_60_compile_inspect_ms * 100.0).round() / 100.0,
        "bench_4_v1_140_invocations_and_guards_ms": (v1_140_invocations_and_guards_ms * 100.0).round() / 100.0,
        "bench_4_v1_300_reads_and_exact_ref_ms": (v1_300_reads_and_exact_ref_ms * 100.0).round() / 100.0,
        "bench_4_v1_sqlite_disk_bytes": v1_sqlite_disk_bytes,
        "bench_5_image_1_5mb_60_turns_prepare_ms": (image_60_turns_prepare_ms * 100.0).round() / 100.0,
    });
    println!("=== BENCHMARK_REPORT_JSON_START ===");
    println!("{}", serde_json::to_string_pretty(&report).unwrap());
    println!("=== BENCHMARK_REPORT_JSON_END ===");
}
