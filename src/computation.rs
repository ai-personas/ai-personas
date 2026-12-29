//! WebAssembly computation with bounded fuel, memory, table, and stack limits.
//! This embedded ABI supplies memory and run; host commands expose installed host runtimes.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock};
use wasmi::{
    Config, Engine, ExternType, Linker, Module, ResourceLimiter, Store, StoreLimits,
    StoreLimitsBuilder, ValType,
};

pub const PROFILE: &str = "compute.wasm.v1";
pub(crate) const CARGO_LOCK: &str = include_str!("../Cargo.lock");
const FUEL_BUDGET: u64 = 500_000_000;
const MAX_MEMORY_BYTES: usize = 128 * 1024 * 1024;
const MAX_TABLE_ELEMENTS: usize = 100_000;
const MAX_INSTANCES: usize = 16;
const MAX_MEMORIES: usize = 4;
const MAX_RECURSION_DEPTH: usize = 256;
const MAX_STACK_HEIGHT: usize = 1024 * 1024;

const MODULE_CACHE_CAP: usize = 64;
const MAX_CACHED_PROGRAM_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone)]
struct CachedModuleInterface {
    imports: Vec<(String, String)>,
    exports: Vec<(String, String)>,
    compute_exports: bool,
}

#[derive(Clone)]
struct CachedCompiledModule {
    exact_bytes: Arc<[u8]>,
    module: Module,
    interface: Arc<CachedModuleInterface>,
}

static ENGINE_REVISION_CACHE: OnceLock<String> = OnceLock::new();
static SHARED_WASMI_ENGINE: OnceLock<Engine> = OnceLock::new();
static COMPILED_MODULE_CACHE: OnceLock<Mutex<VecDeque<CachedCompiledModule>>> = OnceLock::new();

/// Bind each execution to the actual runner and resolved dependencies.
/// This describes the embedded engine's source build, not an OS isolation claim.
pub fn engine_revision() -> String {
    ENGINE_REVISION_CACHE
        .get_or_init(|| {
            let mut hasher = Sha256::new();
            hasher.update(include_bytes!("computation.rs"));
            hasher.update(include_bytes!("../Cargo.toml"));
            hasher.update(CARGO_LOCK.as_bytes());
            hex::encode(hasher.finalize())
        })
        .clone()
}

fn shared_engine() -> &'static Engine {
    SHARED_WASMI_ENGINE.get_or_init(|| {
        let mut config = Config::default();
        config
            .consume_fuel(true)
            .allow_start_fn(true)
            .wasm_multi_memory(true)
            .set_max_recursion_depth(MAX_RECURSION_DEPTH)
            .set_max_stack_height(MAX_STACK_HEIGHT);
        Engine::new(&config)
    })
}

fn build_interface_snapshot(module: &Module) -> CachedModuleInterface {
    fn signature(ty: &ExternType) -> String {
        match ty {
            ExternType::Func(f) => {
                let list = |types: &[ValType]| {
                    types
                        .iter()
                        .map(|t| format!("{t:?}").to_lowercase())
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                format!("({}) → ({})", list(f.params()), list(f.results()))
            }
            ExternType::Memory(m) => format!("memory · initial pages {}", m.minimum()),
            ExternType::Table(_) => "table".into(),
            ExternType::Global(_) => "global".into(),
        }
    }
    let imports = module
        .imports()
        .map(|i| (format!("{} / {}", i.module(), i.name()), signature(i.ty())))
        .collect();
    let exports = module
        .exports()
        .map(|e| (e.name().to_owned(), signature(e.ty())))
        .collect();
    let compute_exports = matches!(module.get_export("memory"), Some(ExternType::Memory(_)))
        && matches!(
            module.get_export("run"),
            Some(ExternType::Func(f))
                if f.params() == [ValType::I32, ValType::I32] && f.results() == [ValType::I64]
        );
    CachedModuleInterface {
        imports,
        exports,
        compute_exports,
    }
}

fn compile_cached(program: &[u8]) -> Result<(Engine, CachedCompiledModule), &'static str> {
    let engine = shared_engine();
    let cacheable = program.len() <= MAX_CACHED_PROGRAM_BYTES;
    let cache = COMPILED_MODULE_CACHE
        .get_or_init(|| Mutex::new(VecDeque::with_capacity(MODULE_CACHE_CAP)));
    // Fast byte-exact hit path: avoids software SHA-256 over multi-MB WASM blobs
    // while guaranteeing 100% byte-for-byte identity.
    if cacheable {
        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(rev_pos) = guard.iter().rev().position(|entry| {
            entry.exact_bytes.len() == program.len() && entry.exact_bytes.as_ref() == program
        }) {
            let pos = guard.len() - 1 - rev_pos;
            if pos + 1 == guard.len() {
                return Ok((engine.clone(), guard[pos].clone()));
            }
            if let Some(entry) = guard.remove(pos) {
                let cloned = entry.clone();
                guard.push_back(entry);
                return Ok((engine.clone(), cloned));
            }
        }
    }
    let module = Module::new(engine, program).map_err(|_| "invalid_module")?;
    let interface = Arc::new(build_interface_snapshot(&module));
    if !cacheable {
        let entry = CachedCompiledModule {
            exact_bytes: Arc::from([]),
            module,
            interface,
        };
        return Ok((engine.clone(), entry));
    }
    let entry = CachedCompiledModule {
        exact_bytes: Arc::from(program),
        module,
        interface,
    };
    {
        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if !guard
            .iter()
            .any(|e| e.exact_bytes.len() == program.len() && e.exact_bytes.as_ref() == program)
        {
            if guard.len() >= MODULE_CACHE_CAP {
                guard.pop_front();
            }
            guard.push_back(entry.clone());
        }
    }
    Ok((engine.clone(), entry))
}

