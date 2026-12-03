//! Just enough of the component model to run a component on a core wasm
//! interpreter.
//!
//! A component is a recipe: instantiate these core modules in this order, wire
//! this one's exports into that one's imports, and at the edges convert
//! between component-level values and core values ("canon lift"/"canon
//! lower"). wasmi knows nothing of that, so this walks the recipe and performs
//! it, with every import a component asks of its host ending up as a wasmi
//! host function.
//!
//! Those host functions do no work themselves. Each raises a host trap that
//! carries its arguments, which wasmi turns into a *resumable* call: control
//! comes back to [`Instance::call`], outside the interpreter, with the guest's
//! stack parked. The import is then served there — where it can be `async`,
//! which a canister needs in order to make an inter-canister call — and the
//! guest is resumed with the result. Running out of fuel parks the guest the
//! same way, which is what lets a long computation be spread over several
//! canister messages.
//!
//! What is supported is what `wit-component` emits for a guest that only
//! imports: core modules, core instances, aliases, `canon lift`/`lower` and
//! `resource.drop`. Nested components, component instances built from parts,
//! guest-defined resources and the async ABI are refused.

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use wasmi::{
    Config, Engine, Extern, Func, FuncType, Memory, Module, ResumableCall, Store, StoreLimits,
    StoreLimitsBuilder, ValType,
};
use wasmparser::{
    CanonicalFunction, CanonicalOption, ComponentAlias, ComponentExternalKind, ComponentTypeRef,
    Encoding, ExternalKind, Instance as CoreInstanceDecl, InstantiationArgKind, Parser, Payload,
    ValidPayload, Validator, WasmFeatures,
    component_types::{ComponentDefinedType, ComponentValType},
    types::Types,
};

use crate::abi::{self, AbiError, Core, CoreVal, FuncTy, Ty, Val};

/// Fuel handed to the guest at a time. When it runs out the guest is parked
/// and [`Host::checkpoint`] is asked whether to carry on.
const FUEL_SLICE: u64 = 20_000_000;

/// Fuel for one `realloc` call made while lowering a value. An allocator that
/// needs more than this is not allocating.
const REALLOC_FUEL: u64 = 1 << 32;

#[derive(Debug)]
pub enum Error {
    /// The component could not be loaded, or asked for something unsupported.
    Load(String),
    /// The guest trapped, or a value could not cross the boundary.
    Trap(String),
    /// The guest called `wasi:cli/exit`.
    Exit { success: bool },
    /// The host refused to go on: a limit was reached.
    Host(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Load(m) => write!(f, "failed to load component: {m}"),
            Error::Trap(m) => write!(f, "component trapped: {m}"),
            Error::Exit { success: true } => write!(f, "component exited"),
            Error::Exit { success: false } => write!(f, "component exited with a failure status"),
            Error::Host(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for Error {}

impl From<AbiError> for Error {
    fn from(e: AbiError) -> Self {
        Error::Trap(e.0)
    }
}

fn load_err(e: impl fmt::Display) -> Error {
    Error::Load(e.to_string())
}

fn trap(e: impl fmt::Display) -> Error {
    Error::Trap(e.to_string())
}

macro_rules! unsupported {
    ($($arg:tt)*) => { return Err(Error::Load(format!("unsupported: {}", format!($($arg)*)))) };
}

/// What serves a component's imports.
#[async_trait]
pub trait Host: Send {
    /// A call the guest made to `name` of `interface`. `interface` is the
    /// import's name as the component spells it (`wasi:io/streams@0.2.6`), or
    /// empty for a function the component imports directly.
    async fn call(&mut self, interface: &str, name: &str, args: Vec<Val>) -> Result<Option<Val>, Error>;

    /// The guest dropped a resource handle.
    fn drop_resource(&mut self, handle: u32);

    /// Called between slices of guest execution, and around every import.
    /// The place to yield to a scheduler, or to refuse to go on.
    async fn checkpoint(&mut self) -> Result<(), Error>;
}

/// The host trap an import raises to hand its arguments out of the interpreter.
#[derive(Debug)]
struct Suspend {
    import: usize,
    params: Vec<CoreVal>,
}

impl fmt::Display for Suspend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "import {} called outside a resumable call", self.import)
    }
}

