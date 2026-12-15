//! Direct output into the flat INTEGER, BOOLEAN and VARCHAR vectors of the
//! DuckDB 1.5.3 C API. This module has no link-time dependency on DuckDB.
//! A binding owns the encoded file bytes, never a pointer to a DuckDB chunk.
use super::{build_engine, emitter};
use crate::interp::physical::{Args, Encoding, Slot, VerifiedKernel};
use melior::ExecutionEngine;
use std::{collections::HashMap, mem::MaybeUninit, ops::Range, rc::Rc};

type Result<T> = std::result::Result<T, &'static str>;
type Entry = unsafe extern "C" fn(*const u8, *mut u8, *const usize, usize, usize, usize) -> usize;

/// The caller assigns these exceptional rows through DuckDB's string heap API
/// once the mutable vector borrow ends. Indices are relative to this chunk.
pub type LongStrings = Vec<(usize, Vec<u8>)>;

/// DuckDB's inline string layout. A longer value must never be represented
/// by a pointer into an input batch or temporary decoder allocation.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InlineString {
    pub len: u32,
    pub bytes: [u8; 12],
}

const _: () = assert!(std::mem::size_of::<InlineString>() == 16);

struct Code {
    _owner: ExecutionEngine,
    entry: Entry,
    template: VerifiedKernel,
}

#[derive(Clone)]
pub struct DuckDbKernel(Rc<Code>);

/// Separate from the buffer cache because the machine ABI and output layouts
/// differ. There is one closed template per encoding within this target.
#[derive(Default)]
pub struct DuckDbCache {
    entries: HashMap<Encoding, DuckDbKernel>,
}

impl DuckDbCache {
    pub fn compilations(&self) -> usize {
        self.entries.len()
    }

    pub fn get(&mut self, template: &VerifiedKernel) -> Result<DuckDbKernel> {
        use std::collections::hash_map::Entry::*;
        match self.entries.entry(template.encoding()) {
            Occupied(e) => Ok(e.get().clone()),
            Vacant(e) => {
                if !cfg!(all(target_endian = "little", target_pointer_width = "64")) {
                    return Err("DuckDB vector kernels require little-endian 64-bit targets");
                }
                let text = lower(template);
                let (engine, symbol) = build_engine(&text)?;
                // SAFETY: lower() defines this exact ABI. Code owns the engine.
                let entry = unsafe { std::mem::transmute::<*mut (), Entry>(symbol) };
                let code = Code {
                    _owner: engine,
                    entry,
                    template: template.clone(),
                };
                Ok(e.insert(DuckDbKernel(Rc::new(code))).clone())
            }
        }
    }
}

pub struct BoundVectors {
    kernel: DuckDbKernel,
    raw: Rc<Vec<u8>>,
    range: Range<usize>,
    rows: usize,
    args: Vec<Args>,
}

impl DuckDbKernel {
    /// Bind once per file batch, then serve multiple DuckDB chunk requests.
    pub fn bind(&self, raw: Rc<Vec<u8>>, range: Range<usize>, rows: usize) -> Result<BoundVectors> {
        let bytes = raw.get(range.clone()).ok_or("invalid encoded range")?;
        let checked = self.0.template.bind(bytes, rows)?;
        let args = checked.operands().1.to_vec();
        Ok(BoundVectors {
            kernel: self.clone(),
            raw,
            range,
            rows,
            args,
        })
    }
}

impl BoundVectors {
    fn checked(&self, kind: Encoding, start: usize, n: usize) -> Result<&[u8]> {
        if kind != self.kernel.0.template.encoding() {
            return Err("incorrect DuckDB vector type");
        }
        if start > self.rows || n > self.rows - start {
            return Err("chunk outside verified batch");
        }
        Ok(&self.raw[self.range.clone()])
    }

