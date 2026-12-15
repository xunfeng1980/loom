//! Lower the closed physical instruction set to the MLIR LLVM dialect.
//! Registers start as local stack slots. mem2reg synthesizes the loop and
//! branch block arguments, so the generated function has no VM dispatch.
use crate::interp::physical::{
    Encoding, Op, Program, Slot, VerifiedKernel, Width, REGISTERS, SLOT_COUNT,
};
use melior::ir::operation::OperationLike;
use melior::{dialect::DialectRegistry, ir::Module, pass, utility, Context, ExecutionEngine};
use std::fmt::Write;

pub mod duckdb;

type Entry = unsafe extern "C" fn(*const u8, *mut u8, *const usize);

/// Bounded by the three closed templates. Cache ownership follows the caller
/// (e.g. one per SQL worker). Engines and entry points are never serialized.
#[derive(Default)]
pub struct KernelCache {
    kernels: std::collections::HashMap<Encoding, MachineCode>,
    hits: usize,
}

impl KernelCache {
    pub fn get(&mut self, kernel: &VerifiedKernel) -> Result<&MachineCode, &'static str> {
        use std::collections::hash_map::Entry;
        match self.kernels.entry(kernel.encoding()) {
            Entry::Occupied(entry) => {
                self.hits += 1;
                Ok(entry.into_mut())
            }
            Entry::Vacant(entry) => Ok(entry.insert(MachineCode::compile(kernel, true)?)),
        }
    }
    pub fn compilations(&self) -> usize {
        self.kernels.len()
    }
    pub fn hits(&self) -> usize {
        self.hits
    }
}

/// Compatibility API for measuring the cost of a fresh compilation.
pub struct Compiled<'a> {
    code: MachineCode,
    bound: Program<'a>,
}
impl<'a> Compiled<'a> {
    pub fn compile(program: &Program<'a>) -> Result<Self, &'static str> {
        Ok(Self {
            code: MachineCode::compile(program.kernel(), true)?,
            bound: program.clone(),
        })
    }
    pub fn decode(&self, output: &mut [u8]) -> Result<(), &'static str> {
        self.code.decode(&self.bound, output)
    }
}

pub struct MachineCode {
    _engine: ExecutionEngine,
    entry: Entry,
    encoding: Encoding,
}

impl MachineCode {
    /// Disable vectorization for differential testing on the same CPU.
    pub fn scalar(kernel: &VerifiedKernel) -> Result<Self, &'static str> {
        Self::compile(kernel, false)
    }

    fn compile(program: &VerifiedKernel, simd: bool) -> Result<Self, &'static str> {
        if !cfg!(all(target_endian = "little", target_pointer_width = "64")) {
            return Err("physical kernels require a 64-bit little-endian target");
        }
        let text = lower(program, simd);
        let (engine, symbol) = build_engine(&text)?;
        // SAFETY: lower() defines this exact C ABI and we retain the engine.
        let entry = unsafe { std::mem::transmute::<*mut (), Entry>(symbol) };
        Ok(Self {
            _engine: engine,
            entry,
            encoding: program.encoding(),
        })
    }

    pub fn decode(&self, program: &Program<'_>, output: &mut [u8]) -> Result<(), &'static str> {
        if program.kernel().encoding() != self.encoding {
            return Err("physical template mismatch");
        }
        if output.len() < program.output_len() {
            return Err("short output");
        }
        let (input, operands) = program.operands();
        for args in operands {
            // SAFETY: only bind() constructs these operands. They describe the
            // same immutable slice, and match the closed template of this entry.
            // Mutable output is disjoint and sized for all stores, including
            // speculative 8-byte FSST writes. No addresses survive this call.
            unsafe { (self.entry)(input.as_ptr(), output.as_mut_ptr(), args.as_ptr()) };
        }
        Ok(())
    }
}

fn build_engine(text: &str) -> Result<(ExecutionEngine, *mut ()), &'static str> {
    let context = Context::new();
    let registry = DialectRegistry::new();
    utility::register_all_dialects(&registry);
    context.append_dialect_registry(&registry);
    context.load_all_available_dialects();
    utility::register_all_llvm_translations(&context);
    utility::register_all_passes();
    let mut module = Module::parse(&context, text).ok_or("physical MLIR parse failed")?;
    let pm = pass::PassManager::new(&context);
    utility::parse_pass_pipeline(
        pm.as_operation_pass_manager(),
        "builtin.module(llvm.func(mem2reg,canonicalize,cse))",
    )
    .map_err(|_| "physical MLIR pipeline parse failed")?;
    pm.run(&mut module)
        .map_err(|_| "physical MLIR optimization failed")?;
    if !module.as_operation().verify() {
        return Err("invalid physical module");
    }
    let engine = ExecutionEngine::new(&module, 3, &[], false, false);
    let symbol = engine.lookup("loom_physical");
    if symbol.is_null() {
        return Err("missing physical entry point");
    }

    Ok((engine, symbol))
}

