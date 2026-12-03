//! The component model's canonical ABI, over dynamically typed values.
//!
//! wasmtime generates this code per function from WIT at build time. A plugin
//! here is a component nobody has seen before the bundle arrives, so the types
//! are read out of the component itself ([`crate::component`]) and values are
//! moved between host and guest by walking those types at run time.
//!
//! Only what the synchronous ABI of WASI 0.2 needs is here: no `async`, no
//! `future`/`stream`, no guest-defined resources, UTF-8 strings only.

use std::fmt;

#[derive(Debug)]
pub struct AbiError(pub String);

impl fmt::Display for AbiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for AbiError {}

pub type Result<T> = std::result::Result<T, AbiError>;

macro_rules! bail {
    ($($arg:tt)*) => { return Err(AbiError(format!($($arg)*))) };
}

/// A component-level type, resolved to a tree.
#[derive(Clone, Debug, PartialEq)]
pub enum Ty {
    Bool,
    S8,
    U8,
    S16,
    U16,
    S32,
    U32,
    S64,
    U64,
    F32,
    F64,
    Char,
    String,
    List(Box<Ty>),
    Record(Vec<(String, Ty)>),
    Tuple(Vec<Ty>),
    Variant(Vec<(String, Option<Ty>)>),
    Enum(Vec<String>),
    Option(Box<Ty>),
    Result(Option<Box<Ty>>, Option<Box<Ty>>),
    Flags(Vec<String>),
    /// A handle to a resource, owned or borrowed. Every resource a plugin sees
    /// is the host's, and the host keeps one table for all of them, so which
    /// resource type a handle is of does not matter here.
    Own,
    Borrow,
}

/// A component-level value. Shaped like `wasmtime::component::Val`: records
/// and cases carry their names, so a host function reads and builds values by
/// name and a mistake in field order cannot silently produce a wrong layout.
#[derive(Clone, Debug, PartialEq)]
pub enum Val {
    Bool(bool),
    S8(i8),
    U8(u8),
    S16(i16),
    U16(u16),
    S32(i32),
    U32(u32),
    S64(i64),
    U64(u64),
    F32(f32),
    F64(f64),
    Char(char),
    String(String),
    List(Vec<Val>),
    /// A `list<u8>`, kept as bytes.
    Bytes(Vec<u8>),
    Record(Vec<(String, Val)>),
    Tuple(Vec<Val>),
    Variant(String, Option<Box<Val>>),
    Enum(String),
    Option(Option<Box<Val>>),
    Result(std::result::Result<Option<Box<Val>>, Option<Box<Val>>>),
    Flags(Vec<String>),
    Handle(u32),
}

impl Val {
    pub fn some(v: Val) -> Val {
        Val::Option(Some(Box::new(v)))
    }
    pub fn none() -> Val {
        Val::Option(None)
    }
    pub fn ok(v: Val) -> Val {
        Val::Result(Ok(Some(Box::new(v))))
    }
    pub fn ok_unit() -> Val {
        Val::Result(Ok(None))
    }
    pub fn err(v: Val) -> Val {
        Val::Result(Err(Some(Box::new(v))))
    }
    pub fn string(s: impl Into<String>) -> Val {
        Val::String(s.into())
    }
    pub fn enum_(s: &str) -> Val {
        Val::Enum(s.to_owned())
    }
    pub fn record<const N: usize>(fields: [(&str, Val); N]) -> Val {
        Val::Record(fields.into_iter().map(|(k, v)| (k.to_owned(), v)).collect())
    }

    /// Any integer, as an `i128`.
    fn int(&self) -> Option<i128> {
        Some(match self {
            Val::S8(v) => *v as i128,
            Val::U8(v) => *v as i128,
            Val::S16(v) => *v as i128,
            Val::U16(v) => *v as i128,
            Val::S32(v) => *v as i128,
            Val::U32(v) => *v as i128,
            Val::S64(v) => *v as i128,
            Val::U64(v) => *v as i128,
            Val::Handle(v) => *v as i128,
            _ => return None,
        })
    }

    pub fn as_u64(&self) -> Result<u64> {
        match self.int() {
            Some(v) => Ok(v as u64),
            None => bail!("expected an integer, got {self:?}"),
        }
    }
    pub fn as_u32(&self) -> Result<u32> {
        Ok(self.as_u64()? as u32)
    }
    pub fn as_bool(&self) -> Result<bool> {
        match self {
            Val::Bool(b) => Ok(*b),
            _ => bail!("expected a bool, got {self:?}"),
        }
    }
    pub fn as_str(&self) -> Result<&str> {
        match self {
            Val::String(s) => Ok(s),
            _ => bail!("expected a string, got {self:?}"),
        }
    }
    pub fn as_bytes(&self) -> Result<&[u8]> {
        match self {
            Val::Bytes(b) => Ok(b),
            _ => bail!("expected a list<u8>, got {self:?}"),
        }
    }
    pub fn as_list(&self) -> Result<&[Val]> {
        match self {
            Val::List(l) => Ok(l),
            _ => bail!("expected a list, got {self:?}"),
        }
    }
    pub fn field(&self, name: &str) -> Result<&Val> {
        match self {
            Val::Record(fields) => match fields.iter().find(|(k, _)| k == name) {
                Some((_, v)) => Ok(v),
                None => bail!("record has no field '{name}'"),
            },
            _ => bail!("expected a record with field '{name}', got {self:?}"),
        }
    }
    /// The name of an enum's or a variant's case, and its payload.
    pub fn case(&self) -> Result<(&str, Option<&Val>)> {
        match self {
            Val::Enum(name) => Ok((name, None)),
            Val::Variant(name, payload) => Ok((name, payload.as_deref())),
            _ => bail!("expected an enum or variant, got {self:?}"),
        }
    }
    pub fn has_flag(&self, name: &str) -> bool {
        matches!(self, Val::Flags(set) if set.iter().any(|f| f == name))
    }
}