    /// Expand clipped runs. Runs may span any number of chunks.
    pub fn integers(&self, start: usize, out: &mut [MaybeUninit<i32>]) -> Result<()> {
        let input = self.checked(Encoding::RunEnds, start, out.len())?;
        if out.is_empty() {
            return Ok(());
        }
        let args = &self.args[0];
        let ends = input[..args[Slot::Data as usize]].as_chunks::<4>().0;
        let first = ends.partition_point(|x| u32::from_le_bytes(*x) as usize <= start);
        // SAFETY: the validated final end is rows. Each run advances and the
        // JIT clamps the last store to the end of this disjoint output slice.
        unsafe {
            (self.kernel.0.entry)(
                input.as_ptr(),
                out.as_mut_ptr().cast(),
                args.as_ptr(),
                start,
                out.len(),
                first,
            )
        };
        Ok(())
    }

    /// Direct Boolean bytes. Scalar edges also support unaligned row slices.
    pub fn booleans(&self, start: usize, out: &mut [MaybeUninit<u8>]) -> Result<()> {
        let input = self.checked(Encoding::PackedStatus, start, out.len())?;
        let mut args = self.args[0];
        let data = args[Slot::Data as usize];
        let head = (start.next_multiple_of(8) - start).min(out.len());
        let groups = (out.len() - head) / 8;
        let edge = |row: usize| (input[data + row / 8] >> (row % 8)) & 1;
        for (i, byte) in out[..head].iter_mut().enumerate() {
            byte.write(edge(start + i));
        }
        if groups > 0 {
            args[Slot::Data as usize] += (start + head) / 8;
            args[Slot::Limit as usize] = groups;
            // SAFETY: groups full bytes fit the input, and each emits eight
            // canonical 0/1 bytes into the middle of the output.
            unsafe {
                (self.kernel.0.entry)(
                    input.as_ptr(),
                    out[head..].as_mut_ptr().cast(),
                    args.as_ptr(),
                    0,
                    8 * groups,
                    0,
                )
            };
        }
        let tail = head + 8 * groups;
        for (i, byte) in out[tail..].iter_mut().enumerate() {
            byte.write(edge(start + tail + i));
        }
        Ok(())
    }

    /// Write short strings in-place. The JIT stops before the first long
    /// string, which the caller must send to DuckDB after this method returns.
    pub fn strings(
        &self,
        col: usize,
        start: usize,
        out: &mut [MaybeUninit<InlineString>],
    ) -> Result<LongStrings> {
        let input = self.checked(Encoding::Fsst3, start, out.len())?;
        let args = self.args.get(col).ok_or("bad FSST column")?;
        let mut long = Vec::new();
        let mut i = 0;
        while i < out.len() {
            // SAFETY: bind verified offsets, codes and escapes. The inline
            // kernel writes exactly 16 bytes per completed row, without any
            // speculative writes past a slot or a pointer to guest memory.
            let done = unsafe {
                (self.kernel.0.entry)(
                    input.as_ptr(),
                    out[i..].as_mut_ptr().cast(),
                    args.as_ptr(),
                    start + i,
                    out.len() - i,
                    0,
                )
            };
            i += done;
            if i < out.len() {
                long.push((i, decode_long(input, args, start + i)));
                out[i].write(InlineString {
                    len: 0,
                    bytes: [0; 12],
                });
                i += 1;
            }
        }
        Ok(long)
    }
}

fn decode_long(input: &[u8], a: &Args, row: usize) -> Vec<u8> {
    let offsets = a[Slot::Offsets as usize] + 4 * row;
    let at = |p| {
        a[Slot::Data as usize] + u32::from_le_bytes(input[p..p + 4].try_into().unwrap()) as usize
    };
    let mut codes = input[at(offsets)..at(offsets + 4)].iter().copied();
    let mut value = Vec::new();
    while let Some(b) = codes.next() {
        if b == 255 {
            value.push(codes.next().expect("verified escape"));
        } else {
            let len = input[a[Slot::Lengths as usize] + b as usize] as usize;
            let p = a[Slot::Symbols as usize] + 8 * b as usize;
            value.extend_from_slice(&input[p..p + len]);
        }
    }
    value
}

