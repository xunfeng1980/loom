//! Compile a sequence of BIGINT projections into one L2S1 transition.
//! State, event, action and limits are host bindings, never SQL side effects.
use crate::{
    expr::*,
    frontend::{self, Table},
};
use anyhow::{bail, ensure, Result};
use prost::Message;
use sqlparser::{
    ast::{Expr, SelectItem, Statement, UnaryOperator},
    dialect::AnsiDialect,
    keywords::Keyword,
    parser::Parser,
    tokenizer::{Token, Tokenizer},
};
use std::collections::HashMap;
use substrait_prost::{
    expression::literal::LiteralType, rel::RelType, Expression, Plan, ProjectRel, Rel,
};

struct Definition {
    params: Columns,
    body: Expr,
}

fn label(s: &str) -> Result<String> {
    ensure!(
        !s.is_empty()
            && s.len() <= 64
            && s.bytes().enumerate().all(|(i, c)| c.is_ascii_alphabetic()
                || c == b'_'
                || (i > 0 && c.is_ascii_digit())),
        "expected a simple transition identifier"
    );
    Ok(s.to_ascii_lowercase())
}

fn fields(cols: &Columns) -> Vec<(Expression, bool)> {
    (0..cols.len()).map(|i| (field(i), false)).collect()
}

fn bind(
    plan: &mut Plan,
    columns: &Columns,
    args: &mut [(Expression, bool)],
    expr: &Expr,
) -> Result<Expression> {
    let (value, ty) = Binder {
        plan,
        columns,
        transition: Some(TransitionBindings {
            arguments: args,
            remaining: 16,
        }),
    }
    .scalar(expr, 0)?;
    ensure!(
        ty.kind == K::I64 && !ty.nullable,
        "transition results must be required BIGINT"
    );
    Ok(value)
}

fn declaration(p: &mut Parser<'_>) -> Result<(String, Definition)> {
    p.expect_keyword(Keyword::FUNCTION)?;
    let name = label(&ident(&p.parse_identifier()?)?)?;
    ensure!(
        !matches!(name.as_str(), "least" | "greatest"),
        "reserved function name"
    );
    p.expect_token(&Token::LParen)?;
    let mut params = vec![];
    loop {
        let param = label(&ident(&p.parse_identifier()?)?)?;
        p.expect_keyword(Keyword::BIGINT)?;
        params.push(Column::new(param, K::I64.ty(false)));
        if !p.consume_token(&Token::Comma) {
            break;
        }
    }
    frontend::check_columns(&params, 16)?;
    p.expect_token(&Token::RParen)?;
    p.expect_keyword(Keyword::AS)?;
    let body = p.parse_expr()?;
    p.expect_keyword(Keyword::USING)?;
    ensure!(
        ident(&p.parse_identifier()?)? == "loom",
        "expected USING LOOM"
    );

    // Check even definitions that are never invoked. Local bodies cannot call
    // one another, so no recursion or exponential substitution is possible.
    let mut args = fields(&params);
    bind(&mut Plan::default(), &params, &mut args, &body)?;
    ensure!(
        args.iter().all(|(_, used)| *used),
        "unused parameter in {name}"
    );
    Ok((name, Definition { params, body }))
}

fn lower(
    plan: &mut Plan,
    cols: &Columns,
    defs: &HashMap<String, Definition>,
    expr: &Expr,
) -> Result<Expression> {
    let mut scope = fields(cols);
    if let Expr::Function(f) = expr {
        let (name, args) = call(f)?;
        if let Some(def) = defs.get(&name) {
            ensure!(args.len() == def.params.len(), "wrong arity for {name}");
            // Duplicating a formal never duplicates a checked/fallible computation.
            let mut values = vec![];
            for x in args {
                ensure!(
                    matches!(
                        x,
                        Expr::Identifier(_)
                            | Expr::Value(_)
                            | Expr::UnaryOp {
                                op: UnaryOperator::Minus,
                                ..
                            }
                    ),
                    "bind computed arguments in a previous SELECT"
                );
                values.push((bind(plan, cols, &mut scope, x)?, false));
            }
            return bind(plan, &def.params, &mut values, &def.body);
        }
    }
    bind(plan, cols, &mut scope, expr)
}

