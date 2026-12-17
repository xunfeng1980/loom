#![forbid(unsafe_code)]

use std::{fmt, ops::Range};

pub const MAGIC: &[u8; 8] = b"\x89MCAP0\r\n";
const RECORD_PREFIX_BYTES: usize = 9;
const FOOTER_BODY_BYTES: usize = 20;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Limits {
    pub max_input_bytes: usize,
    pub max_record_body_bytes: u64,
    pub max_records: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_input_bytes: 64 * 1024 * 1024,
            max_record_body_bytes: 16 * 1024 * 1024,
            max_records: 1_000_000,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Section {
    Data,
    Summary,
    SummaryOffset,
    Footer,
    Chunk,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CrcKind {
    DataSection,
    Summary,
    Attachment,
    UncompressedChunk,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LimitKind {
    InputBytes,
    RecordBodyBytes,
    RecordCount,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Error {
    BadMagic {
        offset: u64,
    },
    Truncated {
        offset: u64,
    },
    OffsetOverflow {
        offset: u64,
    },
    Malformed {
        offset: u64,
        reason: &'static str,
    },
    CrcMismatch {
        kind: CrcKind,
        offset: u64,
        expected: u32,
        actual: u32,
    },
    LimitExceeded {
        kind: LimitKind,
        limit: u64,
        actual: u64,
    },
    UnsupportedCompression {
        offset: u64,
    },
    AllocationFailed,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadMagic { offset } => write!(f, "invalid MCAP magic at byte {offset}"),
            Self::Truncated { offset } => write!(f, "truncated MCAP record at byte {offset}"),
            Self::OffsetOverflow { offset } => {
                write!(f, "MCAP offset overflow at byte {offset}")
            }
            Self::Malformed { offset, reason } => {
                write!(f, "malformed MCAP at byte {offset}: {reason}")
            }
            Self::CrcMismatch {
                kind,
                offset,
                expected,
                actual,
            } => write!(
                f,
                "{kind:?} CRC mismatch at byte {offset}: expected {expected:#010x}, got {actual:#010x}"
            ),
            Self::LimitExceeded {
                kind,
                limit,
                actual,
            } => write!(f, "MCAP {kind:?} limit {limit} exceeded by {actual}"),
            Self::UnsupportedCompression { offset } => write!(
                f,
                "compressed chunk at byte {offset} requires host decompression"
            ),
            Self::AllocationFailed => f.write_str("MCAP record allocation failed"),
        }
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Debug)]
pub struct Record<'a> {
    pub opcode: u8,
    pub offset: u64,
    pub body_offset: u64,
    pub end_offset: u64,
    pub section: Section,
    pub body: &'a [u8],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Footer {
    pub offset: u64,
    pub summary_start: u64,
    pub summary_offset_start: u64,
    pub summary_crc: u32,
}

#[derive(Clone, Debug)]
pub struct Chunk<'a> {
    pub record_offset: u64,
    pub records_offset: u64,
    pub message_start_time: u64,
    pub message_end_time: u64,
    pub uncompressed_size: u64,
    pub uncompressed_crc: u32,
    pub compression: &'a str,
    pub records: &'a [u8],
}

impl<'a> Chunk<'a> {
    pub fn records(&self, limits: Limits) -> Result<Vec<Record<'a>>> {
        if !self.compression.is_empty() {
            return Err(Error::UnsupportedCompression {
                offset: self.record_offset,
            });
        }
        let mut count = 0;
        parse_record_region(
            self.records,
            self.records_offset,
            Section::Chunk,
            limits,
            &mut count,
        )
    }
}

#[derive(Debug)]
pub struct Container<'a> {
    records: Vec<Record<'a>>,
    footer: Footer,
    data_end_offset: u64,
    data_end_crc: u32,
    summary_range: Option<Range<usize>>,
    summary_offset_range: Option<Range<usize>>,
}

impl<'a> Container<'a> {
    pub fn parse(input: &'a [u8], limits: Limits) -> Result<Self> {
        parse(input, limits)
    }

    pub fn records(&self) -> &[Record<'a>] {
        &self.records
    }

    pub fn footer(&self) -> Footer {
        self.footer
    }

    pub fn data_end_offset(&self) -> u64 {
        self.data_end_offset
    }

    pub fn data_end_crc(&self) -> u32 {
        self.data_end_crc
    }