/// A core wasm value type, as far as the canonical ABI uses them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Core {
    I32,
    I64,
    F32,
    F64,
}

/// A core wasm value. Floats are kept as bits, so a NaN passes through whole.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoreVal {
    I32(u32),
    I64(u64),
    F32(u32),
    F64(u64),
}

impl CoreVal {
    fn zero(ty: Core) -> Self {
        match ty {
            Core::I32 => CoreVal::I32(0),
            Core::I64 => CoreVal::I64(0),
            Core::F32 => CoreVal::F32(0),
            Core::F64 => CoreVal::F64(0),
        }
    }
    fn i32(self) -> Result<u32> {
        match self {
            CoreVal::I32(v) => Ok(v),
            other => bail!("expected a core i32, got {other:?}"),
        }
    }
}

pub const MAX_FLAT_PARAMS: usize = 16;
pub const MAX_FLAT_RESULTS: usize = 1;

fn align_to(offset: u32, align: u32) -> u32 {
    (offset + align - 1) & !(align - 1)
}

fn discriminant_size(cases: usize) -> u32 {
    match cases {
        0..=0x100 => 1,
        0x101..=0x10000 => 2,
        _ => 4,
    }
}

fn join(a: Core, b: Core) -> Core {
    match (a, b) {
        _ if a == b => a,
        (Core::I32, Core::F32) | (Core::F32, Core::I32) => Core::I32,
        _ => Core::I64,
    }
}

/// An `option`'s and a `result`'s cases have no names of their own.
const NONE_SOME: [&str; 2] = ["none", "some"];
const OK_ERR: [&str; 2] = ["ok", "error"];

impl Ty {
    /// The payload types of a variant-like type's cases, in order.
    fn cases(&self) -> Option<Vec<Option<&Ty>>> {
        Some(match self {
            Ty::Variant(cases) => cases.iter().map(|(_, ty)| ty.as_ref()).collect(),
            Ty::Enum(names) => names.iter().map(|_| None).collect(),
            Ty::Option(some) => vec![None, Some(some)],
            Ty::Result(ok, err) => vec![ok.as_deref(), err.as_deref()],
            _ => return None,
        })
    }

    pub fn align(&self) -> u32 {
        match self {
            Ty::Bool | Ty::S8 | Ty::U8 => 1,
            Ty::S16 | Ty::U16 => 2,
            Ty::S32 | Ty::U32 | Ty::F32 | Ty::Char | Ty::Own | Ty::Borrow => 4,
            Ty::S64 | Ty::U64 | Ty::F64 => 8,
            Ty::String | Ty::List(_) => 4,
            Ty::Record(fields) => fields.iter().map(|(_, t)| t.align()).max().unwrap_or(1),
            Ty::Tuple(types) => types.iter().map(Ty::align).max().unwrap_or(1),
            Ty::Flags(names) => flags_size(names.len()).max(1),
            Ty::Variant(_) | Ty::Enum(_) | Ty::Option(_) | Ty::Result(..) => {
                let cases = self.cases().expect("variant-like");
                let payload = cases.iter().flatten().map(|t| t.align()).max().unwrap_or(1);
                discriminant_size(cases.len()).max(payload)
            }
        }
    }

    pub fn size(&self) -> u32 {
        match self {
            Ty::Bool | Ty::S8 | Ty::U8 => 1,
            Ty::S16 | Ty::U16 => 2,
            Ty::S32 | Ty::U32 | Ty::F32 | Ty::Char | Ty::Own | Ty::Borrow => 4,
            Ty::S64 | Ty::U64 | Ty::F64 => 8,
            Ty::String | Ty::List(_) => 8,
            Ty::Record(fields) => struct_size(fields.iter().map(|(_, t)| t), self.align()),
            Ty::Tuple(types) => struct_size(types.iter(), self.align()),
            Ty::Flags(names) => flags_size(names.len()),
            Ty::Variant(_) | Ty::Enum(_) | Ty::Option(_) | Ty::Result(..) => {
                let cases = self.cases().expect("variant-like");
                let payload_size = cases.iter().flatten().map(|t| t.size()).max().unwrap_or(0);
                align_to(self.payload_offset() + payload_size, self.align())
            }
        }
    }

    /// Where a variant-like type's payload starts, past its discriminant.
    fn payload_offset(&self) -> u32 {
        let cases = self.cases().expect("variant-like");
        let payload_align = cases.iter().flatten().map(|t| t.align()).max().unwrap_or(1);
        align_to(discriminant_size(cases.len()), payload_align)
    }

    pub fn flatten(&self, out: &mut Vec<Core>) {
        match self {
            Ty::Bool
            | Ty::S8
            | Ty::U8
            | Ty::S16
            | Ty::U16
            | Ty::S32
            | Ty::U32
            | Ty::Char
            | Ty::Own
            | Ty::Borrow => out.push(Core::I32),
            Ty::S64 | Ty::U64 => out.push(Core::I64),
            Ty::F32 => out.push(Core::F32),
            Ty::F64 => out.push(Core::F64),
            Ty::String | Ty::List(_) => out.extend([Core::I32, Core::I32]),
            Ty::Record(fields) => fields.iter().for_each(|(_, t)| t.flatten(out)),
            Ty::Tuple(types) => types.iter().for_each(|t| t.flatten(out)),
            Ty::Flags(names) => {
                if !names.is_empty() {
                    out.push(Core::I32)
                }
            }
            Ty::Variant(_) | Ty::Enum(_) | Ty::Option(_) | Ty::Result(..) => {
                out.push(Core::I32);
                out.extend(self.flat_payload());
            }
        }
    }

