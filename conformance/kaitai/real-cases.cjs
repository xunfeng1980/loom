const assert = require('node:assert/strict')
const original = require('./cases.cjs')

function exact(input, length) {
  assert.equal(input.length, length, 'native reader consumed length mismatch')
  return input
}

function udp(input) {
  assert(input.length >= 8)
  const length = input.readUInt16BE(4)
  exact(input, length)
  return {
    srcPort: input.readUInt16BE(0), dstPort: input.readUInt16BE(2), length,
    checksum: input.readUInt16BE(6), body: Uint8Array.from(input.subarray(8)),
  }
}

function stl(input) {
  assert(input.length >= 84)
  const numTriangles = input.readUInt32LE(80)
  exact(input, 84 + numTriangles * 50)
  const triangles = []
  for (let i = 0; i < numTriangles; i++) {
    const at = 84 + i * 50
    const vector = offset => ({
      x: input.readFloatLE(at + offset), y: input.readFloatLE(at + offset + 4),
      z: input.readFloatLE(at + offset + 8),
    })
    triangles.push({
      normal: vector(0), vertices: [vector(12), vector(24), vector(36)],
      abr: input.readUInt16LE(at + 48),
    })
  }
  assert(input.subarray(0, 80).toString('ascii').includes('numpy-stl'))
  assert(triangles.some(triangle => Object.values(triangle.normal).some(value => value !== 0)))
  return { header: Uint8Array.from(input.subarray(0, 80)), numTriangles, triangles }
}

function shapefileIndex(input) {
  assert(input.length >= 100)
  assert.equal(input.subarray(0, 4).toString('hex'), '0000270a')
  assert.equal(input.subarray(4, 24).toString('hex'), '0000000000000000000000000000000000000000')
  assert.equal(input.readInt32BE(24) * 2, input.length)
  assert.equal(input.subarray(28, 32).toString('hex'), 'e8030000')
  assert.equal((input.length - 100) % 8, 0)
  const bounds = offset => ({ min: input.readDoubleBE(offset), max: input.readDoubleBE(offset + 8) })
  const actualBounds = offset => ({ min: input.readDoubleLE(offset), max: input.readDoubleLE(offset + 8) })
  const shapeType = input.readInt32LE(32)
  assert.equal(shapeType, 5, 'Natural Earth variant must contain polygons')
  const header = {
    fileCode: Uint8Array.from(input.subarray(0, 4)),
    unusedField1: Uint8Array.from(input.subarray(4, 8)),
    unusedField2: Uint8Array.from(input.subarray(8, 12)),
    unusedField3: Uint8Array.from(input.subarray(12, 16)),
    unusedField4: Uint8Array.from(input.subarray(16, 20)),
    unusedField5: Uint8Array.from(input.subarray(20, 24)),
    fileLength: input.readInt32BE(24), version: Uint8Array.from(input.subarray(28, 32)),
    shapeType,
    boundingBox: { x: bounds(36), y: bounds(52), z: bounds(68), m: bounds(84) },
  }
  const geographic = {
    x: { min: input.readDoubleLE(36), max: input.readDoubleLE(52) },
    y: { min: input.readDoubleLE(44), max: input.readDoubleLE(60) },
    z: actualBounds(68), m: actualBounds(84),
  }
  assert(Object.values(geographic).every(axis => Number.isFinite(axis.min) && Number.isFinite(axis.max)))
  if (input.length === 1516) {
    assert.equal(geographic.x.min, -180)
    assert(geographic.x.max > 180 && geographic.y.min === -90 && geographic.y.max > 80)
  } else {
    const xy = [geographic.x.min, geographic.y.min, geographic.x.max, geographic.y.max]
    assert.deepEqual(xy, input.length === 108 ? [-2, -2, -1, -1] : [-4, -8, 2, 3])
  }
  const records = []
  for (let at = 100; at < input.length; at += 8) {
    const offset = input.readInt32BE(at)
    const contentLength = input.readInt32BE(at + 4)
    assert(offset >= 50 && contentLength > 0)
    records.push({ offset, contentLength })
  }
  return { header, records }
}

const entryTypes = ['empty', 'run_lvl', 'boot_time', 'new_time', 'old_time',
  'init_process', 'login_process', 'user_process', 'dead_process', 'accounting']

function glibcUtmp(input) {
  assert.equal(input.length % 384, 0)
  const records = []
  for (let at = 0; at < input.length; at += 384) {
    const type = input.readInt32LE(at)
    assert(type >= 0 && type < entryTypes.length)
    const string = (offset, length) => input.subarray(at + offset, at + offset + length).toString('utf8')
    records.push({
      utType: type, pid: input.readInt32LE(at + 4),
      line: string(8, 32), id: string(40, 4), user: string(44, 32), host: string(76, 256),
      exit: input.readUInt32LE(at + 332), session: input.readInt32LE(at + 336),
      tv: { sec: input.readUInt32LE(at + 340), usec: input.readInt32LE(at + 344) },
      addrV6: Uint8Array.from(input.subarray(at + 348, at + 364)),
      reserved: Uint8Array.from(input.subarray(at + 364, at + 384)),
    })
  }
  assert(records.some(record => record.utType === 7))
  assert(records.some(record => record.utType === 8))
  return { records }
}

module.exports = {
  'udp/isolated-test-net': {
    layout: 'network/udp_datagram', adapt: original['network/udp_datagram'].full, native: udp,
    truncations: [[0, 'empty'], [1, 'source-port-minus-1'], [7, 'fixed-header-minus-1'],
      [19, 'payload'], [34, 'payload-minus-1']],
  },
  'stl/numpy-stl-tetrahedron': {
    layout: 'media/stl', adapt: original['media/stl'].full, native: stl,
    truncations: [[0, 'empty'], [79, 'header-minus-1'], [83, 'triangle-count-minus-1'],
      [133, 'first-triangle-minus-1'], [283, 'last-triangle-minus-1']],
  },
  'shapefile_index/natural-earth-110m-countries': {
    layout: 'geospatial/shapefile_index', adapt: original['geospatial/shapefile_index'].full,
    native: shapefileIndex,
    truncations: [[0, 'empty'], [27, 'file-length-minus-1'], [99, 'header-minus-1'],
      [103, 'first-record-minus-1'], [1515, 'last-record-minus-1']],
  },
  'glibc_utmp/fictional-multi': {
    layout: 'log/glibc_utmp', adapt: original['log/glibc_utmp'].full, native: glibcUtmp,
    truncations: [[0, 'empty', 'valid-empty-loom-rejects'], [3, 'record-type-minus-1'],
      [383, 'first-record-minus-1'], [767, 'second-record-minus-1'], [1151, 'last-record-minus-1']],
  },
}

// Additional independently exported inputs. The last byte of a complete
// packet or row is deliberately missing in each final truncation.
for (const [id, parent, size] of [
  ['udp/dpkt-single-byte', 'udp/isolated-test-net', 9],
  ['udp/dpkt-all-octets', 'udp/isolated-test-net', 264],
  ['stl/fractional', 'stl/numpy-stl-tetrahedron', 134],
  ['stl/flat-pair', 'stl/numpy-stl-tetrahedron', 184],
  ['shapefile_index/single-square', 'shapefile_index/natural-earth-110m-countries', 108],
  ['shapefile_index/three-squares', 'shapefile_index/natural-earth-110m-countries', 124],
]) {
  const sample = module.exports[parent]
  module.exports[id] = {
    ...sample,
    truncations: [[0, 'empty'], [1, 'partial-header'], [size - 1, 'last-byte-missing']],
  }
}