    pub fn summary_range(&self) -> Option<Range<usize>> {
        self.summary_range.clone()
    }

    pub fn summary_offset_range(&self) -> Option<Range<usize>> {
        self.summary_offset_range.clone()
    }

    pub fn chunk(&self, record: &Record<'a>) -> Result<Chunk<'a>> {
        parse_chunk(record)
    }
}

pub fn parse(input: &[u8], limits: Limits) -> Result<Container<'_>> {
    if input.len() > limits.max_input_bytes {
        return Err(Error::LimitExceeded {
            kind: LimitKind::InputBytes,
            limit: limits.max_input_bytes as u64,
            actual: input.len() as u64,
        });
    }
    if input.len() < MAGIC.len() * 2 + RECORD_PREFIX_BYTES + FOOTER_BODY_BYTES {
        return Err(Error::Truncated { offset: 0 });
    }
    if input[..MAGIC.len()] != MAGIC[..] {
        return Err(Error::BadMagic { offset: 0 });
    }
    let trailing_magic_offset = input.len() - MAGIC.len();
    if input[trailing_magic_offset..] != MAGIC[..] {
        return Err(Error::BadMagic {
            offset: trailing_magic_offset as u64,
        });
    }

    let footer_start = trailing_magic_offset
        .checked_sub(RECORD_PREFIX_BYTES + FOOTER_BODY_BYTES)
        .ok_or(Error::Truncated {
            offset: trailing_magic_offset as u64,
        })?;
    if input[footer_start] != 0x02 {
        return Err(malformed(footer_start, "last record is not Footer"));
    }
    let footer_body_len = read_u64(&input[footer_start + 1..footer_start + RECORD_PREFIX_BYTES]);
    validate_record_body_len(footer_body_len, limits)?;
    if footer_body_len != FOOTER_BODY_BYTES as u64 {
        return Err(malformed(footer_start, "Footer body length must be 20"));
    }
    let footer_body = footer_start + RECORD_PREFIX_BYTES;
    let footer = Footer {
        offset: footer_start as u64,
        summary_start: read_u64(&input[footer_body..footer_body + 8]),
        summary_offset_start: read_u64(&input[footer_body + 8..footer_body + 16]),
        summary_crc: read_u32(&input[footer_body + 16..footer_body + 20]),
    };

    let mut records = Vec::new();
    let mut count = 0;
    let mut cursor = MAGIC.len();
    let mut data_end = None;
    let mut summary_groups = [false; 256];
    let mut previous_summary_opcode = None;

    while cursor < footer_start {
        let section = match data_end {
            None => Section::Data,
            Some(_)
                if footer.summary_offset_start != 0
                    && cursor as u64 >= footer.summary_offset_start =>
            {
                Section::SummaryOffset
            }
            Some(_) => Section::Summary,
        };
        let record = read_record(input, cursor, footer_start, 0, section, limits, &mut count)?;
        validate_record_position(&record, records.is_empty(), data_end.is_some())?;

        match section {
            Section::Data => {
                if record.opcode == 0x0f {
                    validate_data_end(&record)?;
                    data_end = Some((record.offset, record.end_offset, read_u32(record.body)));
                } else {
                    validate_data_record(&record)?;
                }
            }
            Section::Summary => {
                if !is_summary_opcode(record.opcode) {
                    return Err(malformed(
                        record.offset,
                        "opcode is not allowed in the summary section",
                    ));
                }
                if previous_summary_opcode != Some(record.opcode) {
                    if summary_groups[record.opcode as usize] {
                        return Err(malformed(
                            record.offset,
                            "summary records are not grouped by opcode",
                        ));
                    }
                    summary_groups[record.opcode as usize] = true;
                    previous_summary_opcode = Some(record.opcode);
                }
                validate_summary_record(&record)?;
            }
            Section::SummaryOffset => validate_summary_offset_record(&record)?,
            Section::Footer | Section::Chunk => unreachable!(),
        }

        if record.opcode == 0x06 {
            let chunk = parse_chunk(&record)?;
            if chunk.compression.is_empty() {
                parse_record_region(
                    chunk.records,
                    chunk.records_offset,
                    Section::Chunk,
                    limits,
                    &mut count,
                )?;
            }
        }
        if record.opcode == 0x09 {
            validate_attachment(&record)?;
        }

        push_record(&mut records, record)?;
        cursor = records.last().expect("just pushed").end_offset as usize;
    }