    /// The flat types a variant-like type's payload occupies: each position
    /// is the join of what the cases put there.
    fn flat_payload(&self) -> Vec<Core> {
        let mut joined: Vec<Core> = Vec::new();
        for case in self.cases().expect("variant-like").into_iter().flatten() {
            let mut flat = Vec::new();
            case.flatten(&mut flat);
            for (i, ty) in flat.into_iter().enumerate() {
                match joined.get_mut(i) {
                    Some(have) => *have = join(*have, ty),
                    None => joined.push(ty),
                }
            }
        }
        joined
    }

    pub fn flat(&self) -> Vec<Core> {
        let mut out = Vec::new();
        self.flatten(&mut out);
        out
    }

    /// The name of case `index` of a variant-like type.
    fn case_name(&self, index: usize) -> &str {
        match self {
            Ty::Variant(cases) => &cases[index].0,
            Ty::Enum(names) => &names[index],
            Ty::Option(_) => NONE_SOME[index],
            Ty::Result(..) => OK_ERR[index],
            _ => unreachable!("not variant-like"),
        }
    }
}

fn flags_size(count: usize) -> u32 {
    match count {
        0 => 0,
        1..=8 => 1,
        9..=16 => 2,
        _ => 4,
    }
}

fn struct_size<'a>(fields: impl Iterator<Item = &'a Ty>, align: u32) -> u32 {
    let mut offset = 0;
    for field in fields {
        offset = align_to(offset, field.align()) + field.size();
    }
    align_to(offset, align)
}

/// A function's component-level type.
#[derive(Clone, Debug)]
pub struct FuncTy {
    pub params: Vec<(String, Ty)>,
    pub result: Option<Ty>,
}

impl FuncTy {
    fn params_tuple(&self) -> Ty {
        Ty::Tuple(self.params.iter().map(|(_, t)| t.clone()).collect())
    }

    pub fn flat_params(&self) -> Vec<Core> {
        self.params_tuple().flat()
    }

    pub fn flat_results(&self) -> Vec<Core> {
        self.result.as_ref().map(Ty::flat).unwrap_or_default()
    }

    /// The core signature a guest imports this function under.
    pub fn lowered_signature(&self) -> (Vec<Core>, Vec<Core>) {
        let mut params = self.flat_params();
        if params.len() > MAX_FLAT_PARAMS {
            params = vec![Core::I32];
        }
        let results = self.flat_results();
        if results.len() > MAX_FLAT_RESULTS {
            params.push(Core::I32);
            return (params, Vec::new());
        }
        (params, results)
    }

    /// Lift the arguments of a call the guest made to an import.
    pub fn lift_import_args(&self, mem: &[u8], core: &[CoreVal]) -> Result<Vec<Val>> {
        if self.flat_params().len() > MAX_FLAT_PARAMS {
            let ptr = core.first().copied().map(CoreVal::i32).transpose()?;
            let Some(ptr) = ptr else {
                bail!("missing argument pointer")
            };
            return match load(mem, ptr, &self.params_tuple())? {
                Val::Tuple(values) => Ok(values),
                _ => unreachable!("a tuple loads as a tuple"),
            };
        }
        let mut it = core.iter().copied();
        self.params.iter().map(|(_, ty)| lift_flat(mem, &mut it, ty)).collect()
    }