impl wasmi::errors::HostError for Suspend {}

struct Import {
    interface: String,
    name: String,
    kind: ImportKind,
}

enum ImportKind {
    Lowered {
        ty: FuncTy,
        memory: Option<Memory>,
        realloc: Option<Func>,
    },
    ResourceDrop,
}

#[derive(Clone)]
struct Export {
    ty: FuncTy,
    func: Func,
    memory: Option<Memory>,
    realloc: Option<Func>,
    post_return: Option<Func>,
}

/// An entry of the component function index space.
#[derive(Clone)]
enum ComponentFunc {
    /// Imported from the host.
    Host { interface: String, name: String },
    /// Defined by the guest and lifted.
    Lifted(Export),
}

/// An entry of the component instance index space.
enum ComponentInstance {
    /// An imported interface, by its import name.
    Import(String),
    Other,
}

/// An entry of the core instance index space.
enum CoreInstance {
    Module(wasmi::Instance),
    /// A bag of items gathered under names, to be passed as one import module.
    Synthetic(HashMap<String, Extern>),
}

/// The names a component imports from its host, in order. Read without
/// instantiating anything, to tell what a component is before running it.
pub fn import_names(bytes: &[u8]) -> Result<Vec<String>, Error> {
    let mut names = Vec::new();
    let mut depth = 0u32;
    for payload in Parser::new(0).parse_all(bytes) {
        match payload.map_err(load_err)? {
            Payload::Version { encoding, .. } if depth == 0 && encoding != Encoding::Component => {
                return Err(Error::Load("not a WebAssembly component".to_owned()));
            }
            Payload::ModuleSection { .. } | Payload::ComponentSection { .. } => depth += 1,
            Payload::End(_) => depth = depth.saturating_sub(1),
            Payload::ComponentImportSection(reader) if depth == 0 => {
                for import in reader {
                    names.push(import.map_err(load_err)?.name.0.to_owned());
                }
            }
            _ => {}
        }
    }
    Ok(names)
}

/// A component, instantiated and ready to have its exports called.
pub struct Instance {
    store: Store<StoreLimits>,
    imports: Vec<Arc<Import>>,
    exports: HashMap<String, Export>,
}

/// The resolved types of the component, as wasmparser's validator sees them.
fn validate(bytes: &[u8]) -> Result<Types, Error> {
    let mut validator = Validator::new_with_features(WasmFeatures::default());
    let mut types = None;
    for payload in Parser::new(0).parse_all(bytes) {
        let payload = payload.map_err(load_err)?;
        // Function bodies are left to the interpreter, which validates each
        // module it is given; here only the component's structure is needed.
        if let ValidPayload::End(t) = validator.payload(&payload).map_err(load_err)? {
            types = Some(t);
        }
    }
    types.ok_or_else(|| Error::Load("component has no end".to_owned()))
}

fn primitive(ty: wasmparser::PrimitiveValType) -> Result<Ty, Error> {
    use wasmparser::PrimitiveValType as P;
    Ok(match ty {
        P::Bool => Ty::Bool,
        P::S8 => Ty::S8,
        P::U8 => Ty::U8,
        P::S16 => Ty::S16,
        P::U16 => Ty::U16,
        P::S32 => Ty::S32,
        P::U32 => Ty::U32,
        P::S64 => Ty::S64,
        P::U64 => Ty::U64,
        P::F32 => Ty::F32,
        P::F64 => Ty::F64,
        P::Char => Ty::Char,
        P::String => Ty::String,
        other => unsupported!("value type {other:?}"),
    })
}

