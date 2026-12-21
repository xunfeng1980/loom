//! Cache the exact internally emitted module. It contains neither input
//! pointers nor file digests. LLJIT owns the entry point until eviction.
use super::*;
use std::{
    collections::VecDeque,
    ffi::{c_char, c_void, CStr, CString},
    ptr::NonNull,
    sync::{Arc, Mutex, OnceLock},
};

type Entry = unsafe extern "C" fn(*const c_void, u64, *mut i64) -> i32;
unsafe extern "C" {
    fn loom_jit_compile(
        ir: *const c_char,
        entry: *mut Option<Entry>,
        err: *mut c_char,
        size: usize,
    ) -> *mut c_void;
    fn loom_jit_dispose(engine: *mut c_void);
}
struct Engine {
    handle: NonNull<c_void>,
    entry: Entry,
}
// SAFETY: ORC finishes compilation and symbol lookup before publication.
// The handle owns executable memory. It is never queried or mutated again
// and only the final owner disposes it, possibly on another thread.
unsafe impl Send for Engine {}
// SAFETY: published kernels have no mutable globals or host symbol lookup.
// Each invocation gets its own buffers. An Arc pins code until return.
unsafe impl Sync for Engine {}

impl Drop for Engine {
    fn drop(&mut self) {
        // SAFETY: all calls holding a reference to this engine have finished.
        unsafe { loom_jit_dispose(self.handle.as_ptr()) }
    }
}
impl Engine {
    fn compile(ir: &str) -> Result<Self> {
        let ir = CString::new(ir)?;
        let mut error = [0 as c_char; 1024];
        let mut entry = None;
        // SAFETY: all buffers live until compile returns. The bridge copies
        // the module and always NUL terminates the diagnostic on failure.
        let p =
            unsafe { loom_jit_compile(ir.as_ptr(), &mut entry, error.as_mut_ptr(), error.len()) };
        let handle = NonNull::new(p).with_context(|| {
            format!(
                "LLVM ORC: {}",
                unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy()
            )
        })?;
        Ok(Self {
            handle,
            entry: entry.context("missing kernel")?,
        })
    }
}
// Process-local only: target, native CPU, LLVM, ABI and compilation
// options are fixed by this loaded binary. Compare the exact emitted
// module rather than a file identity. Plans with the same code can share
// it without sharing authorization, counters, output or input addresses.
const CAPACITY: usize = 16;
type Compiled = OnceLock<Result<Engine, String>>;
static CACHE: Mutex<VecDeque<(String, Arc<Compiled>)>> = Mutex::new(VecDeque::new());

fn acquire(ir: &str) -> Result<Arc<Compiled>> {
    let mut cache = CACHE
        .lock()
        .map_err(|_| anyhow::anyhow!("JIT cache poisoned"))?;
    if let Some(index) = cache.iter().position(|(key, _)| key == ir) {
        let pair = cache.remove(index).expect("position found under lock");
        let slot = Arc::clone(&pair.1);
        cache.push_front(pair);
        return Ok(slot);
    }
    let slot = Arc::new(OnceLock::new());
    let evicted = if cache.len() == CAPACITY {
        cache.pop_back()
    } else {
        None
    };
    cache.push_front((ir.to_owned(), Arc::clone(&slot)));
    drop(cache);
    drop(evicted);
    Ok(slot)
}