    /// Lower the result of an import back to the guest. `core_params` are the
    /// arguments the guest called with, whose last is the return pointer when
    /// the result does not fit in a core result.
    pub fn lower_import_result(
        &self,
        guest: &mut dyn Guest,
        core_params: &[CoreVal],
        value: Option<&Val>,
    ) -> Result<Vec<CoreVal>> {
        let Some(ty) = &self.result else {
            return Ok(Vec::new());
        };
        let Some(value) = value else {
            bail!("host function returned nothing where a value was expected")
        };
        if self.flat_results().len() > MAX_FLAT_RESULTS {
            let Some(ptr) = core_params.last() else {
                bail!("missing return pointer")
            };
            store(guest, ptr.i32()?, value, ty)?;
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        lower_flat(guest, value, ty, &mut out)?;
        Ok(out)
    }

    /// Lower the arguments of a call the host makes to an export.
    pub fn lower_export_args(&self, guest: &mut dyn Guest, args: &[Val]) -> Result<Vec<CoreVal>> {
        if args.len() != self.params.len() {
            bail!("expected {} arguments, got {}", self.params.len(), args.len());
        }
        if self.flat_params().len() > MAX_FLAT_PARAMS {
            let tuple = self.params_tuple();
            let ptr = guest.realloc(tuple.align(), tuple.size())?;
            store(guest, ptr, &Val::Tuple(args.to_vec()), &tuple)?;
            return Ok(vec![CoreVal::I32(ptr)]);
        }
        let mut out = Vec::new();
        for (value, (_, ty)) in args.iter().zip(&self.params) {
            lower_flat(guest, value, ty, &mut out)?;
        }
        Ok(out)
    }

    /// The core results an export returns.
    pub fn lifted_results(&self) -> Vec<Core> {
        let results = self.flat_results();
        match results.len() > MAX_FLAT_RESULTS {
            true => vec![Core::I32],
            false => results,
        }
    }

    /// Lift what an export returned.
    pub fn lift_export_result(&self, mem: &[u8], core: &[CoreVal]) -> Result<Option<Val>> {
        let Some(ty) = &self.result else {
            return Ok(None);
        };
        if self.flat_results().len() > MAX_FLAT_RESULTS {
            let Some(ptr) = core.first() else {
                bail!("missing result pointer")
            };
            return load(mem, ptr.i32()?, ty).map(Some);
        }
        lift_flat(mem, &mut core.iter().copied(), ty).map(Some)
    }
}

/// The guest side of a lowering: its memory, and its allocator.
pub trait Guest {
    fn memory(&mut self) -> Result<&mut [u8]>;
    /// Allocate `size` bytes at `align` in the guest, through its `realloc`.
    fn realloc(&mut self, align: u32, size: u32) -> Result<u32>;
}

fn slice(mem: &[u8], ptr: u32, len: u32) -> Result<&[u8]> {
    let (start, len) = (ptr as usize, len as usize);
    match start.checked_add(len).and_then(|end| mem.get(start..end)) {
        Some(bytes) => Ok(bytes),
        None => bail!("pointer {ptr}+{len} is out of the guest's memory"),
    }
}

fn slice_mut(mem: &mut [u8], ptr: u32, len: u32) -> Result<&mut [u8]> {
    let (start, len) = (ptr as usize, len as usize);
    match start.checked_add(len).and_then(|end| mem.get_mut(start..end)) {
        Some(bytes) => Ok(bytes),
        None => bail!("pointer {ptr}+{len} is out of the guest's memory"),
    }
}

fn read_uint(mem: &[u8], ptr: u32, size: u32) -> Result<u64> {
    let mut buf = [0u8; 8];
    buf[..size as usize].copy_from_slice(slice(mem, ptr, size)?);
    Ok(u64::from_le_bytes(buf))
}

fn write_uint(mem: &mut [u8], ptr: u32, size: u32, value: u64) -> Result<()> {
    slice_mut(mem, ptr, size)?.copy_from_slice(&value.to_le_bytes()[..size as usize]);
    Ok(())
}

fn char_from(code: u32) -> Result<char> {
    match char::from_u32(code) {
        Some(c) => Ok(c),
        None => bail!("{code:#x} is not a unicode scalar value"),
    }
}

fn load_string(mem: &[u8], ptr: u32, len: u32) -> Result<Val> {
    match std::str::from_utf8(slice(mem, ptr, len)?) {
        Ok(s) => Ok(Val::String(s.to_owned())),
        Err(_) => bail!("string is not valid UTF-8"),
    }
}

fn load_list(mem: &[u8], ptr: u32, len: u32, elem: &Ty) -> Result<Val> {
    if *elem == Ty::U8 {
        return Ok(Val::Bytes(slice(mem, ptr, len)?.to_vec()));
    }
    let size = elem.size();
    // Checked before anything is loaded, so a length the guest made up cannot
    // make the host allocate for it.
    let Some(total) = len.checked_mul(size) else {
        bail!("list of {len} elements is too large")
    };
    slice(mem, ptr, total)?;
    (0..len).map(|i| load(mem, ptr + i * size, elem)).collect::<Result<_>>().map(Val::List)
}

fn flags_from(names: &[String], bits: u64) -> Val {
    Val::Flags(
        names.iter().enumerate().filter(|(i, _)| bits & (1 << i) != 0).map(|(_, n)| n.clone()).collect(),
    )
}

fn flags_bits(names: &[String], value: &Val) -> Result<u64> {
    let Val::Flags(set) = value else {
        bail!("expected flags, got {value:?}")
    };
    let mut bits = 0;
    for flag in set {
        match names.iter().position(|n| n == flag) {
            Some(i) => bits |= 1 << i,
            None => bail!("no flag named '{flag}'"),
        }
    }
    Ok(bits)
}

/// Build the value of case `index` of a variant-like type.
fn make_case(ty: &Ty, index: usize, payload: Option<Val>) -> Val {
    let payload = payload.map(Box::new);
    match ty {
        Ty::Variant(_) => Val::Variant(ty.case_name(index).to_owned(), payload),
        Ty::Enum(_) => Val::Enum(ty.case_name(index).to_owned()),
        Ty::Option(_) => Val::Option(payload),
        Ty::Result(..) => Val::Result(match index {
            0 => Ok(payload),
            _ => Err(payload),
        }),
        _ => unreachable!("not variant-like"),
    }
}

/// Take a variant-like value apart into its case index and payload.
fn split_case<'a>(ty: &Ty, value: &'a Val) -> Result<(usize, Option<&'a Val>)> {
    let named = |name: &str| -> Result<usize> {
        let count = ty.cases().expect("variant-like").len();
        match (0..count).find(|i| ty.case_name(*i) == name) {
            Some(i) => Ok(i),
            None => bail!("no case named '{name}'"),
        }
    };
    Ok(match (ty, value) {
        (Ty::Variant(_), Val::Variant(name, payload)) => (named(name)?, payload.as_deref()),
        (Ty::Variant(_), Val::Enum(name)) => (named(name)?, None),
        (Ty::Enum(_), Val::Enum(name)) => (named(name)?, None),
        (Ty::Option(_), Val::Option(payload)) => (payload.is_some() as usize, payload.as_deref()),
        (Ty::Result(..), Val::Result(Ok(payload))) => (0, payload.as_deref()),
        (Ty::Result(..), Val::Result(Err(payload))) => (1, payload.as_deref()),
        _ => bail!("value {value:?} does not fit type {ty:?}"),
    })
}

