//! Stateless backend callbacks. Validation uses discard and has no dialect.
//! Borrowed operands are local to a single walk and never enter ValidatedPlan.
use super::{Expr, Result};
use substrait_prost::{expression::literal::LiteralType, sort_field::SortDirection, Type};
pub type Emit = fn(Step<'_>) -> Result<String>;
pub(super) fn discard(_: Step<'_>) -> Result<String> {
    Ok(String::new())
}

pub enum OffsetCheck {
    Positive,
    NonNegative,
    Finite,
    Interval,
}
pub enum FrameEndpoint {
    Unbounded,
    Current,
    Offset(String, bool),
}

pub struct Aggregate<'a> {
    pub name: &'a str,
    pub distribution: Option<&'a str>,
    pub args: &'a [Expr],
    pub order: &'a [(Expr, SortDirection)],
    pub distinct: bool,
    pub merge: bool,
    pub integer_average: bool,
    pub keep_nulls: bool,
    pub filter: Option<&'a str>,
    pub window: Option<&'a str>,
}

use substrait_prost::{
    comparison_join_key::SimpleComparisonType,
    expression::subquery::set_comparison::{ComparisonOp, ReductionOp},
    join_rel::JoinType,
    set_rel::SetOp,
};
pub enum Step<'a> {
    Column(&'a str, usize),
    Project(&'a [Expr], &'a str),
    From(&'a str, &'a str),
    Source(&'a str, &'a str),
    Cross(&'a str, &'a str, &'a str, &'a str),
    Filter(&'a str, &'a str, &'a str),
    Row(&'a [String]),
    Rows(&'a [String], &'a [Type]),
    Series(&'a [String], &'a Type),
    Set(&'a [String], SetOp),
    Null(&'a Type),
    Ordinal(usize, bool),
    Group(&'a str, &'a [String]),
    Expand(&'a str),
    Bind(&'a str, &'a str, &'a str, bool),
    ScalarQuery(&'a str),
    Exists(&'a str),
    Unique(&'a str, usize),
    InQuery(&'a [String], &'a str),
    CompareSet(&'a str, &'a str, ComparisonOp, ReductionOp),
    Always,
    Conditions(&'a [String]),
    Aliased(&'a str, &'a str),
    Semi(&'a str, &'a str, &'a str, bool),
    Mark(&'a str, &'a str),
    MarkSource(&'a str),
    Single(&'a str, &'a str, &'a str, &'a str, &'a [Expr]),
    Join(&'a str, &'a str, &'a str, JoinType, bool),
    JoinKey(&'a str, &'a str, SimpleComparisonType),
    Type(&'a Type),
    Value(&'a LiteralType),
    Tuple(&'a [Expr]),
    List(&'a [Expr]),
    Map(&'a [Expr], &'a [Expr]),
    Convert(&'a Expr, &'a Type, bool, bool),
    Cast(&'a str, &'a Type, bool),
    Call(&'a str, &'a str, &'a [Expr], &'a [String], &'a Type),
    Field(&'a str, usize),
    Index(&'a str, i32),
    Lookup(&'a str, &'a str),
    Case(Option<Expr>, Vec<(Expr, Expr)>, &'a Expr),
    Member(&'a Expr, &'a [Expr]),
    TupleMember(&'a [Expr], &'a [Vec<Expr>]),
    Context(&'a Type),
    LambdaSymbol(usize),
    Invoke(&'a [Expr], &'a str, &'a str),
    ListCall(&'a str, &'a str, &'a str, &'a str),
    Aggregate(Aggregate<'a>),
    Order(&'a [(Expr, SortDirection)]),
    Offset(&'a str, OffsetCheck),
    Frame {
        partitions: &'a [Expr],
        keys: &'a [(Expr, SortDirection)],
        range: bool,
        lower: FrameEndpoint,
        upper: FrameEndpoint,
    },
}
