// Translate resolved bindings and typed expressions, never EXPLAIN text or the
// user's SQL. The private JSON buffer only lives for the synchronous Rust call.
#include "bound.hpp"
#include "scalar_subquery.hpp"
#include "duckdb/main/client_context.hpp"
#include "duckdb/main/settings.hpp"
#include "duckdb/catalog/catalog_entry/schema_catalog_entry.hpp"
#include "duckdb/catalog/catalog_entry/table_catalog_entry.hpp"
#include "duckdb/common/types/date.hpp"
#include "duckdb/parser/constraints/not_null_constraint.hpp"
#include "duckdb/parser/sql_statement.hpp"
#include "duckdb/planner/binder.hpp"
#include "duckdb/planner/expression/bound_aggregate_expression.hpp"
#include "duckdb/planner/expression/bound_between_expression.hpp"
#include "duckdb/planner/expression/bound_case_expression.hpp"
#include "duckdb/planner/expression/bound_cast_expression.hpp"
#include "duckdb/planner/expression/bound_columnref_expression.hpp"
#include "duckdb/planner/expression/bound_comparison_expression.hpp"
#include "duckdb/planner/expression/bound_conjunction_expression.hpp"
#include "duckdb/planner/expression/bound_constant_expression.hpp"
#include "duckdb/planner/expression/bound_function_expression.hpp"
#include "duckdb/planner/expression/bound_operator_expression.hpp"
#include "duckdb/planner/operator/logical_aggregate.hpp"
#include "duckdb/planner/operator/logical_any_join.hpp"
#include "duckdb/planner/operator/logical_comparison_join.hpp"
#include "duckdb/planner/operator/logical_cteref.hpp"
#include "duckdb/planner/operator/logical_dependent_join.hpp"
#include "duckdb/planner/operator/logical_distinct.hpp"
#include "duckdb/planner/operator/logical_get.hpp"
#include "duckdb/planner/operator/logical_limit.hpp"
#include "duckdb/planner/operator/logical_materialized_cte.hpp"
#include "duckdb/planner/operator/logical_order.hpp"
#include "duckdb/planner/operator/logical_projection.hpp"
#include <algorithm>
#include <cmath>
#include <cfloat>
#include <string_view>

extern "C" {
#include "loom.h"
#include "loom_duckdb.h"
}

namespace duckdb::loom_audit {
namespace {

using Op = LogicalOperatorType;
using Expr = ExpressionType;
using Bindings = vector<ColumnBinding>;
using Expressions = vector<unique_ptr<Expression>>;

struct Unsupported {
    const char *reason;
};

static void Require(bool value, const char *reason) {
    if (!value) throw Unsupported{reason};
}

static vector<string> Identity(const TableCatalogEntry &table) {
    return {table.ParentCatalog().GetName(), table.ParentSchema().name, table.name};
}

// Only shorten names reviewed by the SQL preflight. Derive the grant and
// wire representation together so that the verifier sees the exported names.
static Tables ExportGrants(const Tables &tables, const ExportNames &exports, ExportNames &wire_names) {
    Tables granted;
    for (const auto &name : tables) {
        auto entry = exports.find(name);
        if (entry == exports.end()) {
            granted.insert(name);
            continue;
        }
        const auto &parts = entry->second;
        Require(!parts.empty() && parts.size() <= 3, "invalid export identifier");
        for (const auto &part : parts) {
            Require(!part.empty() && part.size() <= 256 && part.find('.') == string::npos &&
                        part.find('\0') == string::npos,
                    "invalid export identifier");
        }
        granted.insert(StringUtil::Join(parts, "."));
        // Rust strips the empty prefix from this fixed-width JSON array.
        auto &wire = wire_names[name];
        wire.resize(3 - parts.size());
        wire.insert(wire.end(), parts.begin(), parts.end());
    }
    Require(granted.size() == tables.size(), "ambiguous export identifiers");
    return granted;
}

// Inventory all scans independently of the mapping. An unsupported expression
// in one branch must not hide an ungranted base table in a different branch.
struct Inventory {
    Tables tables;
    bool control = false;
    bool other_scan = false;
    idx_t visited = 0;

