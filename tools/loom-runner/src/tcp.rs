//! The demo pins the whole compiled transition, not a path or a plan label.
//! Each input record is a u16 big-endian length followed by one client segment.
use crate::read_input;
use loom_runtime::{HostPolicy, RunLimits, TransitionProgram};
use serde_json::{json, Value};

pub const PLAN: &[u8] = include_bytes!("../../../assets/demos/tcp.substrait");
const MAX_EVENTS: usize = 64;
const MAX_PACKET: usize = 20 + 1024;
const EVENTS: [&str; 9] = [
    "IGNORE",
    "BAD_HEADER",
    "SYN",
    "RESEND_SYN_ACK",
    "REPEAT_ACK",
    "OPEN",
    "ECHO",
    "FIN",
    "CLOSE",
];
const PHASES: [&str; 5] = ["LISTEN", "SYN_RCVD", "ESTABLISHED", "LAST_ACK", "CLOSED"];

fn packets(mut bytes: &[u8]) -> Result<Vec<&[u8]>, String> {
    let mut result = Vec::new();
    while !bytes.is_empty() {
        let len = u16::from_be_bytes(
            bytes
                .get(..2)
                .ok_or("truncated TCP length")?
                .try_into()
                .unwrap(),
        ) as usize;
        if !(20..=MAX_PACKET).contains(&len) || result.len() == MAX_EVENTS {
            return Err("invalid TCP length or packet count".into());
        }
        result.push(bytes.get(2..2 + len).ok_or("truncated TCP segment")?);
        bytes = &bytes[2 + len..];
    }
    if result.is_empty() {
        return Err("expected TCP segments".into());
    }
    Ok(result)
}

fn event(p: &[u8]) -> [i64; 7] {
    let port = |i: usize| u16::from_be_bytes([p[i], p[i + 1]]) as i64;
    let seq = |i: usize| u32::from_be_bytes(p[i..i + 4].try_into().unwrap()) as i64;
    [
        port(0),
        port(2),
        p[12] as i64,
        p[13] as i64,
        seq(4),
        seq(8),
        (p.len() - 20) as i64,
    ]
}

pub fn run(
    path: Option<&str>,
    policy: &HostPolicy,
    mut limits: RunLimits,
    actions: &[i64],
    verify: bool,
) -> Result<(), String> {
    let program = TransitionProgram::load_authorized(PLAN, policy).map_err(|e| e.to_string())?;
    if verify {
        println!("Verified TCP transition and JIT shape. Packets and action grants are checked at execution.");
        return Ok(());
    }
    let data = read_input(
        path.ok_or("TCP requires --input FILE|-")?,
        limits.max_input_bytes.min(MAX_EVENTS * (MAX_PACKET + 2)),
    )?;
    limits.max_input_bytes -= data.len();
    let segments = packets(&data)?;
    let inputs: Vec<_> = segments.iter().map(|p| event(p)).collect();
    let mut session = program
        .start(&[0, 0, 500], limits, MAX_EVENTS)
        .map_err(|e| e.to_string())?;
    let events: Vec<_> = inputs.iter().map(|v| v.as_slice()).collect();
    let proposals = session
        .fold(&events, policy, actions)
        .map_err(|e| e.to_string())?;
    let mut rows = Vec::<Value>::new();
    let mut body = Vec::new();
    for (packet, proposal) in segments.iter().zip(proposals) {
        let [phase, cn, sn] = proposal.state[..] else {
            return Err("invalid state".into());
        };
        let [seq, count, first, second, n] = proposal.args[..] else {
            return Err("invalid action".into());
        };
        let action = EVENTS
            .get(proposal.action as usize)
            .ok_or("unknown TCP event")?;
        let state = PHASES.get(phase as usize).ok_or("unknown TCP state")?;
        let expected_bytes = if proposal.action == 6 {
            packet.len() - 20
        } else {
            0
        };
        if n != expected_bytes as i64 || !(0..=2).contains(&count) {
            return Err("invalid TCP proposal".into());
        }
        body.extend_from_slice(&packet[20..20 + n as usize]);
        rows.push(json!({"event":action,"phase":state,"cn":cn,"sn":sn,
            "reply_seq":seq,"reply_flags":&[first,second][..count as usize],"echo_bytes":n}));
    }
    let delivered = std::str::from_utf8(&body).ok();
    let hex: String = body.iter().map(|b| format!("{b:02x}")).collect();
    println!(
        "{}",
        json!({"trace":rows,"delivered":delivered,"delivered_hex":hex,"state":session.state()})
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn framing_is_bounded_and_exact() {
        let sample = include_bytes!("../../../assets/demos/packets.bin");
        let frames = packets(sample).unwrap();
        assert_eq!(frames.len(), 5);
        assert_eq!(event(frames[2]), [50000, 8080, 80, 24, 101, 501, 10]);
        for bad in [
            &[][..],
            &[0],
            &[0, 1, 2],
            &sample[..sample.len() - 1],
            &sample.repeat(13),
        ] {
            assert!(packets(bad).is_err());
        }
    }
}
