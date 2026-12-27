//! Named types inherit defaults from their *declaration* scope, independent
//! of the order in which a layout happens to reference them.
use super::yaml::Node;
use anyhow::{ensure, Context, Result};
use std::collections::{BTreeMap, BTreeSet};
use yaml_rust2::Yaml;

#[derive(Clone, Copy, Default)]
pub(super) struct Defaults<'a> {
    pub endian: Option<&'a str>,
    pub bit_endian: Option<&'a str>,
    pub encoding: Option<&'a str>,
}

pub(super) struct Class<'a> {
    pub name: String,
    pub defaults: Defaults<'a>,
    pub seq: &'a [Yaml],
    pub instances: &'a Yaml,
}

pub(super) type Enum = BTreeMap<String, i64>;

#[derive(Default)]
pub(super) struct Definitions<'a> {
    classes: BTreeMap<String, Class<'a>>,
    enums: BTreeMap<String, Enum>,
}

fn lookup<'a, T>(defs: &'a BTreeMap<String, T>, mut scope: &str, name: &str) -> Option<&'a T> {
    loop {
        if let Some(def) = defs.get(&format!("{scope}::{name}")) {
            return Some(def);
        }
        let Some((parent, _)) = scope.rsplit_once("::") else {
            return defs.get(name);
        };
        scope = parent;
    }
}

impl<'a> Definitions<'a> {
    pub fn class(&self, scope: &str, name: &str) -> Result<&Class<'a>> {
        lookup(&self.classes, scope, name)
            .with_context(|| format!("unsupported or unknown Kaitai type {name}"))
    }

    pub fn enumeration(&self, scope: &str, name: &str) -> Option<&Enum> {
        lookup(&self.enums, scope, name)
    }

    pub fn define(
        &mut self,
        name: String,
        body: &'a Yaml,
        mut defaults: Defaults<'a>,
    ) -> Result<()> {
        body.keys(&[
            "meta",
            "seq",
            "types",
            "enums",
            "instances",
            "to-string",
            "-webide-representation",
            "doc",
            "doc-ref",
            "-orig-id",
        ])?;
        let meta = &body["meta"];
        if meta.present() {
            meta.keys(&[
                "id",
                "imports",
                "endian",
                "bit-endian",
                "encoding",
                "title",
                "application",
                "file-extension",
                "xref",
                "tags",
                "license",
                "ks-version",
            ])?;
            ensure!(
                !name.contains("::") || (!meta["id"].present() && !meta["imports"].present()),
                "nested meta.id or meta.imports"
            );
            if meta["ks-version"].present() {
                // YAML retains the spelling of real scalars (0.10 != 0.1).
                let (Yaml::String(v) | Yaml::Real(v)) = &meta["ks-version"] else {
                    anyhow::bail!("expected a Kaitai version such as '0.11'")
                };
                let minor = v.strip_prefix("0.").and_then(|s| s.parse::<u32>().ok());
                ensure!(
                    matches!(minor, Some(1..=11)),
                    "unsupported Kaitai version {v}"
                );
            }
            defaults.endian = meta["endian"].optional_str()?.or(defaults.endian);
            defaults.bit_endian = meta["bit-endian"].optional_str()?.or(defaults.bit_endian);
            defaults.encoding = meta["encoding"].optional_str()?.or(defaults.encoding);
            for endian in [defaults.endian, defaults.bit_endian].into_iter().flatten() {
                ensure!(matches!(endian, "le" | "be"), "expected le or be");
            }
        }
        let seq = body["seq"].as_vec().context("expected a Kaitai seq list")?;
        ensure!(!seq.is_empty(), "expected at least one seq field");
        let mut ids = BTreeSet::new();
        for (index, field) in seq.iter().enumerate() {
            field.keys(&[
                "id",
                "type",
                "size",
                "size-eos",
                "contents",
                "terminator",
                "consume",
                "include",
                "eos-error",
                "pad-right",
                "encoding",
                "repeat",
                "repeat-expr",
                "repeat-until",
                "if",
                "valid",
                "-webide-representation",
                "-affected-by",
                "enum",
                "doc",
                "doc-ref",
                "-orig-id",
            ])?;
            if field["id"].present() {
                let id = field["id"].id()?;
                ensure!(ids.insert(id), "duplicate Kaitai field {id}");
            } else {
                // A size-only unnamed slot consumes bytes but has no column.
                // The regular primitive path still validates its extent.
                let padding = !field["type"].present()
                    && !field["repeat"].present()
                    && (field["size"].present() || field["size-eos"].present());
                ensure!(
                    field["contents"].present() || padding,
                    "missing seq field id"
                );
            }
            let repeat = field["repeat"].optional_str()?;
            ensure!(
                repeat != Some("eos") || index + 1 == seq.len(),
                "repeat: eos must end its containing sequence"
            );
            match repeat {
                Some("expr") => ensure!(
                    field["repeat-expr"].present() && !field["repeat-until"].present(),
                    "expected repeat-expr"
                ),
                Some("until") => ensure!(
                    field["repeat-until"].present() && !field["repeat-expr"].present(),
                    "expected repeat-until"
                ),
                None | Some("eos") => ensure!(
                    !field["repeat-expr"].present() && !field["repeat-until"].present(),
                    "unexpected repeat parameter"
                ),
                Some(other) => anyhow::bail!("unsupported Kaitai repeat {other}"),
            }
        }
        if body["instances"].present() {
            for (id, instance) in body["instances"].map()? {
                let id = id.id()?;
                ensure!(ids.insert(id), "duplicate Kaitai instance {id}");
                instance.keys(&[
                    "value",
                    "if",
                    "enum",
                    "doc",
                    "doc-ref",
                    "-orig-id",
                    "-webide-representation",
                    "-affected-by",
                ])?;
                ensure!(instance["value"].present(), "expected a value instance");
            }
        }
        if body["enums"].present() {
            for (id, variants) in body["enums"].map()? {
                let mut labels = Enum::new();
                for (value, label) in variants.map()? {
                    let value = value.as_i64().context("expected an integer enum key")?;
                    let label = if label.as_hash().is_some() {
                        label.keys(&["id", "doc", "doc-ref", "-orig-id", "-affected-by"])?;
                        label["id"].id()?
                    } else {
                        label.id()?
                    };
                    ensure!(
                        labels.insert(label.to_owned(), value).is_none(),
                        "duplicate enum label {label}"
                    );
                }
                ensure!(!labels.is_empty(), "empty Kaitai enum");
                self.enums.insert(format!("{name}::{}", id.id()?), labels);
            }
        }
        if body["types"].present() {
            for (id, ty) in body["types"].map()? {
                self.define(format!("{name}::{}", id.id()?), ty, defaults)?;
            }
        }
        self.classes.insert(
            name.clone(),
            Class {
                name,
                defaults,
                seq,
                instances: &body["instances"],
            },
        );
        Ok(())
    }
}
