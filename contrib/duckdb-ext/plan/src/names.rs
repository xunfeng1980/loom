//! Substrait names only struct fields, in depth-first order. At the catalog
//! boundary convert those names to f0, f1, ... and reverse this at RelRoot.
use super::{check_len, Result};
use std::collections::HashSet;
use substrait_prost::{r#type as ty, Type};

pub(super) fn ident(s: &str) -> Result<String> {
    if s.is_empty() || s.contains('\0') {
        return Err("invalid identifier".into());
    }
    Ok(format!("\"{}\"", s.replace('"', "\"\"")))
}

#[cfg(test)]
fn source(types: &[Type], names: &[String], alias: &str) -> Result<Vec<String>> {
    project(types, names, Some(alias))
}
#[cfg(test)]
fn output(types: &[Type], names: &[String]) -> Result<Vec<String>> {
    project(types, names, None)
}

pub(super) fn project(
    types: &[Type],
    names: &[String],
    alias: Option<&str>,
) -> Result<Vec<String>> {
    let mut fields = Fields {
        names: names.iter(),
        input: alias.is_some(),
        path_bytes: 0,
    };
    let mut seen = HashSet::new();
    let mut cols = Vec::new();
    let mut bytes = 0;
    for (i, t) in types.iter().enumerate() {
        let name = fields.next(&mut seen)?;
        let col = match alias {
            Some(a) => fields.convert(t, format!("{a}.{name}"), 0)?,
            None => format!("{} AS {name}", fields.convert(t, format!("c{i}"), 0)?),
        };
        bytes += col.len();
        check_len(bytes)?;
        cols.push(col);
    }
    if fields.names.len() != 0 {
        return Err("too many field names for schema".into());
    }
    Ok(cols)
}

struct Fields<'a> {
    names: std::slice::Iter<'a, String>,
    input: bool,
    path_bytes: usize,
}

impl Fields<'_> {
    fn next(&mut self, seen: &mut HashSet<String>) -> Result<String> {
        let name = self.names.next().ok_or("missing field name in schema")?;
        check_len(name.len())?;
        if !seen.insert(name.to_ascii_lowercase()) {
            return Err("duplicate field name".into());
        }
        ident(name)
    }

    fn convert(&mut self, t: &Type, path: String, depth: usize) -> Result<String> {
        if depth >= 32 {
            return Err("field name nesting limit".into());
        }
        // Charge repeated prefixes on descent, before holding a copy per level.
        self.path_bytes += path.len();
        check_len(self.path_bytes)?;
        let before = self.names.len();
        let item = format!("__loom_item{depth}");
        let sql = match t.kind.as_ref().ok_or("missing field type")? {
            ty::Kind::Struct(s) => {
                // A NULL struct differs from a present struct of NULL fields.
                let mut sql = format!("CASE WHEN {path} IS NULL THEN NULL ELSE struct_pack(");
                let mut seen = HashSet::new();
                for (i, child) in s.types.iter().enumerate() {
                    let name = self.next(&mut seen)?;
                    let positional = format!("f{i}");
                    let (src, dst) = if self.input {
                        (name, positional)
                    } else {
                        (positional, name)
                    };
                    let value = self.convert(child, format!("({path}).{src}"), depth + 1)?;
                    if i != 0 {
                        sql.push_str(", ");
                    }
                    // Bound repeated long parent paths while building each struct.
                    check_len(sql.len() + dst.len() + 4 + value.len())?;
                    sql.push_str(&dst);
                    sql.push_str(" := ");
                    sql.push_str(&value);
                }
                sql.push_str(") END");
                sql
            }
            ty::Kind::List(l) => {
                let child = l.r#type.as_deref().ok_or("missing list element type")?;
                let value = self.convert(child, item.clone(), depth + 1)?;
                if self.names.len() == before {
                    return Ok(path);
                }
                format!("list_transform({path}, lambda {item}: {value})")
            }
            ty::Kind::Map(m) => {
                let key = m.key.as_deref().ok_or("missing map key type")?;
                let value = m.value.as_deref().ok_or("missing map value type")?;
                let k = self.convert(key, format!("({item}).key"), depth + 1)?;
                let v = self.convert(value, format!("({item}).value"), depth + 1)?;
                let entries = if self.names.len() == before {
                    format!("map_entries({path})")
                } else {
                    format!("list_transform(map_entries({path}), lambda {item}: struct_pack(key := {k}, value := {v}))")
                };
                format!("map_from_entries(list_sort({entries}))")
            }
            _ => return Ok(path),
        };
        check_len(sql.len())?;
        Ok(sql)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn int() -> Type {
        Type {
            kind: Some(ty::Kind::I32(Default::default())),
        }
    }

    fn row(types: Vec<Type>) -> Type {
        Type {
            kind: Some(ty::Kind::Struct(ty::Struct {
                types,
                ..Default::default()
            })),
        }
    }

    #[test]
    fn nested_names_are_scoped_quoted_and_consumed_before_siblings() {
        let types = [row(vec![int()]), int()];
        let names = ["a", "b\"c", "b\"c"].map(String::from);
        assert_eq!(
            source(&types, &names, "t0").unwrap(),
            [
                r#"CASE WHEN t0."a" IS NULL THEN NULL ELSE struct_pack(f0 := (t0."a")."b""c") END"#,
                r#"t0."b""c""#
            ]
        );
        assert_eq!(
            output(&types, &names).unwrap(),
            [
                r#"CASE WHEN c0 IS NULL THEN NULL ELSE struct_pack("b""c" := (c0).f0) END AS "a""#,
                r#"c1 AS "b""c""#
            ]
        );
    }

    #[test]
    fn lists_and_maps_visit_struct_keys_before_values() {
        let map = Type {
            kind: Some(ty::Kind::Map(Box::new(ty::Map {
                key: Some(Box::new(row(vec![int()]))),
                value: Some(Box::new(row(vec![int()]))),
                ..Default::default()
            }))),
        };
        let list = Type {
            kind: Some(ty::Kind::List(Box::new(ty::List {
                r#type: Some(Box::new(map)),
                ..Default::default()
            }))),
        };
        let names = ["items", "id", "score"].map(String::from);
        let sql = output(&[list], &names).unwrap().remove(0);
        assert!(sql.contains(r#""id" := ((__loom_item1).key).f0"#));
        assert!(sql.contains(r#""score" := ((__loom_item1).value).f0"#));
    }

    #[test]
    fn bound_repeated_paths_and_depth() {
        let mut t = int();
        for _ in 0..32 {
            t = row(vec![t]);
        }
        let names = vec![String::from("x"); 33];
        assert!(output(&[t], &names).unwrap_err().contains("nesting"));

        let mut names = vec!["x".repeat((4 << 20) / 128)];
        names.extend((0..128).map(|i| format!("child{i}")));
        let types = [row(vec![int(); 128])];
        assert!(source(&types, &names, "t0").unwrap_err().contains("budget"));
    }

    #[test]
    fn reject_incomplete_excess_or_ambiguous_nested_names() {
        let types = [row(vec![int(), int()])];
        for names in [
            vec!["a"],
            vec!["a", "b", "c", "d"],
            vec!["a", "b", "B"],
            vec!["a", "", "b"],
            vec!["a", "nul\0", "b"],
        ] {
            let names = names.into_iter().map(String::from).collect::<Vec<_>>();
            assert!(output(&types, &names).is_err());
            assert!(source(&types, &names, "t0").is_err());
        }
    }
}
