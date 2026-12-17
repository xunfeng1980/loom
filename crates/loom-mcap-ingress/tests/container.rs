use loom_mcap_ingress::{Chunk, Container, CrcKind, Error, LimitKind, Limits, Section, MAGIC};

fn record(opcode: u8, body: &[u8]) -> Vec<u8> {
    let mut bytes = vec![opcode];
    bytes.extend_from_slice(&(body.len() as u64).to_le_bytes());
    bytes.extend_from_slice(body);
    bytes
}

fn text(value: &[u8]) -> Vec<u8> {
    let mut bytes = (value.len() as u32).to_le_bytes().to_vec();
    bytes.extend_from_slice(value);
    bytes
}

fn header() -> Vec<u8> {
    let mut body = text(b"");
    body.extend(text(b"synthetic unit test"));
    record(0x01, &body)
}

fn message() -> Vec<u8> {
    record(0x05, &[0; 22])
}

fn schema(id: u16) -> Vec<u8> {
    let mut body = id.to_le_bytes().to_vec();
    body.extend(text(b"test_msgs/msg/Empty"));
    body.extend(text(b"ros2msg"));
    body.extend(0u32.to_le_bytes());
    record(0x03, &body)
}

fn channel(id: u16) -> Vec<u8> {
    let mut body = id.to_le_bytes().to_vec();
    body.extend(id.to_le_bytes());
    body.extend(text(b"/test"));
    body.extend(text(b"cdr"));
    body.extend(0u32.to_le_bytes());
    record(0x04, &body)
}

fn chunk(inner: &[u8], compression: &str, crc: u32) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend(1u64.to_le_bytes());
    body.extend(2u64.to_le_bytes());
    body.extend(inner.len().to_le_bytes());
    body.extend(crc.to_le_bytes());
    body.extend(text(compression.as_bytes()));
    body.extend(inner.len().to_le_bytes());
    body.extend(inner);
    record(0x06, &body)
}

fn attachment(data: &[u8], crc: u32) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend(1u64.to_le_bytes());
    body.extend(2u64.to_le_bytes());
    body.extend(text(b"test.txt"));
    body.extend(text(b"text/plain"));
    body.extend(data.len().to_le_bytes());
    body.extend(data);
    body.extend(crc.to_le_bytes());
    record(0x09, &body)
}

fn assemble(data: &[Vec<u8>], summary: &[Vec<u8>], with_offsets: bool) -> Vec<u8> {
    let mut bytes = MAGIC.to_vec();
    bytes.extend(header());
    for record in data {
        bytes.extend(record);
    }
    let data_end_offset = bytes.len();
    let data_crc = crc32fast::hash(&bytes);
    bytes.extend(record(0x0f, &data_crc.to_le_bytes()));
    assert_ne!(data_end_offset, 0);

    let summary_start = if summary.is_empty() { 0 } else { bytes.len() };
    let mut groups = Vec::new();
    for summary_record in summary {
        let offset = bytes.len();
        let opcode = summary_record[0];
        if groups.last().map(|group: &(u8, usize, usize)| group.0) != Some(opcode) {
            groups.push((opcode, offset, offset));
        }
        bytes.extend(summary_record);
        groups.last_mut().unwrap().2 = bytes.len();
    }
    let summary_offset_start = if with_offsets { bytes.len() } else { 0 };
    if with_offsets {
        for (opcode, start, end) in groups {
            let mut body = vec![opcode];
            body.extend(start.to_le_bytes());
            body.extend((end - start).to_le_bytes());
            bytes.extend(record(0x0e, &body));
        }
    }

    bytes.push(0x02);
    bytes.extend(20u64.to_le_bytes());
    bytes.extend(summary_start.to_le_bytes());
    bytes.extend(summary_offset_start.to_le_bytes());
    let summary_crc = if summary_start == 0 {
        0
    } else {
        crc32fast::hash(&bytes[summary_start..])
    };
    bytes.extend(summary_crc.to_le_bytes());
    bytes.extend(MAGIC);
    bytes
}