    void Walk(const LogicalOperator &op, idx_t depth = 0) {
        Require(depth < 128 && ++visited <= 4096, "scan inventory limit");
        if (op.type == Op::LOGICAL_GET) {
            const auto &get = op.Cast<LogicalGet>();
            if (get.function.name == "loom_audit" || get.function.name == "loom_audit_log") {
                control = true;
            } else {
                other_scan = true;
                if (get.function.name == "seq_scan") {
                    auto table = get.GetTable();
                    if (table) {
                        auto parts = Identity(*table);
                        for (auto &part : parts) {
                            Require(!part.empty() && part.size() <= 256 && part.find('.') == string::npos,
                                    "unsupported catalog identifier");
                        }
                        tables.insert(StringUtil::Join(parts, "."));
                        Require(tables.size() <= 64, "table inventory limit");
                    }
                }
            }
        }
        for (auto &child : op.children)
            Walk(*child, depth + 1);
    }
};

static const char *Comparison(Expr type) {
    switch (type) {
    case Expr::COMPARE_EQUAL: return "equal";
    case Expr::COMPARE_DISTINCT_FROM: return "is_distinct_from";
    case Expr::COMPARE_NOT_DISTINCT_FROM: return "is_not_distinct_from";
    case Expr::COMPARE_NOTEQUAL: return "not_equal";
    case Expr::COMPARE_LESSTHAN: return "lt";
    case Expr::COMPARE_LESSTHANOREQUALTO: return "lte";
    case Expr::COMPARE_GREATERTHAN: return "gt";
    case Expr::COMPARE_GREATERTHANOREQUALTO: return "gte";
    default: throw Unsupported{"comparison operator"};
    }
}

static void CheckType(const LogicalType &type) {
    Require(!type.HasAlias(), "aliased type");
    switch (type.id()) {
    case LogicalTypeId::BOOLEAN:
    case LogicalTypeId::INTEGER:
    case LogicalTypeId::BIGINT:
    case LogicalTypeId::DATE:
    case LogicalTypeId::DECIMAL:
    case LogicalTypeId::DOUBLE: return;
    case LogicalTypeId::VARCHAR: Require(StringType::GetCollation(type).empty(), "column collation"); return;
    case LogicalTypeId::HUGEINT: return;
    default: throw Unsupported{"unsupported DuckDB column type or expression type"};
    }
}

class Writer {
    ClientContext &context;
    const ExportNames &wire_names;
    string json;
    vector<Bindings> outers;
    idx_t nodes = 0;

