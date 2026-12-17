//! Compile a single fixed-width Kaitai Struct field repeated to EOF.
//! The ordinary portable decoder requires at least one complete row.
use anyhow::{bail, ensure, Context, Result};
use loom_substrait_scan::program::{encode_input, Op};
use prost::Message;
use std::{collections::BTreeMap, str::Chars};
use substrait_prost::{
    execution_behavior::VariableEvaluationMode, plan_rel, ExecutionBehavior, Plan,
};
use yaml_rust2::{
    parser::{Event, Parser},
    scanner::TScalarStyle,
    Yaml,
};

// Consume only the events for the fixed grammar. Never build an arbitrary YAML
// tree or expand aliases. An anchor or tag changes the event and is rejected.
struct Schema<'a>(Parser<Chars<'a>>);

impl Schema<'_> {
    fn expect(&mut self, expected: Event, description: &str) -> Result<()> {
        let (event, mark) = self.0.next_token()?;
        ensure!(
            event == expected,
            "expected {description} at line {}",
            mark.line()
        );
        Ok(())
    }

    fn word(&mut self) -> Result<String> {
        let (event, mark) = self.0.next_token()?;
        if let Event::Scalar(s, style, 0, None) = event {
            if style != TScalarStyle::Plain || matches!(Yaml::from_str(&s), Yaml::String(_)) {
                return Ok(s);
            }
        }
        bail!("expected a string at line {}", mark.line())
    }

    fn fields(&mut self, allowed: &[&str]) -> Result<BTreeMap<String, String>> {
        self.expect(Event::MappingStart(0, None), "a mapping")?;
        let mut fields = BTreeMap::new();
        while self.0.peek()?.0 != Event::MappingEnd {
            let key = self.word()?;
            ensure!(
                allowed.contains(&key.as_str()),
                "unsupported Kaitai key {key}"
            );
            ensure!(!fields.contains_key(&key), "duplicate Kaitai key {key}");
            fields.insert(key, self.word()?);
        }
        self.expect(Event::MappingEnd, "end of mapping")?;
        Ok(fields)
    }

    fn parse(mut self) -> Result<(String, Op)> {
        self.expect(Event::StreamStart, "YAML stream")?;
        self.expect(Event::DocumentStart, "Kaitai document")?;
        self.expect(Event::MappingStart(0, None), "a Kaitai mapping")?;
        let (mut meta, mut seq) = (None, None);
        while self.0.peek()?.0 != Event::MappingEnd {
            match self.word()?.as_str() {
                "meta" if meta.is_none() => meta = Some(self.fields(&["id", "endian"])?),
                "seq" if seq.is_none() => {
                    self.expect(Event::SequenceStart(0, None), "a seq list")?;
                    seq = Some(self.fields(&["id", "type", "repeat"])?);
                    self.expect(Event::SequenceEnd, "exactly one seq field")?;
                }
                key => bail!("unsupported or duplicate Kaitai key {key}"),
            }
        }
        self.expect(Event::MappingEnd, "end of mapping")?;
        self.expect(Event::DocumentEnd, "end of document")?;
        self.expect(Event::StreamEnd, "a single Kaitai document")?;

        let meta = meta.context("missing meta")?;
        let mut field = seq.context("missing seq")?;
        check_id(meta.get("id").context("missing meta.id")?)?;
        let id = field.remove("id").context("missing seq field id")?;
        check_id(&id)?;
        ensure!(
            field.get("repeat").is_some_and(|v| v == "eos"),
            "expected repeat: eos"
        );
        let endian = meta.get("endian").map(String::as_str);
        ensure!(
            matches!(endian, None | Some("le")),
            "only little endian is supported"
        );
        let op = match field
            .get("type")
            .context("missing seq field type")?
            .as_str()
        {
            "s1" => Op::ReadI8,
            "u1" => Op::ReadU8,
            "s2le" => Op::ReadI16Le,
            "s4le" => Op::ReadI32Le,
            "s2" if endian == Some("le") => Op::ReadI16Le,
            "s4" if endian == Some("le") => Op::ReadI32Le,
            "s2" | "s4" => bail!("expected meta.endian: le for unsuffixed multibyte type"),
            other => bail!("unsupported Kaitai type {other}"),
        };
        Ok((id, op))
    }
}

fn check_id(id: &str) -> Result<()> {
    ensure!(
        id.len() <= 64
            && id.starts_with(|c: char| c.is_ascii_lowercase())
            && id
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_'),
        "expected a Kaitai identifier matching [a-z][a-z0-9_]{{0,63}}"
    );
    Ok(())
}

/// Lower one repeated primitive to a verified, anonymous DecodeInput scan.
/// The field id names the output column. No YAML or input path travels with it.
pub fn compile(source: &str) -> Result<Vec<u8>> {
    ensure!(
        source.len() <= crate::MAX_SQL && !source.contains('\0'),
        "invalid Kaitai source size or NUL byte"
    );
    let (name, op) = Schema(Parser::new_from_str(source))
        .parse()
        .context("invalid Kaitai schema")?;
    let bytes = encode_input(&[op], &[op]).map_err(anyhow::Error::msg)?;
    let mut plan = Plan::decode(bytes.as_slice())?;
    plan.execution_behavior = Some(ExecutionBehavior {
        variable_eval_mode: VariableEvaluationMode::PerPlan as i32,
    });
    let Some(plan_rel::RelType::Root(root)) =
        plan.relations.first_mut().and_then(|r| r.rel_type.as_mut())
    else {
        bail!("missing DecodeInput root")
    };
    root.names = vec![name];
    super::finish(plan)
}
