//! Lower a bounded DuckDB SELECT to a typed, unprivileged Substrait Plan.

use prost::Message;
use sqlparser::ast::{
    BinaryOperator, Expr, JoinConstraint, JoinOperator, TableFactor, TableWithJoins,
};
use substrait_prost::{
    execution_behavior::VariableEvaluationMode,
    join_rel::JoinType,
    plan_rel,
    r#type::{Nullability, Struct},
    read_rel::{NamedTable, ReadType},
    rel::RelType,
    ExecutionBehavior, FilterRel, JoinRel, NamedStruct, Plan, PlanRel, ReadRel, Rel, RelRoot,
    Version,
};

mod expr;
mod parse;
mod project;
pub(crate) mod wire;

use wire::rel;

pub(super) struct Schema {
    pub(super) columns: Vec<(String, String, bool)>,
    pub(super) resolved: Option<[String; 3]>,
}
type Lookup<'a> = dyn FnMut(&str) -> Result<Schema> + 'a;
type Result<T> = std::result::Result<T, String>;

pub(crate) const MAX_COLUMNS: usize = 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Bool,
    I32,
    I64,
    F64,
    String,
}

struct Column {
    qualifier: String,
    name: String,
    kind: Kind,
    nullable: bool,
}

#[derive(Default)]
struct Builder {
    plan: Plan,
    // Left-to-right fields of all joined inputs, before SELECT projection.
    columns: Vec<Column>,
}

fn unnest(mut expr: &Expr) -> &Expr {
    while let Expr::Nested(inner) = expr {
        expr = inner;
    }
    expr
}

impl Builder {
    fn resolve(&self, expr: &Expr) -> Result<usize> {
        let (qualifier, name) = match unnest(expr) {
            Expr::Identifier(id) => (None, &id.value),
            Expr::CompoundIdentifier(ids) if ids.len() == 2 => (Some(&ids[0].value), &ids[1].value),
            _ => return Err("expected a column or table.column".into()),
        };
        let mut found = self.columns.iter().enumerate().filter(|(_, c)| {
            c.name.eq_ignore_ascii_case(name)
                && qualifier.is_none_or(|q| q.eq_ignore_ascii_case(&c.qualifier))
        });
        let (index, _) = found
            .next()
            .ok_or_else(|| format!("unknown column {expr}"))?;
        if found.next().is_some() {
            return Err(format!("ambiguous column {expr}"));
        }
        Ok(index)
    }

    fn read(&mut self, table: &TableFactor, lookup: &mut Lookup<'_>) -> Result<Rel> {
        let TableFactor::Table {
            name,
            alias,
            args: None,
            with_hints,
            version: None,
            with_ordinality: false,
            partitions,
            json_path: None,
            sample: None,
            index_hints,
        } = table
        else {
            return Err("expected a named base table".into());
        };
        if !with_hints.is_empty()
            || !partitions.is_empty()
            || !index_hints.is_empty()
            || alias.as_ref().is_some_and(|a| !a.columns.is_empty())
            || !(1..=2).contains(&name.0.len())
        {
            return Err("expected [schema.]table [AS alias]".into());
        }
        let mut names = vec![];
        for part in &name.0 {
            let identifier = part.as_ident().ok_or("expected a table identifier")?;
            let id = &identifier.value;
            // A quoted identifier containing a dot must never consume a
            // schema.table grant. Reject file/glob names before lookup too.
            if id.is_empty()
                || !matches!(identifier.quote_style, None | Some('"'))
                || id.contains(['.', '/', '\\', ':', '*', '?', '[', ']'])
                || id.to_ascii_lowercase().starts_with("__loom_")
            {
                return Err("unsupported table identifier".into());
            }
            names.push(id.clone());
        }
        let qualifier = alias
            .as_ref()
            .map_or(&names[names.len() - 1], |a| &a.name.value);
        if qualifier.is_empty()
            || qualifier.len() > 256
            || self
                .columns
                .iter()
                .any(|c| c.qualifier.eq_ignore_ascii_case(qualifier))
        {
            return Err("empty, long or duplicate table alias".into());
        }
        let Schema {
            columns: schema,
            resolved,
        } = lookup(&names.join("."))?;
        if schema.is_empty() || self.columns.len() + schema.len() > MAX_COLUMNS {
            return Err("expected 1..1024 input columns in total".into());
        }
        let mut fields = vec![];
        let mut types = vec![];
        for (name, ty, nullable) in schema {
            if name.is_empty() || name.len() > 256 {
                return Err("empty or long column name".into());
            }
            let kind = Kind::from_catalog(&ty)?;
            types.push(kind.ty(nullable));
            fields.push(name.clone());
            self.columns.push(Column {
                name,
                kind,
                nullable,
                qualifier: qualifier.clone(),
            });
        }
        Ok(rel(RelType::Read(Box::new(ReadRel {
            base_schema: Some(NamedStruct {
                names: fields,
                r#struct: Some(Struct {
                    types,
                    nullability: Nullability::Required as i32,
                    ..Default::default()
                }),
            }),
            read_type: Some(ReadType::NamedTable(NamedTable {
                names: resolved.map_or(names, Vec::from),
                ..Default::default()
            })),
            ..Default::default()
        }))))
    }

    fn source(&mut self, from: &TableWithJoins, lookup: &mut Lookup<'_>) -> Result<Rel> {
        let mut input = self.read(&from.relation, lookup)?;
        for join in &from.joins {
            let condition = match &join.join_operator {
                JoinOperator::Join(JoinConstraint::On(e))
                | JoinOperator::Inner(JoinConstraint::On(e))
                    if !join.global =>
                {
                    e
                }
                _ => return Err("expected an inner JOIN ... ON".into()),
            };
            let Expr::BinaryOp {
                left,
                op: BinaryOperator::Eq,
                right,
            } = unnest(condition)
            else {
                return Err("expected a column equality for JOIN".into());
            };
            let split = self.columns.len();
            let other = self.read(&join.relation, lookup)?;
            if (self.resolve(left)? < split) == (self.resolve(right)? < split) {
                return Err("JOIN must compare a column from each side".into());
            }
            input = rel(RelType::Join(Box::new(JoinRel {
                left: Some(Box::new(input)),
                right: Some(Box::new(other)),
                r#type: JoinType::Inner as i32,
                expression: Some(Box::new(self.scalar(condition, 0)?.node)),
                ..Default::default()
            })));
        }
        Ok(input)
    }
}

