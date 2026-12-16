use super::*;
use crate::substrait::{BINDINGS, INDEXED, KERNEL, REQUIRED};
use prost::Message;
use read_rel::{
    local_files::file_or_files::{FileFormat, PathType},
    ReadType,
};

impl Planner<'_> {
    pub(super) fn read(&mut self, r: &ReadRel, alias: &str) -> Result<Query> {
        let schema = r
            .base_schema
            .as_ref()
            .ok_or("missing ReadRel.base_schema")?;
        let row = schema
            .r#struct
            .as_ref()
            .ok_or("missing base_schema.struct")?;
        if row.nullability != REQUIRED || row.type_variation_reference != 0 {
            return Err("expected required row struct".into());
        }
        check_width(row.types.len())?;
        let types = row
            .types
            .iter()
            .map(|t| self.functions.resolve_type(t))
            .collect::<Result<Vec<_>>>()?;
        let fields = names::source(&types, &schema.names, alias)?;
        let mut q = match r.read_type.as_ref().ok_or("missing read type")? {
            ReadType::VirtualTable(v) => self.values(v, &types)?,
            other => {
                let source = match other {
                    ReadType::NamedTable(t) => {
                        if t.names.is_empty()
                            || t.names.len() > 3
                            || t.names.iter().any(|n| {
                                n.is_empty()
                                    || n.contains(['.', '/', '\\', ':', '*', '?', '[', ']'])
                                    || n.to_ascii_lowercase().starts_with("__loom_")
                            })
                        {
                            return Err("invalid catalog identifier".into());
                        }
                        let name = t.names.join(".");
                        if !self.tables.contains(&name) {
                            return Err("denied: named table not granted in tables".into());
                        }
                        t.names
                            .iter()
                            .map(|n| ident(n))
                            .collect::<Result<Vec<_>>>()?
                            .join(".")
                    }
                    ReadType::LocalFiles(files) => self.local(files, schema)?,
                    ReadType::ExtensionTable(ext) => self.physical(schema, ext)?,
                    ReadType::IcebergTable(_) => return Err("unsupported Iceberg catalog".into()),
                    ReadType::VirtualTable(_) => unreachable!(),
                };
                let mut cols = Vec::new();
                for (field, ty) in fields.iter().zip(&types) {
                    let expected = expr::sql_type(ty)?;
                    let check = if expr::nullable(ty)? {
                        String::new()
                    } else {
                        format!(" OR {field} IS NULL")
                    };
                    // Bind actual host columns by name. Do not silently coerce a stale schema.
                    let sql = format!(
                        "CASE WHEN typeof({field}) <> typeof(NULL::{expected}){check} \
                         THEN error('Substrait source schema mismatch') ELSE {field} END"
                    );
                    cols.push(Expr {
                        sql,
                        ty: ty.clone(),
                    });
                }
                Query::select(cols, format!("FROM {source} AS {alias}"))?
            }
        };
        let cols = q.cols(alias);
        if let Some(filter) = &r.best_effort_filter {
            // The hint can be dropped, but must still be a valid predicate.
            boolean(self.eval(filter, &cols, &r.common)?)?;
        }
        if let Some(filter) = &r.filter {
            let predicate = boolean(self.eval(filter, &cols, &r.common)?)?;
            q.sql = format!("SELECT * FROM ({}) {alias} WHERE {predicate}", q.sql);
        }
        if let Some(mask) = &r.projection {
            let items = &mask
                .select
                .as_ref()
                .ok_or("missing read mask")?
                .struct_items;
            check_width(items.len())?;
            let mut projection = vec![];
            for item in items {
                if item.child.is_some() {
                    return Err("unsupported nested mask".into());
                }
                projection.push(
                    cols.get(item.field as usize)
                        .ok_or("invalid mask field")?
                        .clone(),
                );
            }
            q = Query::select(projection, format!("FROM ({}) {alias}", q.sql))?;
        }
        Ok(q)
    }

    fn values(&self, t: &read_rel::VirtualTable, types: &[Type]) -> Result<Query> {
        let mut rows = Vec::new();
        let mut bytes = 0;
        let raw = types
            .iter()
            .map(expr::sql_type)
            .collect::<Result<Vec<_>>>()?;
        for row in &t.expressions {
            if row.fields.len() != types.len() {
                return Err("virtual row width mismatch".into());
            }
            let mut fields = vec![];
            for (i, e) in row.fields.iter().enumerate() {
                let x = self.functions.expr(e, &[])?;
                same_type(&x.ty, &types[i])?;
                if expr::nullable(&x.ty)? && !expr::nullable(&types[i])? {
                    return Err("nullable value in required field".into());
                }
                fields.push(format!("CAST({} AS {})", x.sql, raw[i]));
            }
            if fields.is_empty() {
                fields.push("1".into())
            }
            let tuple = format!("({})", fields.join(","));
            bytes += tuple.len();
            check_len(bytes)?;
            rows.push(tuple);
        }
        let sql = if rows.is_empty() {
            let cols = types
                .iter()
                .zip(&raw)
                .map(|(t, s)| Expr {
                    sql: format!("NULL::{s}"),
                    ty: t.clone(),
                })
                .collect();
            return Query::select(cols, "WHERE FALSE".into());
        } else {
            let names = (0..types.len().max(1))
                .map(|i| format!("c{i}"))
                .collect::<Vec<_>>()
                .join(",");
            format!("SELECT * FROM (VALUES {}) AS v({names})", rows.join(","))
        };
        Ok(Query {
            sql,
            types: types.to_vec(),
        })
    }

    fn file(&self) -> Result<&str> {
        let path = self
            .input
            .ok_or("denied: file read requires explicit input")?;
        if path.is_empty() || path.contains(['\0', '*', '?', '[', ']']) || path.contains("://") {
            return Err("denied: expected a single local input path".into());
        }
        Ok(path)
    }

    fn local(&self, files: &read_rel::LocalFiles, schema: &NamedStruct) -> Result<String> {
        let path = self.file()?;
        let [f] = files.items.as_slice() else {
            return Err("expected one granted local file".into());
        };
        let Some(PathType::UriFile(uri) | PathType::UriPath(uri)) = &f.path_type else {
            return Err("denied: folder or glob".into());
        };
        if uri != path && !(path.starts_with('/') && uri == &format!("file://{path}")) {
            return Err("denied: URI differs from granted input".into());
        }
        if f.start != 0 || f.length != 0 || f.partition_index != 0 {
            return Err("unsupported file slice or partition".into());
        }
        let path = quote(path)?;
        match &f.file_format {
            Some(FileFormat::Parquet(_)) => {
                Ok(format!("read_parquet({path},hive_partitioning=false)"))
            }
            Some(FileFormat::Text(t)) => {
                if t.field_delimiter.is_empty() || t.max_line_size > 16 << 20 {
                    return Err("invalid CSV delimiter or line budget".into());
                }
                let columns = schema
                    .names
                    .iter()
                    .map(|n| Ok(format!("{}:'VARCHAR'", quote(n)?)))
                    .collect::<Result<Vec<_>>>()?
                    .join(",");
                let nulls = match &t.value_treated_as_null {
                    Some(s) => format!("nullstr={}", quote(s)?),
                    None => format!(
                        "force_not_null=[{}]",
                        schema
                            .names
                            .iter()
                            .map(|n| quote(n))
                            .collect::<Result<Vec<_>>>()?
                            .join(",")
                    ),
                };
                let max_line_size = if t.max_line_size == 0 {
                    2_000_000
                } else {
                    t.max_line_size
                };
                Ok(format!(
                    "read_csv({path},columns={{{columns}}},auto_detect=false,header=false,\
                     delim={},quote={},escape={},skip={},max_line_size={max_line_size},{nulls})",
                    quote(&t.field_delimiter)?,
                    quote(&t.quote)?,
                    quote(&t.escape)?,
                    t.header_lines_to_skip
                ))
            }
            _ => Err("unsupported LocalFiles encoding".into()),
        }
    }

    fn physical(&mut self, schema: &NamedStruct, ext: &read_rel::ExtensionTable) -> Result<String> {
        if schema.names.len() != schema.r#struct.as_ref().unwrap().types.len() {
            return Err("unsupported nested struct in physical schema".into());
        }
        let detail = ext
            .detail
            .as_ref()
            .ok_or("missing extension_table.detail")?;
        let mut leaf = crate::substrait::read_plan(
            schema
                .names
                .iter()
                .cloned()
                .zip(schema.r#struct.as_ref().unwrap().types.iter().cloned()),
            detail.value.clone(),
            self.plan.version.as_ref().unwrap().producer.clone(),
            &detail.type_url,
        );
        match detail.type_url.as_str() {
            INDEXED | KERNEL => {
                let binding = self
                    .plan
                    .advanced_extensions
                    .as_ref()
                    .and_then(|x| x.enhancement.clone())
                    .ok_or("physical read requires Bindings")?;
                leaf.advanced_extensions = Some(extensions::AdvancedExtension {
                    enhancement: Some(binding),
                    optimization: vec![],
                });
                leaf.expected_type_urls.push(BINDINGS.into());
                self.bound_reads += 1;
            }
            "type.googleapis.com/loom.scan.v1.FixedWidthScan"
            | "type.googleapis.com/loom.scan.v1.DecodeScan" => (),
            _ => return Err("unsupported extension table".into()),
        }
        // Reuse loom_scan's verifier, file checks, and JIT. It receives exactly
        // the original physical leaf, without the outer relational operators.
        let bytes = leaf.encode_to_vec();
        (self.verify_leaf)(&bytes)?;
        let hex = bytes.into_iter().fold(String::new(), |mut out, b| {
            use std::fmt::Write;
            write!(out, "{b:02x}").unwrap();
            out
        });
        Ok(format!(
            "system.main.loom_scan({},substrait_bytes := system.main.from_hex('{hex}'))",
            quote(self.file()?)?
        ))
    }
}