fn minimal_container_with_short_header() -> Vec<u8> {
    let mut bytes = MAGIC.to_vec();
    bytes.extend(record(0x01, &[0; 8]));
    let data_crc = crc32fast::hash(&bytes);
    bytes.extend(record(0x0f, &data_crc.to_le_bytes()));
    bytes.extend(record(0x02, &[0; 20]));
    bytes.extend(MAGIC);
    bytes
}

fn parse_error(bytes: &[u8]) -> Error {
    Container::parse(bytes, Limits::default()).unwrap_err()
}

fn footer_mut(bytes: &mut [u8]) -> &mut [u8] {
    let start = bytes.len() - MAGIC.len() - 29;
    &mut bytes[start..]
}

#[test]
fn accepts_empty_summary_and_checks_data_crc() {
    let bytes = assemble(&[], &[], false);
    let container = Container::parse(&bytes, Limits::default()).unwrap();
    assert_eq!(container.records().len(), 3);
    assert_eq!(container.summary_range(), None);
    assert_eq!(container.summary_offset_range(), None);
}

#[test]
fn reads_uncompressed_chunk_records_without_copies() {
    let inner = [record(0x80, b"private"), message()].concat();
    let bytes = assemble(&[chunk(&inner, "", crc32fast::hash(&inner))], &[], false);
    let container = Container::parse(&bytes, Limits::default()).unwrap();
    let chunk = container.chunk(&container.records()[1]).unwrap();
    let records = chunk.records(Limits::default()).unwrap();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].body, b"private");
    assert_eq!(records[0].section, Section::Chunk);
    assert_eq!(records[0].offset, chunk.records_offset);
}

#[test]
fn compressed_chunks_require_host_decompression() {
    let bytes = assemble(&[chunk(b"not-zstd", "zstd", 0)], &[], false);
    let container = Container::parse(&bytes, Limits::default()).unwrap();
    let chunk = container.chunk(&container.records()[1]).unwrap();
    assert!(matches!(
        chunk.records(Limits::default()),
        Err(Error::UnsupportedCompression { .. })
    ));
}

#[test]
fn rejects_bad_magic_and_every_truncation() {
    let bytes = assemble(&[message()], &[schema(1)], true);
    for end in 0..bytes.len() {
        assert!(
            Container::parse(&bytes[..end], Limits::default()).is_err(),
            "prefix {end}"
        );
    }
    let mut bad_start = bytes.clone();
    bad_start[0] = 0;
    assert!(matches!(
        parse_error(&bad_start),
        Error::BadMagic { offset: 0 }
    ));
    let mut bad_end = bytes;
    let last = bad_end.len() - 1;
    bad_end[last] = 0;
    assert!(matches!(parse_error(&bad_end), Error::BadMagic { .. }));
}

#[test]
fn rejects_declared_length_overflow_and_truncation() {
    let bytes = assemble(&[], &[], false);
    let mut overflow = bytes.clone();
    overflow[9..17].copy_from_slice(&u64::MAX.to_le_bytes());
    let limits = Limits {
        max_record_body_bytes: u64::MAX,
        ..Limits::default()
    };
    assert!(matches!(
        Container::parse(&overflow, limits),
        Err(Error::OffsetOverflow { .. })
    ));

    let mut truncated = bytes;
    truncated[9..17].copy_from_slice(&1000u64.to_le_bytes());
    assert!(matches!(parse_error(&truncated), Error::Truncated { .. }));
}

#[test]
fn enforces_input_record_and_cumulative_count_limits() {
    let inner = [message(), message()].concat();
    let bytes = assemble(&[chunk(&inner, "", 0)], &[], false);

    let limits = Limits {
        max_input_bytes: bytes.len() - 1,
        ..Limits::default()
    };
    assert!(matches!(
        Container::parse(&bytes, limits),
        Err(Error::LimitExceeded {
            kind: LimitKind::InputBytes,
            ..
        })
    ));

    let limits = Limits {
        max_record_body_bytes: 0,
        ..Limits::default()
    };
    assert!(matches!(
        Container::parse(&bytes, limits),
        Err(Error::LimitExceeded {
            kind: LimitKind::RecordBodyBytes,
            ..
        })
    ));

    let limits = Limits {
        max_records: 4,
        ..Limits::default()
    };
    assert!(matches!(
        Container::parse(&bytes, limits),
        Err(Error::LimitExceeded {
            kind: LimitKind::RecordCount,
            actual: 5,
            ..
        })
    ));
}