    void Put(std::string_view text) {
        Require(text.size() <= LOOM_PLAN_MAX_BYTES - json.size(), "bound tree byte limit");
        json.append(text.data(), text.size());
    }
    void Quote(const string &value) {
        static constexpr char hex[] = "0123456789abcdef";
        Put("\"");
        Require(value.size() <= LOOM_PLAN_MAX_BYTES, "bound string byte limit");
        size_t start = 0;
        for (size_t i = 0; i < value.size(); ++i) {
            auto ch = static_cast<unsigned char>(value[i]);
            if (ch >= 32 && ch != '"' && ch != '\\') continue;
            Put(std::string_view(value).substr(start, i - start));
            char escaped[] = {'\\', 'u', '0', '0', hex[ch >> 4], hex[ch & 15]};
            Put(std::string_view(escaped, 6));
            start = i + 1;
        }
        Put(std::string_view(value).substr(start));
        Put("\"");
    }
    template <class Items, class Fn> void List(const Items &items, Fn write) {
        bool first = true;
        Put("[");
        for (auto &item : items) {
            if (!first) Put(",");
            first = false;
            write(item);
        }
        Put("]");
    }
    void Strings(const vector<string> &strings) {
        List(strings, [&](auto &s) { Quote(s); });
    }
    void Call(const string &name, const LogicalType &type) {
        Put(R"({"op":"call","name":)");
        Quote(name);
        Put(R"(,"ty":)");
        Quote(type.ToString());
        Put(R"(,"args":)");
    }
    void Compare(Expr type, const Expression &left, const Expression &right, const Bindings &scope, idx_t depth) {
        Call(Comparison(type), LogicalType::BOOLEAN);
        Put("[");
        Scalar(left, scope, depth + 1);
        Put(",");
        Scalar(right, scope, depth + 1);
        Put("]}");
    }
    void Args(const Expressions &args, const Bindings &scope, idx_t depth) {
        List(args, [&](auto &arg) { Scalar(*arg, scope, depth); });
    }
    void Null(const LogicalType &type) {
        Put(R"({"op":"null","ty":)");
        Quote(type.ToString());
    }
    void DateLiteral(date_t date) {
        Put(R"({"op":"lit","ty":"DATE","value":)");
        Quote(std::to_string(date.days));
    }
    void Function(const BoundFunctionExpression &fn, const Bindings &scope, idx_t depth) {
        const auto &name = fn.function.name;
        const auto n = fn.children.size();
        Require(!fn.IsVolatile(), "volatile function");
        if (name == "date_part" && n == 2 && !fn.bind_info &&
            fn.children[0]->GetExpressionClass() == ExpressionClass::BOUND_CONSTANT) {
            const auto &part = fn.children[0]->Cast<BoundConstantExpression>().value;
            Require(!part.IsNull() && part.type().id() == LogicalTypeId::VARCHAR &&
                        StringUtil::Lower(part.GetValue<string>()) == "year",
                    "date part");
            Call("year", fn.return_type);
            Put("[");
            Scalar(*fn.children[1], scope, depth + 1);
            Put("]");
            return;
        }
        if (n == 2 && (name == "~~" || name == "!~~")) {
            Call(name == "~~" ? "like" : "not_like", fn.return_type);
        } else if (n == 2 && (name == "+" || name == "-" || name == "*")) {
            // DuckDB attaches precision and overflow information to DECIMAL overloads.
            Require(!fn.bind_info || fn.return_type.id() == LogicalTypeId::DECIMAL, "arithmetic binding");
            Call(name == "+" ? "add" : name == "-" ? "subtract" : "multiply", fn.return_type);
        } else {
            Require(!fn.bind_info, "scalar function binding");
            if (name == "/" && n == 2 && fn.return_type.id() == LogicalTypeId::DOUBLE)
                Call("divide", fn.return_type);
            else if (name == "year" && n == 1)
                Call("year", fn.return_type);
            else if ((name == "prefix" || name == "starts_with") && n == 2)
                Call("starts_with", fn.return_type);
            else if ((name == "suffix" || name == "ends_with") && n == 2)
                Call("ends_with", fn.return_type);
            else if ((name == "contains" && n == 2) || (name == "substring" && n == 3))
                Call(name, fn.return_type);
            else
                throw Unsupported{"scalar function"};
        }
        Args(fn.children, scope, depth + 1);
    }
    void Scalar(const Expression &expr, const Bindings &scope, idx_t depth) {
        Require(depth < 12 && ++nodes <= 4096, "expression depth or size limit");
        CheckType(expr.return_type);
        auto type = expr.GetExpressionType();
        switch (expr.GetExpressionClass()) {
        case ExpressionClass::BOUND_COLUMN_REF: {
            const auto &ref = expr.Cast<BoundColumnRefExpression>();
            Require(ref.depth <= outers.size(), "unknown outer scope");
            const auto &bindings = ref.depth ? outers[outers.size() - ref.depth] : scope;
            auto pos = std::find(bindings.begin(), bindings.end(), ref.binding);
            Require(pos != bindings.end(), "unknown bound column");
            if (ref.depth) {
                Put(R"({"op":"outer_col","depth":)");
                Put(std::to_string(ref.depth));
                Put(R"(,"index":)");
            } else {
                Put(R"({"op":"col","index":)");
            }
            Put(std::to_string(pos - bindings.begin()));
            break;
        }
        case ExpressionClass::BOUND_CONSTANT: {
            const auto &v = expr.Cast<BoundConstantExpression>().value;
            if (v.IsNull()) {
                Null(expr.return_type);
                break;
            }
            if (expr.return_type.id() == LogicalTypeId::DATE) {
                DateLiteral(v.GetValue<date_t>());
                break;
            }
            if (expr.return_type.id() == LogicalTypeId::DOUBLE) {
                Require(std::isfinite(v.GetValue<double>()), "non-finite number");
            }
            Put(R"({"op":"lit","ty":)");
            Quote(expr.return_type.ToString());
            Put(R"(,"value":)");
            Quote(v.ToString());
            break;
        }
        case ExpressionClass::BOUND_BETWEEN: {
            const auto &test = expr.Cast<BoundBetweenExpression>();
            Require(test.lower_inclusive && test.upper_inclusive, "exclusive BETWEEN");
            Call("between", expr.return_type);
            Put("[");
            Scalar(*test.input, scope, depth + 1);
            Put(",");
            Scalar(*test.lower, scope, depth + 1);
            Put(",");
            Scalar(*test.upper, scope, depth + 1);
            Put("]");
            break;
        }
        case ExpressionClass::BOUND_COMPARISON: {
            const auto &c = expr.Cast<BoundComparisonExpression>();
            return Compare(type, *c.left, *c.right, scope, depth);
        }
        case ExpressionClass::BOUND_CONJUNCTION: {
            Require(type == Expr::CONJUNCTION_AND || type == Expr::CONJUNCTION_OR, "boolean operator");
            Call(type == Expr::CONJUNCTION_AND ? "and" : "or", expr.return_type);
            Args(expr.Cast<BoundConjunctionExpression>().children, scope, depth + 1);
            break;
        }
        case ExpressionClass::BOUND_OPERATOR: {
            if (type == Expr::COMPARE_IN || type == Expr::COMPARE_NOT_IN) {
                bool negated = type == Expr::COMPARE_NOT_IN;
                if (negated) {
                    Call("not", expr.return_type);
                    Put("[");
                }
                Call("in", expr.return_type);
                Args(expr.Cast<BoundOperatorExpression>().children, scope, depth + (negated ? 2 : 1));
                if (negated) Put("}]");
                break;
            }
            const char *name;
            if (type == Expr::OPERATOR_NOT)
                name = "not";
            else if (type == Expr::OPERATOR_IS_NULL)
                name = "is_null";
            else if (type == Expr::OPERATOR_IS_NOT_NULL)
                name = "is_not_null";
            else
                throw Unsupported{"scalar operator"};
            Call(name, expr.return_type);
            Args(expr.Cast<BoundOperatorExpression>().children, scope, depth + 1);
            break;
        }
        case ExpressionClass::BOUND_FUNCTION: Function(expr.Cast<BoundFunctionExpression>(), scope, depth); break;
        case ExpressionClass::BOUND_AGGREGATE: {
            const auto &agg = expr.Cast<BoundAggregateExpression>();
            const bool decimal_avg = agg.function.name == "avg" && agg.children.size() == 1 &&
                                     agg.children[0]->return_type.id() == LogicalTypeId::DECIMAL;
            Require(!agg.filter && !agg.order_bys && (!agg.bind_info || decimal_avg), "aggregate modifier");
            if (decimal_avg) {
                Require(agg.bind_info != nullptr, "missing decimal AVG binding");
            }
            Put(R"({"op":"measure","name":)");
            // Wider long double finalizers need the native numeric extension
            // to preserve DuckDB's single rounding step.
            const auto avg = LDBL_MANT_DIG == DBL_MANT_DIG ? "avg_decimal_fp64" : "avg_decimal_native";
            Quote(decimal_avg ? avg : agg.function.name);
            Put(R"(,"distinct":)");
            Put(agg.IsDistinct() ? "true" : "false");
            Put(R"(,"ty":)");
            Quote(expr.return_type.ToString());
            Put(R"(,"args":)");
            Args(agg.children, scope, depth + 1);
            break;
        }
        case ExpressionClass::BOUND_CAST: {
            const auto &cast = expr.Cast<BoundCastExpression>();
            Require(!cast.bound_cast.cast_data && !cast.bound_cast.init_local_state, "custom cast");
            if (cast.child->GetExpressionClass() == ExpressionClass::BOUND_CONSTANT) {
                const auto &v = cast.child->Cast<BoundConstantExpression>().value;
                if (v.IsNull()) {
                    if (v.type().id() != LogicalTypeId::SQLNULL) CheckType(v.type());
                    Null(expr.return_type);
                    break;
                }
                // DATE '...' binds as a string cast. Only collapse a fully parsed
                // literal; keep fallible casts and TRY_CAST explicit.
                if (expr.return_type.id() == LogicalTypeId::DATE && v.type().id() == LogicalTypeId::VARCHAR) {
                    const auto &text = StringValue::Get(v);
                    date_t date;
                    idx_t pos = 0;
                    bool special = false;
                    if (Date::TryConvertDate(text.data(), text.size(), pos, date, special, true) ==
                            DateCastResult::SUCCESS &&
                        pos == text.size()) {
                        Require(!special, "special DATE literal");
                        DateLiteral(date);
                        break;
                    }
                }
            }
            Put(R"({"op":"cast","ty":)");
            Quote(expr.return_type.ToString());
            Put(R"(,"safe":)");
            Put(cast.try_cast ? "true" : "false");
            Put(R"(,"input":)");
            Scalar(*cast.child, scope, depth + 1);
            break;
        }
        case ExpressionClass::BOUND_CASE: {
            const auto &choice = expr.Cast<BoundCaseExpression>();
            Require(!choice.case_checks.empty() && choice.else_expr, "invalid CASE");
            Call("if_then", expr.return_type);
            Put("[");
            for (const auto &branch : choice.case_checks) {
                Scalar(*branch.when_expr, scope, depth + 1);
                Put(",");
                Scalar(*branch.then_expr, scope, depth + 1);
                Put(",");
            }
            Scalar(*choice.else_expr, scope, depth + 1);
            Put("]");
            break;
        }
        default: throw Unsupported{"expression class"};
        }
        Put("}");
    }