pub(super) fn invoke(
    kernel: &Kernel,
    data: &Source,
    rows: usize,
    out: &mut [i64],
    offset: usize,
) -> Result<bool> {
    ensure!(
        rows != 0 && !matches!(kernel.layout, Layout::Variable(_)),
        "expected a nonempty fixed-width kernel"
    );
    // SAFETY: run() binds matching buffers. The record stream additionally
    // limits each invocation to a whole number of validated strides.
    let (code, hit) = unsafe { call(&kernel.ir, data, rows, out.as_mut_ptr())? };
    match (code, &kernel.layout) {
        (0, _) => {}
        (1, _) => bail!("JIT INTEGER overflow"),
        (-1, Layout::Words(_)) => bail!("non-finite scalar arithmetic result"),
        (group::GROUP_LIMIT, _) if kernel.group_keys != 0 => {
            bail!("group or materialization byte budget exceeded")
        }
        (group::STEP_LIMIT, _) if kernel.group_keys != 0 || kernel.post => {
            bail!("step budget exceeded")
        }
        (_, Layout::Records(layout)) => {
            record::failure(layout, code, offset + usize::try_from(out[0])?)?
        }
        (_, Layout::TypedRecords(layout)) => {
            layout.failure(code, offset + usize::try_from(out[0])?)?
        }
        _ => bail!("invalid JIT status"),
    }
    Ok(hit)
}

/// The caller must bind a nonempty source and writable output storage
/// matching this exact internally generated module, including nested buffers.
pub(super) unsafe fn call(
    ir: &str,
    data: &Source,
    rows: usize,
    out: *mut i64,
) -> Result<(i32, bool)> {
    // Wait for this exact kernel only. Neither compilation nor execution
    // holds the process-wide LRU lock. Avoid retaining transient errors.
    let slot = acquire(ir)?;
    let mut hit = true;
    let compiled = slot.get_or_init(|| {
        hit = false;
        Engine::compile(ir).map_err(|err| err.to_string())
    });
    let engine = match compiled {
        Ok(engine) => engine,
        Err(error) => {
            if let Ok(mut cache) = CACHE.lock() {
                cache.retain(|(_, entry)| !Arc::ptr_eq(entry, &slot));
            }
            bail!("{error}")
        }
    };
    let p = match data {
        Source::Bytes(b) | Source::Words(b) => b.as_ptr().cast(),
        Source::Values(v) => v.as_ptr().cast(),
        Source::Tensor(v) => v.as_ptr().cast(),
    };
    // SAFETY: caller binds buffers to this exact module. The Arc keeps
    // the entry alive even if another caller evicts it during execution.
    let code = unsafe { (engine.entry)(p, rows as u64, out) };
    Ok((code, hit))
}

struct FixedSum {
    ir: String,
    layout: FixedLayout,
    types: Vec<Type>,
    mapping: Vec<usize>,
    sums: usize,
}

