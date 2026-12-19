// Run from any directory after npm ci. Upstream files and generated code stay under target.
const assert = require('node:assert/strict')
const { execFileSync, spawnSync } = require('node:child_process')
const { createHash } = require('node:crypto')
const fs = require('node:fs')
const path = require('node:path')
const compiler = require('kaitai-struct-compiler')
const KaitaiStream = require('kaitai-struct/KaitaiStream')
const yaml = require('yaml')
const cases = require('./cases.cjs')

const revision = 'dec30633bf27276ce2135e1bf294a1eeb9c716a7'
const digest = 'd905b6c0b4f54e65fbb754872cd599d0565663d2fb9a528544039642c678f5c4'
const repo = 'kaitai-io/kaitai_struct_formats'
const target = path.resolve(__dirname, '../../target')
const loom = process.env.LOOM || path.join(target, 'release/loom')
const cache = path.join(target, 'program-demo/ilf-compat')
const flags = new Set()

function sources(work, offline = flags.has('--offline')) {
  const archive = path.join(cache, revision + '.tar.gz')
  let source = archive
  if (!fs.existsSync(archive)) {
    assert(!offline, 'missing cached ' + archive)
    source = path.join(work, 'download.tar.gz')
    execFileSync('curl', ['-fsSL', '--retry', '3', '--max-time', '90', '-o', source,
      'https://codeload.github.com/' + repo + '/tar.gz/' + revision])
  }
  assert.equal(createHash('sha256').update(fs.readFileSync(source)).digest('hex'), digest,
    'untrusted or corrupt Kaitai source archive')
  if (source !== archive) fs.renameSync(source, archive)
  execFileSync('tar', ['-xzf', archive, '-C', work])
  return path.join(work, 'kaitai_struct_formats-' + revision)
}

async function reference(work, root, name) {
  const load = file => yaml.parse(fs.readFileSync(path.join(root, file + '.ksy'), 'utf8'))
  const schema = load(name)
  const importer = {
    async importYaml(file, mode) {
      return load(mode === 'abs' ? file : path.join(path.dirname(name), file))
    },
  }
  const files = await compiler.compile('javascript', schema, importer, false)
  const dir = path.join(work, schema.meta.id)
  fs.mkdirSync(dir)
  for (const [file, code] of Object.entries(files)) fs.writeFileSync(path.join(dir, file), code)
  const cls = schema.meta.id.replace(/(^|_)(.)/g, (_, sep, c) => c.toUpperCase())
  const Parser = require(path.join(dir, cls + '.js'))[cls]
  return input => new Parser(new KaitaiStream(Uint8Array.from(input).buffer))
}

// Normalize public generated fields only. Preserve order, NULs, zeroes, and
// empty byte strings. Nested structs and fixed repeats become prefixed columns.
function flatten(fields, prefix = '', out = {}) {
  for (const [key, value] of Object.entries(fields)) {
    if (key.startsWith('_')) continue
    const column = prefix + key.replace(/[A-Z]/g, c => '_' + c.toLowerCase())
    if (value instanceof Uint8Array) out[column] = Buffer.from(value).toString('hex')
    else if (value !== null && typeof value === 'object') flatten(value, column + '_', out)
    else {
      assert.notEqual(value, undefined, 'missing oracle value ' + column)
      out[column] = value
    }
  }
  return out
}

function invoke(args) {
  const result = spawnSync(loom, args, { encoding: 'utf8', timeout: 15000 })
  if (result.error) throw result.error
  assert.equal(result.signal, null, 'Loom crashed')
  return result
}

function matrix(records) {
  const rows = records.map(record => flatten(record))
  assert(rows.length > 0)
  const columns = Object.keys(rows[0])
  assert(columns.length > 0)
  for (const row of rows) assert.deepEqual(Object.keys(row), columns)
  return { columns, rows: rows.map(Object.values) }
}