    if cursor != footer_start {
        return Err(Error::OffsetOverflow {
            offset: cursor as u64,
        });
    }
    let (data_end_offset, data_end_end, data_end_crc) = data_end.ok_or(Error::Malformed {
        offset: footer_start as u64,
        reason: "missing DataEnd",
    })?;

    let summary_range = if footer.summary_start == 0 {
        if footer.summary_offset_start != 0 || footer.summary_crc != 0 {
            return Err(malformed(
                footer_start,
                "empty summary has nonzero summary fields",
            ));
        }
        if data_end_end != footer_start as u64 {
            return Err(malformed(
                data_end_offset,
                "records follow DataEnd without a summary",
            ));
        }
        None
    } else {
        if footer.summary_start != data_end_end || footer.summary_start >= footer_start as u64 {
            return Err(malformed(
                footer_start,
                "summary_start does not follow DataEnd",
            ));
        }
        let summary_end = if footer.summary_offset_start == 0 {
            footer_start as u64
        } else {
            if footer.summary_offset_start <= footer.summary_start
                || footer.summary_offset_start >= footer_start as u64
            {
                return Err(malformed(footer_start, "invalid summary_offset_start"));
            }
            footer.summary_offset_start
        };
        let range = usize_range(footer.summary_start, summary_end, footer_start)?;
        if records
            .iter()
            .find(|record| record.section == Section::Summary)
            .map(|record| record.offset)
            != Some(footer.summary_start)
        {
            return Err(malformed(
                footer_start,
                "summary_start is not a record boundary",
            ));
        }
        if footer.summary_offset_start != 0 {
            let offset_record = records
                .iter()
                .find(|record| record.section == Section::SummaryOffset)
                .ok_or(Error::Malformed {
                    offset: footer_start as u64,
                    reason: "missing SummaryOffset records",
                })?;
            if offset_record.offset != footer.summary_offset_start {
                return Err(malformed(
                    offset_record.offset,
                    "summary_offset_start is not a record boundary",
                ));
            }
        }
        Some(range)
    };

    let summary_offset_range = if footer.summary_offset_start == 0 {
        None
    } else {
        Some(usize_range(
            footer.summary_offset_start,
            footer_start as u64,
            footer_start,
        )?)
    };
    if footer.summary_offset_start != 0 {
        validate_summary_offsets(&records, footer_start)?;
    }

    if data_end_crc != 0 {
        validate_crc(
            CrcKind::DataSection,
            data_end_offset,
            data_end_crc,
            &input[..data_end_offset as usize],
        )?;
    }
    if footer.summary_crc != 0 {
        let summary_start = footer.summary_start as usize;
        let crc_end = footer_body + 16;
        validate_crc(
            CrcKind::Summary,
            footer_start as u64,
            footer.summary_crc,
            &input[summary_start..crc_end],
        )?;
    }

    let footer_record = Record {
        opcode: 0x02,
        offset: footer_start as u64,
        body_offset: footer_body as u64,
        end_offset: trailing_magic_offset as u64,
        section: Section::Footer,
        body: &input[footer_body..footer_body + FOOTER_BODY_BYTES],
    };
    account_record(limits, &mut count, footer_start)?;
    push_record(&mut records, footer_record)?;

    Ok(Container {
        records,
        footer,
        data_end_offset,
        data_end_crc,
        summary_range,
        summary_offset_range,
    })
}

fn read_record<'a>(
    input: &'a [u8],
    cursor: usize,
    end: usize,
    base: u64,
    section: Section,
    limits: Limits,
    count: &mut usize,
) -> Result<Record<'a>> {
    account_record(limits, count, cursor)?;
    let prefix_end = cursor
        .checked_add(RECORD_PREFIX_BYTES)
        .filter(|value| *value <= end)
        .ok_or(Error::Truncated {
            offset: base + cursor as u64,
        })?;
    let opcode = input[cursor];
    if opcode == 0 {
        return Err(malformed(base + cursor as u64, "opcode zero is invalid"));
    }
    let body_len = read_u64(&input[cursor + 1..prefix_end]);
    validate_record_body_len(body_len, limits)?;
    let absolute_offset = base
        .checked_add(cursor as u64)
        .ok_or(Error::OffsetOverflow { offset: base })?;
    let body_offset = absolute_offset
        .checked_add(RECORD_PREFIX_BYTES as u64)
        .ok_or(Error::OffsetOverflow {
            offset: absolute_offset,
        })?;
    let end_offset = body_offset
        .checked_add(body_len)
        .ok_or(Error::OffsetOverflow {
            offset: absolute_offset,
        })?;
    let body_end = prefix_end
        .checked_add(
            usize::try_from(body_len).map_err(|_| Error::OffsetOverflow {
                offset: absolute_offset,
            })?,
        )
        .ok_or(Error::OffsetOverflow {
            offset: absolute_offset,
        })?;
    if body_end > end {
        return Err(Error::Truncated {
            offset: absolute_offset,
        });
    }
    Ok(Record {
        opcode,
        offset: absolute_offset,
        body_offset,
        end_offset,
        section,
        body: &input[prefix_end..body_end],
    })
}