fn project(
    plan: &mut Plan,
    table: Table,
    defs: &HashMap<String, Definition>,
    p: &mut Parser<'_>,
) -> Result<Table> {
    let Statement::Query(q) = p.parse_statement()? else {
        bail!("expected a transition SELECT")
    };
    frontend::modifiers(&q, false)?;
    let s = frontend::select(&q.body, false)?;
    let [from] = s.from.as_slice() else {
        bail!("expected FROM step")
    };
    ensure!(
        q.with.is_none()
            && s.selection.is_none()
            && from.joins.is_empty()
            && frontend::table_name(&from.relation)? == "step",
        "expected projection over step only"
    );
    ensure!(s.projection.len() <= 16, "too many transition outputs");
    let mut columns = vec![];
    let mut expressions = vec![];
    for item in &s.projection {
        let (x, id) = match item {
            SelectItem::ExprWithAlias { expr, alias } => (expr, alias),
            SelectItem::UnnamedExpr(x @ Expr::Identifier(id)) => (x, id),
            _ => bail!("expected a field or aliased expression"),
        };
        columns.push(Column::new(label(&ident(id)?)?, K::I64.ty(false)));
        expressions.push(lower(plan, &table.columns, defs, x)?);
    }
    frontend::check_columns(&columns, 16)?;
    let offset = table.columns.len() as i32;
    let rel = Rel {
        rel_type: Some(RelType::Project(Box::new(ProjectRel {
            input: Some(Box::new(table.rel)),
            common: frontend::emit((offset..offset + columns.len() as i32).collect()),
            expressions,
            ..Default::default()
        }))),
    };
    Ok(Table { rel, columns })
}

