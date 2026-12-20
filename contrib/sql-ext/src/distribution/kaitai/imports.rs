//! Resolve a closed bundle. Logical paths are never passed to the OS.
use super::{yaml, Node, MAX_BUNDLE, MAX_IMPORTS, MAX_KSY};
use anyhow::{ensure, Context, Result};
use std::collections::{BTreeMap, BTreeSet};
use yaml_rust2::Yaml;

fn check_name(name: &str) -> Result<()> {
    ensure!(
        name.len() <= 256
            && name.split('/').all(|part| {
                !part.is_empty()
                    && part.len() <= 64
                    && part
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
            }),
        "invalid Kaitai import name {name:?}"
    );
    Ok(())
}

pub(super) fn resolve(
    root: &Yaml,
    mut bytes: usize,
    sources: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, Yaml>> {
    ensure!(sources.len() <= MAX_IMPORTS, "too many Kaitai imports");
    for (name, source) in sources {
        check_name(name)?;
        ensure!(source.len() <= MAX_KSY, "Kaitai import too large");
        bytes += source.len();
        ensure!(bytes <= MAX_BUNDLE, "Kaitai bundle too large");
    }
    let mut bundle = Bundle {
        sources,
        loaded: BTreeSet::new(),
        documents: BTreeMap::new(),
    };
    bundle.visit(root, "", 0)?;
    ensure!(
        bundle.loaded.len() == sources.len(),
        "unused Kaitai import grant"
    );
    Ok(bundle.documents)
}

struct Bundle<'a> {
    sources: &'a BTreeMap<String, String>,
    loaded: BTreeSet<String>,
    documents: BTreeMap<String, Yaml>,
}

impl Bundle<'_> {
    fn visit(&mut self, doc: &Yaml, directory: &str, depth: usize) -> Result<()> {
        let imports = &doc["meta"]["imports"];
        if !imports.present() {
            return Ok(());
        }
        let names = imports
            .as_vec()
            .context("expected a list of Kaitai imports")?;
        ensure!(
            depth < 8 && names.len() <= MAX_IMPORTS,
            "Kaitai import limit exceeded"
        );
        let mut local = BTreeSet::new();
        for item in names {
            let name = item.string()?;
            let path = match name.strip_prefix('/') {
                Some(absolute) => absolute.to_owned(),
                None => format!("{directory}{name}"),
            };
            check_name(&path)?;
            ensure!(local.insert(path.clone()), "duplicate Kaitai import {path}");
            // Already visited dependencies include cyclic references. Their
            // type expansion is checked separately by the layout lowerer.
            if !self.loaded.insert(path.clone()) {
                continue;
            }
            let source = self
                .sources
                .get(&path)
                .with_context(|| format!("missing Kaitai import grant {path}"))?;
            let body =
                yaml::parse(source).with_context(|| format!("invalid Kaitai import {path}"))?;
            let id = body["meta"]["id"].id()?.to_owned();
            let parent = path.rfind('/').map_or("", |index| &path[..=index]);
            self.visit(&body, parent, depth + 1)?;
            ensure!(
                self.documents.insert(id.clone(), body).is_none(),
                "duplicate imported meta.id {id}"
            );
        }
        Ok(())
    }
}