/// Read a value out of linear memory.
pub fn load(mem: &[u8], ptr: u32, ty: &Ty) -> Result<Val> {
    Ok(match ty {
        Ty::Bool => Val::Bool(read_uint(mem, ptr, 1)? != 0),
        Ty::S8 => Val::S8(read_uint(mem, ptr, 1)? as i8),
        Ty::U8 => Val::U8(read_uint(mem, ptr, 1)? as u8),
        Ty::S16 => Val::S16(read_uint(mem, ptr, 2)? as i16),
        Ty::U16 => Val::U16(read_uint(mem, ptr, 2)? as u16),
        Ty::S32 => Val::S32(read_uint(mem, ptr, 4)? as i32),
        Ty::U32 => Val::U32(read_uint(mem, ptr, 4)? as u32),
        Ty::S64 => Val::S64(read_uint(mem, ptr, 8)? as i64),
        Ty::U64 => Val::U64(read_uint(mem, ptr, 8)?),
        Ty::F32 => Val::F32(f32::from_bits(read_uint(mem, ptr, 4)? as u32)),
        Ty::F64 => Val::F64(f64::from_bits(read_uint(mem, ptr, 8)?)),
        Ty::Char => Val::Char(char_from(read_uint(mem, ptr, 4)? as u32)?),
        Ty::Own | Ty::Borrow => Val::Handle(read_uint(mem, ptr, 4)? as u32),
        Ty::String => {
            load_string(mem, read_uint(mem, ptr, 4)? as u32, read_uint(mem, ptr + 4, 4)? as u32)?
        }
        Ty::List(elem) => {
            let (data, len) = (read_uint(mem, ptr, 4)? as u32, read_uint(mem, ptr + 4, 4)? as u32);
            load_list(mem, data, len, elem)?
        }
        Ty::Record(fields) => {
            let mut offset = ptr;
            let mut values = Vec::with_capacity(fields.len());
            for (name, field) in fields {
                offset = align_to(offset, field.align());
                values.push((name.clone(), load(mem, offset, field)?));
                offset += field.size();
            }
            Val::Record(values)
        }
        Ty::Tuple(types) => {
            let mut offset = ptr;
            let mut values = Vec::with_capacity(types.len());
            for field in types {
                offset = align_to(offset, field.align());
                values.push(load(mem, offset, field)?);
                offset += field.size();
            }
            Val::Tuple(values)
        }
        Ty::Flags(names) => flags_from(names, read_uint(mem, ptr, flags_size(names.len()))?),
        Ty::Variant(_) | Ty::Enum(_) | Ty::Option(_) | Ty::Result(..) => {
            let cases = ty.cases().expect("variant-like");
            let index = read_uint(mem, ptr, discriminant_size(cases.len()))? as usize;
            let Some(case) = cases.get(index) else {
                bail!("discriminant {index} is out of range")
            };
            let payload = match case {
                Some(case) => Some(load(mem, ptr + ty.payload_offset(), case)?),
                None => None,
            };
            make_case(ty, index, payload)
        }
    })
}

fn write_int(guest: &mut dyn Guest, ptr: u32, size: u32, value: &Val) -> Result<()> {
    let Some(v) = value.int() else {
        bail!("expected an integer, got {value:?}")
    };
    write_uint(guest.memory()?, ptr, size, v as u64)
}

/// Copy `bytes` into fresh guest memory, returning where.
fn store_bytes(guest: &mut dyn Guest, bytes: &[u8], align: u32) -> Result<(u32, u32)> {
    let Ok(len) = u32::try_from(bytes.len()) else {
        bail!("{} bytes do not fit in a guest", bytes.len())
    };
    let ptr = guest.realloc(align, len)?;
    slice_mut(guest.memory()?, ptr, len)?.copy_from_slice(bytes);
    Ok((ptr, len))
}

fn store_list(guest: &mut dyn Guest, value: &Val, elem: &Ty) -> Result<(u32, u32)> {
    match value {
        Val::Bytes(bytes) if *elem == Ty::U8 => store_bytes(guest, bytes, 1),
        Val::List(values) => {
            let size = elem.size();
            let total = u32::try_from(values.len()).ok().and_then(|n| n.checked_mul(size));
            let Some(total) = total else {
                bail!("list of {} elements is too large", values.len())
            };
            let ptr = guest.realloc(elem.align(), total)?;
            slice(guest.memory()?, ptr, total)?;
            for (i, value) in values.iter().enumerate() {
                store(guest, ptr + i as u32 * size, value, elem)?;
            }
            Ok((ptr, values.len() as u32))
        }
        _ => bail!("value {value:?} does not fit type list<{elem:?}>"),
    }
}

fn record_field<'a>(fields: &'a [(String, Val)], name: &str) -> Result<&'a Val> {
    match fields.iter().find(|(k, _)| k == name) {
        Some((_, v)) => Ok(v),
        None => bail!("record value is missing field '{name}'"),
    }
}