fn lower(template: &VerifiedKernel) -> String {
    let mut e = emitter(", %start: i64, %count: i64, %first: i64) -> i64", true);
    match template.encoding() {
        Encoding::RunEnds => e.text.push_str(&run_ends()),
        Encoding::PackedStatus => {
            e.packed(template.instructions());
            e.text.push_str("llvm.return %count : i64\n");
        }
        Encoding::Fsst3 => e.text.push_str(&strings()),
    }
    e.text.push_str("}\n}\n");
    e.text
}

fn run_ends() -> String {
    format!(
        r#"
    %zero = llvm.mlir.constant(0 : i64) : i64
    %one = llvm.mlir.constant(1 : i64) : i64
    %values = llvm.getelementptr %in[%p{values}] : (!llvm.ptr, i64) -> !llvm.ptr, i8
    llvm.br ^run(%first, %zero : i64, i64)
  ^run(%index: i64, %pos: i64):
    %ep = llvm.getelementptr %in[%index] : (!llvm.ptr, i64) -> !llvm.ptr, i32
    %vp = llvm.getelementptr %values[%index] : (!llvm.ptr, i64) -> !llvm.ptr, i32
    %end32 = llvm.load %ep {{alignment = 1 : i64}} : !llvm.ptr -> i32
    %value = llvm.load %vp {{alignment = 1 : i64}} : !llvm.ptr -> i32
    %end = llvm.zext %end32 : i32 to i64
    %relative = llvm.sub %end, %start : i64
    %before = llvm.icmp "ult" %relative, %count : i64
    %stop = llvm.select %before, %relative, %count : i1, i64
    llvm.br ^fill(%pos : i64)
  ^fill(%i: i64):
    %dst = llvm.getelementptr %out[%i] : (!llvm.ptr, i64) -> !llvm.ptr, i32
    llvm.store %value, %dst {{alignment = 1 : i64}} : i32, !llvm.ptr
    %next = llvm.add %i, %one : i64
    %more = llvm.icmp "ult" %next, %stop : i64
    llvm.cond_br %more, ^fill(%next : i64), ^advance
  ^advance:
    %idx = llvm.add %index, %one : i64
    llvm.cond_br %before, ^run(%idx, %next : i64, i64), ^done
  ^done:
    llvm.return %count : i64
"#,
        values = Slot::Data as usize
    )
}

