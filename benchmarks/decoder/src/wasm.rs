//! Minimal host for the paper artifact's unmodified anyblox_decode export.
//! Pointers in the returned ArrowArray tree are wasm32 linear-memory offsets.
use crate::{data::Case, native::word};
use anyhow::{bail, ensure, Result};
use wasmtime::{Caller, Engine, Linker, Memory, Module, Store, TypedFunc};

type Args = (u32, u32, u32, u32, u32, u32, u32);

pub struct Guest {
    store: Store<()>,
    memory: Memory,
    entry: TypedFunc<Args, u32>,
    args: Args,
    result: u32,
}

impl Guest {
    pub fn new(engine: &Engine, module: &Module, case: &Case) -> Result<Self> {
        Self::instantiate(engine, module, &case.input, case.rows, case.columns.len())
    }

    pub fn instantiate(
        engine: &Engine,
        module: &Module,
        input: &[u8],
        rows: usize,
        columns: usize,
    ) -> Result<Self> {
        let mut store = Store::new(engine, ());
        let mut linker = Linker::new(engine);
        linker.func_wrap(
            "host",
            "panic",
            |mut caller: Caller<'_, ()>, p: u32, n: u32| -> Result<()> {
                let memory = caller.get_export("memory").unwrap().into_memory().unwrap();
                let mut bytes = vec![0; n.min(1024) as usize];
                memory.read(&caller, p as usize, &mut bytes)?;
                bail!("AnyBlox decoder panic: {}", String::from_utf8_lossy(&bytes))
            },
        )?;
        let instance = linker.instantiate(&mut store, module)?;
        let memory = instance.get_memory(&mut store, "memory").unwrap();
        let entry = instance.get_typed_func(&mut store, "anyblox_decode")?;
        // Reserve the input and one zeroed state page beyond the guest's
        // static memory. The guest grows memory itself for output buffers.
        let pages = input.len().div_ceil(65536) as u64;
        let base = memory.grow(&mut store, pages + 1)? * 65536;
        memory.write(&mut store, base as usize, input)?;
        let state = base + pages * 65536;
        let args = (
            base.try_into()?,
            input.len().try_into()?,
            0,
            rows.try_into()?,
            state.try_into()?,
            (1 << columns) - 1,
            0,
        );
        Ok(Self {
            store,
            memory,
            entry,
            args,
            result: 0,
        })
    }

    pub fn decode(&mut self) -> Result<()> {
        self.result = self.entry.call(&mut self.store, self.args)?;
        Ok(())
    }

    #[cfg(feature = "sql")]
    pub fn copy_column(&self, column: usize, index: usize, dst: &mut [u8]) -> Result<()> {
        let mem = self.memory.data(&self.store);
        let root = self.result as usize;
        ensure!(column < word(mem, root + 16), "missing output column");
        let child = word(mem, word(mem, root + 24) + 4 * column);
        ensure!(
            word(mem, child) == self.args.3 as usize
                && word(mem, child + 4) == 0
                && word(mem, child + 8) == 0
                && index < word(mem, child + 12),
            "invalid guest batch"
        );
        let data = word(mem, word(mem, child + 20) + 4 * index);
        self.memory.read(&self.store, data, dst)?;
        Ok(())
    }

    pub fn check(&self, case: &Case) -> Result<()> {
        let mem = self.memory.data(&self.store);
        let input = self.args.0 as usize;
        ensure!(
            mem.get(input..input + case.input.len()) == Some(case.input.as_slice()),
            "guest changed the input"
        );
        let root = self.result as usize;
        let check_header = |p: usize, buffers, children| -> Result<()> {
            ensure!(p > 0 && p + 32 <= mem.len(), "bad ArrowArray pointer");
            ensure!(
                word(mem, p) == case.rows && word(mem, p + 4) == 0 && word(mem, p + 8) == 0,
                "bad length/null count/offset"
            );
            ensure!(
                word(mem, p + 12) == buffers
                    && word(mem, p + 16) == children
                    && word(mem, p + 28) == 0,
                "bad ArrowArray shape"
            );
            Ok(())
        };
        check_header(root, 1, case.columns.len())?;
        let children = word(mem, root + 24);
        for (col, expected) in case.columns.iter().enumerate() {
            let child = word(mem, children + 4 * col);
            let first = usize::from(expected.len() == 1);
            check_header(child, first + expected.len(), 0)?;
            let buffers = word(mem, child + 20);
            for (i, buf) in expected.iter().enumerate() {
                let p = word(mem, buffers + 4 * (first + i));
                ensure!(
                    p > 0 && mem.get(p..p + buf.bytes.len()) == Some(buf.bytes.as_slice()),
                    "AnyBlox mismatch in column {col}, buffer {i}"
                );
            }
        }
        Ok(())
    }
}