#[test]
fn rejects_data_section_and_summary_crc_corruption() {
    let mut data = assemble(&[message()], &[], false);
    data[35] ^= 1;
    assert!(matches!(
        parse_error(&data),
        Error::CrcMismatch {
            kind: CrcKind::DataSection,
            ..
        }
    ));

    let mut summary = assemble(&[], &[schema(1)], false);
    let summary_start = Container::parse(&summary, Limits::default())
        .unwrap()
        .footer()
        .summary_start as usize;
    summary[summary_start + 9] ^= 1;
    assert!(matches!(
        parse_error(&summary),
        Error::CrcMismatch {
            kind: CrcKind::Summary,
            ..
        }
    ));
}

#[test]
fn rejects_uncompressed_chunk_crc_and_size_mismatches() {
    let inner = message();
    let mut crc = assemble(&[chunk(&inner, "", crc32fast::hash(&inner))], &[], false);
    let container = Container::parse(&crc, Limits::default()).unwrap();
    let records_offset = container
        .chunk(&container.records()[1])
        .unwrap()
        .records_offset as usize;
    crc[records_offset + 9] ^= 1;
    assert!(matches!(
        parse_error(&crc),
        Error::CrcMismatch {
            kind: CrcKind::UncompressedChunk,
            ..
        }
    ));

    let mut bad_size = chunk(&inner, "", 0);
    bad_size[9 + 16..9 + 24].copy_from_slice(&999u64.to_le_bytes());
    let bytes = assemble(&[bad_size], &[], false);
    assert!(matches!(parse_error(&bytes), Error::Malformed { .. }));
}

#[test]
fn rejects_attachment_crc_mismatch() {
    let valid_attachment = attachment(b"abc", 0);
    let body = &valid_attachment[9..];
    let crc = crc32fast::hash(&body[..body.len() - 4]);
    let mut bytes = assemble(&[attachment(b"abc", crc)], &[], false);
    let data_offset = 8 + header().len() + 9 + 16 + 4 + 8 + 4 + 10 + 8;
    bytes[data_offset] ^= 1;
    assert!(matches!(
        parse_error(&bytes),
        Error::CrcMismatch {
            kind: CrcKind::Attachment,
            ..
        }
    ));
}

#[test]
fn rejects_missing_or_mis_sized_data_end() {
    let valid = assemble(&[], &[], false);
    let data_end = Container::parse(&valid, Limits::default())
        .unwrap()
        .data_end_offset() as usize;

    let mut wrong_len = valid.clone();
    wrong_len[data_end + 1..data_end + 9].copy_from_slice(&3u64.to_le_bytes());
    assert!(matches!(parse_error(&wrong_len), Error::Malformed { .. }));

    let mut missing = valid[..data_end].to_vec();
    missing.extend(valid[data_end + 13..].to_vec());
    assert!(matches!(parse_error(&missing), Error::Malformed { .. }));
}

#[test]
fn rejects_invalid_summary_bounds_and_ungrouped_records() {
    let bytes = assemble(&[], &[schema(1)], true);
    let mut bad_start = bytes.clone();
    let footer = footer_mut(&mut bad_start);
    let start = u64::from_le_bytes(footer[9..17].try_into().unwrap());
    footer[9..17].copy_from_slice(&(start + 1).to_le_bytes());
    assert!(matches!(parse_error(&bad_start), Error::Malformed { .. }));

    let ungrouped = assemble(&[], &[schema(1), channel(1), schema(1)], false);
    assert!(matches!(parse_error(&ungrouped), Error::Malformed { .. }));

    let mut bad_group = bytes;
    let group = Container::parse(&bad_group, Limits::default())
        .unwrap()
        .summary_offset_range()
        .unwrap()
        .start;
    bad_group[group + 9 + 9..group + 9 + 17].copy_from_slice(&u64::MAX.to_le_bytes());
    assert!(matches!(
        parse_error(&bad_group),
        Error::OffsetOverflow { .. }
    ));
}