struct Emitter {
    boolean: bool,
    text: String,
    next: usize,
}

fn emitter(signature: &str, boolean: bool) -> Emitter {
    let mut e = Emitter {
        text: format!("module {{\nllvm.func @loom_physical(%in: !llvm.ptr, %out: !llvm.ptr, %args: !llvm.ptr{signature} {{\n"),
        boolean,
        next: 0,
    };
    let one = e.constant(1);
    for r in 0..REGISTERS {
        writeln!(
            e.text,
            "%r{r} = llvm.alloca {one} x i64 : (i64) -> !llvm.ptr"
        )
        .unwrap();
    }
    // Hoist all batch parameters out of the loops. Canonicalization
    // eliminates unused slots and the zero base is always constant.
    for i in 0..SLOT_COUNT {
        writeln!(
            e.text,
            "%slot{i} = llvm.getelementptr %args[{i}] : (!llvm.ptr) -> !llvm.ptr, i64"
        )
        .unwrap();
        writeln!(e.text, "%p{i} = llvm.load %slot{i} : !llvm.ptr -> i64").unwrap();
    }

    e
}

fn lower(program: &VerifiedKernel, simd: bool) -> String {
    let mut e = emitter(")", false);
    let ops = program.instructions();
    if simd && program.encoding() == Encoding::PackedStatus {
        e.packed(ops);
    } else {
        e.emit(ops);
    }
    e.text.push_str("llvm.return\n}\n}\n");
    e.text
}

impl Emitter {
    fn id(&mut self) -> usize {
        self.next += 1;
        self.next
    }
    fn value(&mut self, expr: String) -> String {
        let name = format!("%v{}", self.id());
        writeln!(self.text, "{name} = llvm.{expr}").unwrap();
        name
    }
    fn constant(&mut self, n: usize) -> String {
        self.value(format!("mlir.constant({n} : i64) : i64"))
    }
    fn get(&mut self, r: usize) -> String {
        self.value(format!("load %r{r} : !llvm.ptr -> i64"))
    }
    fn set(&mut self, r: usize, v: String) {
        writeln!(self.text, "llvm.store {v}, %r{r} : i64, !llvm.ptr").unwrap();
    }
    fn address(&mut self, ptr: &str, w: Width, base: Slot, idx: usize) -> String {
        let i = self.get(idx);
        let offset = format!("%p{}", base as usize);
        let start = self.value(format!(
            "getelementptr %{ptr}[{offset}] : (!llvm.ptr, i64) -> !llvm.ptr, i8"
        ));
        let bits = 8 * w as usize;
        self.value(format!(
            "getelementptr {start}[{i}] : (!llvm.ptr, i64) -> !llvm.ptr, i{bits}"
        ))
    }
    // Load 16 packed bytes only when all 128 output rows are present.
    // Each shuffle spreads two packed bytes over two groups of eight lanes.
    // Use the original scalar loop for the final 0..15 groups.
    fn packed(&mut self, ops: &[Op]) {
        let [Op::Set(group, 0), Op::Param(limit, Slot::Limit), Op::Set(pos, 0), Op::RepeatUntil(_, _, _)] =
            ops
        else {
            unreachable!("verified packed template")
        };
        self.emit(&ops[..3]);
        let n = self.get(*limit);
        let mask = self.constant(15);
        let tail = self.value(format!("and {n}, {mask} : i64"));
        let stop = self.value(format!("sub {n}, {tail} : i64"));
        let zero = self.constant(0);
        let none = self.value(format!("icmp \"eq\" {stop}, {zero} : i64"));
        let data = Slot::Data as usize;
        writeln!(
            self.text,
            "%src = llvm.getelementptr %in[%p{data}] : (!llvm.ptr, i64) -> !llvm.ptr, i8"
        )
        .unwrap();
        self.text.push_str("%bits = llvm.mlir.constant(dense<[1,2,4,8,16,32,64,-128,1,2,4,8,16,32,64,-128]> : vector<16xi8>) : vector<16xi8>\n");
        let (zero_code, one_code) = if self.boolean { (0, 1) } else { (b'O', b'F') };
        for (name, val) in [("one", one_code), ("zero", zero_code)] {
            writeln!(
                self.text,
                "%{name} = llvm.mlir.constant(dense<{val}> : vector<16xi8>) : vector<16xi8>"
            )
            .unwrap();
        }
        writeln!(self.text, "llvm.cond_br {none}, ^rest, ^simd\n^simd:").unwrap();
        let g = self.get(*group);
        let p = self.get(*pos);
        let src = self.value(format!(
            "getelementptr %src[{g}] : (!llvm.ptr, i64) -> !llvm.ptr, i8"
        ));
        let dest = self.value(format!(
            "getelementptr %out[{p}] : (!llvm.ptr, i64) -> !llvm.ptr, i8"
        ));
        let v = self.value(format!(
            "load {src} {{alignment = 1 : i64}} : !llvm.ptr -> vector<16xi8>"
        ));
        for pair in 0..8 {
            let shuffle: Vec<_> = (0..16).map(|lane| pair * 2 + lane / 8).collect();
            let broadcast = self.value(format!(
                "shufflevector {v}, {v} {shuffle:?} : vector<16xi8>"
            ));
            let bits = self.value(format!("and {broadcast}, %bits : vector<16xi8>"));
            let set = self.value(format!("icmp \"eq\" {bits}, %bits : vector<16xi8>"));
            let result = self.value(format!(
                "select {set}, %one, %zero : vector<16xi1>, vector<16xi8>"
            ));
            let dst = self.value(format!(
                "getelementptr {dest}[{pair}] : (!llvm.ptr) -> !llvm.ptr, vector<16xi8>"
            ));
            writeln!(
                self.text,
                "llvm.store {result}, {dst} {{alignment = 1 : i64}} : vector<16xi8>, !llvm.ptr"
            )
            .unwrap();
        }
        self.emit(&[Op::Inc(*group, 16), Op::Inc(*pos, 128)]);
        let next = self.get(*group);
        let done = self.value(format!("icmp \"eq\" {next}, {stop} : i64"));
        writeln!(self.text, "llvm.cond_br {done}, ^rest, ^simd\n^rest:").unwrap();
        let empty = self.value(format!("icmp \"eq\" {tail}, {zero} : i64"));
        writeln!(
            self.text,
            "llvm.cond_br {empty}, ^finish, ^scalar\n^scalar:"
        )
        .unwrap();
        self.emit(&ops[3..]);
        self.text.push_str("llvm.br ^finish\n^finish:\n");
    }