// Reduced layouts have at most one final dynamic record array. Flatten the
// independently generated reduced parser too, to catch invalid KSY shortcuts.
function projectedRecords(parsed) {
  const array = Object.keys(parsed).find(k => !k.startsWith('_') && Array.isArray(parsed[k]))
  if (!array) return [parsed]
  const { [array]: rows, ...header } = parsed
  return rows.map(row => ({ ...header, ...row }))
}

let streamed = 0
function compare(plan, inputPath, expected) {
  const inspect = invoke(['inspect', plan])
  assert.equal(inspect.status, 0, inspect.stderr)
  const capabilities = JSON.parse(inspect.stdout)
  const native = capabilities.backends.jit.status === 'supported'
  const result = invoke(['run', plan, '--backend', 'auto', '--input', inputPath])
  if (!native) {
    assert.equal(result.status, 1, result.stderr)
    assert.equal(result.stdout, '')
    assert.match(result.stderr, /backend_unavailable/)
    return { native, shape: 'No JIT (' + expected.rows.length + ' × ' + expected.columns.length + ')',
      stream: '—' }
  }
  assert.equal(result.status, 0, result.stderr)
  assert.deepEqual(JSON.parse(result.stdout), expected)
  const streamable = capabilities.streaming.jit
  const fragmented = invoke(['run', plan, '--backend', 'auto', '--input', inputPath, '--chunk-bytes', '1'])
  if (streamable) {
    assert.equal(fragmented.status, 0, fragmented.stderr)
    assert.deepEqual(JSON.parse(fragmented.stdout), expected)
    streamed++
  } else {
    assert.equal(fragmented.status, 1)
    assert.equal(fragmented.stdout, '')
    assert.match(fragmented.stderr, /backend_unavailable/)
  }
  return { native, shape: expected.rows.length + ' × ' + expected.columns.length,
    stream: streamable ? 'Match' : 'Buffer only' }
}

async function measure(work, root, name, test) {
  const id = path.basename(name)
  const base = path.join(work, id)
  const raw = path.join(root, name + '.ksy')
  const input = fs.readFileSync(base + '.bin')
  const parse = await reference(work, root, name)
  const oracle = parse(input)
  test.oracle?.(oracle)
  const plan = base + '.substrait'
  const compile = invoke(['compile', raw, '-o', plan])
  let direct, projection = '—', stream = '—'
  if (test.full) {
    assert.equal(compile.status, 0, compile.stderr)
    const full = compare(plan, base + '.bin', matrix(test.full(oracle)))
    direct = full.native ? 'Matched ' + full.shape : full.shape
    stream = full.stream
    // A short tail must not silently drop a record or emit earlier rows.
    const short = input.subarray(0, -1)
    assert.throws(() => parse(short), KaitaiStream.EOFError)
    fs.writeFileSync(base + '.short', short)
    const failure = invoke(['run', plan, '--backend', 'auto', '--input', base + '.short'])
    assert.equal(failure.status, 1, failure.stderr)
    assert.match(failure.stderr, full.native ? /truncated|incomplete/ : /backend_unavailable/)
    assert.equal(failure.stdout, '')
  } else {
    assert.equal(compile.status, 1, 'New upstream support requires a full oracle adapter')
    assert(!fs.existsSync(plan), 'compiler emitted a plan despite rejection')
    assert.match(compile.stderr, /^loom: (file exceeds byte budget|unsupported Kaitai |invalid Kaitai )/)
    direct = '`' + compile.stderr.trim().replace(/^loom: /, '') + '`'
    if (test.project) {
      const reduced = path.join(__dirname, 'projections', id + '.ksy')
      const projected = test.slice ? test.slice(input) : input.subarray(0, test.prefix)
      fs.writeFileSync(base + '.slice', projected)
      const result = invoke(['compile', reduced, '-o', plan])
      assert.equal(result.status, 0, result.stderr)
      const expected = matrix(test.project(oracle))
      const reducedParser = await reference(work, path.dirname(reduced), id)
      assert.deepEqual(matrix(projectedRecords(reducedParser(projected))), expected)
      const reducedRun = compare(plan, base + '.slice', expected)
      const shape = reducedRun.shape
      stream = reducedRun.stream
      if (id === 'mcap' && flags.has('--jit')) {
        // Run the variable record cursor on the actual MCAP envelope bytes.
        const sql = base + '.sql'
        fs.writeFileSync(sql, 'SELECT count(*), min(op), max(op) FROM mcap_records')
        const compiled = invoke(['compile', sql, '--schema', reduced, '-o', base + '.query'])
        assert.equal(compiled.status, 0, compiled.stderr)
        const ops = oracle.records.map(r => r.op)
        for (const chunk of [[], ['--chunk-bytes', '3']]) {
          const native = invoke(['run', base + '.query', '--input', base + '.slice', '--backend', 'jit', ...chunk])
          assert.equal(native.status, 0, native.stderr)
          assert.deepEqual(JSON.parse(native.stdout).rows, [[ops.length, Math.min(...ops), Math.max(...ops)]])
        }
        console.log('MCAP record region matched the reference in JIT buffer and stream modes')
      }
      projection = '[' + shape + '](projections/' + id + '.ksy) on ' + projected.length + ' B'
    }
  }
  const link = 'https://github.com/' + repo + '/blob/' + revision + '/' + name + '.ksy'
  return '| [' + name + '](' + link + ') | ' + fs.statSync(raw).size + ' | ' + input.length +
    ' | ' + direct + ' | ' + projection + ' | ' + stream + ' |'
}