    Bindings Read(const LogicalGet &get) {
        Require(get.function.name == "seq_scan", "table function");
        auto table = get.GetTable();
        Require(table && table->ParentCatalog().IsDuckCatalog() && !table->internal &&
                    !table->HasGeneratedColumns(),
                "non-native table or generated column");
        Require(get.children.empty() && get.expressions.empty() && get.table_filters.filters.empty() &&
                    get.projection_ids.empty() && !get.extra_info.sample_options && !get.dynamic_filters &&
                    !get.ordinality_idx.IsValid() && get.projected_input.empty(),
                "special scan options");
        Put(R"({"op":"read","table":)");
        auto names = Identity(*table);
        if (!wire_names.empty()) {
            auto entry = wire_names.find(StringUtil::Join(names, "."));
            if (entry != wire_names.end()) names = entry->second;
        }
        Strings(names);
        Put(R"(,"columns":)");
        Bindings output;
        std::set<idx_t> required;
        for (auto &c : table->GetConstraints()) {
            if (c->type == ConstraintType::NOT_NULL) required.insert(c->Cast<NotNullConstraint>().index.index);
        }
        const auto &ids = get.GetColumnIds();
        Require(ids.size() <= 1024, "scan width limit");
        List(ids, [&](const ColumnIndex &col) {
            Require(!col.IsVirtualColumn() && !col.HasChildren(), "virtual or nested column");
            auto index = col.GetPrimaryIndex();
            Require(index < get.names.size() && index < get.returned_types.size(), "unknown scan field");
            const auto &type = get.returned_types[index];
            CheckType(type);
            Put(R"({"name":)");
            Quote(get.names[index]);
            Put(R"(,"ty":)");
            Quote(type.ToString());
            Put(R"(,"nullable":)");
            Put(required.count(index) ? "false" : "true");
            Put("}");
            output.emplace_back(get.table_index, output.size());
        });
        Put("}");
        return output;
    }