    fn emit(&mut self, code: &[Op]) {
        use Op::*;
        for op in code {
            match *op {
                Param(dst, slot) => self.set(dst, format!("%p{}", slot as usize)),
                Set(dst, n) => {
                    let v = self.constant(n);
                    self.set(dst, v);
                }
                Inc(dst, n) | Add(dst, n) => {
                    let a = self.get(dst);
                    let b = if matches!(op, Inc(..)) {
                        self.constant(n)
                    } else {
                        self.get(n)
                    };
                    let v = self.value(format!("add {a}, {b} : i64"));
                    self.set(dst, v);
                }
                Load(dst, w, base, idx) => {
                    let p = self.address("in", w, base, idx);
                    let bits = 8 * w as usize;
                    let mut v = self.value(format!(
                        "load {p} {{alignment = 1 : i64}} : !llvm.ptr -> i{bits}"
                    ));
                    if bits < 64 {
                        v = self.value(format!("zext {v} : i{bits} to i64"));
                    }
                    self.set(dst, v);
                }
                Store(w, base, idx, src) => {
                    let p = self.address("out", w.output_stride(), base, idx);
                    let bits = 8 * w as usize;
                    let mut v = self.get(src);
                    if bits < 64 {
                        v = self.value(format!("trunc {v} : i64 to i{bits}"));
                    }
                    writeln!(
                        self.text,
                        "llvm.store {v}, {p} {{alignment = 1 : i64}} : i{bits}, !llvm.ptr"
                    )
                    .unwrap();
                }
                BitSelect(dst, src, bit, zero, one) => {
                    let b = self.get(src);
                    let mask = self.constant(1 << bit);
                    let x = self.value(format!("and {b}, {mask} : i64"));
                    let c = self.value(format!("icmp \"eq\" {x}, {mask} : i64"));
                    let (zero, one) = if self.boolean { (0, 1) } else { (zero, one) };
                    let f = self.constant(zero.into());
                    let t = self.constant(one.into());
                    let v = self.value(format!("select {c}, {t}, {f} : i1, i64"));
                    self.set(dst, v);
                }
                IfEq(src, n, ref yes, ref no) => {
                    let id = self.id();
                    let a = self.get(src);
                    let b = self.constant(n);
                    let c = self.value(format!("icmp \"eq\" {a}, {b} : i64"));
                    writeln!(self.text, "llvm.cond_br {c}, ^yes{id}, ^no{id}\n^yes{id}:").unwrap();
                    self.emit(yes);
                    writeln!(self.text, "llvm.br ^end{id}\n^no{id}:").unwrap();
                    self.emit(no);
                    writeln!(self.text, "llvm.br ^end{id}\n^end{id}:").unwrap();
                }
                RepeatUntil(idx, end, ref body) => {
                    let id = self.id();
                    writeln!(self.text, "llvm.br ^loop{id}\n^loop{id}:").unwrap();
                    self.emit(body);
                    let a = self.get(idx);
                    let b = self.get(end);
                    let c = self.value(format!("icmp \"eq\" {a}, {b} : i64"));
                    writeln!(
                        self.text,
                        "llvm.cond_br {c}, ^end{id}, ^loop{id}\n^end{id}:"
                    )
                    .unwrap();
                }
            }
        }
    }
}