fn resolve_type(types: &Types, ty: &ComponentValType) -> Result<Ty, Error> {
    let id = match ty {
        ComponentValType::Primitive(p) => return primitive(*p),
        ComponentValType::Type(id) => *id,
    };
    let opt = |ty: &Option<ComponentValType>| -> Result<Option<Box<Ty>>, Error> {
        ty.as_ref().map(|t| resolve_type(types, t).map(Box::new)).transpose()
    };
    Ok(match &types[id] {
        ComponentDefinedType::Primitive(p) => primitive(*p)?,
        ComponentDefinedType::Record(record) => Ty::Record(
            record
                .fields
                .iter()
                .map(|(name, ty)| Ok((name.to_string(), resolve_type(types, ty)?)))
                .collect::<Result<_, Error>>()?,
        ),
        ComponentDefinedType::Variant(variant) => Ty::Variant(
            variant
                .cases
                .iter()
                .map(|(name, case)| {
                    let ty = case.ty.as_ref().map(|t| resolve_type(types, t)).transpose()?;
                    Ok((name.to_string(), ty))
                })
                .collect::<Result<_, Error>>()?,
        ),
        ComponentDefinedType::List(elem) => Ty::List(Box::new(resolve_type(types, elem)?)),
        ComponentDefinedType::Tuple(tuple) => {
            Ty::Tuple(tuple.types.iter().map(|t| resolve_type(types, t)).collect::<Result<_, Error>>()?)
        }
        ComponentDefinedType::Flags(names) => {
            if names.len() > 32 {
                unsupported!("flags with more than 32 members");
            }
            Ty::Flags(names.iter().map(|n| n.to_string()).collect())
        }
        ComponentDefinedType::Enum(names) => Ty::Enum(names.iter().map(|n| n.to_string()).collect()),
        ComponentDefinedType::Option(some) => Ty::Option(Box::new(resolve_type(types, some)?)),
        ComponentDefinedType::Result { ok, err } => Ty::Result(opt(ok)?, opt(err)?),
        ComponentDefinedType::Own(_) => Ty::Own,
        ComponentDefinedType::Borrow(_) => Ty::Borrow,
        other => unsupported!("type {other:?}"),
    })
}

/// The type of entry `index` of the component function index space.
fn func_type(types: &Types, index: u32) -> Result<FuncTy, Error> {
    let ty = &types[types.as_ref().component_function_at(index)];
    Ok(FuncTy {
        params: ty
            .params
            .iter()
            .map(|(name, ty)| Ok((name.to_string(), resolve_type(types, ty)?)))
            .collect::<Result<_, Error>>()?,
        result: ty.result.as_ref().map(|t| resolve_type(types, t)).transpose()?,
    })
}

fn val_type(ty: Core) -> ValType {
    match ty {
        Core::I32 => ValType::I32,
        Core::I64 => ValType::I64,
        Core::F32 => ValType::F32,
        Core::F64 => ValType::F64,
    }
}

fn from_wasmi(value: &wasmi::Val) -> Result<CoreVal, Error> {
    Ok(match value {
        wasmi::Val::I32(v) => CoreVal::I32(*v as u32),
        wasmi::Val::I64(v) => CoreVal::I64(*v as u64),
        wasmi::Val::F32(v) => CoreVal::F32(v.to_bits()),
        wasmi::Val::F64(v) => CoreVal::F64(v.to_bits()),
        other => return Err(Error::Trap(format!("unexpected core value {other:?}"))),
    })
}

fn to_wasmi(value: CoreVal) -> wasmi::Val {
    match value {
        CoreVal::I32(v) => wasmi::Val::I32(v as i32),
        CoreVal::I64(v) => wasmi::Val::I64(v as i64),
        CoreVal::F32(v) => wasmi::Val::F32(wasmi::F32::from_bits(v)),
        CoreVal::F64(v) => wasmi::Val::F64(wasmi::F64::from_bits(v)),
    }
}

/// Index spaces of a component being instantiated.
#[derive(Default)]
struct Linking {
    modules: Vec<std::ops::Range<usize>>,
    core_instances: Vec<CoreInstance>,
    core_funcs: Vec<Func>,
    core_memories: Vec<Memory>,
    core_tables: Vec<wasmi::Table>,
    core_globals: Vec<wasmi::Global>,
    funcs: Vec<ComponentFunc>,
    instances: Vec<ComponentInstance>,
    imports: Vec<Arc<Import>>,
    exports: HashMap<String, Export>,
}

