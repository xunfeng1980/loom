//! Keep work bounded before sqlparser builds a recursive AST.

use super::Result;
use sqlparser::{
    ast::{Query, Select, SelectFlavor, SetExpr, Statement},
    dialect::DuckDbDialect,
    keywords::Keyword,
    parser::Parser,
    tokenizer::{Token, Tokenizer},
};

// The parser has its own recursion guard, but a chain of left-associative
// operators can still build a deep tree even with little parser recursion.
pub(super) fn query(sql: &str) -> Result<Box<Query>> {
    if !(1..=super::super::LOOM_SQL_MAX_BYTES).contains(&sql.len()) || sql.contains('\0') {
        return Err("expected a nonempty SELECT up to 16 KiB".into());
    }
    let dialect = DuckDbDialect {};
    let tokens = Tokenizer::new(&dialect, sql)
        .tokenize_with_location()
        .map_err(|e| format!("invalid SQL: {e}"))?;
    let mut count = 0;
    let mut depth = 0;
    let mut ops = 0;
    let mut ended = false;
    for token in &tokens {
        use Token::*;
        if matches!(token.token, Whitespace(_)) {
            continue;
        }
        count += 1;
        if ended || (count == 1 && !matches!(&token.token, Word(w) if w.keyword == Keyword::SELECT))
        {
            return Err("expected exactly one SELECT statement".into());
        }
        match &token.token {
            Word(w) => match w.keyword {
                Keyword::SELECT if count > 1 => {
                    return Err("unsupported nested or compound SELECT".into())
                }
                Keyword::NOT | Keyword::AND | Keyword::OR | Keyword::IS | Keyword::CASE => ops += 1,
                _ => (),
            },
            LParen => depth += 1,
            RParen if depth > 0 => depth -= 1,
            Plus | Minus | Mul | Eq | Neq | Lt | Gt | LtEq | GtEq | DoubleColon => ops += 1,
            Comma | Period | Number(_, false) | SingleQuotedString(_) => (),
            SemiColon => ended = true,
            _ => return Err("unsupported or malformed SQL token".into()),
        }
        if count > 256 || depth > 8 || ops > 32 {
            return Err("SQL token, nesting or operator limit exceeded".into());
        }
    }
    if depth != 0 {
        return Err("unbalanced SQL parentheses".into());
    }
    let mut statements = Parser::new(&dialect)
        .with_recursion_limit(16)
        .with_tokens_with_locations(tokens)
        .parse_statements()
        .map_err(|e| format!("invalid SQL: {e}"))?;
    match statements.pop() {
        Some(Statement::Query(query)) if statements.is_empty() => Ok(query),
        _ => Err("expected exactly one SELECT statement".into()),
    }
}

// Match every field so a sqlparser upgrade cannot silently drop a clause.
pub(super) fn select(query: &Query) -> Result<&Select> {
    let Query {
        with: None,
        body,
        order_by: _,
        limit_clause: _,
        fetch: None,
        locks,
        for_clause: None,
        settings: None,
        format_clause: None,
        pipe_operators,
    } = query
    else {
        return Err("unsupported SQL query clause".into());
    };
    let SetExpr::Select(select) = body.as_ref() else {
        return Err("expected a simple SELECT".into());
    };
    let Select {
        select_token: _,
        optimizer_hint: None,
        distinct: None,
        select_modifiers: None,
        top: None,
        top_before_distinct: _,
        projection,
        exclude: None,
        into: None,
        from,
        lateral_views,
        prewhere: None,
        selection: _,
        connect_by,
        group_by: _,
        cluster_by,
        distribute_by,
        sort_by,
        having: None,
        named_window,
        qualify: None,
        window_before_qualify: _,
        value_table_mode: None,
        flavor: SelectFlavor::Standard,
    } = select.as_ref()
    else {
        return Err("unsupported SELECT clause".into());
    };
    if !locks.is_empty()
        || !pipe_operators.is_empty()
        || !lateral_views.is_empty()
        || !connect_by.is_empty()
        || !cluster_by.is_empty()
        || !distribute_by.is_empty()
        || !sort_by.is_empty()
        || !named_window.is_empty()
        || from.len() != 1
        || from[0].joins.len() > 8
        || projection.is_empty()
    {
        return Err("expected a SELECT with one FROM source and at most eight inner joins".into());
    }
    Ok(select)
}