    static const char *JoinName(JoinType type) {
        switch (type) {
        case JoinType::INNER: return "join";
        case JoinType::LEFT: return "left_join";
        case JoinType::RIGHT: return "right_join";
        case JoinType::OUTER: return "full_join";
        case JoinType::SEMI: return "semi_join";
        case JoinType::ANTI: return "anti_join";
        case JoinType::RIGHT_SEMI: return "right_semi_join";
        case JoinType::RIGHT_ANTI: return "right_anti_join";
        case JoinType::MARK: return "mark_join";
        case JoinType::SINGLE: return "single_join";
        default: throw Unsupported{"join type"};
        }
    }

    static const char *DependentName(const LogicalDependentJoin &join) {
        // Only the right subtree contains the predicate for these two forms.
        // ANY also needs the comparison between the probe and right output.
        Require(!join.is_lateral_join && !join.join_condition && !join.predicate && join.conditions.empty() &&
                    join.arbitrary_expressions.empty() && join.expression_children.empty() &&
                    !join.filter_pushdown && join.perform_delim && !join.correlated_columns.empty(),
                "special dependent join");
        if (join.join_type == JoinType::MARK && join.subquery_type == SubqueryType::EXISTS) return "exists_join";
        if (join.join_type == JoinType::SINGLE && join.subquery_type == SubqueryType::SCALAR) return "scalar_join";
        throw Unsupported{"dependent join type"};
    }

