//! Check parser events *before* the YAML loader can expand aliases or build
//! a deeply nested tree. The pinned loader also rejects duplicate keys.
use anyhow::{bail, ensure, Context, Result};
use yaml_rust2::{
    parser::{Event, Parser},
    yaml::Hash,
    Yaml, YamlLoader,
};

pub(super) fn parse(source: &str) -> Result<Yaml> {
    ensure!(
        source.len() <= super::MAX_KSY && !source.contains('\0'),
        "invalid Kaitai source size or NUL byte"
    );
    let mut parser = Parser::new_from_str(source);
    let mut depth = 0;
    for _ in 0..32768 {
        let (event, mark) = parser.next_token()?;
        match event {
            Event::MappingStart(0, None) | Event::SequenceStart(0, None) => {
                depth += 1;
                ensure!(depth <= 32, "Kaitai YAML nesting exceeds 32");
            }
            Event::MappingEnd | Event::SequenceEnd => depth -= 1,
            Event::StreamStart
            | Event::DocumentStart
            | Event::DocumentEnd
            | Event::Scalar(_, _, 0, None) => {}
            Event::StreamEnd => {
                let mut docs = YamlLoader::load_from_str(source)?;
                ensure!(docs.len() == 1, "expected a single Kaitai document");
                return docs.pop().context("missing Kaitai document");
            }
            _ => bail!(
                "unsupported YAML anchor, alias or tag at line {}",
                mark.line()
            ),
        }
    }
    bail!("too many Kaitai YAML events")
}

pub(super) trait Node {
    fn present(&self) -> bool;
    fn string(&self) -> Result<&str>;
    fn id(&self) -> Result<&str>;
    fn optional_str(&self) -> Result<Option<&str>>;
    fn scalar(&self) -> Result<String>;
    fn byte(&self) -> Result<u32>;
    fn map(&self) -> Result<&Hash>;
    fn keys(&self, allowed: &[&str]) -> Result<()>;
}

impl Node for Yaml {
    fn present(&self) -> bool {
        !self.is_badvalue()
    }

    fn string(&self) -> Result<&str> {
        self.as_str().context("expected a Kaitai string")
    }

    fn id(&self) -> Result<&str> {
        let id = self.string()?;
        ensure!(
            id.len() <= 64
                && id.starts_with(|c: char| c.is_ascii_lowercase())
                && id
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_'),
            "expected a Kaitai identifier matching [a-z][a-z0-9_]{{0,63}}"
        );
        Ok(id)
    }

    fn optional_str(&self) -> Result<Option<&str>> {
        self.present().then(|| self.string()).transpose()
    }

    fn scalar(&self) -> Result<String> {
        match self {
            Self::String(s) => Ok(s.clone()),
            Self::Boolean(v) => Ok(v.to_string()),
            Self::Integer(v) => Ok(v.to_string()),
            _ => bail!("expected a Kaitai expression"),
        }
    }

    fn byte(&self) -> Result<u32> {
        let value = self.as_i64().context("expected a byte")?;
        Ok(u8::try_from(value).context("byte outside 0..255")?.into())
    }

    fn map(&self) -> Result<&Hash> {
        self.as_hash().context("expected a Kaitai mapping")
    }

    fn keys(&self, allowed: &[&str]) -> Result<()> {
        for key in self.map()?.keys() {
            let key = key.string()?;
            ensure!(allowed.contains(&key), "unsupported Kaitai key {key}");
        }
        Ok(())
    }
}