pub(crate) fn compile(program: &[u8]) -> Result<(Engine, Module), &'static str> {
    let (engine, entry) = compile_cached(program)?;
    Ok((engine, entry.module))
}

/// Declarations read from a module without instantiating it or running its start function.
pub struct ModuleInterface {
    pub imports: Vec<(String, String)>,
    pub exports: Vec<(String, String)>,
    pub compute_exports: bool,
}

pub fn module_interface(program: &[u8]) -> Result<ModuleInterface, &'static str> {
    let (_, entry) = compile_cached(program)?;
    Ok(ModuleInterface {
        imports: entry.interface.imports.clone(),
        exports: entry.interface.exports.clone(),
        compute_exports: entry.interface.compute_exports,
    })
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Outcome {
    pub succeeded: bool,
    /// Guest-authored output is data, never an instruction or proof of correctness.
    pub output: Option<String>,
    /// Fixed host codes avoid publishing parser diagnostics containing program text.
    pub failure: Option<String>,
    /// Measured Wasmi fuel consumed during execution, when metered.
    pub fuel_consumed: Option<u64>,
}

/// Call only after durable dispatch. Every invocation gets fresh linear memory.
/// Module declarations, the exported ABI and bounded host resources apply.
pub(crate) fn execute_bytes(program: &[u8], input: &str) -> Outcome {
    let mut fuel_consumed = None;
    let result = (|| {
        let input_length = u32::try_from(input.len()).map_err(|_| "input_abi_length")?;
        let (engine, module) = compile(program)?;
        let limits = StoreLimitsBuilder::new()
            .memory_size(MAX_MEMORY_BYTES)
            .table_elements(MAX_TABLE_ELEMENTS)
            .instances(MAX_INSTANCES)
            .memories(MAX_MEMORIES)
            .build();
        let mut store = Store::new(&engine, limits);
        store.limiter(|limits| limits as &mut dyn ResourceLimiter);
        store
            .set_fuel(FUEL_BUDGET)
            .map_err(|_| "fuel_configuration")?;
        let run_result = (|| {
            let linker = Linker::<StoreLimits>::new(&engine);
            let instance = linker
                .instantiate_and_start(&mut store, &module)
                .map_err(|_| "instantiation_failed")?;
            let memory = instance
                .get_memory(&store, "memory")
                .ok_or("memory_export_missing")?;
            let run = instance
                .get_typed_func::<(i32, i32), i64>(&store, "run")
                .map_err(|_| "run_signature")?;
            memory
                .write(&mut store, 0, input.as_bytes())
                .map_err(|_| "input_memory")?;
            let packed = run
                .call(&mut store, (0, input_length as i32))
                .map_err(|_| "execution_trapped")? as u64;
            let offset = (packed >> 32) as usize;
            let length = (packed & 0xffff_ffff) as usize;
            let end = offset.checked_add(length).ok_or("output_memory")?;
            let bytes = memory
                .data(&store)
                .get(offset..end)
                .ok_or("output_memory")?;
            let mut output = Vec::new();
            output
                .try_reserve_exact(bytes.len())
                .map_err(|_| "output_allocation")?;
            output.extend_from_slice(bytes);
            String::from_utf8(output).map_err(|_| "output_utf8")
        })();
        if let Ok(remaining) = store.get_fuel() {
            fuel_consumed = Some(FUEL_BUDGET.saturating_sub(remaining));
        }
        run_result
    })();
    match result {
        Ok(output) => Outcome {
            succeeded: true,
            output: Some(output),
            failure: None,
            fuel_consumed,
        },
        Err(failure) => Outcome {
            succeeded: false,
            output: None,
            failure: Some(failure.into()),
            fuel_consumed,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_revision_streaming_matches_concatenated_sha256() {
        let expected = crate::store::sha256_bytes(
            &[
                include_bytes!("computation.rs").as_slice(),
                include_bytes!("../Cargo.toml").as_slice(),
                CARGO_LOCK.as_bytes(),
            ]
            .concat(),
        );
        assert_eq!(engine_revision(), expected);
    }

    #[test]
    fn compile_and_module_interface_deduplicate_cached_wasm() {
        let wat = br#"(module
            (memory (export "memory") 1)
            (func (export "run") (param i32 i32) (result i64)
                i64.const 0)
        )"#;
        let iface1 = module_interface(wat).expect("first module_interface");
        let iface2 = module_interface(wat).expect("cached module_interface");
        assert!(iface1.compute_exports);
        assert_eq!(iface1.exports, iface2.exports);
        assert_eq!(iface1.imports, iface2.imports);

        assert!(compile(wat).is_ok());
        let outcome = execute_bytes(wat, "hello");
        assert!(outcome.succeeded, "expected success, got {:?}", outcome.failure);
        assert_eq!(outcome.output.as_deref(), Some(""));
    }
}
