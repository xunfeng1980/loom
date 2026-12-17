#![cfg(feature = "frontend")]

use loom_sql::{
    distribution::{kaitai::compile, Program},
    Cell::{self, Bool, Int, Null, Text},
    Limits,
};

fn program(source: &str) -> Program {
    let bytes = compile(source).unwrap_or_else(|e| panic!("{e:#}\n{source}"));
    Program::load(&bytes).unwrap()
}

fn run(p: &Program, data: &[u8]) -> Vec<Vec<Cell>> {
    p.run(Some(data), &Limits::default()).unwrap()
}

fn rejects(p: &Program, data: &[u8]) {
    assert!(
        p.run(Some(data), &Limits::default()).is_err(),
        "accepted {data:?}"
    );
}

#[test]
fn one_record_preserves_signed_unsigned_and_float_widths() {
    let p = program(
        r#"
meta: {id: packet, endian: be}
seq:
  - {id: a, type: s1}
  - {id: b, type: u1}
  - {id: c, type: s2}
  - {id: d, type: u2le}
  - {id: e, type: s4le}
  - {id: f, type: u4}
  - {id: g, type: s8}
  - {id: h, type: u8le}
  - {id: i, type: f4}
  - {id: j, type: f8le}
"#,
    );
    let mut data = vec![0xff, 0xff, 0x80, 0, 1, 0xff];
    data.extend(i32::MIN.to_le_bytes());
    data.extend(u32::MAX.to_be_bytes());
    data.extend((-1234567890123i64).to_be_bytes());
    data.extend((1_u64 << 60).to_le_bytes());
    data.extend(2.5_f32.to_be_bytes());
    data.extend((-3.75_f64).to_le_bytes());
    let rows = run(&p, &data);
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0][..8],
        [
            Int(-1),
            Int(255),
            Int(-32768),
            Int(65281),
            Int(i32::MIN.into()),
            Int(u32::MAX.into()),
            Int(-1234567890123),
            Int(1 << 60)
        ]
    );
    assert!(matches!(rows[0][8], Cell::Double(f) if f.get() == 2.5));
    assert!(matches!(rows[0][9], Cell::Double(f) if f.get() == -3.75));
    rejects(&p, &data[..data.len() - 1]);
    data.push(0);
    rejects(&p, &data);
    data.pop();
    data[30..34].copy_from_slice(&f32::NAN.to_be_bytes());
    rejects(&p, &data);
}

#[test]
fn prefix_count_nested_types_and_instances_use_their_own_scopes() {
    let p = program(
        r#"
meta: {id: sensor, endian: be, encoding: UTF-8}
seq:
  - contents: [S, 0x01]
  - {id: header, type: header}
  - {id: samples, type: sample, repeat: expr, repeat-expr: header.n}
types:
  header:
    seq:
      - {id: n, type: u1, valid: {max: 3}}
      - {id: offset, type: s2}
  sample:
    meta: {endian: le}
    seq:
      - {id: temperature, type: s2, valid: {min: -50, max: 100}}
      - {id: len, type: u1}
      - {id: label, type: str, size: len, if: len > 0}
    instances:
      adjusted: {value: temperature + _parent.header.offset}
      positive: {value: temperature > 0}
"#,
    );
    let data = b"S\x01\x02\0\x05\x18\0\x02hi\xfb\xff\0";
    assert_eq!(
        p.columns().unwrap(),
        [
            "header_n",
            "header_offset",
            "temperature",
            "len",
            "label",
            "adjusted",
            "positive"
        ]
    );
    assert_eq!(
        run(&p, data),
        [
            [
                Int(2),
                Int(5),
                Int(24),
                Int(2),
                Text("hi".into()),
                Int(29),
                Bool(true)
            ],
            [Int(2), Int(5), Int(-5), Int(0), Null, Int(0), Bool(false)],
        ]
    );
    for length in 0..data.len() {
        rejects(&p, &data[..length]);
    }
    for pos in [0, 2, 6, 9] {
        let mut bad = *data;
        bad[pos] = 0x80;
        rejects(&p, &bad);
    }
    assert!(run(&p, b"S\x01\0\0\0").is_empty());
}