fn at<'a, T>(space: &'a [T], index: u32, what: &str) -> Result<&'a T, Error> {
    space.get(index as usize).ok_or_else(|| Error::Load(format!("no {what} at index {index}")))
}

/// The memory, realloc and post-return a `canon` definition names.
struct Options {
    memory: Option<Memory>,
    realloc: Option<Func>,
    post_return: Option<Func>,
}

impl Linking {
    fn options(&self, options: &[CanonicalOption]) -> Result<Options, Error> {
        let mut out = Options { memory: None, realloc: None, post_return: None };
        for option in options {
            match option {
                CanonicalOption::UTF8 => {}
                CanonicalOption::Memory(i) => out.memory = Some(*at(&self.core_memories, *i, "core memory")?),
                CanonicalOption::Realloc(i) => out.realloc = Some(*at(&self.core_funcs, *i, "core function")?),
                CanonicalOption::PostReturn(i) => {
                    out.post_return = Some(*at(&self.core_funcs, *i, "core function")?)
                }
                other => unsupported!("canonical option {other:?}"),
            }
        }
        Ok(out)
    }

    /// A wasmi host function standing in for import number `self.imports.len()`.
    fn host_func(
        &mut self,
        store: &mut Store<StoreLimits>,
        import: Import,
        params: Vec<Core>,
        results: Vec<Core>,
    ) -> Func {
        let index = self.imports.len();
        self.imports.push(Arc::new(import));
        let ty = FuncType::new(params.into_iter().map(val_type), results.into_iter().map(val_type));
        Func::new(store, ty, move |_caller, params, _results| {
            let params = params.iter().map(from_wasmi).collect::<Result<Vec<_>, _>>();
            match params {
                Ok(params) => Err(wasmi::Error::host(Suspend { import: index, params })),
                Err(e) => Err(wasmi::Error::new(e.to_string())),
            }
        })
    }

    fn core_export(&self, store: &Store<StoreLimits>, instance: u32, name: &str) -> Result<Extern, Error> {
        let found = match at(&self.core_instances, instance, "core instance")? {
            CoreInstance::Module(instance) => instance.get_export(store, name),
            CoreInstance::Synthetic(items) => items.get(name).cloned(),
        };
        found.ok_or_else(|| Error::Load(format!("core instance {instance} has no export '{name}'")))
    }
}