#[test]
fn rejects_summary_offset_length_and_coverage_mismatch() {
    let bytes = assemble(&[], &[schema(1), channel(1)], true);
    let range = Container::parse(&bytes, Limits::default())
        .unwrap()
        .summary_offset_range()
        .unwrap();
    let mut bad_len = bytes.clone();
    bad_len[range.start + 9 + 9..range.start + 9 + 17].copy_from_slice(&1u64.to_le_bytes());
    assert!(matches!(parse_error(&bad_len), Error::Malformed { .. }));

    let mut missing = assemble(&[], &[schema(1), channel(1)], true);
    let container = Container::parse(&missing, Limits::default()).unwrap();
    let summary_start = container.footer().summary_start as usize;
    let range = container.summary_offset_range().unwrap();
    let second_offset = range.start + 9 + 17;
    let second_len = 9 + 17;
    let footer_start = missing.len() - MAGIC.len() - 29;
    missing.splice(second_offset..second_offset + second_len, []);
    let new_footer_start = footer_start - second_len;
    let summary_crc = crc32fast::hash(&missing[summary_start..new_footer_start + 9 + 16]);
    missing[new_footer_start + 9 + 16..new_footer_start + 9 + 20]
        .copy_from_slice(&summary_crc.to_le_bytes());
    assert!(matches!(parse_error(&missing), Error::Malformed { .. }));
}

#[test]
fn rejects_truncated_records_inside_uncompressed_chunks() {
    let bytes = assemble(&[chunk(b"\x05", "", 0)], &[], false);
    assert!(matches!(parse_error(&bytes), Error::Truncated { .. }));

    let bytes = assemble(&[chunk(&record(0, b""), "", 0)], &[], false);
    assert!(matches!(parse_error(&bytes), Error::Malformed { .. }));
}

#[test]
fn rejects_disallowed_opcodes_inside_uncompressed_chunks() {
    for opcode in [0x01, 0x02, 0x09, 0x0b, 0x0f, 0x10] {
        let inner = record(opcode, b"");
        let bytes = assemble(&[chunk(&inner, "", 0)], &[], false);
        assert!(
            matches!(parse_error(&bytes), Error::Malformed { .. }),
            "Container::parse accepted chunk opcode {opcode:#x}"
        );

        let direct = Chunk {
            record_offset: 0,
            records_offset: 0,
            message_start_time: 0,
            message_end_time: 0,
            uncompressed_size: inner.len() as u64,
            uncompressed_crc: 0,
            compression: "",
            records: &inner,
        };
        assert!(
            matches!(
                direct.records(Limits::default()),
                Err(Error::Malformed { .. })
            ),
            "Chunk::records accepted chunk opcode {opcode:#x}"
        );
    }

    let short_message = record(0x05, &[0; 21]);
    let bytes = assemble(&[chunk(&short_message, "", 0)], &[], false);
    assert!(matches!(parse_error(&bytes), Error::Malformed { .. }));
}

#[test]
fn footer_uses_the_record_body_limit() {
    let bytes = minimal_container_with_short_header();
    let limits = Limits {
        max_record_body_bytes: 19,
        ..Limits::default()
    };
    assert!(matches!(
        Container::parse(&bytes, limits),
        Err(Error::LimitExceeded {
            kind: LimitKind::RecordBodyBytes,
            limit: 19,
            actual: 20,
        })
    ));

    let limits = Limits {
        max_record_body_bytes: 20,
        ..Limits::default()
    };
    assert!(Container::parse(&bytes, limits).is_ok());
}

#[test]
fn rejects_invalid_opcodes_and_accepts_private_data_records() {
    let private = assemble(&[record(0x80, b"ok")], &[], false);
    assert!(Container::parse(&private, Limits::default()).is_ok());

    let reserved = assemble(&[record(0x10, b"unknown")], &[], false);
    assert!(matches!(parse_error(&reserved), Error::Malformed { .. }));

    let zero = assemble(&[record(0, b"")], &[], false);
    assert!(matches!(parse_error(&zero), Error::Malformed { .. }));
}