#[test]
fn until_is_inclusive_and_switch_only_consumes_the_selected_branch() {
    let p = program(
        r#"
meta: {id: stream, endian: le}
seq:
  - id: rows
    type: entry
    repeat: until
    repeat-until: _.kind == tag::end
enums:
  tag:
    1: small
    2: {id: wide, doc: A pair of bytes}
    0: end
types:
  entry:
    seq:
      - {id: kind, type: u1, enum: tag, valid: {in-enum: true}}
      - id: payload
        type:
          switch-on: kind
          cases:
            'tag::small': s1
            'tag::wide': u2
            _: u1
"#,
    );
    assert_eq!(
        p.columns().unwrap(),
        ["kind", "payload_small", "payload_wide", "payload_default"]
    );
    let data = [1, 255, 2, 1, 2, 0, 42];
    assert_eq!(
        run(&p, &data),
        [
            [Int(1), Int(-1), Null, Null],
            [Int(2), Null, Int(513), Null],
            [Int(0), Null, Null, Int(42)],
        ]
    );
    rejects(&p, &data[..5]);
    rejects(&p, &[3, 0, 0, 42]);
    rejects(&p, &[0, 42, 0, 42]);

    let scalar =
        program("meta: {id: data}\nseq: [{id: n, type: u1, repeat: until, repeat-until: _ == 0}]");
    assert_eq!(run(&scalar, &[2, 1, 0]), [[Int(2)], [Int(1)], [Int(0)]]);
    rejects(&scalar, &[2, 1]);
}

#[test]
fn packed_bits_byte_alignment_and_constant_inner_repeats() {
    let p = program(
        r#"
meta: {id: flags, bit-endian: le}
seq:
  - {id: rows, type: item, repeat: eos}
types:
  item:
    seq:
      - {id: active, type: b1}
      - {id: code, type: b3}
      - {id: raw, type: u1, if: active, valid: {any-of: [10, 11]}}
      - {id: pair, type: b4be, repeat: expr, repeat-expr: 2}
    instances:
      combined: {value: '(pair[0] << 4) | pair[1]'}
"#,
    );
    assert_eq!(
        p.columns().unwrap(),
        ["active", "code", "raw", "pair_0", "pair_1", "combined"]
    );
    assert_eq!(
        run(&p, &[0xf7, 10, 0x12]),
        [[Bool(true), Int(3), Int(10), Int(1), Int(2), Int(0x12)]]
    );
    rejects(&p, &[0xf7, 12, 0x12]);
    // KSC 0.11 aligns to a byte even when raw is absent.
    assert_eq!(
        run(&p, &[0xf6, 0x12]),
        [[Bool(false), Int(3), Null, Int(1), Int(2), Int(0x12)]]
    );

    let packed =
        program("meta: {id: packed}\nseq: [{id: x, type: b3, repeat: expr, repeat-expr: 4}]");
    assert_eq!(
        run(&packed, &[0b00101011, 0b10010000]),
        [[Int(1)], [Int(2)], [Int(7)], [Int(1)]]
    );
}

#[test]
fn bounded_strings_raw_bytes_and_delimiters() {
    let p = program(
        r#"
meta: {id: packet, encoding: ASCII}
seq:
  - {id: kind, contents: [0xde, 0xad]}
  - {id: name, type: strz, consume: true, include: false, eos-error: true}
  - {id: padded, type: str, size: 4, pad-right: 32}
  - {id: fixed, type: str, size: 4, terminator: 0}
  - {id: opaque, size-eos: true}
"#,
    );
    assert_eq!(
        run(&p, b"\xde\xadx\0xy  ab\0c\0\xff"),
        [[
            Text("dead".into()),
            Text("x".into()),
            Text("xy".into()),
            Text("ab".into()),
            Text("00ff".into())
        ]]
    );
    rejects(&p, b"\xde\xadx");
    rejects(&p, b"\xde\xad\xff\0xy  ab\0c");
}

#[test]
fn validation_is_never_optimized_into_a_legacy_read() {
    let p = program(
        "meta: {id: data}\nseq: [{id: n, type: u1, repeat: eos, valid: {expr: _ % 2 == 0}}]",
    );
    assert_eq!(run(&p, &[2, 4]), [[Int(2)], [Int(4)]]);
    rejects(&p, &[2, 3]);
}

#[test]
fn malformed_and_out_of_profile_layouts_fail_closed() {
    for body in [
        "seq: [{id: x, type: u1, type: s1}]",
        "seq: [{id: x, type: u1}, {id: x, type: s1}]",
        "seq: [{id: x, type: u1, if: n}, {id: n, type: b1}]",
        "seq: [{id: x, size: _}]",
        "seq: [{id: x, size: _index}]",
        "seq: [{id: x, size: true}]",
        "seq: [{id: x, size: 3, size-eos: true}]",
        "seq: [{id: x, type: strz}]",
        "seq: [{id: x, type: strz, encoding: ASCII, consume: false}]",
        "seq: [{id: x, type: item, repeat: eos}]\ntypes: {item: {seq: [{id: a, type: u1, if: _index == 0}]}}",
        "seq: [{id: x, type: u1, process: xor(1)}]",
        "seq: [{id: x, type: u1, repeat-expr: 1}]",
        "seq: [{id: x, type: u1, repeat: eos}, {id: y, type: u1}]",
        "seq: [{id: x, type: u1, repeat: expr, repeat-expr: _index}]",
        "seq: [{id: x, type: u1, valid: {min: 1, expr: true}}]",
        "seq: [{id: x, type: u1, valid: {any-of: []}}]",
        "seq: [{id: x, type: b65}]",
        "seq: [{id: x, type: b0}]",
        "seq: [{id: x, type: u1, enum: bad}]",
        "seq: [{id: x, type: u1}]\ninstances: {y: {pos: 5, type: u1}}",
        "seq: [{id: x, type: tree}]\ntypes: {tree: {seq: [{id: x, type: tree}]}}",
        "seq: [{id: x, type: a}]\ntypes: {a: {seq: [{id: y, type: b}]}, b: {seq: [{id: z, type: a}]}}",
        "seq: [{id: x, type: a}]\ntypes: {a: {seq: [{id: y, type: u1, repeat: expr, repeat-expr: 100000000}]}}",
        "seq: [{id: x, type: a}, {id: x_y, type: u1}]\ntypes: {a: {seq: [{id: y, type: u1}]}}",
        "seq: [&x {id: x, type: u1}, *x]",
    ] {
        assert!(compile(&format!("meta: {{id: data}}\n{body}")).is_err(), "accepted {body}");
    }
}

