// Run from any directory after npm ci. Core inputs and frozen oracles are local.
const assert = require('node:assert/strict')
const { createHash } = require('node:crypto')
const fs = require('node:fs')
const path = require('node:path')
const KaitaiStream = require('kaitai-struct/KaitaiStream')
const shared = require('./check.cjs')
const cases = require('./real-cases.cjs')

const root = path.join(__dirname, 'real')
const manifest = JSON.parse(fs.readFileSync(path.join(root, 'manifest.json'), 'utf8'))
const args = process.argv.slice(2)
const suiteIndex = args.indexOf('--suite')
if (suiteIndex !== -1) {
  assert.equal(args[suiteIndex + 1], 'core', '--suite requires core')
  args.splice(suiteIndex, 2)
}
assert(!args.includes('core'), 'core requires --suite')
const parsed = shared.parseOptions(args, ['--offline', '--update', '--update-expected', '--jit'])
const flags = parsed.flags

// Keep this list synchronized with newly observed real-sample JIT matches.
const requiredJitMatches = [
  'udp/isolated-test-net|original|tool-generated|complete|buffered',
  'stl/numpy-stl-tetrahedron|original|tool-generated|complete|buffered',
  'shapefile_index/natural-earth-110m-countries|original|real-world|complete|buffered',
  'glibc_utmp/fictional-multi|original|tool-generated|complete|buffered',
  'udp/dpkt-single-byte|original|tool-generated|complete|buffered',
  'udp/dpkt-all-octets|original|tool-generated|complete|buffered',
  'stl/fractional|original|tool-generated|complete|buffered',
  'stl/flat-pair|original|tool-generated|complete|buffered',
  'shapefile_index/single-square|original|tool-generated|complete|buffered',
  'shapefile_index/three-squares|original|tool-generated|complete|buffered',
]

assert.equal(manifest.format, 'loom-kaitai-real-samples/1')
assert.equal(manifest.ksyRevision, 'dec30633bf27276ce2135e1bf294a1eeb9c716a7')
assert.equal(manifest.kaitaiCompiler, '0.11.0')
assert.equal(manifest.cases.length, 10)
assert.deepEqual(new Set(manifest.cases.map(test => test.id)), new Set(Object.keys(cases)))

const sha256 = file => createHash('sha256').update(fs.readFileSync(file)).digest('hex')
function local(name) {
  const file = path.resolve(root, name)
  assert(file.startsWith(root + path.sep), 'manifest path escapes real/')
  return file
}
function digest(file, expected) {
  assert.equal(sha256(file), expected, 'SHA-256 mismatch for ' + file)
}
function verifyIdentity(test) {
  assert.equal(test.storage, 'repo')
  for (const key of ['url', 'version', 'producer', 'command']) assert(test.source[key])
  const input = local(test.file)
  assert.equal(fs.statSync(input).size, test.bytes)
  digest(input, test.sha256)
  assert.equal(test.input.slice, 'whole-file')
  assert.equal(test.input.bytes, test.bytes)
  assert.equal(test.input.sha256, test.sha256)
  assert(test.license.attribution)
  for (const license of [test.license, test.producerLicense].filter(Boolean)) {
    assert(license.id)
    digest(local(license.evidence), license.evidenceSha256)
  }
  if (test.source.producerSource) digest(local(test.source.producerSource), test.source.producerSha256)
  return input
}

function compilePlan(raw, plan) {
  const result = shared.invoke(['compile', raw, '-o', plan])
  assert.equal(result.status, 0, result.stderr)
  const inspected = shared.invoke(['inspect', plan])
  assert.equal(inspected.status, 0, inspected.stderr)
  const info = JSON.parse(inspected.stdout)
  assert.equal(info.profile, 'substrait-l2core/1')
  assert.equal(typeof info.hash, 'string')
  assert(info.hash.length > 0)
  return info.hash
}

function truncationRow(base, complete, plan, shortPath, truncation) {
  if (complete.classification !== 'jit_matched') {
    return shared.notRun(base, 'complete_input_not_jit_matched', complete.compile)
  }
  const result = shared.invoke(['run', plan, '--input', shortPath])
  assert.equal(result.stdout, '', truncation.label + ' emitted rows')
  const row = shared.classifyResult(base, result, null)
  if (truncation.category.startsWith('valid-empty')) {
    assert.equal(row.classification, 'expected_rejection', truncation.label)
    assert.equal(row.execution, 'failed', truncation.label)
    assert.equal(result.status, truncation.loomStatus, truncation.label)
  } else {
    assert.equal(row.classification, 'invalid_input', truncation.label)
    assert.equal(result.status, truncation.loomStatus, truncation.label)
  }
  return row
}

