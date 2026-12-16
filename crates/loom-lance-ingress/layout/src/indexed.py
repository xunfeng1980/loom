"""Offline Lance SDK bridge. Emit locations only, never decoded column data."""

import hashlib
import json
from pathlib import Path
import struct
import sys

import lance
import lance.file as lf
import pyarrow as pa


def require(condition, message):
    if not condition:
        raise ValueError(message)


def schema_fields(schema):
    result = []
    for f in schema:
        ty, dimension = f.type, 0
        if pa.types.is_fixed_size_list(ty):
            dimension = ty.list_size
            ty = ty.value_type
            require(0 < dimension <= 16384, "unsupported vector dimension")
        kinds = {
            pa.int32(): "I32",
            pa.int64(): "I64",
            pa.float32(): "F32",
            pa.float64(): "F64",
        }
        if not dimension:
            kinds.update({pa.string(): "Utf8", pa.binary(): "Binary"})
        require(ty in kinds, f"unsupported Lance field {f}")
        result.append(
            dict(name=f.name, kind=kinds[ty], dimension=dimension, nullable=f.nullable)
        )
    return result


def integer(data, start, width):
    require(0 <= start <= len(data) - width, "truncated buffer")
    return int.from_bytes(data[start : start + width], "little")


def varint(data, cursor):
    value = 0
    for shift in range(0, 70, 7):
        byte = data[cursor]
        cursor += 1
        value |= (byte & 127) << shift
        if byte < 128:
            return value, cursor
    raise ValueError("invalid protobuf varint")


def fields(data, region, number):
    # Only the length-delimited and varint fields of file2.proto are needed.
    # Keep absolute positions, including inline constant values.
    cursor, end = region
    while cursor < end:
        key, cursor = varint(data, cursor)
        value, cursor = varint(data, cursor)
        if key & 7 == 2:
            value, cursor = (cursor, cursor + value), cursor + value
        else:
            require(key & 7 == 0, "unsupported metadata wire type")
        require(cursor <= end, "bad metadata bounds")
        if key >> 3 == number:
            yield value


def page_info(data, col):
    table = integer(data, len(data) - 32, 8)
    pos, size = struct.unpack_from("<QQ", data, table + 16 * col)
    for page in fields(data, (pos, pos + size), 2):
        rows = next(fields(data, page, 3))
        # Page.encoding -> Encoding.direct -> Direct.encoding -> Any.value
        layout = page
        for tag in (4, 2, 1, 2):
            layout = next(fields(data, layout, tag))
        yield rows, layout


def align(value):
    return (value + 7) & ~7


def fsst_table(data, layout, layout_tag):
    # encodings_v2_0.ArrayEncoding.Fsst or encodings_v2_1.CompressiveEncoding.Fsst.
    if layout_tag == 0:
        fsst = next(fields(data, layout, 8), None)
        tag = 2
    else:
        encoding = next(fields(data, layout, 3 if layout_tag == 1 else 7))
        fsst = next(fields(data, encoding, 6), None)
        tag = 1
    if fsst is None:
        return None
    pos, end = next(fields(data, fsst, tag))
    require(
        end - pos == 2312 and data[pos + 4 : pos + 8] == b"TSSF", "invalid FSST table"
    )
    require(data[pos + 3] in (0, 1), "unsupported FSST header")
    if not data[pos + 3]:  # Writer stored the page uncompressed.
        return None
    count = data[pos]
    sizes = data[pos + 8 + 8 * count : pos + 8 + 9 * count]
    require(all(1 <= n <= 8 for n in sizes), "invalid FSST lengths")
    symbols = [data[pos + 8 + 8 * i : pos + 8 + 8 * i + n] for i, n in enumerate(sizes)]
    return pos, symbols


def decode_codes(data, start, size, symbols):
    # Compare the exact encoded interval with the independent native reader.
    out = bytearray()
    cursor = start
    end = start + size
    while cursor < end:
        code = data[cursor]
        cursor += 1
        if code == 255:
            require(cursor < end, "incomplete FSST escape")
            out.append(data[cursor])
            cursor += 1
        else:
            require(code < len(symbols), "unknown FSST code")
            out.extend(symbols[code])
    return out