fn parse_record_region<'a>(
    input: &'a [u8],
    base: u64,
    section: Section,
    limits: Limits,
    count: &mut usize,
) -> Result<Vec<Record<'a>>> {
    let mut records = Vec::new();
    let mut cursor = 0;
    while cursor < input.len() {
        let record = read_record(input, cursor, input.len(), base, section, limits, count)?;
        if section == Section::Chunk {
            validate_chunk_record(&record)?;
        }
        cursor = usize::try_from(record.end_offset - base).map_err(|_| Error::OffsetOverflow {
            offset: record.offset,
        })?;
        push_record(&mut records, record)?;
    }
    Ok(records)
}

fn parse_chunk<'a>(record: &Record<'a>) -> Result<Chunk<'a>> {
    if record.opcode != 0x06 {
        return Err(malformed(record.offset, "record is not a Chunk"));
    }
    let mut cursor = Cursor::new(record.body, record.body_offset);
    let message_start_time = cursor.u64()?;
    let message_end_time = cursor.u64()?;
    let uncompressed_size = cursor.u64()?;
    let uncompressed_crc = cursor.u32()?;
    let compression = cursor.string()?;
    let records_len = cursor.u64()?;
    let records_offset = cursor.absolute_position();
    let records = cursor.bytes(records_len)?;
    cursor.finish()?;
    let chunk = Chunk {
        record_offset: record.offset,
        records_offset,
        message_start_time,
        message_end_time,
        uncompressed_size,
        uncompressed_crc,
        compression,
        records,
    };
    if compression.is_empty() {
        if uncompressed_size != records.len() as u64 {
            return Err(malformed(
                record.offset,
                "uncompressed Chunk size does not match records length",
            ));
        }
        if uncompressed_crc != 0 {
            validate_crc(
                CrcKind::UncompressedChunk,
                record.offset,
                uncompressed_crc,
                records,
            )?;
        }
    }
    Ok(chunk)
}

fn validate_record_position(record: &Record<'_>, first: bool, after_data_end: bool) -> Result<()> {
    if first && record.opcode != 0x01 {
        return Err(malformed(record.offset, "first record is not Header"));
    }
    if !first && record.opcode == 0x01 {
        return Err(malformed(record.offset, "duplicate Header"));
    }
    if record.opcode == 0x02 {
        return Err(malformed(record.offset, "Footer before end of file"));
    }
    if after_data_end && record.opcode == 0x0f {
        return Err(malformed(record.offset, "duplicate DataEnd"));
    }
    Ok(())
}

fn validate_record_body_len(body_len: u64, limits: Limits) -> Result<()> {
    if body_len > limits.max_record_body_bytes {
        return Err(Error::LimitExceeded {
            kind: LimitKind::RecordBodyBytes,
            limit: limits.max_record_body_bytes,
            actual: body_len,
        });
    }
    Ok(())
}

fn validate_chunk_record(record: &Record<'_>) -> Result<()> {
    match record.opcode {
        0x03 | 0x04 | 0x80..=0xff => Ok(()),
        0x05 if record.body.len() >= 22 => Ok(()),
        0x05 => Err(malformed(
            record.offset,
            "Message body is shorter than 22 bytes",
        )),
        _ => Err(malformed(
            record.offset,
            "opcode is not allowed inside a Chunk",
        )),
    }
}

