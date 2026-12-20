//! Cache the exact internally emitted module. It contains neither input
//! pointers nor file digests. LLJIT owns the entry point until eviction.
use super::*;
use std::{
    cell::RefCell,
    collections::VecDeque,
    ffi::{c_char, c_void, CStr, CString},
    ptr::NonNull,
};

type Entry = unsafe extern "C" fn(*const c_void, u64, *mut i64) -> i32;
unsafe extern "C" {
    fn loom_sql_compile(
        ir: *const c_char,
        entry: *mut Option<Entry>,
        err: *mut c_char,
        size: usize,
    ) -> *mut c_void;
    fn loom_sql_dispose(engine: *mut c_void);
}
struct Engine {
    handle: NonNull<c_void>,
    entry: Entry,
}
impl Drop for Engine {
    fn drop(&mut self) {
        // SAFETY: the cache owns this engine exclusively and is thread-local.
        unsafe { loom_sql_dispose(self.handle.as_ptr()) }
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
            unsafe { loom_sql_compile(ir.as_ptr(), &mut entry, error.as_mut_ptr(), error.len()) };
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
thread_local! {
    static CACHE: RefCell<VecDeque<(String,Engine)>>=const{RefCell::new(VecDeque::new())};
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
        (group::GROUP_LIMIT, _) if kernel.group_keys != 0 => {
            bail!("group or materialization byte budget exceeded")
        }
        (group::STEP_LIMIT, _) if kernel.group_keys != 0 || kernel.post => {
            bail!("step budget exceeded")
        }
        (_, Layout::Records(layout)) => {
            record::failure(layout, code, offset + usize::try_from(out[0])?)?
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
    CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        let pos = cache.iter().position(|(key, _)| key == ir);
        let pair = if let Some(i) = pos {
            cache.remove(i).unwrap()
        } else {
            let engine = Engine::compile(ir)?;
            if cache.len() == 16 {
                cache.pop_back();
            }
            (ir.to_owned(), engine)
        };
        let entry = pair.1.entry;
        cache.push_front(pair);
        let p = match data {
            Source::Bytes(b) | Source::Words(b) => b.as_ptr().cast(),
            Source::Values(v) => v.as_ptr().cast(),
        };
        // SAFETY: both buffers satisfy the caller contract. The cached
        // function retains no pointers and its engine stays live throughout.
        let code = unsafe { entry(p, rows as u64, out) };
        Ok((code, pos.is_some()))
    })
}