    Bindings Join(const LogicalOperator &op, idx_t depth) {
        Require(op.children.size() == 2 && op.expressions.empty(), "unexpected join inputs");
        const bool cross = op.type == Op::LOGICAL_CROSS_PRODUCT;
        const bool dependent = op.type == Op::LOGICAL_DEPENDENT_JOIN;
        const auto *scalar = cross ? ScalarInput(*op.children[1]) : nullptr;
        const auto type = cross ? JoinType::INNER : op.Cast<LogicalJoin>().join_type;
        if (type == JoinType::SINGLE || scalar) {
            Require(Settings::Get<ScalarSubqueryErrorOnMultipleRowsSetting>(context),
                    "non-strict scalar subquery");
        }
        Put(R"({"op":)");
        Quote(scalar      ? "single_join"
              : cross     ? "cross"
              : dependent ? DependentName(op.Cast<LogicalDependentJoin>())
                          : JoinName(type));
        Put(R"(,"left":)");
        auto both = Relation(*op.children[0], depth + 1);
        const auto split = both.size();
        Put(R"(,"right":)");
        if (scalar) {
            nodes += 2; // The checked projection and aggregate above the scalar input.
            auto right = Relation(*scalar, depth + 3);
            Require(right.size() == 1 && split < 1024, "scalar subquery width");
            Put(R"(,"condition":{"op":"lit","ty":"BOOLEAN","value":"true"}})");
            both.emplace_back(op.children[1]->Cast<LogicalProjection>().table_index, 0);
            return both;
        }
        if (dependent) outers.push_back(both);
        auto right = Relation(*op.children[1], depth + 1);
        if (dependent) outers.pop_back();
        Require(both.size() + right.size() <= 1024, "join width limit");
        both.insert(both.end(), right.begin(), right.end());
        if (op.type == Op::LOGICAL_ANY_JOIN) {
            Put(R"(,"condition":)");
            Scalar(*op.Cast<LogicalAnyJoin>().condition, both, 0);
        } else if (!cross && !dependent) {
            const auto &join = op.Cast<LogicalComparisonJoin>();
            Require(!join.conditions.empty() && join.duplicate_eliminated_columns.empty() &&
                        join.mark_types.empty() && !join.filter_pushdown,
                    "special join condition");
            Put(R"(,"condition":)");
            auto comparison = [&](const JoinCondition &cond) {
                Compare(cond.comparison, *cond.left, *cond.right, both, 0);
            };
            if (join.predicate) Put(R"({"op":"call","name":"and","ty":"BOOLEAN","args":[)");
            if (join.conditions.size() == 1) {
                comparison(join.conditions.front());
            } else {
                Call("and", LogicalType::BOOLEAN);
                List(join.conditions, comparison);
                Put("}");
            }
            if (join.predicate) {
                Put(",");
                Scalar(*join.predicate, both, 0);
                Put("]}");
            }
        }
        Put("}");
        // ON sees both children. Parent expressions see only DuckDB's emitted columns.
        if (type == JoinType::RIGHT_SEMI || type == JoinType::RIGHT_ANTI) return right;
        if (type == JoinType::SEMI || type == JoinType::ANTI || type == JoinType::MARK) both.resize(split);
        if (type == JoinType::MARK) both.emplace_back(op.Cast<LogicalJoin>().mark_index, 0);
        return both;
    }

    Bindings Cte(const LogicalMaterializedCTE &cte, idx_t depth) {
        Require(cte.children.size() == 2 && cte.expressions.empty() && cte.correlated_columns.empty(),
                "special CTE");
        Put(R"({"op":"cte","index":)");
        Put(std::to_string(cte.table_index));
        Put(R"(,"input":)");
        Relation(*cte.children[0], depth + 1);
        Put(R"(,"body":)");
        auto output = Relation(*cte.children[1], depth + 1);
        // Binder::FinishCTE stores the body width. Each reference checks the definition separately.
        Require(output.size() == cte.column_count, "CTE width mismatch");
        Put("}");
        return output;
    }

    Bindings CteRef(const LogicalCTERef &ref) {
        Require(ref.children.empty() && ref.expressions.empty() && !ref.correlated_columns && !ref.is_recurring &&
                    ref.chunk_types.size() <= 1024,
                "special CTE reference");
        Put(R"({"op":"cte_ref","index":)");
        Put(std::to_string(ref.cte_index));
        Put(R"(,"types":)");
        Bindings output;
        List(ref.chunk_types, [&](const LogicalType &type) {
            CheckType(type);
            Quote(type.ToString());
            output.emplace_back(ref.table_index, output.size());
        });
        Put("}");
        return output;
    }