pub(super) fn compile(sql: &str, lookup: &mut Lookup<'_>) -> Result<Vec<u8>> {
    let query = parse::query(sql)?;
    let select = parse::select(&query)?;
    let mut builder = Builder::default();
    let mut input = builder.source(&select.from[0], lookup)?;
    if let Some(expr) = &select.selection {
        let predicate = builder.scalar(expr, 0)?;
        if predicate.kind != Kind::Bool {
            return Err("WHERE requires a boolean".into());
        }
        input = rel(RelType::Filter(Box::new(FilterRel {
            input: Some(Box::new(input)),
            condition: Some(Box::new(predicate.node)),
            ..Default::default()
        })));
    }
    let (mut input, outputs) = builder.project(input, select)?;
    if let Some(order) = &query.order_by {
        input = builder.order(input, order, &outputs)?;
    }
    if let Some(limit) = &query.limit_clause {
        input = project::fetch(input, limit)?;
    }
    let root = RelRoot {
        input: Some(input),
        names: outputs.into_iter().map(|o| o.name).collect(),
    };
    let plan = Plan {
        version: Some(Version {
            minor_number: 110,
            producer: "loom".into(),
            ..Default::default()
        }),
        relations: vec![PlanRel {
            rel_type: Some(plan_rel::RelType::Root(root)),
            ..Default::default()
        }],
        execution_behavior: Some(ExecutionBehavior {
            variable_eval_mode: VariableEvaluationMode::PerPlan as i32,
        }),
        ..builder.plan
    };
    if plan.encoded_len() > super::LOOM_PLAN_MAX_BYTES {
        return Err("generated plan exceeds 1 MiB".into());
    }
    Ok(plan.encode_to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_ffi::plan::validate_plan;

    fn catalog(name: &str) -> Result<Schema> {
        let fields = match name {
            "orders" | "main.orders" => &[
                ("customer", "INTEGER", false),
                ("amount", "INTEGER", true),
                ("paid", "BOOLEAN", false),
            ][..],
            "customers" => &[("id", "INTEGER", false), ("region", "VARCHAR", false)],
            "prices" => &[("id", "BIGINT", false), ("price", "DOUBLE", true)],
            _ => return Err(format!("no access to {name}")),
        };
        Ok(Schema {
            columns: fields
                .iter()
                .map(|&(n, t, b)| (n.into(), t.into(), b))
                .collect(),
            resolved: None,
        })
    }

    fn check(sql: &str, names: &[&str], tables: &[&str]) -> String {
        let bytes = compile(sql, &mut catalog).unwrap();
        let plan = Plan::decode(bytes.as_slice()).unwrap();
        let Some(plan_rel::RelType::Root(root)) = &plan.relations[0].rel_type else {
            panic!("expected a root")
        };
        assert_eq!(root.names, names);
        let checked = validate_plan(&bytes, 0).unwrap();
        checked.check_capabilities().unwrap();
        let grants: Vec<_> = tables.iter().map(|&t| t.to_owned()).collect();
        for i in 0..grants.len() {
            let mut partial = grants.clone();
            partial.remove(i);
            assert!(checked.authorize(&partial, None).is_err());
        }
        checked.bind(&grants, None).unwrap()
    }

    #[test]
    fn star_and_nullable_filter_preserve_catalog_order() {
        check(
            "SELECT * FROM orders WHERE amount > 100;",
            &["customer", "amount", "paid"],
            &["orders"],
        );
        check(
            "SELECT o.amount * 2 AS price FROM main.orders AS o WHERE paid AND amount IS NOT NULL",
            &["price"],
            &["main.orders"],
        );
    }

    #[test]
    fn join_group_sort_and_fetch() {
        let sql = "SELECT c.region AS area, count(*) AS buyers FROM orders o
                   JOIN customers c ON c.id = o.customer WHERE o.paid
                   GROUP BY c.region ORDER BY buyers DESC, c.region LIMIT 3";
        let bound = check(sql, &["area", "buyers"], &["orders", "customers"]);
        assert!(bound.contains("GROUP BY") && bound.contains("DESC NULLS LAST"));
        check(
            "SELECT count(DISTINCT o.customer) AS buyers, c.region,
                    sum(o.amount * 2)::BIGINT AS revenue
             FROM orders o INNER JOIN customers c ON o.customer = c.id
             WHERE NOT o.paid OR c.region <> 'O''Hara'
             GROUP BY c.region ORDER BY revenue DESC NULLS FIRST, region LIMIT 3 OFFSET 1",
            &["buyers", "region", "revenue"],
            &["orders", "customers"],
        );
    }

    #[test]
    fn aggregate_types_and_names_match_duckdb() {
        check(
            r#"SELECT count(*), count("amount"), min(amount), max(customer),
                      CAST(sum(amount) AS BIGINT) AS total FROM orders"#,
            &[
                "count_star()",
                "count(amount)",
                "min(amount)",
                "max(customer)",
                "total",
            ],
            &["orders"],
        );
        check(
            "SELECT avg(price), sum(price) FROM prices WHERE id > 1 AND price >= -2",
            &["avg(price)", "sum(price)"],
            &["prices"],
        );
    }

    #[test]
    fn bound_table_and_identifier_checks() {
        check(
            r#"SELECT O.*, o.Amount - 1 AS "net amount" FROM "orders" o WHERE ((((((((paid))))))))"#,
            &["customer", "amount", "paid", "net amount"],
            &["orders"],
        );
        for source in [
            r#""main.orders""#,
            "'orders'",
            "read_csv('orders')",
            "__loom_private",
        ] {
            let sql = format!("SELECT * FROM {source}");
            assert!(compile(&sql, &mut |_| panic!("unexpected lookup for {source}")).is_err());
        }
        assert!(compile("SELECT * FROM orders", &mut |_| Ok(Schema {
            columns: vec![("x".into(), "BLOB".into(), false)],
            resolved: None,
        }))
        .is_err());
    }

    #[test]
    fn rejects_unsupported_or_ambiguous_semantics() {
        for sql in [
            "DELETE FROM orders",
            "SELECT * FROM orders; SELECT * FROM customers",
            "SELECT * FROM orders WHERE amount",
            "SELECT * FROM orders WHERE amount = '20'",
            "SELECT sum(amount) FROM orders",
            "SELECT avg(amount) FROM orders",
            "SELECT count(*) OVER () AS n FROM orders",
            "SELECT * FROM orders LIMIT -1",
            "SELECT amount, paid AS Amount FROM orders",
            "SELECT * FROM orders o JOIN customers c ON o.customer = o.amount",
            "SELECT * FROM orders o LEFT JOIN customers c ON o.customer = c.id",
            "SELECT * FROM orders o JOIN orders p ON o.customer=p.customer WHERE paid",
            "SELECT missing FROM orders",
            "SELECT count(*) AS n, amount FROM orders",
            "SELECT DISTINCT amount FROM orders",
            "SELECT * EXCLUDE (amount) FROM orders",
            "SELECT paid FROM orders GROUP BY paid HAVING paid",
            "SELECT * FROM orders LIMIT 5 PERCENT",
            "SELECT evil(amount) AS x FROM orders",
            "SELECT count(*) FILTER (WHERE paid) AS n FROM orders",
            "SELECT * FROM (SELECT * FROM orders) t",
            "SELECT * FROM read_csv('orders')",
        ] {
            assert!(compile(sql, &mut catalog).is_err(), "{sql}");
        }
    }

    #[test]
    fn rejects_excessive_work_before_catalog_lookup() {
        for expr in [
            format!("{}paid{}", "(".repeat(200), ")".repeat(200)),
            format!("{}paid", "NOT ".repeat(100)),
            format!("{}paid", "paid OR ".repeat(512)),
        ] {
            let sql = format!("SELECT * FROM orders WHERE {expr}");
            assert!(compile(&sql, &mut |_| panic!("unexpected lookup")).is_err());
        }
    }
}