/// Declare local `CREATE FUNCTION ... USING LOOM` expressions, then write one
/// or more `SELECT ... FROM step` statements. Each sees only its predecessor.
pub fn compile(sql: &str, inputs: &[&str]) -> Result<Vec<u8>> {
    ensure!(
        (2..=32).contains(&inputs.len()),
        "expected 2..32 transition inputs"
    );
    ensure!(
        sql.len() <= crate::MAX_SQL && !sql.contains('\0'),
        "invalid SQL size or NUL byte"
    );
    let names = inputs.iter().map(|n| label(n)).collect::<Result<_>>()?;
    let row = vec![(lit(LiteralType::I64(0)), K::I64.ty(false)); inputs.len()];
    let mut table = frontend::bounded_values(names, vec![row], 32)?;
    let mut plan = frontend::new_plan();
    let mut defs = HashMap::new();
    let mut stages = 0;
    let dialect = AnsiDialect {};
    let tokens = Tokenizer::new(&dialect, sql).tokenize()?;
    for stmt in tokens.split(|t| *t == Token::SemiColon) {
        let mut parser = Parser::new(&dialect)
            .with_recursion_limit(32)
            .with_tokens(stmt.to_vec());
        if parser.peek_token().token == Token::EOF {
            continue;
        }
        ensure!(stmt.len() <= 1024, "statement token budget exceeded");
        if parser.parse_keyword(Keyword::CREATE) {
            ensure!(
                stages == 0 && defs.len() < 32,
                "expected at most 32 leading declarations"
            );
            let (name, def) = declaration(&mut parser)?;
            ensure!(defs.insert(name, def).is_none(), "duplicate function");
        } else {
            stages += 1;
            ensure!(stages <= 24, "too many transition stages");
            table = project(&mut plan, table, &defs, &mut parser)?;
            ensure!(
                table.rel.encoded_len() <= 65536,
                "transition plan too large"
            );
        }
        ensure!(
            parser.peek_token().token == Token::EOF,
            "trailing tokens in transition statement"
        );
    }
    ensure!(stages > 0, "missing transition SELECT");
    ensure!(
        table.columns.len() >= 2,
        "expected state and action outputs"
    );
    let bytes = frontend::root(plan, table).encode_to_vec();
    ensure!(bytes.len() <= 65536, "transition plan too large");
    loom_decode::validate_plan(&bytes, 0).map_err(anyhow::Error::msg)?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tcp_is_one_plan_with_six_projections() {
        let sql = concat!(
            include_str!("../../../scripts/tcp/rules.sql"),
            "\n",
            include_str!("../../../scripts/tcp/transition.sql")
        );
        let bytes = compile(
            sql,
            &[
                "phase", "cn", "sn", "src", "dst", "hdr", "flags", "seq_no", "ack_no", "n",
            ],
        )
        .unwrap();
        loom_runtime::Program::load(&bytes).unwrap();
        let plan = Plan::decode(bytes.as_slice()).unwrap();
        assert_eq!(plan.relations.len(), 1);
        let Some(substrait_prost::plan_rel::RelType::Root(root)) = &plan.relations[0].rel_type
        else {
            panic!("not a rooted plan")
        };
        assert_eq!(
            root.names,
            [
                "next_phase",
                "new_cn",
                "new_sn",
                "action",
                "reply_seq",
                "reply_count",
                "flag_one",
                "flag_two",
                "echo_bytes"
            ]
        );
        let mut rel = root.input.as_ref().unwrap();
        for _ in 0..6 {
            let Some(RelType::Project(p)) = &rel.rel_type else {
                panic!("expected projection")
            };
            rel = p.input.as_ref().unwrap();
        }
        assert!(matches!(rel.rel_type, Some(RelType::Read(_))));
    }

    #[test]
    fn invalid_declarations_and_unreachable_expressions_fail_closed() {
        let invalid = [
            "CREATE FUNCTION f(x BIGINT) AS f(x) USING LOOM; SELECT x,y FROM step",
            "CREATE FUNCTION f(x BIGINT) AS missing USING LOOM; SELECT x,y FROM step",
            "CREATE FUNCTION f(x BIGINT, y BIGINT) AS x USING LOOM; SELECT x,y FROM step",
            "CREATE FUNCTION f(x BIGINT) AS x USING LOOM; SELECT f(x+1) AS v,y FROM step",
            "CREATE FUNCTION f(x BIGINT) AS x USING LOOM; SELECT f(x,x) AS v,y FROM step",
            "CREATE FUNCTION f(x BIGINT) AS x USING LOOM; SELECT f(x) AS v,y FROM step WHERE false",
            "SELECT CASE WHEN x=0 THEN 1 ELSE random() END AS v,y FROM step",
            "SELECT CASE WHEN x>0 THEN 1 END AS v,y FROM step",
            "SELECT NULL AS x,y FROM step",
            "SELECT 2.2 AS x,y FROM step",
            "SELECT x AS a FROM step; SELECT x,y FROM step",
            "SELECT x,y FROM elsewhere",
            "SELECT * FROM step",
            "SELECT x,x FROM step",
            "SELECT x,y FROM step ORDER BY x",
            "SELECT x,y FROM step LIMIT 1",
            "SELECT x,y FROM step; DELETE FROM step",
        ];
        for sql in invalid {
            assert!(compile(sql, &["x", "y"]).is_err(), "accepted {sql}");
        }
    }

    #[test]
    fn depth_and_input_limits() {
        let sql = "SELECT x, y FROM step;";
        let inputs = &["x", "y"];
        assert!(compile(&sql.repeat(25), inputs).is_err());
        assert!(compile("SELECT x FROM step", inputs).is_err());
        assert!(compile("SELECT x, 0 AS action FROM step", &["x"]).is_err());
        assert!(compile(sql, &["x", "X", "y"]).is_err());
        assert!(compile(sql, &[]).is_err());
        let many = (0..33).map(|i| format!("x{i}")).collect::<Vec<_>>();
        let names = many.iter().map(String::as_str).collect::<Vec<_>>();
        assert!(compile("SELECT x0,x1 FROM step", &names).is_err());
        let deep = |n| {
            format!(
                "SELECT x{} AS total, y AS action FROM step",
                "+2147483647".repeat(n)
            )
        };
        assert!(compile(&deep(17), inputs).is_err());
        for plan in [
            compile(&deep(16), inputs),
            compile("SELECT x0,x31 FROM step", &names[..32]),
            compile(&sql.repeat(24), inputs),
        ] {
            loom_runtime::Program::load(&plan.unwrap()).unwrap();
        }
    }
}
