// Run from any directory after npm ci. Upstream files and generated code stay under target.
const assert = require('node:assert/strict')
const { execFileSync, spawnSync } = require('node:child_process')
const { createHash } = require('node:crypto')
const fs = require('node:fs')
const path = require('node:path')
const { isDeepStrictEqual } = require('node:util')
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
let reportDir

// CI compares this set with observed JIT matches. Add each new complete-input
// row key only after its real execution and independent oracle comparison pass.
const requiredJitMatches = [
  'network/udp_datagram|original|synthetic|complete|buffered',
  'network/tcp_segment|original|synthetic|complete|buffered',
  'network/tcp_segment|reduced|synthetic|complete|buffered',
  'network/dns_packet|reduced|synthetic|complete|buffered',
  'network/pcap|reduced|synthetic|complete|buffered',
  'archive/gzip|reduced|synthetic|complete|buffered',
  'archive/gzip|original|synthetic|complete|buffered',
  'archive/zip|reduced|synthetic|complete|buffered',
  'database/sqlite3|reduced|synthetic|complete|buffered',
  'executable/elf|reduced|synthetic|complete|buffered',
  'image/png|reduced|synthetic|complete|buffered',
  'image/bmp|reduced|synthetic|complete|buffered',
  'image/gif|reduced|synthetic|complete|buffered',
  'media/au|reduced|synthetic|complete|buffered',
  'media/stl|original|synthetic|complete|buffered',
  'media/wav|reduced|synthetic|complete|buffered',
  'ml/gguf|reduced|synthetic|complete|buffered',
  'geospatial/shapefile_index|original|synthetic|complete|buffered',
  'log/glibc_utmp|original|synthetic|complete|buffered',
]

function parseOptions(args, allowed) {
  const parsed = new Set()
  let output
  for (let index = 0; index < args.length; index++) {
    const arg = args[index]
    if (arg === '--report-dir') {
      assert(index + 1 < args.length, '--report-dir requires a path')
      output = path.resolve(args[++index])
    } else {
      assert(allowed.includes(arg), 'unknown flag ' + arg)
      parsed.add(arg)
    }
  }
  return { flags: parsed, reportDir: output }
}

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

let streamRunner
function invokeStream(plan, inputPath) {
  if (!streamRunner) {
    streamRunner = execFileSync('python3', [path.join(__dirname, '../../scripts/stream-input.py'),
      '--build-runner'], { encoding: 'utf8' }).trim()
  }
  const result = spawnSync(streamRunner, [plan, inputPath, '8388608', '1', '8388608', '8388608'],
    { encoding: 'utf8', timeout: 15000 })
  if (result.error) throw result.error
  assert.equal(result.signal, null, 'Loom stream runner crashed')
  return result
}

function diagnostic(result, fallbackStage = 'execute', fallbackCode = 'process_failed') {
  const text = (result.stderr || '').trim()
  const match = text.match(/(?:^|\s)([a-z_]+)\/([a-z0-9_]+):/)
  return {
    error_stage: match ? match[1] : fallbackStage,
    error_code: match ? match[2] : fallbackCode,
    diagnostic: text || (result.stdout || '').trim(),
  }
}

function baseRow({ id, layout, sampleSource, inputKind = 'complete', mode = 'buffered' }) {
  return {
    key: [id, layout, sampleSource, inputKind, mode].join('|'),
    id,
    layout,
    sample_source: sampleSource,
    input: inputKind,
    mode,
    plan_hash: null,
    compile: 'not_run',
    preflight: 'not_run',
    actual_backend: 'not_run',
    execution: 'not_run',
    match: 'not_run',
    error_stage: null,
    error_code: null,
    diagnostic: '',
    classification: 'not_run',
    not_run: true,
    not_run_reason: 'not_attempted',
  }
}

function notRun(base, reason, compile = base.compile) {
  return {
    ...base,
    compile,
    preflight: 'not_run',
    actual_backend: 'not_run',
    execution: 'not_run',
    match: 'not_run',
    error_stage: null,
    error_code: null,
    classification: 'not_run',
    not_run: true,
    not_run_reason: reason,
  }
}