/// Write a value into linear memory at `ptr`.
pub fn store(guest: &mut dyn Guest, ptr: u32, value: &Val, ty: &Ty) -> Result<()> {
    match ty {
        Ty::Bool => write_uint(guest.memory()?, ptr, 1, value.as_bool()? as u64)?,
        Ty::S8 | Ty::U8 => write_int(guest, ptr, 1, value)?,
        Ty::S16 | Ty::U16 => write_int(guest, ptr, 2, value)?,
        Ty::S32 | Ty::U32 | Ty::Own | Ty::Borrow => write_int(guest, ptr, 4, value)?,
        Ty::S64 | Ty::U64 => write_int(guest, ptr, 8, value)?,
        Ty::F32 => match value {
            Val::F32(v) => write_uint(guest.memory()?, ptr, 4, v.to_bits() as u64)?,
            _ => bail!("expected an f32, got {value:?}"),
        },
        Ty::F64 => match value {
            Val::F64(v) => write_uint(guest.memory()?, ptr, 8, v.to_bits())?,
            _ => bail!("expected an f64, got {value:?}"),
        },
        Ty::Char => match value {
            Val::Char(c) => write_uint(guest.memory()?, ptr, 4, *c as u64)?,
            _ => bail!("expected a char, got {value:?}"),
        },
        Ty::String => {
            let (data, len) = store_bytes(guest, value.as_str()?.as_bytes(), 1)?;
            write_uint(guest.memory()?, ptr, 4, data as u64)?;
            write_uint(guest.memory()?, ptr + 4, 4, len as u64)?;
        }
        Ty::List(elem) => {
            let (data, len) = store_list(guest, value, elem)?;
            write_uint(guest.memory()?, ptr, 4, data as u64)?;
            write_uint(guest.memory()?, ptr + 4, 4, len as u64)?;
        }
        Ty::Record(fields) => {
            let Val::Record(values) = value else {
                bail!("expected a record, got {value:?}")
            };
            let mut offset = ptr;
            for (name, field) in fields {
                offset = align_to(offset, field.align());
                store(guest, offset, record_field(values, name)?, field)?;
                offset += field.size();
            }
        }
        Ty::Tuple(types) => {
            let Val::Tuple(values) = value else {
                bail!("expected a tuple, got {value:?}")
            };
            if values.len() != types.len() {
                bail!("expected a tuple of {}, got one of {}", types.len(), values.len());
            }
            let mut offset = ptr;
            for (value, field) in values.iter().zip(types) {
                offset = align_to(offset, field.align());
                store(guest, offset, value, field)?;
                offset += field.size();
            }
        }
        Ty::Flags(names) => {
            let bits = flags_bits(names, value)?;
            write_uint(guest.memory()?, ptr, flags_size(names.len()), bits)?;
        }
        Ty::Variant(_) | Ty::Enum(_) | Ty::Option(_) | Ty::Result(..) => {
            let cases = ty.cases().expect("variant-like");
            let (index, payload) = split_case(ty, value)?;
            write_uint(guest.memory()?, ptr, discriminant_size(cases.len()), index as u64)?;
            match (cases[index], payload) {
                (Some(case), Some(payload)) => store(guest, ptr + ty.payload_offset(), payload, case)?,
                (None, None) => {}
                (Some(_), None) => bail!("case '{}' needs a payload", ty.case_name(index)),
                (None, Some(_)) => bail!("case '{}' takes no payload", ty.case_name(index)),
            }
        }
    }
    Ok(())
}

fn next(it: &mut dyn Iterator<Item = CoreVal>) -> Result<CoreVal> {
    match it.next() {
        Some(v) => Ok(v),
        None => bail!("ran out of core values"),
    }
}

/// Read a value out of core values (function arguments or results).
pub fn lift_flat(mem: &[u8], it: &mut dyn Iterator<Item = CoreVal>, ty: &Ty) -> Result<Val> {
    Ok(match ty {
        Ty::Bool => Val::Bool(next(it)?.i32()? != 0),
        Ty::S8 => Val::S8(next(it)?.i32()? as i8),
        Ty::U8 => Val::U8(next(it)?.i32()? as u8),
        Ty::S16 => Val::S16(next(it)?.i32()? as i16),
        Ty::U16 => Val::U16(next(it)?.i32()? as u16),
        Ty::S32 => Val::S32(next(it)?.i32()? as i32),
        Ty::U32 => Val::U32(next(it)?.i32()?),
        Ty::Char => Val::Char(char_from(next(it)?.i32()?)?),
        Ty::Own | Ty::Borrow => Val::Handle(next(it)?.i32()?),
        Ty::S64 | Ty::U64 => match next(it)? {
            CoreVal::I64(v) if *ty == Ty::S64 => Val::S64(v as i64),
            CoreVal::I64(v) => Val::U64(v),
            other => bail!("expected a core i64, got {other:?}"),
        },
        Ty::F32 => match next(it)? {
            CoreVal::F32(bits) => Val::F32(f32::from_bits(bits)),
            other => bail!("expected a core f32, got {other:?}"),
        },
        Ty::F64 => match next(it)? {
            CoreVal::F64(bits) => Val::F64(f64::from_bits(bits)),
            other => bail!("expected a core f64, got {other:?}"),
        },
        Ty::String => {
            let (ptr, len) = (next(it)?.i32()?, next(it)?.i32()?);
            load_string(mem, ptr, len)?
        }
        Ty::List(elem) => {
            let (ptr, len) = (next(it)?.i32()?, next(it)?.i32()?);
            load_list(mem, ptr, len, elem)?
        }
        Ty::Record(fields) => Val::Record(
            fields
                .iter()
                .map(|(name, field)| Ok((name.clone(), lift_flat(mem, it, field)?)))
                .collect::<Result<_>>()?,
        ),
        Ty::Tuple(types) => {
            Val::Tuple(types.iter().map(|field| lift_flat(mem, it, field)).collect::<Result<_>>()?)
        }
        Ty::Flags(names) => match names.is_empty() {
            true => Val::Flags(Vec::new()),
            false => flags_from(names, next(it)?.i32()? as u64),
        },
        Ty::Variant(_) | Ty::Enum(_) | Ty::Option(_) | Ty::Result(..) => {
            let cases = ty.cases().expect("variant-like");
            let index = next(it)?.i32()? as usize;
            let Some(case) = cases.get(index) else {
                bail!("discriminant {index} is out of range")
            };
            // The payload occupies as many core values as the widest case,
            // each of the joined type; narrow them back to this case's.
            let joined: Vec<CoreVal> =
                ty.flat_payload().iter().map(|_| next(it)).collect::<Result<_>>()?;
            let payload = match case {
                Some(case) => {
                    let narrowed: Vec<CoreVal> = case
                        .flat()
                        .into_iter()
                        .zip(&joined)
                        .map(|(want, have)| narrow(*have, want))
                        .collect::<Result<_>>()?;
                    Some(lift_flat(mem, &mut narrowed.into_iter(), case)?)
                }
                None => None,
            };
            make_case(ty, index, payload)
        }
    })
}