impl FixedSum {
    fn lower(query: &Query) -> Result<Self> {
        let decoder = query.decoder.ok_or(Unsupported)?;
        let Decoder::Record(input) = decoder else {
            return Err(Unsupported.into());
        };
        let layout = input.fixed_layout().ok_or(Unsupported)?;
        let types = query.checked.output_types().to_vec();
        let mut root = query.checked.root().input.as_ref().ok_or(Unsupported)?;
        let post = if let Some(R::Project(project)) = &root.rel_type {
            if matches!(
                project
                    .input
                    .as_deref()
                    .and_then(|input| input.rel_type.as_ref()),
                Some(R::Aggregate(_))
            ) {
                let input = project.input.as_deref().ok_or(Unsupported)?;
                let mapping = project
                    .expressions
                    .iter()
                    .map(|expression| index(expression).map_err(|_| Unsupported.into()))
                    .collect::<Result<Vec<_>>>()?;
                root = input;
                Some(mapping)
            } else {
                None
            }
        } else {
            None
        };
        let Some(R::Aggregate(aggregate)) = &root.rel_type else {
            return Err(Unsupported.into());
        };
        if !aggregate.grouping_expressions.is_empty() || aggregate.measures.is_empty() {
            return Err(Unsupported.into());
        }
        let aggregate_mapping = crate::runtime::mapping(aggregate.as_ref())?;
        if post.as_ref().is_some_and(|mapping| {
            mapping
                .iter()
                .any(|&index| index >= aggregate_mapping.len())
        }) {
            return Err(Unsupported.into());
        }
        let mapping = post.unwrap_or_else(|| (0..aggregate_mapping.len()).collect());
        if mapping.len() != types.len() {
            return Err(Unsupported.into());
        }
        let mapping = mapping
            .into_iter()
            .map(|index| {
                usize::try_from(aggregate_mapping[index])
                    .ok()
                    .filter(|&index| index < aggregate.measures.len())
                    .ok_or(Unsupported.into())
            })
            .collect::<Result<Vec<_>>>()?;

        let mut current = aggregate.input.as_deref().ok_or(Unsupported)?;
        let mut stages = vec![];
        let scan_rel = loop {
            match current.rel_type.as_ref().ok_or(Unsupported)? {
                R::Read(_) => break current,
                R::Filter(filter) => {
                    stages.push(current.rel_type.as_ref().ok_or(Unsupported)?);
                    current = filter.input.as_deref().ok_or(Unsupported)?;
                }
                R::Project(project) => {
                    stages.push(current.rel_type.as_ref().ok_or(Unsupported)?);
                    current = project.input.as_deref().ok_or(Unsupported)?;
                }
                _ => return Err(Unsupported.into()),
            }
        };
        let mut emitter = Emitter::default();
        emitter.allow_bigint = true;
        let (scan_layout, mut fields) = scan(query, scan_rel, &mut emitter)?;
        if !matches!(scan_layout, Layout::Records(_)) {
            return Err(Unsupported.into());
        }
        for field in &mut fields {
            if field.ty == SlotType::RequiredBigInt {
                field.ty = SlotType::BigInt;
            }
        }
        let mut live = "true".to_owned();
        for stage in stages.into_iter().rev() {
            match stage {
                R::Filter(filter) => {
                    let condition = emitter.expr(
                        query,
                        filter.condition.as_deref().ok_or(Unsupported)?,
                        &fields,
                        &live,
                    )?;
                    let valid = emitter.valid(&condition);
                    let passed = emitter.test("eq", &condition.value, "1");
                    let passed = emitter.both(&valid, &passed);
                    live = emitter.both(&live, &passed);
                }
                R::Project(project) => {
                    fields = project
                        .expressions
                        .iter()
                        .map(|expression| emitter.project(query, expression, &fields, &live))
                        .collect::<Result<Vec<_>>>()?;
                }
                _ => return Err(Unsupported.into()),
            }
        }

        let mut phis = String::new();
        let mut stores = String::new();
        for (index, measure) in aggregate.measures.iter().enumerate() {
            let function = measure.measure.as_ref().ok_or(Unsupported)?;
            let signature = query.signature(function.function_reference)?;
            if !matches!(signature, "sum:i32" | "sum:i64") || function.arguments.len() != 1 {
                return Err(Unsupported.into());
            }
            if !matches!(
                function.output_type.as_ref().and_then(|ty| ty.kind.as_ref()),
                Some(Kind::I64(ty)) if ty.nullability == Nullability::Nullable as i32
            ) {
                return Err(Unsupported.into());
            }
            let value =
                emitter.project(query, argument(&function.arguments[0])?, &fields, &live)?;
            let value = if value.ty == SlotType::RequiredBigInt {
                Slot {
                    ty: SlotType::BigInt,
                    ..value
                }
            } else {
                value
            };
            if matches!(value.ty, SlotType::Boolean | SlotType::SkippedBytes)
                || (value.ty == SlotType::BigInt && !value.required)
            {
                return Err(Unsupported.into());
            }
            let valid = emitter.valid(&value);
            let include = emitter.both(&live, &valid);
            let sum = format!("%sum{index}");
            let seen = format!("%seen{index}");
            let pair = emitter.temp(format!(
                "call {{ i64, i1 }} @llvm.sadd.with.overflow.i64(i64 {sum}, i64 {})",
                value.value
            ));
            let added = emitter.temp(format!("extractvalue {{ i64, i1 }} {pair}, 0"));
            let overflow = emitter.temp(format!("extractvalue {{ i64, i1 }} {pair}, 1"));
            let fail = emitter.both(&include, &overflow);
            emitter.body.push_str(&format!(
                "  br i1 {fail}, label %overflow, label %sum_ok{index}\nsum_ok{index}:\n"
            ));
            let next_sum = emitter.temp(format!("select i1 {include}, i64 {added}, i64 {sum}"));
            let included = emitter.temp(format!("zext i1 {include} to i64"));
            let next_seen = emitter.temp(format!("add i64 {seen}, {included}"));
            phis.push_str(&format!(
                "  {sum} = phi i64 [ 0, %entry ], [ {next_sum}, %latch ]\n\
                 \x20 {seen} = phi i64 [ 0, %entry ], [ {next_seen}, %latch ]\n"
            ));
            stores.push_str(&format!(
                "  %sum_slot{index} = getelementptr i64, ptr %out, i64 {}\n\
                 \x20 store i64 {next_sum}, ptr %sum_slot{index}, align 8\n\
                 \x20 %seen_slot{index} = getelementptr i64, ptr %out, i64 {}\n\
                 \x20 store i64 {next_seen}, ptr %seen_slot{index}, align 8\n",
                index * 2,
                index * 2 + 1,
            ));
        }
        let ir = format!(
            r#"{}
declare {{ i64, i1 }} @llvm.sadd.with.overflow.i64(i64, i64)
define i32 @loom_jit_loop(ptr %data, i64 %n, ptr %out) {{
entry:
  br label %loop
loop:
  %i = phi i64 [ 0, %entry ], [ %next, %latch ]
{phis}{}  br label %latch
latch:
  %next = add i64 %i, 1
  %done = icmp eq i64 %next, %n
  br i1 %done, label %exit, label %loop
exit:
{stores}  ret i32 0
overflow:
  ret i32 1
}}
"#,
            record::INTRINSICS,
            emitter.body
        );
        Ok(Self {
            ir,
            layout,
            types,
            mapping,
            sums: aggregate.measures.len(),
        })
    }