function compileFailure(base, result) {
  const error = diagnostic(result, 'compile', 'compile_failed')
  if (error.error_code === 'compile_failed') {
    if (/^loom: unsupported Kaitai /.test(error.diagnostic)) error.error_code = 'unsupported_kaitai'
    else if (/^loom: invalid Kaitai /.test(error.diagnostic)) error.error_code = 'invalid_kaitai'
    else if (/^loom: file exceeds byte budget/.test(error.diagnostic)) error.error_code = 'source_byte_budget'
  }
  return {
    ...base,
    compile: 'failed',
    ...error,
    classification: 'expected_rejection',
    not_run: true,
    not_run_reason: 'compile_failed',
  }
}

// Only the pinned, digest-checked source archive can supply import grants.
// Never allow a generated schema name to select an arbitrary filesystem path.
function importGrants(root, raw) {
  const files = new Map()
  function visit(file, directory) {
    const meta = yaml.parse(fs.readFileSync(file, 'utf8')).meta
    for (const ref of meta.imports ?? []) {
      const key = ref.startsWith('/') ? ref.slice(1) : directory + ref
      assert(/^[a-zA-Z0-9_-]+(?:\/[a-zA-Z0-9_-]+)*$/.test(key), 'invalid import ' + key)
      if (files.has(key)) continue
      const source = path.resolve(ref.startsWith('/') ? root : path.dirname(file),
        ref.replace(/^\//, '') + '.ksy')
      assert(fs.realpathSync(source).startsWith(fs.realpathSync(root) + path.sep))
      files.set(key, source)
      visit(source, key.slice(0, key.lastIndexOf('/') + 1))
    }
  }
  visit(raw, '')
  return [...files].flatMap(([name, file]) => ['--ksy-import', name + '=' + file])
}

function compilePlan(raw, plan, grants = []) {
  fs.rmSync(plan, { force: true })
  const result = invoke(['compile', raw, ...grants, '-o', plan])
  if (result.status !== 0) return { compile: 'failed', result, planHash: null }
  assert(fs.existsSync(plan), 'compiler succeeded without emitting a plan')
  const inspected = invoke(['inspect', plan])
  assert.equal(inspected.status, 0, inspected.stderr)
  const info = JSON.parse(inspected.stdout)
  assert.equal(info.profile, 'substrait-l2core/1')
  assert.equal(typeof info.hash, 'string')
  assert(info.hash.length > 0)
  return { compile: 'succeeded', result, planHash: info.hash }
}

function classifyResult(base, result, expected, options = {}) {
  const inputKind = base.input
  if (result.status === 0) {
    const actualBackend = options.actualBackend || 'jit'
    let actual
    let parseError
    try {
      actual = JSON.parse(result.stdout)
    } catch (error) {
      parseError = error
    }
    const matched = !parseError && expected && isDeepStrictEqual(actual, expected)
    const common = {
      ...base,
      preflight: 'supported',
      actual_backend: actualBackend,
      execution: 'succeeded',
      match: matched ? 'matched' : expected ? 'mismatched' : 'not_run',
      not_run: false,
      not_run_reason: null,
    }
    if (inputKind === 'truncated') {
      return {
        ...common,
        match: 'not_run',
        error_stage: 'execute',
        error_code: 'invalid_input_accepted',
        diagnostic: 'truncated input executed successfully',
        classification: 'execution_error',
      }
    }
    if (parseError) {
      return {
        ...common,
        error_stage: 'match',
        error_code: 'invalid_result_json',
        diagnostic: parseError.message,
        classification: 'result_mismatch',
      }
    }
    if (!matched) {
      return {
        ...common,
        error_stage: 'match',
        error_code: 'output_mismatch',
        diagnostic: 'actual ordered columns and rows differ from the independent oracle',
        classification: 'result_mismatch',
      }
    }
    return {
      ...common,
      classification: actualBackend === 'host' ? 'host_execution' : 'jit_matched',
    }
  }

  const error = diagnostic(result)
  const unavailable = error.error_code === 'backend_unavailable'
  const disabled = unavailable && /LLVM JIT not enabled/.test(error.diagnostic)
  const preflightFailed = unavailable || error.error_stage !== 'execute'
  const common = {
    ...base,
    preflight: disabled ? 'disabled' : unavailable ? 'unsupported' : preflightFailed ? 'error' : 'supported',
    actual_backend: preflightFailed ? 'none' : options.actualBackend || 'jit',
    execution: preflightFailed ? 'not_run' : 'failed',
    match: 'not_run',
    ...error,
    not_run: preflightFailed,
    not_run_reason: preflightFailed ? 'preflight_failed' : null,
  }
  let classification = 'execution_error'
  if (inputKind === 'truncated' && !preflightFailed) classification = 'invalid_input'
  else if (inputKind === 'valid-empty' || unavailable) classification = 'expected_rejection'
  return { ...common, classification }
}

function executeAttempt(base, plan, inputPath, expected, stream = false) {
  const result = stream ? invokeStream(plan, inputPath) : invoke(['run', plan, '--input', inputPath])
  if (result.status !== 0) assert.equal(result.stdout, '', 'failed execution emitted rows')
  return classifyResult(base, result, expected)
}

function completeAttempts(base, plan, inputPath, expected) {
  const buffered = executeAttempt({ ...base, mode: 'buffered', key: base.key.replace(/buffered$/, 'buffered') },
    plan, inputPath, expected)
  const streamBase = { ...base, mode: 'stream', key: base.key.replace(/buffered$/, 'stream') }
  const stream = buffered.classification === 'jit_matched'
    ? executeAttempt(streamBase, plan, inputPath, expected, true)
    : notRun(streamBase, 'complete_buffered_input_not_jit_matched', buffered.compile)
  return { buffered, stream }
}

function compare(plan, inputPath, expected) {
  const base = {
    ...baseRow({ id: path.basename(plan), layout: 'original', sampleSource: 'synthetic' }),
    suite: 'synthetic',
    compile: 'succeeded',
  }
  const attempts = completeAttempts(base, plan, inputPath, expected)
  assertClean(createReport('synthetic', [attempts.buffered, attempts.stream]))
  const native = attempts.buffered.classification === 'jit_matched'
  const dimensions = expected.rows.length + ' × ' + expected.columns.length
  return {
    native,
    shape: native ? dimensions : 'No JIT (' + dimensions + ')',
    stream: legacyStream(attempts.stream),
    buffered: attempts.buffered,
    stream_evidence: attempts.stream,
  }
}

function truncationAttempt(base, complete, plan, inputPath) {
  if (complete.classification !== 'jit_matched') {
    return notRun(base, 'complete_input_not_jit_matched', complete.compile)
  }
  const row = executeAttempt(base, plan, inputPath, null)
  assert.equal(row.classification, 'invalid_input',
    'a runnable complete plan must reject its structural truncation during execution')
  assert.equal(row.actual_backend, 'jit')
  return row
}

function summarize(rows, suite) {
  const count = classification => rows.filter(row => row.classification === classification).length
  const groups = []
  const keys = new Set(rows.filter(row => row.input === 'complete')
    .map(row => [row.layout, row.sample_source, row.mode].join('|')))
  for (const key of keys) {
    const members = rows.filter(row => row.input === 'complete' &&
      [row.layout, row.sample_source, row.mode].join('|') === key)
    const [layout, sampleSource, mode] = key.split('|')
    groups.push({
      layout,
      sample_source: sampleSource,
      mode,
      jit_matched: members.filter(row => row.classification === 'jit_matched').length,
      total: members.length,
    })
  }
  const complete = rows.filter(row => row.input === 'complete')
  const original = complete.filter(row => row.suite === 'synthetic' && row.layout === 'original')
  const reduced = complete.filter(row => row.layout === 'reduced')
  return {
    rows: rows.length,
    jit_matches: count('jit_matched'),
    host_executions: count('host_execution'),
    expected_rejections: count('expected_rejection'),
    invalid_inputs: count('invalid_input'),
    result_mismatches: count('result_mismatch'),
    execution_errors: count('execution_error'),
    not_run: rows.filter(row => row.not_run).length,
    jit_disabled: rows.filter(row => row.preflight === 'disabled').length,
    groups,
    legacy: {
      original_matches: original.filter(row => row.mode === 'buffered' && row.classification === 'jit_matched').length,
      projection_matches: reduced.filter(row => row.mode === 'buffered' && row.classification === 'jit_matched').length,
      matching_streams: complete.filter(row => row.mode === 'stream' && row.classification === 'jit_matched').length,
      compile_refusals: new Set(original.filter(row => row.mode === 'buffered' && row.compile === 'failed')
        .map(row => row.id)).size,
      real_original_matches: complete.filter(row => suite === 'real' && row.layout === 'original' &&
        row.mode === 'buffered' && row.classification === 'jit_matched').length,
    },
  }
}

function createReport(suite, rows) {
  const summary = summarize(rows, suite)
  return {
    format: 'loom-kaitai-coverage/1',
    suite,
    success_rule: 'actual_backend == jit && execution == succeeded && match == matched',
    required_jit_matches: requiredJitMatches,
    ...summary.legacy,
    summary: { ...summary, ...summary.legacy },
    rows,
  }
}

function assertClean(report) {
  assert.equal(report.summary.result_mismatches, 0, 'result mismatch in coverage run')
  assert.equal(report.summary.execution_errors, 0, 'unexpected execution error in coverage run: ' +
    JSON.stringify(report.rows.filter(row => row.classification === 'execution_error')
      .map(row => ({ key: row.key, stage: row.error_stage, code: row.error_code, diagnostic: row.diagnostic }))))
  assert.equal(report.summary.host_executions, 0, 'host execution cannot satisfy the JIT coverage gate')
}

function enforceRequired(report, required = requiredJitMatches) {
  assertClean(report)
  const disabled = report.rows.filter(row => row.preflight === 'disabled')
  assert.equal(disabled.length, 0, 'JIT is disabled; coverage evidence cannot satisfy a JIT gate')
  const actual = report.rows.filter(row => row.classification === 'jit_matched').map(row => row.key).sort()
  const expected = [...required].sort()
  assert.deepEqual(actual, expected,
    'observed JIT matches differ from the required set; add each new verified row key to requiredJitMatches')
}

function text(value) {
  return String(value ?? '—').replaceAll('|', '\\|').replaceAll('\n', ' ')
}

function hash(value) {
  return value ? '`' + value + '`' : '—'
}

function evidenceTable(rows) {
  const table = [
    '| Case | Layout | Sample source | Input | Mode | Plan hash | Compile | Preflight | Actual backend | Execution | Match | Error stage/code | Classification | Not run |',
    '| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |',
  ]
  for (const row of rows) {
    const error = row.error_stage ? row.error_stage + '/' + row.error_code : '—'
    const input = row.input + (row.input_bytes == null ? '' : '@' + row.input_bytes)
    table.push('| ' + [row.id, row.layout, row.sample_source, input, row.mode, hash(row.plan_hash),
      row.compile, row.preflight, row.actual_backend, row.execution, row.match, error,
      row.classification, row.not_run ? row.not_run_reason : 'no'].map(text).join(' | ') + ' |')
  }
  return table
}

function coverageLines(report) {
  return report.summary.groups.map(group => '- ' + [group.layout, group.sample_source, group.mode].join(' / ') +
    ': **' + group.jit_matched + '/' + group.total + ' JIT execution+match**.')
}

function legacyOutcome(row, shape) {
  if (!row) return '—'
  if (row.compile === 'failed') return '`' + row.diagnostic.replace(/^loom: /, '') + '`'
  if (row.classification === 'jit_matched') return 'Matched ' + shape
  if (row.classification === 'host_execution') return 'Host execution ' + shape
  if (row.classification === 'result_mismatch') return 'Mismatch ' + shape
  if (row.classification === 'expected_rejection' && row.execution === 'failed') {
    return '`' + row.diagnostic.replace(/^loom: /, '') + '`'
  }
  if (row.classification === 'execution_error') return 'Error ' + (row.error_code || '')
  return 'No JIT (' + shape + ')'
}

function legacyStream(row) {
  if (!row || row.compile === 'failed' || row.classification === 'not_run') return '—'
  if (row.classification === 'jit_matched') return 'Match'
  if (row.classification === 'result_mismatch') return 'Mismatch'
  if (row.classification === 'execution_error') return 'Error'
  return 'Buffer only'
}

function writeReports({ report, markdown, markdownName, jsonName, update, outputDir }) {
  const generated = markdown.join('\n') + '\n'
  const json = JSON.stringify(report, null, 2) + '\n'
  let markdownPath = path.join(__dirname, markdownName)
  let jsonPath = path.join(cache, jsonName)
  if (outputDir) {
    fs.mkdirSync(outputDir, { recursive: true })
    markdownPath = path.join(outputDir, markdownName)
    jsonPath = path.join(outputDir, jsonName)
    fs.writeFileSync(markdownPath, generated)
  } else if (update) {
    fs.writeFileSync(markdownPath, generated)
  } else {
    assert.equal(generated, fs.readFileSync(markdownPath, 'utf8'),
      'review Kaitai results before updating')
  }
  fs.mkdirSync(path.dirname(jsonPath), { recursive: true })
  fs.writeFileSync(jsonPath, json)
  return { markdownPath, jsonPath }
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
  const compiled = compilePlan(raw, plan, importGrants(root, raw))
  const common = {
    id: name,
    layout: 'original',
    sampleSource: 'synthetic',
    mode: 'buffered',
    compile: compiled.compile,
    plan_hash: compiled.planHash,
  }
  const rows = []
  let direct
  let streamRow
  let originalBuffered
  if (compiled.compile === 'failed') {
    originalBuffered = compileFailure({ ...baseRow(common), compile: 'failed', plan_hash: null }, compiled.result)
    streamRow = {
      ...compileFailure({ ...baseRow({ ...common, mode: 'stream' }), compile: 'failed', plan_hash: null },
        compiled.result),
      classification: 'not_run',
    }
    rows.push(originalBuffered, streamRow)
    assert(!test.full, 'a schema with a complete oracle adapter must still compile')
  } else if (test.full) {
    const expected = matrix(test.full(oracle))
    const attempts = completeAttempts({ ...baseRow(common), compile: 'succeeded', plan_hash: compiled.planHash },
      plan, base + '.bin', expected)
    originalBuffered = attempts.buffered
    if (test.unconsumed && originalBuffered.preflight !== 'disabled') {
      assert.equal(input.length - oracle._io.pos, test.unconsumed)
      assert.equal(originalBuffered.actual_backend, 'jit')
      assert.equal(originalBuffered.execution, 'failed')
      assert.equal(originalBuffered.error_stage, 'execute')
      assert.equal(originalBuffered.error_code, 'execution')
      assert.match(originalBuffered.diagnostic, /trailing bytes after last record$/)
      originalBuffered.classification = 'expected_rejection'
    }
    streamRow = attempts.stream
    rows.push(originalBuffered, streamRow)

    const short = input.subarray(0, test.truncateAt ?? -1)
    assert.throws(() => parse(short), KaitaiStream.EOFError)
    fs.writeFileSync(base + '.short', short)
    const shortBase = {
      ...baseRow({ ...common, inputKind: 'truncated' }),
      input_bytes: short.length,
      compile: 'succeeded',
      plan_hash: compiled.planHash,
    }
    rows.push(truncationAttempt(shortBase, originalBuffered, plan, base + '.short'))
  } else {
    originalBuffered = notRun({
      ...baseRow(common),
      compile: 'succeeded',
      plan_hash: compiled.planHash,
    }, 'missing_full_oracle')
    streamRow = notRun({ ...baseRow({ ...common, mode: 'stream' }), compile: 'succeeded', plan_hash: compiled.planHash },
      'missing_full_oracle')
    rows.push(originalBuffered, streamRow)
  }

  let projection = '—'
  if (test.project) {
    const reduced = path.join(__dirname, 'projections', id + '.ksy')
    const projected = test.slice ? test.slice(input) : input.subarray(0, test.prefix)
    fs.writeFileSync(base + '.slice', projected)
    const reducedCompiled = compilePlan(reduced, plan)
    assert.equal(reducedCompiled.compile, 'succeeded', reducedCompiled.result.stderr)
    const expected = matrix(test.project(oracle))
    const reducedParser = await reference(work, path.dirname(reduced), id)
    assert.deepEqual(matrix(projectedRecords(reducedParser(projected))), expected)
    const reducedCommon = {
      id: name,
      layout: 'reduced',
      sampleSource: 'synthetic',
      mode: 'buffered',
    }
    const attempts = completeAttempts({
      ...baseRow(reducedCommon),
      compile: 'succeeded',
      plan_hash: reducedCompiled.planHash,
    }, plan, base + '.slice', expected)
    rows.push(attempts.buffered, attempts.stream)
    const shape = expected.rows.length + ' × ' + expected.columns.length
    projection = '[' + legacyOutcome(attempts.buffered, shape) + '](projections/' + id + '.ksy) on ' +
      projected.length + ' B'
    if (!test.full) streamRow = attempts.stream
  }
  const shape = test.full ? (() => {
    const expected = matrix(test.full(oracle))
    return expected.rows.length + ' × ' + expected.columns.length
  })() : null
  direct = legacyOutcome(originalBuffered, shape)
  const link = 'https://github.com/' + repo + '/blob/' + revision + '/' + name + '.ksy'
  const line = '| [' + name + '](' + link + ') | ' + fs.statSync(raw).size + ' | ' + input.length +
    ' | ' + direct + ' | ' + projection + ' | ' + legacyStream(streamRow) + ' |'
  return { line, rows: rows.map(row => ({ ...row, suite: 'synthetic' })) }
}

async function check(work) {
  const root = sources(work)
  fs.symlinkSync(path.join(__dirname, 'node_modules'), path.join(work, 'node_modules'), 'dir')
  execFileSync('python3', [path.join(__dirname, 'samples.py'), work])
  assert.equal(Object.keys(cases).length, 19)
  assert.equal(new Set(Object.keys(cases).map(name => path.basename(name))).size, 19)
  const rows = []
  const legacy = []
  for (const [name, test] of Object.entries(cases)) {
    try {
      const measured = await measure(work, root, name, test)
      legacy.push(measured.line)
      rows.push(...measured.rows)
    } catch (error) {
      throw new Error(name, { cause: error })
    }
  }
  const report = createReport('synthetic', rows)
  assertClean(report)
  if (flags.has('--jit') && !flags.has('--update')) enforceRequired(report)
  const table = [
    '# Kaitai compatibility results', '',
    'Generated by [check.cjs](check.cjs). See [method and limitations](README.md).',
    'Only an actual JIT execution whose ordered output matches the independent oracle counts as a match.',
    'Compile or preflight support, host execution, expected rejection and invalid-input rejection are separate.',
    'A truncation or stream is `not_run` until its complete buffered input executes on JIT and matches.', '',
    ...coverageLines(report), '',
    'Legacy summary: ' + report.summary.legacy.original_matches + ' original matches, ' +
      report.summary.legacy.projection_matches + ' reduced-layout matches, ' +
      report.summary.legacy.matching_streams + ' matching streams.', '',
    '| Upstream schema | KSY bytes | Sample bytes | Original KSY | Projection | 1-byte stream |',
    '| --- | ---: | ---: | --- | --- | --- |',
    ...legacy, '',
    '## Execution evidence', '',
    ...evidenceTable(rows),
  ]
  const paths = writeReports({
    report,
    markdown: table,
    markdownName: 'results.md',
    jsonName: 'results.json',
    update: flags.has('--update'),
    outputDir: reportDir,
  })
  console.log('%d matching streams in one-byte chunks', report.summary.legacy.matching_streams)
  console.log('19 reference parses, %d original JIT matches, %d compile refusals, %d reduced-layout JIT matches',
    report.summary.legacy.original_matches, report.summary.legacy.compile_refusals,
    report.summary.legacy.projection_matches)
  console.log('coverage JSON: ' + paths.jsonPath)
}

function selfTest() {
  const expected = { columns: ['n'], rows: [[7]] }
  const base = { ...baseRow({ id: 'fake', layout: 'original', sampleSource: 'synthetic' }),
    suite: 'synthetic', compile: 'succeeded', plan_hash: 'abc' }
  const success = classifyResult(base, { status: 0, stdout: JSON.stringify(expected), stderr: '' }, expected)
  assert.equal(success.classification, 'jit_matched')
  const mismatch = classifyResult(base, {
    status: 0, stdout: JSON.stringify({ columns: ['n'], rows: [[8]] }), stderr: '',
  }, expected)
  assert.equal(mismatch.classification, 'result_mismatch')
  assert.equal(summarize([mismatch], 'synthetic').jit_matches, 0)
  const host = classifyResult(base, { status: 0, stdout: JSON.stringify(expected), stderr: '' }, expected,
    { actualBackend: 'host' })
  assert.equal(host.classification, 'host_execution')
  assert.equal(summarize([host], 'synthetic').jit_matches, 0)
  const disabled = classifyResult(base, {
    status: 1, stdout: '', stderr: 'loom: execute/backend_unavailable: LLVM JIT not enabled',
  }, expected)
  assert.equal(disabled.preflight, 'disabled')
  assert.equal(disabled.classification, 'expected_rejection')
  assert.equal(summarize([disabled], 'synthetic').jit_matches, 0)

  const shortBase = { ...base, input: 'truncated', key: base.key.replace('complete', 'truncated') }
  const invalid = classifyResult(shortBase, {
    status: 1, stdout: '', stderr: 'loom: execute/truncated: incomplete input',
  }, null)
  assert.equal(invalid.classification, 'invalid_input')
  assert.equal(invalid.actual_backend, 'jit')
  assert.equal(summarize([success, invalid], 'synthetic').invalid_inputs, 1)
  const skipped = truncationAttempt(shortBase, disabled, null, null)
  assert.equal(skipped.classification, 'not_run')
  assert.equal(skipped.execution, 'not_run')
  assert.equal(summarize([disabled, skipped], 'synthetic').invalid_inputs, 0)
  assert.throws(() => enforceRequired(createReport('synthetic', [disabled]), []), /JIT is disabled/)
  assert.throws(() => enforceRequired(createReport('synthetic', [success]), []), /required set/)
  enforceRequired(createReport('synthetic', [success]), [success.key])
  console.log('coverage classifier self-test passed: mismatch, host, disabled JIT, complete+truncated, not_run')
}

module.exports = {
  assertClean,
  baseRow,
  check,
  classifyResult,
  compare,
  completeAttempts,
  createReport,
  enforceRequired,
  evidenceTable,
  executeAttempt,
  flatten,
  importGrants,
  invoke,
  legacyOutcome,
  legacyStream,
  matrix,
  notRun,
  parseOptions,
  reference,
  selfTest,
  sources,
  summarize,
  truncationAttempt,
  writeReports,
}

if (require.main === module) {
  const parsed = parseOptions(process.argv.slice(2), ['--offline', '--update', '--jit', '--self-test'])
  for (const arg of parsed.flags) flags.add(arg)
  reportDir = parsed.reportDir
  if (flags.has('--self-test')) {
    assert.equal(process.argv.length, 3, '--self-test cannot be combined with other flags')
    selfTest()
  } else {
    fs.mkdirSync(cache, { recursive: true })
    const work = fs.mkdtempSync(path.join(cache, 'check-'))
    check(work).finally(() => fs.rmSync(work, { recursive: true, force: true }))
  }
}
