use loom_mcap_ingress::{Container, Limits, Section};

const REAL_ROSBAG2: &[u8] = include_bytes!("../../../conformance/mcap/cdr_test_0.mcap");

#[test]
fn validates_real_rosbag2_container_and_uncompressed_chunk() {
    let container = Container::parse(REAL_ROSBAG2, Limits::default()).unwrap();
    assert_eq!(container.records().len(), 16);
    assert_eq!(container.data_end_crc(), 0);
    assert_eq!(container.footer().summary_start, 6860);
    assert_eq!(container.footer().summary_offset_start, 10485);
    assert_eq!(container.footer().summary_crc, 2769071250);
    assert_eq!(container.summary_range(), Some(6860..10485));
    assert_eq!(container.summary_offset_range(), Some(10485..10589));

    let opcodes = container
        .records()
        .iter()
        .map(|record| record.opcode)
        .collect::<Vec<_>>();
    assert_eq!(
        opcodes,
        [
            0x01, 0x06, 0x07, 0x07, 0x0f, 0x03, 0x03, 0x04, 0x04, 0x0b, 0x08, 0x0e, 0x0e, 0x0e,
            0x0e, 0x02,
        ]
    );

    let chunk_record = &container.records()[1];
    assert_eq!(chunk_record.offset, 42);
    assert_eq!(chunk_record.end_offset - chunk_record.offset, 6663);
    let chunk = container.chunk(chunk_record).unwrap();
    assert_eq!(chunk.compression, "");
    assert_eq!(chunk.uncompressed_size, 6614);
    assert_eq!(chunk.records.len(), 6614);

    let records = chunk.records(Limits::default()).unwrap();
    assert_eq!(records.len(), 11);
    assert!(records
        .iter()
        .all(|record| record.section == Section::Chunk));
    let messages = records
        .iter()
        .filter(|record| record.opcode == 0x05)
        .collect::<Vec<_>>();
    assert_eq!(messages.len(), 7);
    assert_eq!(messages[0].body.len(), 74);
    assert_eq!(
        u16::from_le_bytes(messages[0].body[..2].try_into().unwrap()),
        1
    );
    assert_eq!(
        u64::from_le_bytes(messages[0].body[6..14].try_into().unwrap()),
        1586406456763032325
    );
    assert_eq!(messages[1].body.len(), 718);
    assert_eq!(
        u16::from_le_bytes(messages[1].body[..2].try_into().unwrap()),
        2
    );
}