def mini(data, buffers, layout, rows, width, dim):
    block = next(fields(data, layout, 1))
    table = fsst_table(data, block, 1) if not width else None
    levels = next(fields(data, block, 2), None) is not None
    num_buffers = next(fields(data, block, 7))
    stride = 4 if next(fields(data, block, 10), 0) else 2
    require(
        num_buffers == 1 or (num_buffers == 2 and dim), "unsupported compressed values"
    )
    require(len(buffers) == 2, "unsupported dictionary or multi-buffer mini-block")
    meta, payload = buffers
    require(meta.size % stride == 0, "invalid block metadata")
    cursor = payload.position
    for i in range(0, meta.size, stride):
        word = integer(data, meta.position + i, stride)
        end = cursor + ((word >> 4) + 1) * 8
        count = (1 << (word & 15)) if word & 15 else rows
        require(
            0 < count <= rows and end <= payload.position + payload.size,
            "bad block length",
        )
        rows -= count
        header = cursor + 2
        def_bytes = integer(data, header, 2) if levels else 0
        header += 2 if levels else 0
        sizes = [integer(data, header + j * stride, stride) for j in range(num_buffers)]
        start = align(header + stride * num_buffers) + align(def_bytes)
        if num_buffers == 2:
            start += align(sizes[0])  # child validity
        require(start + sizes[-1] <= end, "bad block value range")
        if width:
            require(sizes[-1] == width * count, "expected flat numeric or vector bytes")
            for j in range(count):
                yield start + width * j
        else:
            require(sizes[-1] >= (count + 1) * 4, "short binary offsets")
            for j in range(count):
                offset = integer(data, start + j * 4, 4)
                require((count + 1) * 4 <= offset <= sizes[-1], "invalid binary offset")
                stop = integer(data, start + (j + 1) * 4, 4)
                require(offset <= stop <= sizes[-1], "invalid end offset")
                yield (start + offset, stop - offset, table)
        cursor = end
    require(
        rows == 0 and cursor == payload.position + payload.size,
        "incomplete block stream",
    )