impl Instance {
    /// Instantiate a component. No guest code runs that calls an import: a
    /// core module whose start function does is refused by the trap it raises.
    pub fn new(bytes: &[u8], memory_limit: usize) -> Result<Self, Error> {
        let types = validate(bytes)?;

        let mut config = Config::default();
        config.consume_fuel(true);
        // Validated and translated a function at a time, on first call: a
        // plugin is megabytes of code of which one run touches a fraction.
        config.compilation_mode(wasmi::CompilationMode::Lazy);
        let engine = Engine::new(&config);
        let limits = StoreLimitsBuilder::new().memory_size(memory_limit).build();
        let mut store = Store::new(&engine, limits);
        store.limiter(|limits| limits);

        let mut link = Linking::default();
        let mut depth = 0u32;
        for payload in Parser::new(0).parse_all(bytes) {
            let payload = payload.map_err(load_err)?;
            match payload {
                Payload::Version { encoding, .. } if depth == 0 => {
                    if encoding != Encoding::Component {
                        return Err(Error::Load("not a WebAssembly component".to_owned()));
                    }
                }
                Payload::ModuleSection { unchecked_range, .. } => {
                    if depth == 0 {
                        link.modules.push(unchecked_range);
                    }
                    depth += 1;
                }
                Payload::ComponentSection { .. } => unsupported!("a component nested in the component"),
                Payload::End(_) => depth = depth.saturating_sub(1),
                // Everything else at depth is a core module's own section.
                _ if depth > 0 => {}

                Payload::ComponentImportSection(reader) => {
                    for import in reader {
                        let import = import.map_err(load_err)?;
                        let name = import.name.0.to_owned();
                        match import.ty {
                            ComponentTypeRef::Func(_) => {
                                link.funcs.push(ComponentFunc::Host { interface: String::new(), name })
                            }
                            ComponentTypeRef::Instance(_) => link.instances.push(ComponentInstance::Import(name)),
                            ComponentTypeRef::Type(_) => {}
                            other => unsupported!("import '{name}' of {other:?}"),
                        }
                    }
                }

                Payload::ComponentAliasSection(reader) => {
                    for alias in reader {
                        match alias.map_err(load_err)? {
                            ComponentAlias::InstanceExport { kind, instance_index, name } => match kind {
                                ComponentExternalKind::Func => {
                                    let interface = match at(&link.instances, instance_index, "instance")? {
                                        ComponentInstance::Import(interface) => interface.clone(),
                                        ComponentInstance::Other => {
                                            unsupported!("alias of '{name}' from an instance that is not an import")
                                        }
                                    };
                                    link.funcs.push(ComponentFunc::Host { interface, name: name.to_owned() });
                                }
                                ComponentExternalKind::Instance => link.instances.push(ComponentInstance::Other),
                                ComponentExternalKind::Type => {}
                                other => unsupported!("alias of {other:?} '{name}'"),
                            },
                            ComponentAlias::CoreInstanceExport { kind, instance_index, name } => {
                                let item = link.core_export(&store, instance_index, name)?;
                                let mismatch = || Error::Load(format!("core export '{name}' is not a {kind:?}"));
                                match kind {
                                    ExternalKind::Func => {
                                        link.core_funcs.push(item.into_func().ok_or_else(mismatch)?)
                                    }
                                    ExternalKind::Memory => {
                                        link.core_memories.push(item.into_memory().ok_or_else(mismatch)?)
                                    }
                                    ExternalKind::Table => {
                                        link.core_tables.push(item.into_table().ok_or_else(mismatch)?)
                                    }
                                    ExternalKind::Global => {
                                        link.core_globals.push(item.into_global().ok_or_else(mismatch)?)
                                    }
                                    other => unsupported!("alias of core {other:?} '{name}'"),
                                }
                            }
                            ComponentAlias::Outer { kind, .. } => unsupported!("outer alias of {kind:?}"),
                        }
                    }
                }

                Payload::ComponentCanonicalSection(reader) => {
                    for canon in reader {
                        match canon.map_err(load_err)? {
                            CanonicalFunction::Lift { core_func_index, options, .. } => {
                                let ty = func_type(&types, link.funcs.len() as u32)?;
                                let Options { memory, realloc, post_return } = link.options(&options)?;
                                let func = *at(&link.core_funcs, core_func_index, "core function")?;
                                link.funcs.push(ComponentFunc::Lifted(Export { ty, func, memory, realloc, post_return }));
                            }
                            CanonicalFunction::Lower { func_index, options } => {
                                let (interface, name) = match at(&link.funcs, func_index, "function")? {
                                    ComponentFunc::Host { interface, name } => (interface.clone(), name.clone()),
                                    ComponentFunc::Lifted(_) => unsupported!("lowering a function the guest defines"),
                                };
                                let ty = func_type(&types, func_index)?;
                                let Options { memory, realloc, .. } = link.options(&options)?;
                                let (params, results) = ty.lowered_signature();
                                let import = Import { interface, name, kind: ImportKind::Lowered { ty, memory, realloc } };
                                let func = link.host_func(&mut store, import, params, results);
                                link.core_funcs.push(func);
                            }
                            CanonicalFunction::ResourceDrop { .. } => {
                                let import = Import {
                                    interface: String::new(),
                                    name: "resource.drop".to_owned(),
                                    kind: ImportKind::ResourceDrop,
                                };
                                let func = link.host_func(&mut store, import, vec![Core::I32], Vec::new());
                                link.core_funcs.push(func);
                            }
                            other => unsupported!("canonical built-in {other:?}"),
                        }
                    }
                }

                Payload::InstanceSection(reader) => {
                    for instance in reader {
                        let instance = match instance.map_err(load_err)? {
                            CoreInstanceDecl::Instantiate { module_index, args } => {
                                let mut named = HashMap::new();
                                for arg in args.iter() {
                                    let InstantiationArgKind::Instance = arg.kind;
                                    named.insert(arg.name, arg.index);
                                }
                                let range = at(&link.modules, module_index, "core module")?.clone();
                                let module = Module::new(&engine, &bytes[range]).map_err(load_err)?;
                                let mut externs = Vec::new();
                                for import in module.imports() {
                                    let Some(instance) = named.get(import.module()) else {
                                        return Err(Error::Load(format!(
                                            "core module {module_index} imports from '{}', which it was not given",
                                            import.module()
                                        )));
                                    };
                                    externs.push(link.core_export(&store, *instance, import.name())?);
                                }
                                // A start function may run here, and translation
                                // is charged to whoever first calls a function.
                                store.set_fuel(REALLOC_FUEL).map_err(load_err)?;
                                let instance = wasmi::Instance::new(&mut store, &module, &externs).map_err(load_err)?;
                                CoreInstance::Module(instance)
                            }
                            CoreInstanceDecl::FromExports(exports) => {
                                let mut items = HashMap::new();
                                for export in exports.iter() {
                                    let item = match export.kind {
                                        ExternalKind::Func => {
                                            Extern::Func(*at(&link.core_funcs, export.index, "core function")?)
                                        }
                                        ExternalKind::Memory => {
                                            Extern::Memory(*at(&link.core_memories, export.index, "core memory")?)
                                        }
                                        ExternalKind::Table => {
                                            Extern::Table(*at(&link.core_tables, export.index, "core table")?)
                                        }
                                        ExternalKind::Global => {
                                            Extern::Global(*at(&link.core_globals, export.index, "core global")?)
                                        }
                                        other => unsupported!("core export of {other:?}"),
                                    };
                                    items.insert(export.name.to_owned(), item);
                                }
                                CoreInstance::Synthetic(items)
                            }
                        };
                        link.core_instances.push(instance);
                    }
                }

                Payload::ComponentExportSection(reader) => {
                    for export in reader {
                        let export = export.map_err(load_err)?;
                        match export.kind {
                            // An export is itself a new entry of the index space.
                            ComponentExternalKind::Func => {
                                let func = at(&link.funcs, export.index, "function")?.clone();
                                if let ComponentFunc::Lifted(lifted) = &func {
                                    link.exports.insert(export.name.0.to_owned(), lifted.clone());
                                }
                                link.funcs.push(func);
                            }
                            ComponentExternalKind::Type => {}
                            other => unsupported!("export '{}' of {other:?}", export.name.0),
                        }
                    }
                }

                Payload::ComponentInstanceSection(_) => unsupported!("component instances"),
                Payload::ComponentStartSection { .. } => unsupported!("a component start function"),
                Payload::CoreTypeSection(_)
                | Payload::ComponentTypeSection(_)
                | Payload::CustomSection(_)
                | Payload::Version { .. } => {}
                other => unsupported!("component section {other:?}"),
            }
        }

        Ok(Self { store, imports: link.imports, exports: link.exports })
    }

