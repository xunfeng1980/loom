//! Lower the closed physical instruction set to the MLIR LLVM dialect.
//! Registers start as local stack slots. mem2reg synthesizes the loop and
//! branch block arguments, so the generated function has no VM dispatch.
use crate::interp::physical::{Op, Program, Width, REGISTERS};
use melior::ir::operation::OperationLike;
use melior::{dialect::DialectRegistry, ir::Module, pass, utility, Context, ExecutionEngine};
use std::fmt::Write;

type Entry = unsafe extern "C" fn(*const u8, *mut u8);

pub struct Compiled<'a> {
    _engine: ExecutionEngine,
    entry: Entry,
    input: &'a [u8],
    output_len: usize,
}

impl<'a> Compiled<'a> {
    pub fn compile(program: &Program<'a>) -> Result<Self, &'static str> {
        if !cfg!(all(target_endian = "little", target_pointer_width = "64")) {
            return Err("physical kernels require a 64-bit little-endian target");
        }
        let text = lower(program);
        let context = Context::new();
        let registry = DialectRegistry::new();
        utility::register_all_dialects(&registry);
        context.append_dialect_registry(&registry);
        context.load_all_available_dialects();
        utility::register_all_llvm_translations(&context);
        utility::register_all_passes();
        let mut module = Module::parse(&context, &text).ok_or("physical MLIR parse failed")?;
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
        // SAFETY: lower() defines this exact C ABI and we retain the engine.
        let entry = unsafe { std::mem::transmute::<*mut (), Entry>(symbol) };
        Ok(Self {
            _engine: engine,
            entry,
            input: program.input(),
            output_len: program.output_len(),
        })
    }

    pub fn decode(&self, output: &mut [u8]) -> Result<(), &'static str> {
        if output.len() < self.output_len {
            return Err("short output");
        }
        // SAFETY: the program is constructed exclusively from checked templates.
        // The original immutable slice remains borrowed. The fresh mutable borrow
        // cannot alias that slice, and every load/store permits byte alignment.
        unsafe { (self.entry)(self.input.as_ptr(), output.as_mut_ptr()) };
        Ok(())
    }
}

struct Emitter {
    text: String,
    next: usize,
}

fn lower(program: &Program<'_>) -> String {
    let mut e = Emitter {
        text: "module {\nllvm.func @loom_physical(%in: !llvm.ptr, %out: !llvm.ptr) {\n".into(),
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
    e.emit(program.instructions());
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
    fn address(&mut self, ptr: &str, w: Width, base: usize, idx: usize) -> String {
        let i = self.get(idx);
        let offset = self.constant(base);
        let start = self.value(format!(
            "getelementptr %{ptr}[{offset}] : (!llvm.ptr, i64) -> !llvm.ptr, i8"
        ));
        let bits = 8 * w as usize;
        self.value(format!(
            "getelementptr {start}[{i}] : (!llvm.ptr, i64) -> !llvm.ptr, i{bits}"
        ))
    }
    fn emit(&mut self, code: &[Op]) {
        use Op::*;
        for op in code {
            match *op {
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