/// A joined payload value, back as the type one case put there.
fn narrow(have: CoreVal, want: Core) -> Result<CoreVal> {
    Ok(match (have, want) {
        (CoreVal::I32(v), Core::I32) => CoreVal::I32(v),
        (CoreVal::I32(v), Core::F32) => CoreVal::F32(v),
        (CoreVal::I64(v), Core::I64) => CoreVal::I64(v),
        (CoreVal::I64(v), Core::I32) => CoreVal::I32(v as u32),
        (CoreVal::I64(v), Core::F32) => CoreVal::F32(v as u32),
        (CoreVal::I64(v), Core::F64) => CoreVal::F64(v),
        (CoreVal::F32(v), Core::F32) => CoreVal::F32(v),
        (CoreVal::F64(v), Core::F64) => CoreVal::F64(v),
        _ => bail!("cannot read {have:?} as {want:?}"),
    })
}

/// One case's payload value, as the joined type of its position.
fn widen(have: CoreVal, want: Core) -> Result<CoreVal> {
    Ok(match (have, want) {
        (CoreVal::I32(v), Core::I32) => CoreVal::I32(v),
        (CoreVal::F32(v), Core::I32) => CoreVal::I32(v),
        (CoreVal::I64(v), Core::I64) => CoreVal::I64(v),
        (CoreVal::I32(v), Core::I64) => CoreVal::I64(v as u64),
        (CoreVal::F32(v), Core::I64) => CoreVal::I64(v as u64),
        (CoreVal::F64(v), Core::I64) => CoreVal::I64(v),
        (CoreVal::F32(v), Core::F32) => CoreVal::F32(v),
        (CoreVal::F64(v), Core::F64) => CoreVal::F64(v),
        _ => bail!("cannot pass {have:?} as {want:?}"),
    })
}

fn flat_int(value: &Val) -> Result<i128> {
    match value.int() {
        Some(v) => Ok(v),
        None => bail!("expected an integer, got {value:?}"),
    }
}