// Accumulate at most 12 payload bytes in a register. Mask high dictionary
// bytes, including padding after the last symbol, before publishing the slot.
fn strings() -> String {
    format!(
        r#"
    %zero = llvm.mlir.constant(0 : i64) : i64
    %one = llvm.mlir.constant(1 : i64) : i64
    %eight = llvm.mlir.constant(8 : i64) : i64
    %twelve = llvm.mlir.constant(12 : i64) : i64
    %all = llvm.mlir.constant(-1 : i64) : i64
    %zero128 = llvm.mlir.constant(0 : i128) : i128
    %thirtytwo = llvm.mlir.constant(32 : i128) : i128
    %esc = llvm.mlir.constant(-1 : i8) : i8
    %codes = llvm.getelementptr %in[%p{data}] : (!llvm.ptr, i64) -> !llvm.ptr, i8
    %lens = llvm.getelementptr %in[%p{lens}] : (!llvm.ptr, i64) -> !llvm.ptr, i8
    %syms = llvm.getelementptr %in[%p{symbols}] : (!llvm.ptr, i64) -> !llvm.ptr, i8
    %offsets = llvm.getelementptr %in[%p{offsets}] : (!llvm.ptr, i64) -> !llvm.ptr, i8
    %base = llvm.getelementptr %offsets[%start] : (!llvm.ptr, i64) -> !llvm.ptr, i32
    %from32 = llvm.load %base {{alignment = 1 : i64}} : !llvm.ptr -> i32
    %from = llvm.zext %from32 : i32 to i64
    llvm.br ^row(%zero, %from : i64, i64)
  ^row(%i: i64, %begin: i64):
    %next = llvm.add %i, %one : i64
    %op = llvm.getelementptr %base[%next] : (!llvm.ptr, i64) -> !llvm.ptr, i32
    %to32 = llvm.load %op {{alignment = 1 : i64}} : !llvm.ptr -> i32
    %end = llvm.zext %to32 : i32 to i64
    llvm.br ^code(%begin, %zero, %zero128 : i64, i64, i128)
  ^code(%cursor: i64, %len: i64, %acc: i128):
    %cp = llvm.getelementptr %codes[%cursor] : (!llvm.ptr, i64) -> !llvm.ptr, i8
    %b = llvm.load %cp : !llvm.ptr -> i8
    %after = llvm.add %cursor, %one : i64
    %escaped = llvm.icmp "eq" %b, %esc : i8
    llvm.cond_br %escaped, ^literal, ^dictionary
  ^literal:
    %lp = llvm.getelementptr %cp[1] : (!llvm.ptr) -> !llvm.ptr, i8
    %lit = llvm.load %lp : !llvm.ptr -> i8
    %lit64 = llvm.zext %lit : i8 to i64
    %afterlit = llvm.add %after, %one : i64
    llvm.br ^append(%lit64, %one, %afterlit : i64, i64, i64)
  ^dictionary:
    %idx = llvm.zext %b : i8 to i64
    %lenp = llvm.getelementptr %lens[%idx] : (!llvm.ptr, i64) -> !llvm.ptr, i8
    %size = llvm.load %lenp : !llvm.ptr -> i8
    %size64 = llvm.zext %size : i8 to i64
    %sp = llvm.getelementptr %syms[%idx] : (!llvm.ptr, i64) -> !llvm.ptr, i64
    %raw = llvm.load %sp {{alignment = 1 : i64}} : !llvm.ptr -> i64
    %unused = llvm.sub %eight, %size64 : i64
    %shift = llvm.mul %unused, %eight : i64
    %mask = llvm.lshr %all, %shift : i64
    %sym = llvm.and %raw, %mask : i64
    llvm.br ^append(%sym, %size64, %after : i64, i64, i64)
  ^append(%word: i64, %width: i64, %read: i64):
    %total = llvm.add %len, %width : i64
    %oversize = llvm.icmp "ugt" %total, %twelve : i64
    llvm.cond_br %oversize, ^long, ^pack
  ^long:
    llvm.return %i : i64
  ^pack:
    %bits = llvm.mul %len, %eight : i64
    %offset = llvm.zext %bits : i64 to i128
    %extended = llvm.zext %word : i64 to i128
    %part = llvm.shl %extended, %offset : i128
    %packed = llvm.or %acc, %part : i128
    %more = llvm.icmp "ult" %read, %end : i64
    llvm.cond_br %more, ^code(%read, %total, %packed : i64, i64, i128), ^store
  ^store:
    %payload = llvm.shl %packed, %thirtytwo : i128
    %length = llvm.zext %total : i64 to i128
    %slot = llvm.or %payload, %length : i128
    %dst = llvm.getelementptr %out[%i] : (!llvm.ptr, i64) -> !llvm.ptr, i128
    llvm.store %slot, %dst {{alignment = 1 : i64}} : i128, !llvm.ptr
    %done = llvm.icmp "eq" %next, %count : i64
    llvm.cond_br %done, ^exit, ^row(%next, %end : i64, i64)
  ^exit:
    llvm.return %count : i64
"#,
        data = Slot::Data as usize,
        lens = Slot::Lengths as usize,
        symbols = Slot::Symbols as usize,
        offsets = Slot::Offsets as usize
    )
}