#[test]
fn sized_switches_limit_children_and_keep_unknown_packets() {
    let p = program(
        r#"
meta: {id: packets, endian: be}
seq:
  - {id: entries, type: entry, repeat: eos}
types:
  entry:
    seq:
      - {id: tag, type: u1}
      - {id: len, type: u1}
      - id: data
        size: len
        type:
          switch-on: tag
          cases:
            1: number
            2: message
      - {id: check, type: u1, valid: 170}
  number:
    seq:
      - {id: n, type: u2}
  message:
    seq:
      - {id: marker, type: u1, valid: 0}
      - {id: body, type: str, encoding: ASCII, size: _io.size - _io.pos}
"#,
    );
    assert_eq!(
        p.columns().unwrap(),
        [
            "tag",
            "len",
            "data_1_n",
            "data_2_marker",
            "data_2_body",
            "data_default",
            "check"
        ]
    );
    let data = b"\x01\x03\x12\x34\xff\xaa\x02\x03\0hi\xaa\x07\x02\x00\xff\xaa";
    assert_eq!(
        run(&p, data),
        [
            [Int(1), Int(3), Int(0x1234), Null, Null, Null, Int(170)],
            [
                Int(2),
                Int(3),
                Null,
                Int(0),
                Text("hi".into()),
                Null,
                Int(170)
            ],
            [
                Int(7),
                Int(2),
                Null,
                Null,
                Null,
                Text("00ff".into()),
                Int(170)
            ],
        ]
    );
    rejects(&p, &[1, 1, 0x12, 0x34, 170]); // cannot borrow a byte from the parent
    rejects(&p, &[2, 7, 0, 0, 170]);
}

#[test]
fn guard_is_evaluated_once_before_a_nested_object_or_fixed_array() {
    let p = program(
        r#"
meta: {id: data}
seq:
  - {id: n, type: u1}
  - {id: optional, type: inner, if: n == 1 and _io.pos == 1}
  - {id: pair, type: u1, repeat: expr, repeat-expr: 2, if: _io.pos == 3}
  - {id: tail, type: u1}
types:
  inner:
    seq:
      - {id: a, type: u1}
      - {id: b, type: u1, valid: {expr: _ > a}}
    instances:
      total: {value: a + b + _root.n}
"#,
    );
    assert_eq!(
        run(&p, &[1, 1, 2, 3, 4, 5]),
        [[Int(1), Int(1), Int(2), Int(4), Int(3), Int(4), Int(5)]]
    );
    assert_eq!(
        run(&p, &[0, 5]),
        [[Int(0), Null, Null, Null, Null, Null, Int(5)]]
    );
    rejects(&p, &[1, 2, 1, 3, 4, 5]);
}

#[test]
fn validation_and_until_see_the_counter_before_and_after_increment() {
    let source = r#"
meta: {id: values, ks-version: 0.11}
seq:
  - id: items
    type: u1
    valid: {expr: _ == _index}
    repeat: until
    repeat-until: _index == 2
"#;
    let p = program(source);
    assert_eq!(run(&p, &[0, 1]), [[Int(0)], [Int(1)]]);
    rejects(&p, &[1, 2]);
    rejects(&p, &[0, 1, 2]);
    assert!(compile(&source.replace("0.11", "'0.10'")).is_ok());
    assert!(compile(&source.replace("0.11", "0.12")).is_err());
    assert!(compile(&source.replace("0.11", "'0.100'")).is_err());
}

#[test]
fn switch_can_use_boolean_cases() {
    let p = program(
        r#"
meta: {id: data}
seq:
  - {id: kind, type: u1}
  - id: item
    type:
      switch-on: kind > 0
      cases:
        true: u1
        false: s2be
"#,
    );
    assert_eq!(run(&p, &[1, 9]), [[Int(1), Int(9), Null]]);
    assert_eq!(run(&p, &[0, 255, 255]), [[Int(0), Null, Int(-1)]]);
}