async function check(work) {
  const root = sources(work)
  fs.symlinkSync(path.join(__dirname, 'node_modules'), path.join(work, 'node_modules'), 'dir')
  execFileSync('python3', [path.join(__dirname, 'samples.py'), work])
  assert.equal(Object.keys(cases).length, 20)
  assert.equal(new Set(Object.keys(cases).map(name => path.basename(name))).size, 20)
  const table = [
    '# Kaitai compatibility results', '',
    'Generated by [check.cjs](check.cjs). See [method and limitations](README.md).',
    'Counts are rows × columns, checked against the original Kaitai parser.',
    'The first diagnostic describes the original KSY. Projections are separate tests.', '',
    'The stream check feeds one byte at a time to the matching layout (original or projection).', '',
    '| Upstream schema | KSY bytes | Sample bytes | Original KSY | Projection | 1-byte stream |',
    '| --- | ---: | ---: | --- | --- | --- |',
  ]
  for (const [name, test] of Object.entries(cases)) {
    try {
      table.push(await measure(work, root, name, test))
    } catch (error) {
      throw new Error(name, { cause: error })
    }
  }
  const report = path.join(__dirname, 'results.md')
  const generated = table.join('\n') + '\n'
  if (flags.has('--update')) fs.writeFileSync(report, generated)
  else assert.equal(generated, fs.readFileSync(report, 'utf8'), 'review Kaitai results before updating')
  console.log('%d matching streams in one-byte chunks', streamed)
  const tests = Object.values(cases)
  console.log('20 reference parses, %d original matches (+ truncation checks), %d compile refusals, %d separate projection matches',
    tests.filter(t => t.full).length, tests.filter(t => !t.full).length, tests.filter(t => t.project).length)
}

module.exports = { compare, flatten, invoke, matrix, reference, sources }

if (require.main === module) {
  for (const arg of process.argv.slice(2)) {
    assert(['--offline', '--update', '--jit'].includes(arg), 'unknown flag ' + arg)
    flags.add(arg)
  }
  fs.mkdirSync(cache, { recursive: true })
  const work = fs.mkdtempSync(path.join(cache, 'check-'))
  check(work).finally(() => fs.rmSync(work, { recursive: true, force: true }))
}
