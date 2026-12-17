// Translate resolved bindings and typed expressions, never EXPLAIN text or the
// user's SQL. The private JSON buffer only lives for the synchronous Rust call.
#include "bound.hpp"
#include "duckdb/catalog/catalog_entry/schema_catalog_entry.hpp"
#include "duckdb/catalog/catalog_entry/table_catalog_entry.hpp"
#include "duckdb/parser/constraints/not_null_constraint.hpp"
#include "duckdb/planner/expression/bound_aggregate_expression.hpp"
#include "duckdb/planner/expression/bound_columnref_expression.hpp"
#include "duckdb/planner/expression/bound_cast_expression.hpp"
#include "duckdb/planner/expression/bound_comparison_expression.hpp"
#include "duckdb/planner/expression/bound_conjunction_expression.hpp"
#include "duckdb/planner/expression/bound_constant_expression.hpp"
#include "duckdb/planner/expression/bound_function_expression.hpp"
#include "duckdb/planner/expression/bound_operator_expression.hpp"
#include "duckdb/planner/operator/logical_aggregate.hpp"
#include "duckdb/planner/operator/logical_any_join.hpp"
#include "duckdb/planner/operator/logical_comparison_join.hpp"
#include "duckdb/planner/operator/logical_get.hpp"
#include "duckdb/planner/operator/logical_limit.hpp"
#include "duckdb/planner/operator/logical_order.hpp"
#include "duckdb/planner/operator/logical_projection.hpp"
#include <algorithm>
#include <cmath>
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
    case LogicalTypeId::DOUBLE: return;
    case LogicalTypeId::VARCHAR: Require(StringType::GetCollation(type).empty(), "column collation"); return;
    case LogicalTypeId::DECIMAL: throw Unsupported{"DECIMAL type"};
    case LogicalTypeId::DATE: throw Unsupported{"DATE type"};
    case LogicalTypeId::HUGEINT: throw Unsupported{"HUGEINT type"};
    default: throw Unsupported{"column or expression type"};
    }
}

class Writer {
    string json;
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
    void Scalar(const Expression &expr, const Bindings &scope, idx_t depth) {
        Require(depth < 12 && ++nodes <= 4096, "expression depth or size limit");
        CheckType(expr.return_type);
        auto type = expr.GetExpressionType();
        switch (expr.GetExpressionClass()) {
        case ExpressionClass::BOUND_COLUMN_REF: {
            const auto &ref = expr.Cast<BoundColumnRefExpression>();
            auto pos = std::find(scope.begin(), scope.end(), ref.binding);
            Require(!ref.depth && pos != scope.end(), "correlated or unknown column");
            Put(R"({"op":"col","index":)");
            Put(std::to_string(pos - scope.begin()));
            break;
        }
        case ExpressionClass::BOUND_CONSTANT: {
            const auto &v = expr.Cast<BoundConstantExpression>().value;
            Require(!v.IsNull(), "NULL literal");
            if (expr.return_type.id() == LogicalTypeId::DOUBLE) {
                Require(std::isfinite(v.GetValue<double>()), "non-finite number");
            }
            Put(R"({"op":"lit","ty":)");
            Quote(expr.return_type.ToString());
            Put(R"(,"value":)");
            Quote(v.ToString());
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
        case ExpressionClass::BOUND_FUNCTION: {
            const auto &fn = expr.Cast<BoundFunctionExpression>();
            const auto &name = fn.function.name;
            Require(fn.children.size() == 2 && !fn.IsVolatile(), "scalar function");
            if (name == "~~" || name == "!~~") {
                Call(name == "~~" ? "like" : "not_like", expr.return_type);
            } else {
                Require(!fn.bind_info && (name == "+" || name == "-" || name == "*"), "scalar function");
                Call(name == "+" ? "add" : name == "-" ? "subtract" : "multiply", expr.return_type);
            }
            Args(fn.children, scope, depth + 1);
            break;
        }
        case ExpressionClass::BOUND_AGGREGATE: {
            const auto &agg = expr.Cast<BoundAggregateExpression>();
            Require(!agg.filter && !agg.order_bys && !agg.bind_info, "aggregate modifier");
            Put(R"({"op":"measure","name":)");
            Quote(agg.function.name);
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
            Put(R"({"op":"cast","ty":)");
            Quote(expr.return_type.ToString());
            Put(R"(,"safe":)");
            Put(cast.try_cast ? "true" : "false");
            Put(R"(,"input":)");
            Scalar(*cast.child, scope, depth + 1);
            break;
        }
        case ExpressionClass::BOUND_CASE: throw Unsupported{"CASE expression"};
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
        Strings(Identity(*table));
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

    Bindings Join(const LogicalOperator &op, idx_t depth) {
        Require(op.children.size() == 2 && op.expressions.empty(), "unexpected join inputs");
        const bool cross = op.type == Op::LOGICAL_CROSS_PRODUCT;
        if (cross) {
            Put(R"({"op":"cross","left":)");
        } else {
            auto type = op.Cast<LogicalJoin>().join_type;
            Require(type == JoinType::INNER || type == JoinType::LEFT, "join type");
            Put(type == JoinType::INNER ? R"({"op":"join","left":)" : R"({"op":"left_join","left":)");
        }
        auto both = Relation(*op.children[0], depth + 1);
        Put(R"(,"right":)");
        auto right = Relation(*op.children[1], depth + 1);
        Require(both.size() + right.size() <= 1024, "join width limit");
        both.insert(both.end(), right.begin(), right.end());
        if (op.type == Op::LOGICAL_ANY_JOIN) {
            Put(R"(,"condition":)");
            Scalar(*op.Cast<LogicalAnyJoin>().condition, both, 0);
        } else if (!cross) {
            const auto &join = op.Cast<LogicalComparisonJoin>();
            Require(!join.conditions.empty() && join.duplicate_eliminated_columns.empty() && !join.filter_pushdown,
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
        return both;
    }

    Bindings Relation(const LogicalOperator &op, idx_t depth) {
        Require(depth < 20 && ++nodes <= 4096, "relation depth or size limit");
        Require(!op.HasProjectionMap(), "operator projection map");
        const char *kind;
        switch (op.type) {
        case Op::LOGICAL_GET: return Read(op.Cast<LogicalGet>());
        case Op::LOGICAL_COMPARISON_JOIN:
        case Op::LOGICAL_ANY_JOIN:
        case Op::LOGICAL_CROSS_PRODUCT: return Join(op, depth);
        case Op::LOGICAL_PROJECTION: kind = "project"; break;
        case Op::LOGICAL_FILTER: kind = "filter"; break;
        case Op::LOGICAL_AGGREGATE_AND_GROUP_BY: kind = "aggregate"; break;
        case Op::LOGICAL_ORDER_BY: kind = "sort"; break;
        case Op::LOGICAL_LIMIT: kind = "fetch"; break;
        case Op::LOGICAL_DEPENDENT_JOIN: throw Unsupported{"dependent join"};
        case Op::LOGICAL_DISTINCT: throw Unsupported{"DISTINCT"};
        case Op::LOGICAL_WINDOW: throw Unsupported{"window"};
        case Op::LOGICAL_MATERIALIZED_CTE: throw Unsupported{"materialized CTE"};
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
    ~Result() {
        if (value.bytes) loom_free_bytes(value.bytes, value.len);
        if (value.text) loom_free_cstr(value.text);
    }
};
} // namespace

bool Inspect(const BoundStatement &statement, const Tables &grants, Report &report) {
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
        Writer writer;
        Result result;
        auto status = loom_duckdb_audit(writer.Write(statement, grants), &result.value);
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