// A full projection cannot be published incrementally. Exercise a second
// plan, a global aggregate over the exact same original KSY, separately.
function aggregate(work, entry, raw, input, matrix) {
  const [table, field, op] = {
    'original:network/udp_datagram': ['udp_datagram', 'length', 'sum'],
    'original:media/stl': ['stl', 'abr', 'max'],
    'original:geospatial/shapefile_index': ['shapefile_index', 'content_length', 'sum'],
    'original:log/glibc_utmp': ['glibc_utmp', 'pid', 'max'],
  }[entry.layout]
  const column = matrix.columns.indexOf(field)
  assert(column >= 0)
  const values = matrix.rows.map(row => row[column])
  const total = op === 'sum' ? values.reduce((a, b) => a + b, 0) : Math.max(...values)
  const query = path.join(work, entry.id.replaceAll('/', '-') + '.sql')
  const plan = query + '.substrait'
  fs.writeFileSync(query, 'SELECT count(*), ' + op + '(' + field + ') FROM ' + table)
  const compiled = shared.invoke(['compile', query, '--schema', raw, '-o', plan])
  assert.equal(compiled.status, 0, compiled.stderr)
  for (const chunk of [0, 1, 3, 65533, 1048576]) {
    const args = ['run', plan, '--input', input]
    if (chunk) args.push('--stream', '--chunk-bytes', String(chunk))
    const result = shared.invoke(args)
    assert.equal(result.status, 0, entry.id + ': ' + result.stderr)
    assert.deepEqual(JSON.parse(result.stdout).rows, [[values.length, total]])
  }
  return plan
}

