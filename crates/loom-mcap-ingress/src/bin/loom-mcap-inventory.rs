use loom_mcap_ingress::{Container, Limits, Record, Section};
use std::{env, error::Error, fmt::Write as _, fs, path::PathBuf, process::ExitCode};

fn write_message(output: &mut String, record: &Record<'_>) -> Result<(), Box<dyn Error>> {
    if record.body.len() < 22 {
        return Err("Message body is shorter than 22 bytes".into());
    }
    let body = record.body;
    let channel_id = u16::from_le_bytes(body[0..2].try_into()?);
    let sequence = u32::from_le_bytes(body[2..6].try_into()?);
    let log_time = u64::from_le_bytes(body[6..14].try_into()?);
    let publish_time = u64::from_le_bytes(body[14..22].try_into()?);
    let data = &body[22..];
    write!(
        output,
        "{{\"channel_id\":{channel_id},\"sequence\":{sequence},\"log_time\":{log_time},\"publish_time\":{publish_time},\"data_len\":{},\"data_hex\":\"",
        data.len(),
    )?;
    for byte in data {
        write!(output, "{byte:02x}")?;
    }
    output.push_str("\"}");
    Ok(())
}

fn inventory(path: PathBuf) -> Result<String, Box<dyn Error>> {
    let limits = Limits::default();
    let metadata = fs::metadata(&path)?;
    if metadata.len() > limits.max_input_bytes as u64 {
        return Err("input exceeds the configured limit".into());
    }
    let input = fs::read(path)?;
    let container = Container::parse(&input, limits)?;
    let mut output = String::new();
    write!(
        output,
        "{{\"bytes\":{},\"data_end_offset\":{},\"data_end_crc\":{},\"footer\":{{\"offset\":{},\"summary_start\":{},\"summary_offset_start\":{},\"summary_crc\":{}}},\"records\":[",
        input.len(),
        container.data_end_offset(),
        container.data_end_crc(),
        container.footer().offset,
        container.footer().summary_start,
        container.footer().summary_offset_start,
        container.footer().summary_crc,
    )?;
    for (index, record) in container.records().iter().enumerate() {
        if index != 0 {
            output.push(',');
        }
        write!(
            output,
            "[{},{},{},{}]",
            record.offset,
            record.opcode,
            record.body.len(),
            record.end_offset
        )?;
    }
    output.push_str("],\"chunks\":[");
    let mut messages = String::new();
    let mut message_count = 0;
    let mut first = true;
    for record in container
        .records()
        .iter()
        .filter(|record| record.section == Section::Data && record.opcode == 0x06)
    {
        if !first {
            output.push(',');
        }
        first = false;
        let chunk = container.chunk(record)?;
        let count = if chunk.compression.is_empty() {
            let records = chunk.records(limits)?;
            for message in records.iter().filter(|record| record.opcode == 0x05) {
                if message_count != 0 {
                    messages.push(',');
                }
                write_message(&mut messages, message)?;
                message_count += 1;
            }
            records.len()
        } else {
            0
        };
        write!(
            output,
            "{{\"offset\":{},\"records_offset\":{},\"records_len\":{},\"record_count\":{}}}",
            chunk.record_offset,
            chunk.records_offset,
            chunk.records.len(),
            count,
        )?;
    }
    output.push_str("],\"messages\":[");
    output.push_str(&messages);
    output.push_str("]}");
    Ok(output)
}

fn main() -> ExitCode {
    let Some(path) = env::args_os().nth(1) else {
        eprintln!("usage: loom-mcap-inventory FILE.mcap");
        return ExitCode::FAILURE;
    };
    match inventory(PathBuf::from(path)) {
        Ok(output) => {
            println!("{output}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