fn validate_data_record(record: &Record<'_>) -> Result<()> {
    match record.opcode {
        0x01 => validate_header(record),
        0x03 | 0x04 | 0x06 | 0x07 | 0x09 | 0x0c => Ok(()),
        0x05 if record.body.len() >= 22 => Ok(()),
        0x05 => Err(malformed(
            record.offset,
            "Message body is shorter than 22 bytes",
        )),
        0x80..=0xff => Ok(()),
        _ => Err(malformed(
            record.offset,
            "opcode is not allowed in the data section",
        )),
    }
}

fn validate_summary_record(record: &Record<'_>) -> Result<()> {
    match record.opcode {
        0x03 | 0x04 | 0x08 | 0x0a | 0x0d | 0x0b => Ok(()),
        _ => Err(malformed(record.offset, "invalid summary opcode")),
    }
}

fn validate_summary_offset_record(record: &Record<'_>) -> Result<()> {
    if record.opcode != 0x0e {
        return Err(malformed(
            record.offset,
            "non-SummaryOffset record in summary offset section",
        ));
    }
    if record.body.len() < 17 {
        return Err(malformed(
            record.offset,
            "SummaryOffset body is shorter than 17 bytes",
        ));
    }
    Ok(())
}

fn validate_header(record: &Record<'_>) -> Result<()> {
    let mut cursor = Cursor::new(record.body, record.body_offset);
    cursor.string()?;
    cursor.string()?;
    Ok(())
}

fn validate_data_end(record: &Record<'_>) -> Result<()> {
    if record.body.len() != 4 {
        return Err(malformed(record.offset, "DataEnd body length must be 4"));
    }
    Ok(())
}

fn validate_attachment(record: &Record<'_>) -> Result<()> {
    let mut cursor = Cursor::new(record.body, record.body_offset);
    cursor.u64()?;
    cursor.u64()?;
    cursor.string()?;
    cursor.string()?;
    let data_len = cursor.u64()?;
    cursor.bytes(data_len)?;
    let crc_offset = cursor.absolute_position();
    let expected = cursor.u32()?;
    cursor.finish()?;
    if expected != 0 {
        let crc_len = record.body.len() - 4;
        validate_crc(
            CrcKind::Attachment,
            record.offset,
            expected,
            &record.body[..crc_len],
        )
        .map_err(|error| match error {
            Error::CrcMismatch { .. } => Error::CrcMismatch {
                kind: CrcKind::Attachment,
                offset: crc_offset,
                expected,
                actual: crc32fast::hash(&record.body[..crc_len]),
            },
            other => other,
        })?;
    }
    Ok(())
}

fn validate_summary_offsets(records: &[Record<'_>], footer_start: usize) -> Result<()> {
    let mut offset_groups = [false; 256];
    let mut expected_group_count = 0;
    let mut previous = None;
    for record in records
        .iter()
        .filter(|record| record.section == Section::Summary)
    {
        if previous != Some(record.opcode) {
            expected_group_count += 1;
            previous = Some(record.opcode);
        }
    }

    let mut actual_group_count = 0;
    for record in records
        .iter()
        .filter(|record| record.section == Section::SummaryOffset)
    {
        let group_opcode = record.body[0];
        if !is_summary_opcode(group_opcode) || offset_groups[group_opcode as usize] {
            return Err(malformed(
                record.offset,
                "invalid or duplicate SummaryOffset group",
            ));
        }
        let group_start = read_u64(&record.body[1..9]);
        let group_len = read_u64(&record.body[9..17]);
        let group_end = group_start
            .checked_add(group_len)
            .ok_or(Error::OffsetOverflow {
                offset: record.offset,
            })?;
        if group_len == 0 || group_end > footer_start as u64 {
            return Err(malformed(
                record.offset,
                "invalid SummaryOffset group bounds",
            ));
        }
        let first = records
            .iter()
            .find(|candidate| {
                candidate.section == Section::Summary && candidate.offset == group_start
            })
            .ok_or(Error::Malformed {
                offset: record.offset,
                reason: "SummaryOffset group_start is not a summary record",
            })?;
        if first.opcode != group_opcode {
            return Err(malformed(record.offset, "SummaryOffset opcode mismatch"));
        }
        let mut actual_end = first.end_offset;
        let mut seen_first = false;
        for candidate in records
            .iter()
            .filter(|candidate| candidate.section == Section::Summary)
        {
            if candidate.offset == group_start {
                seen_first = true;
            } else if seen_first && candidate.opcode == group_opcode {
                actual_end = candidate.end_offset;
            } else if seen_first {
                break;
            }
        }
        if actual_end != group_end {
            return Err(malformed(
                record.offset,
                "SummaryOffset group length mismatch",
            ));
        }
        offset_groups[group_opcode as usize] = true;
        actual_group_count += 1;
    }
    if actual_group_count != expected_group_count
        || records
            .iter()
            .filter(|record| record.section == Section::Summary)
            .any(|record| !offset_groups[record.opcode as usize])
    {
        return Err(malformed(
            footer_start,
            "SummaryOffset records do not cover every summary group",
        ));
    }
    Ok(())
}

fn validate_crc(kind: CrcKind, offset: u64, expected: u32, bytes: &[u8]) -> Result<()> {
    let actual = crc32fast::hash(bytes);
    if actual == expected {
        Ok(())
    } else {
        Err(Error::CrcMismatch {
            kind,
            offset,
            expected,
            actual,
        })
    }
}

fn account_record(limits: Limits, count: &mut usize, offset: usize) -> Result<()> {
    if *count >= limits.max_records {
        return Err(Error::LimitExceeded {
            kind: LimitKind::RecordCount,
            limit: limits.max_records as u64,
            actual: *count as u64 + 1,
        });
    }
    *count = count.checked_add(1).ok_or(Error::OffsetOverflow {
        offset: offset as u64,
    })?;
    Ok(())
}

fn push_record<'a>(records: &mut Vec<Record<'a>>, record: Record<'a>) -> Result<()> {
    records
        .try_reserve(1)
        .map_err(|_| Error::AllocationFailed)?;
    records.push(record);
    Ok(())
}

