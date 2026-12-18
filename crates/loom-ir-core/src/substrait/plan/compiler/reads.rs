use super::*;
use crate::substrait::{BINDINGS, INDEXED, LEGACY_KERNEL, REQUIRED};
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
        let types = self.schema_types(schema)?;
        let fields = names::source(&types, &schema.names, alias)?;
        self.read_source(r, alias, schema, types, fields)
    }

    pub(super) fn schema(&self, schema: &NamedStruct) -> Result<Vec<Type>> {
        let types = self.schema_types(schema)?;
        names::source(&types, &schema.names, "t")?;
        Ok(types)
    }

    fn schema_types(&self, schema: &NamedStruct) -> Result<Vec<Type>> {
        let row = schema
            .r#struct
            .as_ref()
            .ok_or("missing base_schema.struct")?;
        if row.nullability != REQUIRED || row.type_variation_reference != 0 {
            return Err("expected required row struct".into());
        }
        check_width(row.types.len())?;
        row.types
            .iter()
            .map(|t| self.functions.resolve_type(t))
            .collect()
    }

    fn read_source(
        &mut self,
        r: &ReadRel,
        alias: &str,
        schema: &NamedStruct,
        types: Vec<Type>,
        fields: Vec<String>,
    ) -> Result<Query> {
        let mut q = match r.read_type.as_ref().ok_or("missing read type")? {
            ReadType::VirtualTable(v) => self.values(v, &types)?,
            other => {
                let source = match other {
                    ReadType::NamedTable(t) => {
                        if t.names.is_empty() {
                            return Err("missing catalog identifier".into());
                        }
                        self.require(Need::Table(t.names.clone()));
                        t.names
                            .iter()
                            .map(|n| ident(n))
                            .collect::<Result<Vec<_>>>()?
                            .join(".")
                    }
                    ReadType::LocalFiles(files) => self.local(files, schema)?,
                    ReadType::ExtensionTable(ext) => self.physical(schema, ext)?,
                    ReadType::IcebergTable(iceberg) => {
                        use read_rel::iceberg_table::{metadata_file_read::Snapshot, TableType};
                        let TableType::Direct(file) = iceberg
                            .table_type
                            .as_ref()
                            .ok_or("missing Iceberg metadata source")?;
                        if file.metadata_uri.trim().is_empty() || file.metadata_uri.contains('\0') {
                            return Err("invalid Iceberg metadata URI".into());
                        }
                        if matches!(&file.snapshot, Some(Snapshot::SnapshotId(id)) if id.trim().is_empty())
                        {
                            return Err("missing Iceberg snapshot ID".into());
                        }
                        // The metadata can reference further resources. A local
                        // path grant does not authorize those transitive reads.
                        self.require(Need::Iceberg);
                        String::new()
                    }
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
                if matches!(self.pass, Pass::Render(_)) {
                    fields.push(format!("CAST({} AS {})", x.sql, raw[i]));
                }
            }
            if matches!(self.pass, Pass::Check(_)) {
                continue;
            }
            if fields.is_empty() {
                fields.push("1".into())
            }
            let tuple = format!("({})", fields.join(","));
            bytes += tuple.len();
            check_len(bytes)?;
            rows.push(tuple);
        }
        if matches!(self.pass, Pass::Check(_)) {
            return Ok(Query::schema(types.to_vec()));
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
        Ok(Query::known(sql, types.to_vec()))
    }

    fn local(&mut self, files: &read_rel::LocalFiles, schema: &NamedStruct) -> Result<String> {
        if files.items.is_empty() {
            return Err("missing local file".into());
        }
        if files.items.len() != 1 {
            self.require(Need::MultipleFiles);
        }
        for f in &files.items {
            let uri = match f.path_type.as_ref().ok_or("missing file path")? {
                PathType::UriFile(uri) | PathType::UriPath(uri) => {
                    self.require(Need::File(Some(uri.clone())));
                    uri
                }
                PathType::UriFolder(uri) | PathType::UriPathGlob(uri) => {
                    self.require(Need::FolderOrGlob);
                    uri
                }
            };
            if uri.is_empty() || uri.contains('\0') {
                return Err("invalid file URI".into());
            }
            if f.start != 0 || f.length != 0 || f.partition_index != 0 {
                self.require(Need::FileSlice);
            }
            match f
                .file_format
                .as_ref()
                .ok_or("missing LocalFiles encoding")?
            {
                FileFormat::Parquet(_) => (),
                FileFormat::Text(t) => {
                    if t.field_delimiter.is_empty()
                        || t.max_line_size > 16 << 20
                        || [&t.field_delimiter, &t.quote, &t.escape]
                            .iter()
                            .any(|s| s.contains('\0'))
                        || t.value_treated_as_null
                            .as_ref()
                            .is_some_and(|s| s.contains('\0'))
                    {
                        return Err("invalid CSV options or line budget".into());
                    }
                }
                FileFormat::Extension(detail) => {
                    self.require(Need::Extension(any_url(Some(detail))?.to_owned()));
                }
                FileFormat::Orc(_) | FileFormat::Dwrf(_) | FileFormat::Arrow(_) => {
                    self.require(Need::FileEncoding);
                }
            }
        }
        // Validate the entire list, but render the schema at most once.
        let [file] = files.items.as_slice() else {
            return Ok(String::new());
        };
        let Pass::Render(renderer) = &mut self.pass else {
            return Ok(String::new());
        };
        let path = renderer.path()?;
        match &file.file_format {
            Some(FileFormat::Parquet(_)) => {
                Ok(format!("read_parquet({path},hive_partitioning=false)"))
            }
            Some(FileFormat::Text(t)) => {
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
            _ => Ok(String::new()), // capability recorded above
        }
    }

    fn physical(&mut self, schema: &NamedStruct, ext: &read_rel::ExtensionTable) -> Result<String> {
        let url = any_url(ext.detail.as_ref())?;
        if url == LEGACY_KERNEL {
            return Err("legacy_kernel".into());
        }
        if !matches!(
            url,
            INDEXED
                | "type.googleapis.com/loom.scan.v1.FixedWidthScan"
                | "type.googleapis.com/loom.scan.v1.DecodeScan"
                | super::super::DECODE_INPUT
                | super::super::RECORD_INPUT
        ) {
            self.require(Need::Extension(url.to_owned()));
            return Ok(String::new());
        }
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
        if url == INDEXED {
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
        if url == super::super::DECODE_INPUT {
            self.require(Need::Buffer);
        } else if url == super::super::RECORD_INPUT {
            self.require(Need::RecordBuffer);
        } else if url == "type.googleapis.com/loom.scan.v1.DecodeScan" {
            self.require(Need::PinnedDecode);
        } else {
            self.require(Need::File(None));
        }
        let bytes = leaf.encode_to_vec();
        let path = match &mut self.pass {
            Pass::Check(verify) => {
                verify(&bytes)?;
                return Ok(String::new());
            }
            Pass::Render(renderer) if url == super::super::DECODE_INPUT => {
                return renderer
                    .buffer
                    .take()
                    .ok_or_else(|| "missing decoded input".into());
            }
            Pass::Render(_) if url == super::super::RECORD_INPUT => {
                return Err("record input requires the portable interpreter".into());
            }
            Pass::Render(renderer) => renderer.path()?,
        };
        let hex = bytes.into_iter().fold(String::new(), |mut out, b| {
            use std::fmt::Write;
            write!(out, "{b:02x}").unwrap();
            out
        });
        Ok(format!(
            "system.main.loom_scan({path},substrait_bytes := system.main.from_hex('{hex}'))"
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
        Ok(Query::known(sql, vec![ty]))
    }
}