    pub fn has_export(&self, name: &str) -> bool {
        self.exports.contains_key(name)
    }

    /// Call an exported function.
    pub async fn call(&mut self, name: &str, args: &[Val], host: &mut dyn Host) -> Result<Option<Val>, Error> {
        let export = self
            .exports
            .get(name)
            .cloned()
            .ok_or_else(|| Error::Load(format!("component has no export '{name}'")))?;

        let core_args = {
            let mut guest = GuestCx { store: &mut self.store, memory: export.memory, realloc: export.realloc };
            export.ty.lower_export_args(&mut guest, args)?
        };
        let results = self.run(export.func, &core_args, export.ty.lifted_results().len(), host).await?;
        let value = {
            let memory = export.memory.map(|m| m.data(&self.store)).unwrap_or(&[]);
            export.ty.lift_export_result(memory, &results)?
        };
        if let Some(post_return) = export.post_return {
            self.run(post_return, &results, 0, host).await?;
        }
        Ok(value)
    }

    /// Run a core function to completion, serving the imports it calls.
    async fn run(
        &mut self,
        func: Func,
        params: &[CoreVal],
        results: usize,
        host: &mut dyn Host,
    ) -> Result<Vec<CoreVal>, Error> {
        let params: Vec<wasmi::Val> = params.iter().copied().map(to_wasmi).collect();
        let mut out = vec![wasmi::Val::I32(0); results];

        host.checkpoint().await?;
        self.store.set_fuel(FUEL_SLICE).map_err(trap)?;
        let mut state = func.call_resumable(&mut self.store, &params, &mut out).map_err(trap)?;
        loop {
            state = match state {
                ResumableCall::Finished => break,
                ResumableCall::OutOfFuel(parked) => {
                    host.checkpoint().await?;
                    self.store.set_fuel(FUEL_SLICE.max(parked.required_fuel())).map_err(trap)?;
                    parked.resume(&mut self.store, &mut out).map_err(trap)?
                }
                ResumableCall::HostTrap(parked) => {
                    let Some(suspend) = parked.host_error().downcast_ref::<Suspend>() else {
                        return Err(trap(parked.into_host_error()));
                    };
                    let import = self.imports[suspend.import].clone();
                    let core_params = suspend.params.clone();
                    let core_results = self.serve(&import, &core_params, host).await?;
                    host.checkpoint().await?;
                    self.store.set_fuel(FUEL_SLICE).map_err(trap)?;
                    let core_results: Vec<wasmi::Val> = core_results.into_iter().map(to_wasmi).collect();
                    parked.resume(&mut self.store, &core_results, &mut out).map_err(trap)?
                }
            };
        }
        out.iter().map(from_wasmi).collect()
    }