    Bindings Relation(const LogicalOperator &op, idx_t depth) {
        Require(depth < 20 && ++nodes <= 4096, "relation depth or size limit");
        Require(!op.HasProjectionMap(), "operator projection map");
        const char *kind;
        switch (op.type) {
        case Op::LOGICAL_GET: return Read(op.Cast<LogicalGet>());
        case Op::LOGICAL_DEPENDENT_JOIN:
        case Op::LOGICAL_COMPARISON_JOIN:
        case Op::LOGICAL_ANY_JOIN:
        case Op::LOGICAL_CROSS_PRODUCT: return Join(op, depth);
        case Op::LOGICAL_PROJECTION: kind = "project"; break;
        case Op::LOGICAL_FILTER: kind = "filter"; break;
        case Op::LOGICAL_AGGREGATE_AND_GROUP_BY: kind = "aggregate"; break;
        case Op::LOGICAL_ORDER_BY: kind = "sort"; break;
        case Op::LOGICAL_LIMIT: kind = "fetch"; break;
        case Op::LOGICAL_DISTINCT: kind = "distinct"; break;
        case Op::LOGICAL_CTE_REF: return CteRef(op.Cast<LogicalCTERef>());
        case Op::LOGICAL_WINDOW: throw Unsupported{"window"};
        case Op::LOGICAL_MATERIALIZED_CTE: return Cte(op.Cast<LogicalMaterializedCTE>(), depth);
        case Op::LOGICAL_DUMMY_SCAN: throw Unsupported{"constant query"};
        case Op::LOGICAL_EXECUTE: throw Unsupported{"prepared execution without a fresh bound tree"};
        default: throw Unsupported{"logical operator"};
        }
        Require(op.children.size() == 1 && op.expressions.size() <= 1024, "unexpected operator size");
        Put(R"({"op":)");
        Quote(kind);
        Put(R"(,"input":)");
        auto scope = Relation(*op.children[0], depth + 1);
        switch (op.type) {
        case Op::LOGICAL_DISTINCT: {
            const auto &d = op.Cast<LogicalDistinct>();
            Require(d.distinct_type == DistinctType::DISTINCT && !d.order_by && op.expressions.empty() &&
                        (d.distinct_targets.empty() || d.distinct_targets.size() == scope.size()),
                    "DISTINCT ON");
            for (idx_t i = 0; i < d.distinct_targets.size(); ++i) {
                const auto &target = *d.distinct_targets[i];
                Require(target.GetExpressionClass() == ExpressionClass::BOUND_COLUMN_REF, "DISTINCT expression");
                const auto &col = target.Cast<BoundColumnRefExpression>();
                Require(!col.depth && col.binding == scope[i], "DISTINCT target");
            }
            break;
        }
        case Op::LOGICAL_PROJECTION: {
            const auto &project = op.Cast<LogicalProjection>();
            Put(R"(,"exprs":)");
            Args(op.expressions, scope, 0);
            scope.clear();
            for (idx_t i = 0; i < op.expressions.size(); ++i)
                scope.emplace_back(project.table_index, i);
            break;
        }
        case Op::LOGICAL_FILTER:
            Require(!op.expressions.empty(), "missing filter predicate");
            Put(R"(,"condition":)");
            if (op.expressions.size() == 1) {
                Scalar(*op.expressions.front(), scope, 0);
            } else {
                Call("and", LogicalType::BOOLEAN);
                Args(op.expressions, scope, 1);
                Put("}");
            }
            break;
        case Op::LOGICAL_AGGREGATE_AND_GROUP_BY: {
            const auto &agg = op.Cast<LogicalAggregate>();
            Require(agg.grouping_functions.empty() &&
                        (agg.grouping_sets.empty() ||
                         (agg.grouping_sets.size() == 1 && agg.grouping_sets.front().size() == agg.groups.size())),
                    "grouping sets");
            Require(agg.groups.size() + op.expressions.size() <= 1024, "aggregate width limit");
            Put(R"(,"groups":)");
            Args(agg.groups, scope, 0);
            Put(R"(,"measures":)");
            Args(op.expressions, scope, 0);
            scope.clear();
            for (idx_t i = 0; i < agg.groups.size(); ++i)
                scope.emplace_back(agg.group_index, i);
            for (idx_t i = 0; i < op.expressions.size(); ++i)
                scope.emplace_back(agg.aggregate_index, i);
            break;
        }
        case Op::LOGICAL_ORDER_BY: {
            const auto &order = op.Cast<LogicalOrder>();
            Require(op.expressions.empty(), "unexpected sort expression");
            Put(R"(,"keys":)");
            List(order.orders, [&](auto &key) {
                Require(key.type == OrderType::ASCENDING || key.type == OrderType::DESCENDING, "unresolved order");
                Require(key.null_order == OrderByNullType::NULLS_FIRST ||
                            key.null_order == OrderByNullType::NULLS_LAST,
                        "unresolved null order");
                Put(R"({"expr":)");
                Scalar(*key.expression, scope, 0);
                Put(R"(,"asc":)");
                Put(key.type == OrderType::ASCENDING ? "true" : "false");
                Put(R"(,"nulls_first":)");
                Put(key.null_order == OrderByNullType::NULLS_FIRST ? "true}" : "false}");
            });
            break;
        }
        case Op::LOGICAL_LIMIT: {
            const auto &limit = op.Cast<LogicalLimit>();
            Require(op.expressions.empty() && limit.limit_val.Type() == LimitNodeType::CONSTANT_VALUE &&
                        (limit.offset_val.Type() == LimitNodeType::UNSET ||
                         limit.offset_val.Type() == LimitNodeType::CONSTANT_VALUE),
                    "dynamic or percent limit");
            Put(R"(,"count":)");
            Put(std::to_string(limit.limit_val.GetConstantValue()));
            Put(R"(,"offset":)");
            Put(limit.offset_val.Type() == LimitNodeType::UNSET
                    ? "0"
                    : std::to_string(limit.offset_val.GetConstantValue()));
            break;
        }
        default: throw Unsupported{"logical operator"};
        }
        Put("}");
        return scope;
    }