    fn run(&self, data: &[u8], limits: &Limits) -> Result<Execution> {
        let rows = if data.is_empty() {
            0
        } else {
            self.layout
                .rows(data.len(), limits.max_steps)
                .map_err(anyhow::Error::msg)?
        };
        let scratch = self
            .sums
            .checked_mul(2 * std::mem::size_of::<i64>())
            .context("materialization size overflow")?;
        limits.check_output(1, self.mapping.len(), scratch)?;
        let mut out = vec![0_i64; self.sums * 2];
        let hit = if rows == 0 {
            false
        } else {
            let (code, hit) =
                unsafe { call(&self.ir, &Source::Bytes(data), rows, out.as_mut_ptr())? };
            match code {
                0 => {}
                1 => bail!("JIT BIGINT overflow"),
                code => record::failure(
                    &self.layout,
                    code,
                    usize::try_from(out[0]).context("invalid JIT failure row")?,
                )?,
            }
            hit
        };
        let row = self
            .mapping
            .iter()
            .map(|&index| {
                if out[index * 2 + 1] == 0 {
                    Cell::Null
                } else {
                    Cell::Int(out[index * 2])
                }
            })
            .collect::<Vec<_>>();
        ensure!(
            row.len() == self.types.len()
                && row
                    .iter()
                    .zip(&self.types)
                    .all(|(cell, ty)| cell.matches(ty)),
            "fixed SUM result violates the verified schema"
        );
        Ok(Execution {
            rows: vec![row],
            cache_hit: Some(hit),
        })
    }
}

pub(crate) fn preflight_fixed_sum(query: &Query) -> Result<()> {
    FixedSum::lower(query).map(|_| ())
}

pub(super) fn run_fixed_sum(query: &Query, data: &[u8], limits: &Limits) -> Result<Execution> {
    FixedSum::lower(query)?.run(data, limits)
}