    /// Serve one import call: lift its arguments, ask the host, lower the answer.
    async fn serve(&mut self, import: &Import, params: &[CoreVal], host: &mut dyn Host) -> Result<Vec<CoreVal>, Error> {
        match &import.kind {
            ImportKind::ResourceDrop => {
                if let Some(CoreVal::I32(handle)) = params.first() {
                    host.drop_resource(*handle);
                }
                Ok(Vec::new())
            }
            ImportKind::Lowered { ty, memory, realloc } => {
                let args = {
                    let memory = memory.map(|m| m.data(&self.store)).unwrap_or(&[]);
                    ty.lift_import_args(memory, params)?
                };
                let value = host.call(&import.interface, &import.name, args).await?;
                let mut guest = GuestCx { store: &mut self.store, memory: *memory, realloc: *realloc };
                Ok(ty.lower_import_result(&mut guest, params, value.as_ref())?)
            }
        }
    }
}

/// The guest as [`abi`] sees it while a value is lowered into it.
struct GuestCx<'a> {
    store: &'a mut Store<StoreLimits>,
    memory: Option<Memory>,
    realloc: Option<Func>,
}

impl abi::Guest for GuestCx<'_> {
    fn memory(&mut self) -> abi::Result<&mut [u8]> {
        match self.memory {
            Some(memory) => Ok(memory.data_mut(&mut *self.store)),
            None => Err(AbiError("the function was given no memory to pass values through".to_owned())),
        }
    }

    fn realloc(&mut self, align: u32, size: u32) -> abi::Result<u32> {
        let Some(realloc) = self.realloc else {
            return Err(AbiError("the function was given no realloc to allocate with".to_owned()));
        };
        // Called to completion, not resumably: an allocator has no business
        // calling imports, and one that does fails here with the trap it raised.
        let fail = |e: wasmi::Error| AbiError(format!("guest realloc failed: {e}"));
        self.store.set_fuel(REALLOC_FUEL).map_err(fail)?;
        let args = [0, 0, align as i32, size as i32].map(wasmi::Val::I32);
        let mut out = [wasmi::Val::I32(0)];
        realloc.call(&mut *self.store, &args, &mut out).map_err(fail)?;
        let wasmi::Val::I32(ptr) = out[0] else {
            return Err(AbiError("guest realloc returned no pointer".to_owned()));
        };
        let ptr = ptr as u32;
        if align > 1 && !ptr.is_multiple_of(align) {
            return Err(AbiError(format!("guest realloc returned {ptr}, not aligned to {align}")));
        }
        Ok(ptr)
    }
}