  public:
    Writer(ClientContext &context, const ExportNames &wire_names) : context(context), wire_names(wire_names) {}

    const char *Write(const BoundStatement &stmt, const Tables &grants) {
        Put(R"({"names":)");
        Strings(stmt.names);
        Put(R"(,"types":)");
        List(stmt.types, [&](const auto &type) { Quote(type.ToString()); });
        Put(R"(,"grants":)");
        List(grants, [&](const string &s) { Quote(s); });
        Put(R"(,"root":)");
        auto output = Relation(*stmt.plan, 0);
        Require(output.size() == stmt.names.size() && output.size() == stmt.types.size(), "root width mismatch");
        Put("}");
        return json.c_str();
    }
};

struct Result {
    LoomSqlResult value{};
    Result() = default;
    Result(const Result &) = delete;
    Result &operator=(const Result &) = delete;
    ~Result() {
        if (value.bytes) loom_free_bytes(value.bytes, value.len);
        if (value.text) loom_free_cstr(value.text);
    }

    int Verify(ClientContext &context, const BoundStatement &statement, const Tables &grants,
               const ExportNames &wire_names = {}) {
        Writer writer(context, wire_names);
        return loom_duckdb_audit(writer.Write(statement, grants), &value);
    }
};
} // namespace

Compiled CompileBound(ClientContext &context, unique_ptr<SQLStatement> statement, const Tables &grants,
                      bool export_plan, const ExportNames &exports) {
    if (!statement || statement->type != StatementType::SELECT_STATEMENT || !statement->named_param_map.empty()) {
        throw BinderException("Loom rejected SELECT: expected one SELECT without parameters");
    }
    // Stop at the same tree seen by the post-bind audit hook. Calling the
    // planner would also run hooks and decorrelate subqueries before inspection.
    auto binder = Binder::CreateBinder(context);
    auto bound = binder->Bind(*statement);
    auto &properties = binder->GetStatementProperties();
    if (!bound.plan || !properties.IsReadOnly() || properties.return_type != StatementReturnType::QUERY_RESULT) {
        throw BinderException("Loom rejected SELECT: expected a read-only query");
    }
    try {
        Inventory reads;
        reads.Walk(*bound.plan);
        Require(!reads.control, "audit control scan");
        Result result;
        int status;
        if (export_plan) {
            ExportNames wire_names;
            auto granted = ExportGrants(reads.tables, exports, wire_names);
            status = result.Verify(context, bound, granted, wire_names);
        } else {
            for (const auto &name : reads.tables) {
                if (!grants.count(name)) {
                    throw BinderException("Loom rejected SELECT: denied ungranted base table");
                }
            }
            status = result.Verify(context, bound, grants);
        }
        const auto &plan = result.value;
        // Audit can return verified bytes for denied queries too. Never let
        // those bytes reach either the execution or the export path.
        if (status != 0 || !plan.bytes || !plan.len || plan.len > LOOM_PLAN_MAX_BYTES) {
            throw BinderException("Loom rejected SELECT: %s%s", status == 2 ? "denied " : "",
                                  plan.text ? plan.text : "bound plan verification failed");
        }
        return {vector<uint8_t>(plan.bytes, plan.bytes + plan.len), std::move(reads.tables)};
    } catch (const Unsupported &e) {
        throw BinderException("Loom rejected SELECT: %s", e.reason);
    }
}

bool Inspect(ClientContext &context, const BoundStatement &statement, const Tables &grants, Report &report) {
    bool missing = false;
    try {
        Inventory reads;
        reads.Walk(*statement.plan);
        if (reads.control && !reads.other_scan) return false;
        for (auto &name : reads.tables) {
            if (!report.tables.empty()) report.tables += ",";
            report.tables += name;
            if (!grants.count(name)) missing = true;
        }
        Result result;
        auto status = result.Verify(context, statement, grants);
        report.bytes = result.value.len;
        switch (status) {
        case 0: report.status = result.value.bytes && report.bytes ? "verified" : "error"; break;
        case 1: report.status = "unsupported"; break;
        case 2: report.status = "denied"; break;
        case 3: report.status = "rejected"; break;
        default: report.status = "error"; break;
        }
        if (result.value.text) report.reason = result.value.text;
    } catch (const Unsupported &e) {
        report.status = "unsupported";
        report.reason = e.reason;
    }
    if (missing && (report.status == "unsupported" || report.status == "verified")) {
        report.status = "denied";
        report.reason =
            "ungranted base table" + (report.reason.empty() ? string() : ", unmapped " + report.reason);
    }
    return true;
}
} // namespace duckdb::loom_audit