fn usize_range(start: u64, end: u64, error_offset: usize) -> Result<Range<usize>> {
    let start = usize::try_from(start).map_err(|_| Error::OffsetOverflow {
        offset: error_offset as u64,
    })?;
    let end = usize::try_from(end).map_err(|_| Error::OffsetOverflow {
        offset: error_offset as u64,
    })?;
    Ok(start..end)
}

fn is_summary_opcode(opcode: u8) -> bool {
    matches!(opcode, 0x03 | 0x04 | 0x08 | 0x0a | 0x0d | 0x0b)
}

fn malformed(offset: impl TryInto<u64>, reason: &'static str) -> Error {
    Error::Malformed {
        offset: offset.try_into().unwrap_or(u64::MAX),
        reason,
    }
}

fn read_u32(bytes: &[u8]) -> u32 {
    u32::from_le_bytes(bytes[..4].try_into().expect("four-byte slice"))
}

fn read_u64(bytes: &[u8]) -> u64 {
    u64::from_le_bytes(bytes[..8].try_into().expect("eight-byte slice"))
}

struct Cursor<'a> {
    bytes: &'a [u8],
    position: usize,
    base: u64,
}

impl<'a> Cursor<'a> {
    fn new(bytes: &'a [u8], base: u64) -> Self {
        Self {
            bytes,
            position: 0,
            base,
        }
    }

    fn absolute_position(&self) -> u64 {
        self.base + self.position as u64
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8]> {
        let end = self
            .position
            .checked_add(len)
            .ok_or(Error::OffsetOverflow {
                offset: self.absolute_position(),
            })?;
        if end > self.bytes.len() {
            return Err(Error::Truncated {
                offset: self.absolute_position(),
            });
        }
        let start = self.position;
        self.position = end;
        Ok(&self.bytes[start..end])
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(read_u32(self.take(4)?))
    }

    fn u64(&mut self) -> Result<u64> {
        Ok(read_u64(self.take(8)?))
    }

    fn string(&mut self) -> Result<&'a str> {
        let len = self.u32()? as usize;
        let offset = self.absolute_position();
        std::str::from_utf8(self.take(len)?).map_err(|_| Error::Malformed {
            offset,
            reason: "string is not valid UTF-8",
        })
    }

    fn bytes(&mut self, len: u64) -> Result<&'a [u8]> {
        let offset = self.absolute_position();
        let len = usize::try_from(len).map_err(|_| Error::OffsetOverflow { offset })?;
        self.take(len)
    }

    fn finish(self) -> Result<()> {
        if self.position == self.bytes.len() {
            Ok(())
        } else {
            Err(Error::Malformed {
                offset: self.absolute_position(),
                reason: "trailing bytes in fixed-layout record",
            })
        }
    }
}