def locations(data, meta, col, array, width, dim):
    first = 0
    for page, (rows, layout) in zip(
        meta.columns[col].pages, page_info(data, col), strict=True
    ):
        b = page.buffers
        if (meta.major_version, meta.minor_version) == (0, 3):
            if width:
                if not b and array.slice(first, rows).null_count == rows:
                    yield from [None] * rows
                else:
                    require(
                        b and b[-1].size == width * rows,
                        "expected flat Lance 2.0 values",
                    )
                    for j in range(rows):
                        yield b[-1].position + j * width
            else:
                require(
                    len(b) == 2,
                    "unsupported dictionary or non-flat Lance 2.0 binary page",
                )
                offsets, values = b
                require(offsets.size == rows * 8, "invalid binary lengths")
                table = fsst_table(data, layout, 0)
                offset = 0
                for j in range(rows):
                    stop = integer(data, offsets.position + j * 8, 8)
                    if stop > values.size:
                        stop -= values.size + 1
                    require(offset <= stop <= values.size, "bad binary offset")
                    yield (values.position + offset, stop - offset, table)
                    offset = stop
        elif (mini_layout := next(fields(data, layout, 1), None)) is not None:
            require(mini_layout[0] < mini_layout[1], "empty mini-block layout")
            yield from mini(data, b, layout, rows, width, dim)
        elif (full := next(fields(data, layout, 3), None)) is not None:
            # FullZip stores large embeddings or strings with per-row controls.
            control = next(fields(data, full, 2), 0)
            require(
                control <= 1 and not next(fields(data, full, 1), 0),
                "unsupported repetition levels",
            )
            cursor = b[0].position
            if width:
                stride, rem = divmod(b[0].size, rows)
                require(
                    not rem and stride - width - control in (0, (dim + 7) // 8),
                    "invalid full-zip vector",
                )
                for j in range(rows):
                    yield cursor + stride * (j + 1) - width
            else:
                table = fsst_table(data, full, 3)
                for j in range(rows):
                    cursor += control
                    if array[first + j].is_valid:
                        size = integer(data, cursor, 4)
                        yield (cursor + 4, size, table)
                        cursor += 4 + size
                    else:
                        yield None
                require(cursor == b[0].position + b[0].size, "bad full-zip byte count")
        else:
            constant = next(fields(data, layout, 2))
            inline = next(fields(data, constant, 6), None)
            offset = inline[0] if inline else None
            if offset is None and b:
                offset = b[0].position if width else b[0].position + 20
            for _ in range(rows):
                yield offset
        first += rows
    require(first == len(array), "invalid Lance page counts")


def column(data, meta, i, field, array, visible):
    dim = field["dimension"]
    unit = {"I32": 4, "I64": 8, "F32": 4, "F64": 8}.get(field["kind"], 0)
    width = unit * max(1, dim)
    if width:
        raw = memoryview((array.values if dim else array).buffers()[1]).cast("B")
    spans = []
    live = iter(visible)
    wanted = next(live, None)
    for row, offset in enumerate(locations(data, meta, i, array, width, dim)):
        value = array[row]
        table = None
        if isinstance(offset, tuple):
            offset, encoded_size, table = offset
        if not value.is_valid:
            table = None
            offset, size = None, 0
        else:
            if width:
                require(
                    not dim or value.values.null_count == 0, "null embedding element"
                )
                actual = raw[row * width : (row + 1) * width]
            else:
                actual = value.as_buffer().to_pybytes()
            size = len(actual)
            decoded = (
                decode_codes(data, offset, encoded_size, table[1])
                if table
                else (data[offset : offset + size] if offset is not None else None)
            )
            require(
                decoded == actual,
                f"column {field['name']} row {row} has no matching flat bytes",
            )
        if row != wanted:
            continue
        wanted = next(live, None)
        if table:
            if spans and len(spans[-1]) == 4:
                last = spans[-1]
                spec = last[3]["Fsst"]
                if (
                    spec["table"] == table[0]
                    and last[0] + last[1] == offset
                    and last[1] + encoded_size <= 64 << 20
                ):
                    last[1] += encoded_size
                    last[2] += 1
                    spec["ends"].append(last[1])
                    continue
            spans.append(
                [
                    offset,
                    encoded_size,
                    1,
                    {"Fsst": {"table": table[0], "ends": [encoded_size]}},
                ]
            )
            continue
        if spans and len(spans[-1]) == 3:
            prev, length, count = spans[-1]
            if (
                length == size
                and (None if prev is None else prev + count * size) == offset
            ):
                spans[-1][2] += 1
                continue
        spans.append([offset, size, 1])
    require(wanted is None, "bad fragment row address")
    return spans


def generate(root, requested):
    sources, hashes, groups = [], [], []

    def source(name):
        path = root / name if name else root
        if name:
            require(
                path.resolve().is_relative_to(root) and not path.is_symlink(),
                "external input",
            )
        data = path.read_bytes()
        sources.append(name)
        hashes.append(hashlib.sha256(data).hexdigest())
        return len(sources) - 1, data

    def add(name, visible, expected):
        index, data = source(name)
        path = root / name if name else root
        reader = lf.LanceFileReader(str(path))
        meta = reader.metadata()
        require(
            (meta.major_version, meta.minor_version) in [(0, 3), (2, 1), (2, 2)],
            "unsupported Lance trailer",
        )
        table = reader.read_all().to_table().combine_chunks()
        require(
            len(table) and len(meta.columns) == table.num_columns,
            "unsupported empty or nested file",
        )
        fields = schema_fields(table.schema)
        if visible is None:
            visible = range(len(table))
        else:
            require(fields == expected, "fragment schema does not match snapshot")
        cols = [
            column(data, meta, i, f, table.column(i).chunk(0), visible)
            for i, f in enumerate(fields)
        ]
        groups.append(dict(file=index, rows=len(visible), columns=cols))
        return fields

    version = None
    if root.is_dir():
        ds = lance.dataset(str(root), version=requested)
        version = ds.version
        require(requested is None or version == requested, "wrong Lance snapshot")
        manifests = [
            f"_versions/{version}.manifest",
            f"_versions/{(1 << 64) - 1 - version:020d}.manifest",
        ]
        candidates = [p for p in manifests if (root / p).is_file()]
        require(len(candidates) == 1, "missing or ambiguous Lance manifest")
        source(candidates[0])
        fields = schema_fields(ds.schema)
        for frag in ds.get_fragments():
            files = frag.data_files()
            require(
                len(files) == 1 and files[0].base_id is None,
                "expected one local data file per fragment",
            )
            if frag.deletion_file():
                source(str(frag.deletion_file()))
            # Row addresses reflect the selected manifest, including deletions.
            addresses = frag.to_table(columns=[], with_row_address=True)[
                "_rowaddr"
            ].to_pylist()
            visible = [a & 0xFFFFFFFF for a in addresses]
            require(
                all(a >> 32 == frag.fragment_id for a in addresses)
                and len(visible) == frag.physical_rows - frag.num_deletions,
                "bad visible row count",
            )
            add("data/" + files[0].path, visible, fields)
        require(
            sum(g["rows"] for g in groups) == ds.count_rows(), "snapshot count mismatch"
        )
    else:
        fields = add("", None, None)
    return dict(version=version, sources=sources, groups=groups, fields=fields), hashes


if __name__ == "__main__":
    try:
        print(
            json.dumps(generate(Path(sys.argv[1]).resolve(), int(sys.argv[2]) or None))
        )
    except Exception as exc:
        sys.exit(f"Lance layout: {exc}")
