use super::{types::Defaults, yaml::Node, Kind, RecordField};
use anyhow::{bail, ensure, Context, Result};
use yaml_rust2::Yaml;

// Explicit byte and bit suffixes override inherited meta independently.
pub(super) fn primitive(
    ty: Option<&str>,
    defaults: Defaults<'_>,
    node: &Yaml,
) -> Result<Option<RecordField>> {
    let mut field = RecordField::default();
    let kind = match ty {
        None => Kind::Bytes,
        Some("str" | "strz") => {
            let encoding = node["encoding"]
                .optional_str()?
                .or(defaults.encoding)
                .context("missing string encoding")?;
            match encoding.to_ascii_uppercase().as_str() {
                "UTF-8" | "UTF8" => Kind::Utf8,
                "ASCII" | "US-ASCII" => Kind::Ascii,
                _ => bail!("unsupported Kaitai encoding {encoding}"),
            }
        }
        Some("u1") => Kind::U1,
        Some("s1") => Kind::S1,
        Some(ty) => {
            let (base, suffix) = if let Some(base) = ty.strip_suffix("le") {
                (base, Some("le"))
            } else if let Some(base) = ty.strip_suffix("be") {
                (base, Some("be"))
            } else {
                (ty, None)
            };
            if let Some(bits) = base
                .strip_prefix('b')
                .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            {
                field.bits = bits.parse()?;
                ensure!((1..=64).contains(&field.bits), "expected b1 through b64");
                match suffix.or(defaults.bit_endian) {
                    Some("le") => Kind::BitsLe,
                    _ => Kind::BitsBe,
                }
            } else {
                match (base, suffix.or(defaults.endian)) {
                    ("u2", Some("le")) => Kind::U2le,
                    ("u2", Some("be")) => Kind::U2be,
                    ("u4", Some("le")) => Kind::U4le,
                    ("u4", Some("be")) => Kind::U4be,
                    ("u8", Some("le")) => Kind::U8le,
                    ("u8", Some("be")) => Kind::U8be,
                    ("s2", Some("le")) => Kind::S2le,
                    ("s2", Some("be")) => Kind::S2be,
                    ("s4", Some("le")) => Kind::S4le,
                    ("s4", Some("be")) => Kind::S4be,
                    ("s8", Some("le")) => Kind::S8le,
                    ("s8", Some("be")) => Kind::S8be,
                    ("f4", Some("le")) => Kind::F4le,
                    ("f4", Some("be")) => Kind::F4be,
                    ("f8", Some("le")) => Kind::F8le,
                    ("f8", Some("be")) => Kind::F8be,
                    ("u2" | "u4" | "u8" | "s2" | "s4" | "s8" | "f4" | "f8", None) => {
                        bail!("expected meta.endian for unsuffixed multibyte type {ty}")
                    }
                    _ => return Ok(None),
                }
            }
        }
    };
    field.kind = kind.into();
    if node["contents"].present() {
        ensure!(ty.is_none(), "contents implies raw bytes");
        let contents = &node["contents"];
        let items = contents
            .as_vec()
            .map(Vec::as_slice)
            .unwrap_or(std::slice::from_ref(contents));
        for item in items {
            if let Some(text) = item.as_str() {
                field.contents.extend_from_slice(text.as_bytes());
            } else {
                field.contents.push(item.byte()? as u8);
            }
        }
        ensure!(!field.contents.is_empty(), "empty Kaitai contents");
    }
    if !matches!(kind, Kind::Ascii | Kind::Utf8) {
        ensure!(!node["encoding"].present(), "encoding requires str or strz");
    }
    if matches!(kind, Kind::Bytes | Kind::Ascii | Kind::Utf8) && field.contents.is_empty() {
        if node["terminator"].present() {
            ensure!(ty != Some("strz"), "strz already implies terminator: 0");
            field.terminator = Some(node["terminator"].byte()?);
        } else if ty == Some("strz") {
            field.terminator = Some(0);
        }
        let sized = node["size"].present() || node["size-eos"].present();
        if node["pad-right"].present() {
            ensure!(sized, "pad-right requires size or size-eos");
            field.pad_right = Some(node["pad-right"].byte()?);
        }
        ensure!(
            sized || field.terminator.is_some(),
            "missing size, size-eos or terminator"
        );
    } else {
        reject_byte_options(node)?;
    }
    if node["enum"].present() {
        ensure!(
            !matches!(
                kind,
                Kind::Bytes
                    | Kind::Ascii
                    | Kind::Utf8
                    | Kind::F4le
                    | Kind::F4be
                    | Kind::F8le
                    | Kind::F8be
            ) && field.bits != 1,
            "enum requires an integer field"
        );
    }
    Ok(Some(field))
}

fn reject_byte_options(node: &Yaml) -> Result<()> {
    if !node["contents"].present() {
        ensure!(
            !node["size"].present(),
            "unsupported size on this Kaitai type"
        );
    }
    for option in ["size-eos", "terminator", "pad-right", "encoding"] {
        ensure!(
            !node[option].present(),
            "unsupported {option} on this Kaitai type"
        );
    }
    Ok(())
}
