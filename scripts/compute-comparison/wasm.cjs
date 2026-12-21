"use strict";

const fs = require("node:fs");
const now = process.hrtime.bigint;
const limit = 8 * 1024 * 1024;

function readInput(path) {
  // Probe one extra byte so even a growing file cannot exceed the budget.
  const data = Buffer.allocUnsafe(limit + 1);
  const fd = fs.openSync(path, "r");
  let bytes = 0;
  try {
    while (bytes <= limit) {
      const n = fs.readSync(fd, data, bytes, data.length - bytes, null);
      if (!n) break;
      bytes += n;
    }
  } finally {
    fs.closeSync(fd);
  }
  if (bytes > limit) throw new Error("input exceeds 8 MiB");
  if (bytes % 8) throw new Error("truncated record");
  return data.subarray(0, bytes);
}

function run(args) {
  const [program, path, trials] = args;
  const inspect = args.length === 2 && path === "--inspect";
  const repeats = Number(trials);
  if (!inspect && (args.length !== 3 || !Number.isInteger(repeats) || repeats < 1 || repeats > 10000)) {
    throw new Error("usage: node wasm.cjs program.wasm (--inspect | input.bin repeats)");
  }
  const code = fs.readFileSync(program);
  const start = now();
  const mod = new WebAssembly.Module(code);
  const imports = WebAssembly.Module.imports(mod);
  const exports = WebAssembly.Module.exports(mod);
  if (imports.length) throw new Error("imports forbidden");
  const expected = { memory: "memory", input: "global", compute: "function" };
  if (exports.length !== 3 || exports.some(({ name, kind }) => expected[name] !== kind)) {
    throw new Error("unexpected module exports");
  }
  const { memory, input, compute } = new WebAssembly.Instance(mod).exports;
  if (inspect) {
    // Only run the locally built test modules. Instantiation can run a start function.
    const memory_bytes = memory.buffer.byteLength;
    try {
      memory.grow(1);
    } catch (err) {
      if (err instanceof RangeError) return { imports, exports, memory_bytes, growth: "denied" };
      throw err;
    }
    throw new Error("expected fixed memory");
  }
  const target = new Uint8Array(memory.buffer, input.value, limit);
  const setup_ns = Number(now() - start);

  const data = readInput(path);
  const copyStart = now();
  target.set(data);
  const copy_ns = Number(now() - copyStart);

  // Time the JS-to-Wasm call, keeping result reads and checks outside it.
  const firstStart = now();
  const result = compute(data.length);
  const first_ns = Number(now() - firstStart);
  const view = new DataView(memory.buffer);
  const count = view.getBigInt64(result, true);
  const sum = view.getBigInt64(result + 8, true);
  const warm_ns = [];
  for (let i = -5; i < repeats; ++i) {
    const before = i >= 0 ? now() : 0n;
    const ptr = compute(data.length);
    if (i >= 0) warm_ns.push(Number(now() - before));
    if (view.getBigInt64(ptr, true) !== count || view.getBigInt64(ptr + 8, true) !== sum) {
      throw new Error("aggregate changed between calls");
    }
  }
  return { row: [Number(count), count ? Number(sum) : null], first_ns, warm_ns, setup_ns, copy_ns };
}

try {
  console.log(JSON.stringify(run(process.argv.slice(2))));
} catch (error) {
  console.error(error.message);
  process.exitCode = 1;
}
