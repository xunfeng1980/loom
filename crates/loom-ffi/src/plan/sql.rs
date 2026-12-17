//! Lower a bounded DuckDB SELECT to a typed, unprivileged Substrait Plan.

type Schema = Vec<(String, String, bool)>;
type Result<T> = std::result::Result<T, String>;

pub(super) fn compile(
    _sql: &str,
    _lookup: &mut dyn FnMut(&str) -> Result<Schema>,
) -> Result<Vec<u8>> {
    Err("SQL lowering not yet implemented".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_substrait_scan::validate_plan;
    use prost::Message;
    use substrait_prost::{plan_rel::RelType, Plan};

    fn catalog(name: &str) -> Result<Schema> {
        let fields = match name {
            "orders" | "main.orders" => &[
                ("customer", "INTEGER", false),
                ("amount", "INTEGER", true),
                ("paid", "BOOLEAN", false),
            ][..],
            "customers" => &[("id", "INTEGER", false), ("region", "VARCHAR", false)],
            _ => return Err(format!("no access to {name}")),
        };
        Ok(fields.iter().map(|&(n, t, b)| (n.into(), t.into(), b)).collect())
    }

    fn check(sql: &str, names: &[&str], tables: &[&str]) -> String {
        let bytes = compile(sql, &mut catalog).unwrap();
        let plan = Plan::decode(bytes.as_slice()).unwrap();
        let Some(RelType::Root(root)) = &plan.relations[0].rel_type else {
            panic!("expected a root")
        };
        assert_eq!(root.names, names);
        let checked = validate_plan(&bytes, 0).unwrap();
        checked.check_capabilities().unwrap();
        let grants: Vec<_> = tables.iter().map(|&t| t.to_owned()).collect();
        assert!(checked.authorize(&grants[1..], None).is_err());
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
    }

    #[test]
    fn rejects_unsupported_or_ambiguous_semantics() {
        for sql in [
            "DELETE FROM orders",
            "SELECT * FROM orders; SELECT * FROM customers",
            "SELECT * FROM orders WHERE amount",
            "SELECT * FROM orders WHERE amount = '20'",
            "SELECT * FROM orders o JOIN orders p ON o.customer=p.customer WHERE paid",
            "SELECT missing FROM orders",
            "SELECT count(*) AS n, amount FROM orders",
            "SELECT DISTINCT amount FROM orders",
            "SELECT * EXCLUDE (amount) FROM orders",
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