/// Write a value as core values (function arguments or results).
pub fn lower_flat(guest: &mut dyn Guest, value: &Val, ty: &Ty, out: &mut Vec<CoreVal>) -> Result<()> {
    match ty {
        Ty::Bool => out.push(CoreVal::I32(value.as_bool()? as u32)),
        // Signed values are sign-extended to the core type's width, unsigned
        // ones zero-extended: `as` on the narrow type does both.
        Ty::S8 => out.push(CoreVal::I32(flat_int(value)? as i8 as i32 as u32)),
        Ty::U8 => out.push(CoreVal::I32(flat_int(value)? as u8 as u32)),
        Ty::S16 => out.push(CoreVal::I32(flat_int(value)? as i16 as i32 as u32)),
        Ty::U16 => out.push(CoreVal::I32(flat_int(value)? as u16 as u32)),
        Ty::S32 | Ty::U32 | Ty::Own | Ty::Borrow => out.push(CoreVal::I32(flat_int(value)? as u32)),
        Ty::S64 | Ty::U64 => out.push(CoreVal::I64(flat_int(value)? as u64)),
        Ty::F32 => match value {
            Val::F32(v) => out.push(CoreVal::F32(v.to_bits())),
            _ => bail!("expected an f32, got {value:?}"),
        },
        Ty::F64 => match value {
            Val::F64(v) => out.push(CoreVal::F64(v.to_bits())),
            _ => bail!("expected an f64, got {value:?}"),
        },
        Ty::Char => match value {
            Val::Char(c) => out.push(CoreVal::I32(*c as u32)),
            _ => bail!("expected a char, got {value:?}"),
        },
        Ty::String => {
            let (ptr, len) = store_bytes(guest, value.as_str()?.as_bytes(), 1)?;
            out.extend([CoreVal::I32(ptr), CoreVal::I32(len)]);
        }
        Ty::List(elem) => {
            let (ptr, len) = store_list(guest, value, elem)?;
            out.extend([CoreVal::I32(ptr), CoreVal::I32(len)]);
        }
        Ty::Record(fields) => {
            let Val::Record(values) = value else {
                bail!("expected a record, got {value:?}")
            };
            for (name, field) in fields {
                lower_flat(guest, record_field(values, name)?, field, out)?;
            }
        }
        Ty::Tuple(types) => {
            let Val::Tuple(values) = value else {
                bail!("expected a tuple, got {value:?}")
            };
            if values.len() != types.len() {
                bail!("expected a tuple of {}, got one of {}", types.len(), values.len());
            }
            for (value, field) in values.iter().zip(types) {
                lower_flat(guest, value, field, out)?;
            }
        }
        Ty::Flags(names) => {
            let bits = flags_bits(names, value)?;
            if !names.is_empty() {
                out.push(CoreVal::I32(bits as u32));
            }
        }
        Ty::Variant(_) | Ty::Enum(_) | Ty::Option(_) | Ty::Result(..) => {
            let cases = ty.cases().expect("variant-like");
            let (index, payload) = split_case(ty, value)?;
            out.push(CoreVal::I32(index as u32));
            let mut flat = Vec::new();
            match (cases[index], payload) {
                (Some(case), Some(payload)) => lower_flat(guest, payload, case, &mut flat)?,
                (None, None) => {}
                (Some(_), None) => bail!("case '{}' needs a payload", ty.case_name(index)),
                (None, Some(_)) => bail!("case '{}' takes no payload", ty.case_name(index)),
            }
            for (i, want) in ty.flat_payload().into_iter().enumerate() {
                out.push(match flat.get(i) {
                    Some(have) => widen(*have, want)?,
                    None => CoreVal::zero(want),
                });
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A guest that is a byte buffer with a bump allocator.
    struct Bump {
        mem: Vec<u8>,
        next: u32,
    }

    impl Guest for Bump {
        fn memory(&mut self) -> Result<&mut [u8]> {
            Ok(&mut self.mem)
        }
        fn realloc(&mut self, align: u32, size: u32) -> Result<u32> {
            let ptr = align_to(self.next, align.max(1));
            self.next = ptr + size;
            Ok(ptr)
        }
    }

    fn guest() -> Bump {
        Bump { mem: vec![0; 1 << 16], next: 8 }
    }

    fn round_trip(ty: &Ty, value: &Val) {
        let mut g = guest();
        let ptr = g.realloc(ty.align(), ty.size()).unwrap();
        store(&mut g, ptr, value, ty).unwrap();
        assert_eq!(&load(&g.mem, ptr, ty).unwrap(), value, "through memory");

        let mut flat = Vec::new();
        lower_flat(&mut g, value, ty, &mut flat).unwrap();
        assert_eq!(flat.len(), ty.flat().len(), "flat width");
        assert_eq!(&lift_flat(&g.mem, &mut flat.into_iter(), ty).unwrap(), value, "through flat values");
    }

    #[test]
    fn layouts_follow_the_canonical_abi() {
        // record { a: u8, b: u32, c: u8 } is laid out as a C struct.
        let rec = Ty::Record(vec![("a".into(), Ty::U8), ("b".into(), Ty::U32), ("c".into(), Ty::U8)]);
        assert_eq!((rec.size(), rec.align()), (12, 4));
        // option<u64>: a one-byte discriminant, then the payload at its alignment.
        let opt = Ty::Option(Box::new(Ty::U64));
        assert_eq!((opt.size(), opt.align()), (16, 8));
        // result<u32, string> joins to [i32, i32, i32].
        let res = Ty::Result(Some(Box::new(Ty::U32)), Some(Box::new(Ty::String)));
        assert_eq!(res.flat(), vec![Core::I32, Core::I32, Core::I32]);
        // result<f32, u64> joins f32 with i64 to i64.
        let res = Ty::Result(Some(Box::new(Ty::F32)), Some(Box::new(Ty::U64)));
        assert_eq!(res.flat(), vec![Core::I32, Core::I64]);
    }

    #[test]
    fn values_round_trip() {
        let datetime = Ty::Record(vec![("seconds".into(), Ty::U64), ("nanoseconds".into(), Ty::U32)]);
        let stat = Ty::Record(vec![
            ("type".into(), Ty::Enum(vec!["unknown".into(), "directory".into(), "regular-file".into()])),
            ("size".into(), Ty::U64),
            ("modified".into(), Ty::Option(Box::new(datetime))),
            ("names".into(), Ty::List(Box::new(Ty::String))),
            ("data".into(), Ty::List(Box::new(Ty::U8))),
            ("flags".into(), Ty::Flags(vec!["read".into(), "write".into()])),
        ]);
        let ty = Ty::Result(Some(Box::new(stat)), Some(Box::new(Ty::Enum(vec!["access".into(), "no-entry".into()]))));

        round_trip(
            &ty,
            &Val::ok(Val::record([
                ("type", Val::enum_("regular-file")),
                ("size", Val::U64(u64::MAX - 1)),
                ("modified", Val::some(Val::record([("seconds", Val::U64(7)), ("nanoseconds", Val::U32(9))]))),
                ("names", Val::List(vec![Val::string("a"), Val::string("héllo")])),
                ("data", Val::Bytes(vec![1, 2, 3])),
                ("flags", Val::Flags(vec!["write".into()])),
            ])),
        );
        round_trip(&ty, &Val::err(Val::enum_("no-entry")));

        let mixed = Ty::Result(Some(Box::new(Ty::F32)), Some(Box::new(Ty::U64)));
        round_trip(&mixed, &Val::ok(Val::F32(1.5)));
        round_trip(&mixed, &Val::err(Val::U64(u64::MAX)));
        round_trip(&Ty::Tuple(vec![Ty::S8, Ty::S16, Ty::Char]), &Val::Tuple(vec![Val::S8(-1), Val::S16(-2), Val::Char('é')]));
    }

    #[test]
    fn a_pointer_outside_memory_is_refused() {
        let g = guest();
        let mut it = [CoreVal::I32(u32::MAX - 2), CoreVal::I32(8)].into_iter();
        assert!(lift_flat(&g.mem, &mut it, &Ty::String).is_err());
        let mut it = [CoreVal::I32(0), CoreVal::I32(u32::MAX)].into_iter();
        assert!(lift_flat(&g.mem, &mut it, &Ty::List(Box::new(Ty::U64))).is_err());
    }
}