impl Planner<'_> {
    pub(super) fn series(&mut self, t: &TableFunctionRel) -> Result<Query> {
        let f = t.function.as_ref().ok_or("missing table function")?;
        if !f.options.is_empty() || f.arguments.len() != 3 {
            return Err("generate_series requires three arguments and no options".into());
        }
        let (field, cast) = match self.functions.anchor(f.function_reference)? {
            ("table", "generate_series", "i32_i32_i32") => (
                ty::Kind::I32(ty::I32 {
                    nullability: REQUIRED,
                    ..Default::default()
                }),
                "INTEGER",
            ),
            ("table", "generate_series", "i64_i64_i64") => (
                ty::Kind::I64(ty::I64 {
                    nullability: REQUIRED,
                    ..Default::default()
                }),
                "BIGINT",
            ),
            _ => return Err("unsupported table function signature".into()),
        };
        let ty = Type { kind: Some(field) };
        let schema = f.schema.as_ref().ok_or("missing table function schema")?;
        if schema.nullability != REQUIRED
            || schema.type_variation_reference != 0
            || schema.types.len() != 1
            || self.functions.resolve_type(&schema.types[0])? != ty
        {
            return Err("table function result schema mismatch".into());
        }
        let mut args = vec![];
        for arg in &f.arguments {
            let Some(function_argument::ArgType::Value(e)) = &arg.arg_type else {
                return Err("expected integer argument".into());
            };
            let value = self.eval(e, &[], &t.common)?;
            same_type(&value.ty, &ty)?;
            args.push(value.sql);
        }
        let sql = format!(
            "SELECT CAST(v AS {cast}) AS c0 FROM system.main.generate_series({}) AS g(v)",
            args.join(",")
        );
        Ok(Query {
            sql,
            types: vec![ty],
        })
    }
}
