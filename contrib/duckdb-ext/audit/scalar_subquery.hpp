#pragma once

#include "duckdb/planner/expression/bound_aggregate_expression.hpp"
#include "duckdb/planner/expression/bound_case_expression.hpp"
#include "duckdb/planner/expression/bound_columnref_expression.hpp"
#include "duckdb/planner/expression/bound_comparison_expression.hpp"
#include "duckdb/planner/expression/bound_constant_expression.hpp"
#include "duckdb/planner/expression/bound_function_expression.hpp"
#include "duckdb/planner/operator/logical_aggregate.hpp"
#include "duckdb/planner/operator/logical_projection.hpp"

namespace duckdb::loom_audit {

// DuckDB 1.5 binds an uncorrelated scalar subquery to a CROSS with
// CASE WHEN count(*) > 1 THEN error(...) ELSE first(value) END.
// Map exactly that cardinality check to LEFT_SINGLE ON TRUE. Keep all
// other CASE, first and error expressions on the ordinary visitor path.
inline const LogicalProjection *ScalarInput(const LogicalOperator &right) {
    using Op = LogicalOperatorType;
    using Class = ExpressionClass;
    if (right.type != Op::LOGICAL_PROJECTION || right.HasProjectionMap() || right.children.size() != 1 ||
        right.expressions.size() != 1 || right.expressions[0]->GetExpressionClass() != Class::BOUND_CASE ||
        right.children[0]->type != Op::LOGICAL_AGGREGATE_AND_GROUP_BY)
        return nullptr;

    const auto &agg = right.children[0]->Cast<LogicalAggregate>();
    if (agg.HasProjectionMap() || !agg.groups.empty() || !agg.grouping_sets.empty() ||
        !agg.grouping_functions.empty() || agg.children.size() != 1 ||
        agg.children[0]->type != Op::LOGICAL_PROJECTION || agg.expressions.size() != 2)
        return nullptr;
    const auto &input = agg.children[0]->Cast<LogicalProjection>();
    if (input.expressions.size() != 1) return nullptr;
    const auto &type = input.expressions[0]->return_type;
    auto refers = [](const Expression &e, idx_t table, idx_t index, const LogicalType &expected) {
        if (e.GetExpressionClass() != Class::BOUND_COLUMN_REF || e.return_type != expected) return false;
        const auto &ref = e.Cast<BoundColumnRefExpression>();
        return ref.depth == 0 && ref.binding == ColumnBinding(table, index);
    };
    for (const auto &expr : agg.expressions) {
        if (expr->GetExpressionClass() != Class::BOUND_AGGREGATE) return nullptr;
        const auto &a = expr->Cast<BoundAggregateExpression>();
        if (a.IsDistinct() || a.bind_info || a.order_bys || a.filter) return nullptr;
    }
    const auto &first = agg.expressions[0]->Cast<BoundAggregateExpression>();
    const auto &count = agg.expressions[1]->Cast<BoundAggregateExpression>();
    if (first.function.name != "first" || first.return_type != type || first.children.size() != 1 ||
        !refers(*first.children[0], input.table_index, 0, type) || count.function.name != "count_star" ||
        count.return_type != LogicalType::BIGINT || !count.children.empty())
        return nullptr;

    const auto &guard = right.expressions[0]->Cast<BoundCaseExpression>();
    if (guard.return_type != type || guard.case_checks.size() != 1 || !guard.else_expr ||
        !refers(*guard.else_expr, agg.aggregate_index, 0, type))
        return nullptr;
    const auto &test = guard.case_checks.front();
    if (test.when_expr->GetExpressionClass() != Class::BOUND_COMPARISON ||
        test.when_expr->GetExpressionType() != ExpressionType::COMPARE_GREATERTHAN ||
        test.then_expr->GetExpressionClass() != Class::BOUND_FUNCTION)
        return nullptr;
    const auto &comparison = test.when_expr->Cast<BoundComparisonExpression>();
    if (!refers(*comparison.left, agg.aggregate_index, 1, LogicalType::BIGINT) ||
        comparison.right->GetExpressionClass() != Class::BOUND_CONSTANT ||
        comparison.right->return_type != LogicalType::BIGINT)
        return nullptr;
    const auto &limit = comparison.right->Cast<BoundConstantExpression>().value;
    if (limit.IsNull() || limit.GetValue<int64_t>() != 1) return nullptr;
    const auto &error = test.then_expr->Cast<BoundFunctionExpression>();
    if (error.function.name != "error" || error.return_type != type || error.bind_info ||
        error.children.size() != 1 || error.children[0]->GetExpressionClass() != Class::BOUND_CONSTANT ||
        error.children[0]->return_type != LogicalType::VARCHAR ||
        error.children[0]->Cast<BoundConstantExpression>().value.IsNull())
        return nullptr;
    return &input;
}
} // namespace duckdb::loom_audit