async function check(work) {
  const upstream = shared.sources(work, flags.has('--offline'))
  fs.symlinkSync(path.join(__dirname, 'node_modules'), path.join(work, 'node_modules'), 'dir')
  const rows = []
  const parsers = new Map()
  const legacy = []
  for (const entry of manifest.cases) {
    try {
      const test = cases[entry.id]
      assert(test && entry.layout === 'original:' + test.layout)
      assert(entry.tags.includes('real-world') || entry.tags.includes('real-producer'))
      const inputPath = verifyIdentity(entry)
      const input = fs.readFileSync(inputPath)
      const raw = path.join(upstream, test.layout + '.ksy')
      digest(raw, entry.oracle.ksySha256)
      if (!parsers.has(test.layout)) parsers.set(test.layout, await shared.reference(work, upstream, test.layout))
      const parse = parsers.get(test.layout)
      const oracle = parse(input)
      assert.equal(oracle._io.pos, input.length, 'official parser did not consume the entire input')
      const actual = shared.matrix(test.adapt(oracle))
      const native = shared.matrix(test.adapt(test.native(input)))
      assert.deepEqual(native, actual, 'independent native reader mismatch')
      const expectedPath = local(entry.oracle.expected)
      const truncations = test.truncations.map(([bytes, label, category = 'unexpected-eof']) => ({
        bytes, label, category, loomStatus: category === 'valid-empty' ? 0 : 1, emittedRows: 0,
      }))
      assert(truncations.length >= 3)
      const frozen = {
        format: 'loom-kaitai-real-expected/1', case: entry.id,
        consumedBytes: input.length, columns: actual.columns, rows: actual.rows, truncations,
      }
      if (flags.has('--update-expected')) {
        fs.mkdirSync(path.dirname(expectedPath), { recursive: true })
        fs.writeFileSync(expectedPath, JSON.stringify(frozen, null, 2) + '\n')
      }
      const expected = JSON.parse(fs.readFileSync(expectedPath, 'utf8'))
      assert.deepEqual(expected, frozen, 'review and explicitly update the frozen real-sample oracle')

      const plan = path.join(work, entry.id.replaceAll('/', '-') + '.substrait')
      const planHash = compilePlan(raw, plan)
      const sampleSource = entry.tags.includes('real-world') ? 'real-world' : 'tool-generated'
      const base = {
        ...shared.baseRow({ id: entry.id, layout: 'original', sampleSource }),
        suite: 'real',
        compile: 'succeeded',
        plan_hash: planHash,
      }
      const attempts = shared.completeAttempts(base, plan, inputPath, actual)
      rows.push(attempts.buffered, attempts.stream)
      const aggregatePlan = flags.has('--jit') ? aggregate(work, entry, raw, inputPath, actual) : null
      let rejected = 0
      let truncationNotRun = 0
      let validEmpty = false
      let validEmptyNotRun = false
      for (const truncation of expected.truncations) {
        const short = input.subarray(0, truncation.bytes)
        const shortPath = path.join(work, entry.id.replaceAll('/', '-') + '-' + truncation.bytes + '.short')
        fs.writeFileSync(shortPath, short)
        const inputKind = truncation.category.startsWith('valid-empty') ? 'valid-empty' : 'truncated'
        if (inputKind === 'valid-empty') assert.equal(parse(short).records.length, 0)
        else assert.throws(() => parse(short), KaitaiStream.EOFError, truncation.label)
        const truncationBase = {
          ...shared.baseRow({ id: entry.id, layout: 'original', sampleSource, inputKind, mode: 'buffered' }),
          suite: 'real',
          compile: 'succeeded',
          plan_hash: planHash,
          input_bytes: truncation.bytes,
          truncation_label: truncation.label,
        }
        truncationBase.key += '@' + truncation.bytes
        const row = truncationRow(truncationBase, attempts.buffered, plan, shortPath, truncation)
        if (aggregatePlan && inputKind === 'truncated') {
          const streamed = shared.invoke(['run', aggregatePlan, '--input', shortPath,
            '--stream', '--chunk-bytes', '1'])
          assert.equal(streamed.status, 1, truncation.label)
          assert.equal(streamed.stdout, '', 'truncated aggregate published output')
          assert.match(streamed.stderr, /truncated|incomplete|validation/i)
        }
        rows.push(row)
        if (inputKind === 'valid-empty') {
          validEmpty = true
          validEmptyNotRun = row.classification === 'not_run'
        } else if (row.classification === 'invalid_input') rejected++
        else if (row.classification === 'not_run') truncationNotRun++
      }
      const evidence = sampleSource === 'real-world' ? 'real-world' : 'tool-generated producer'
      const shape = actual.rows.length + ' × ' + actual.columns.length
      const structural = rejected + ' rejected' +
        (truncationNotRun ? '; ' + truncationNotRun + ' not_run' : '') +
        (validEmpty ? '; empty official-valid/Loom ' + (validEmptyNotRun ? 'not_run' : 'rejected') : '')
      legacy.push('| [' + entry.id + '](real/manifest.json) | ' + evidence + ' | ' + input.length +
        ' | ' + shared.legacyOutcome(attempts.buffered, shape) + ' | Matched | ' + structural +
        ' | ' + shared.legacyStream(attempts.stream) + ' |')
    } catch (error) {
      throw new Error(entry.id, { cause: error })
    }
  }
  const report = shared.createReport('real', rows)
  report.required_jit_matches = requiredJitMatches
  shared.assertClean(report)
  if (flags.has('--jit') && !flags.has('--update')) shared.enforceRequired(report, requiredJitMatches)
  const markdown = [
    '# Real-producer Kaitai results', '',
    'Generated by [real-check.cjs](real-check.cjs) from [real/manifest.json](real/manifest.json).',
    'All ten cases use unmodified original KSY files and whole inputs, with no projections.',
    'Frozen expected JSON, an independent native byte reader, the official Kaitai 0.11.0 parser and Loom must all agree.',
    'Only actual JIT execution with an ordered output match counts as a match; truncations on an unrun complete sample are `not_run`.',
    'The upstream SHX schema declares bounding-box doubles big-endian; native validation also checks the actual little-endian geographic bounds.',
    'An empty utmp is a valid zero-record input to the official parser; Loom rejects it as incomplete, recorded separately below.', '',
    'Original independent-sample buffered coverage: **' + report.summary.legacy.real_original_matches +
      '/' + manifest.cases.length + ' JIT execution+match**.', '',
    ...(flags.has('--jit') ? [
      'Separate global aggregate plans matched for **' + manifest.cases.length +
      ' files** in buffered mode and with 1, 3, 65,533 and 1,048,576 byte chunks.',
      'Every structural truncation failed with empty stdout. The stream column below tests full rows, which require buffering.', '',
    ] : []),
    '| Case | Evidence | Bytes | Original KSY | Independent native reader | Structural truncations | 1-byte stream |',
    '| --- | --- | ---: | --- | --- | ---: | --- |',
    ...legacy, '',
    '## Execution evidence', '',
    ...shared.evidenceTable(rows),
  ]
  const paths = shared.writeReports({
    report,
    markdown,
    markdownName: 'real-results.md',
    jsonName: 'real-results.json',
    update: flags.has('--update'),
    outputDir: parsed.reportDir,
  })
  console.log('%d original real-producer JIT matches; %d structural truncations rejected; %d truncations not run',
    report.summary.legacy.real_original_matches,
    rows.filter(row => row.input === 'truncated' && row.classification === 'invalid_input').length,
    rows.filter(row => row.input === 'truncated' && row.classification === 'not_run').length)
  if (flags.has('--jit')) console.log('%d streaming aggregates matched in four chunk sizes', manifest.cases.length)
  console.log('coverage JSON: ' + paths.jsonPath)
}

const cache = path.resolve(__dirname, '../../target/program-demo/ilf-compat')
fs.mkdirSync(cache, { recursive: true })
const work = fs.mkdtempSync(path.join(cache, 'real-check-'))
check(work).finally(() => fs.rmSync(work, { recursive: true, force: true }))
