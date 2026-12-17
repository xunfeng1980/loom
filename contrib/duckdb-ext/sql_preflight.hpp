#pragma once

#include "audit/bound.hpp"
#include "duckdb/catalog/catalog_entry/schema_catalog_entry.hpp"
#include "duckdb/parser/expression/cast_expression.hpp"
#include "duckdb/parser/expression/function_expression.hpp"
#include "duckdb/parser/expression/subquery_expression.hpp"
#include "duckdb/parser/expression/type_expression.hpp"
#include "duckdb/catalog/catalog_entry/table_catalog_entry.hpp"
#include "duckdb/parser/parsed_expression_iterator.hpp"
#include "duckdb/parser/query_node/select_node.hpp"
#include "duckdb/parser/statement/select_statement.hpp"
#include "duckdb/parser/tableref/basetableref.hpp"
#include "duckdb/parser/tableref/joinref.hpp"
#include "duckdb/parser/tableref/subqueryref.hpp"

namespace duckdb::loom_audit {

// DuckDB may open files, expand macros or invoke table functions during binding.
// Check the parsed tree first, including unused CTEs and nested expressions.
// The independent bound scan inventory and plan verifier still run afterwards.
struct Preflight {
    ClientContext &context;
    const Tables &allowed;
    bool exporting;
    Tables resolved;
    ExportNames exports;

    void Query(QueryNode &node, Tables ctes = {}, idx_t depth = 0) {
        CheckDepth(depth);
        if (node.type != QueryNodeType::SELECT_NODE) throw BinderException("expected a nonrecursive SELECT");
        auto &select = node.Cast<SelectNode>();
        if (select.sample || select.qualify) throw BinderException("unsupported SELECT clause");
        for (auto &cte : node.cte_map.map) {
            if (!cte.second->key_targets.empty()) throw BinderException("unsupported CTE keys");
            Query(*cte.second->query->node, ctes, depth + 1);
            ctes.insert(StringUtil::Lower(cte.first));
        }
        Source(*select.from_table, ctes, depth + 1);
        auto visit = [&](unique_ptr<ParsedExpression> &expr) {
            if (expr) Expression(*expr, ctes, depth + 1);
        };
        for (auto &expr : select.select_list) visit(expr);
        for (auto &expr : select.groups.group_expressions) visit(expr);
        visit(select.where_clause);
        visit(select.having);
        ParsedExpressionIterator::EnumerateQueryNodeModifiers(node, visit);
    }

private:
    static void CheckDepth(idx_t depth) {
        if (depth >= 64) throw BinderException("SELECT nesting limit exceeded");
    }

    void Source(TableRef &ref, const Tables &ctes, idx_t depth) {
        CheckDepth(depth);
        if (ref.sample) throw BinderException("sampling is unsupported");
        switch (ref.type) {
        case TableReferenceType::JOIN: {
            auto &join = ref.Cast<JoinRef>();
            Source(*join.left, ctes, depth + 1);
            Source(*join.right, ctes, depth + 1);
            if (join.condition) Expression(*join.condition, ctes, depth + 1);
            return;
        }
        case TableReferenceType::SUBQUERY:
            Query(*ref.Cast<SubqueryRef>().subquery->node, ctes, depth + 1);
            return;
        case TableReferenceType::BASE_TABLE:
            return Table(ref.Cast<BaseTableRef>(), ctes);
        case TableReferenceType::EMPTY_FROM:
            return;
        default:
            throw BinderException("expected a DuckDB base table or a subquery");
        }
    }

    void Table(BaseTableRef &ref, const Tables &ctes) {
        if (ref.at_clause) throw BinderException("table versions are unsupported");
        vector<string> parts;
        if (!ref.catalog_name.empty()) parts.push_back(ref.catalog_name);
        if (!ref.schema_name.empty()) parts.push_back(ref.schema_name);
        parts.push_back(ref.table_name);
        if (parts.size() == 1 && ctes.count(StringUtil::Lower(ref.table_name))) return;
        for (auto &part : parts) {
            if (part.empty() || part.size() > 256 || StringUtil::StartsWith(StringUtil::Lower(part), "__loom_") ||
                part.find_first_of("./\\:*?[]") != string::npos) {
                throw BinderException("expected a base table identifier");
            }
        }
        auto name = StringUtil::Join(parts, ".");
        if (!exporting && !allowed.count(name)) throw BinderException("denied: named table not granted in tables");
        auto entry = Catalog::GetEntry(context, ref.catalog_name, ref.schema_name,
                                       EntryLookupInfo(CatalogType::TABLE_ENTRY, ref.table_name),
                                       OnEntryNotFound::RETURN_NULL);
        if (!entry || entry->type != CatalogType::TABLE_ENTRY || entry->internal ||
            !entry->ParentCatalog().IsDuckCatalog()) {
            throw BinderException("expected an existing DuckDB base table");
        }
        const auto &table = entry->Cast<TableCatalogEntry>();
        if (table.HasGeneratedColumns()) throw BinderException("generated columns are unsupported");
        const auto &fields = table.GetColumns();
        if (fields.empty() || fields.LogicalColumnCount() > 1024) throw BinderException("invalid table width");
        for (idx_t i = 0; i < fields.LogicalColumnCount(); i++) {
            auto &type = fields.GetColumn(LogicalIndex(i)).Type();
            if (type.id() == LogicalTypeId::VARCHAR && !StringType::GetCollation(type).empty()) {
                throw BinderException("column collations are unsupported");
            }
        }
        auto full = table.ParentCatalog().GetName() + "." + table.ParentSchema().name + "." + table.name;
        resolved.insert(full);
        if (exporting) {
            auto existing = exports.emplace(full, parts);
            if (!existing.second && existing.first->second != parts) {
                throw BinderException("use a consistent spelling for each exported table");
            }
        }
    }

    void Function(const FunctionExpression &fn) {
        static const Tables functions = {"+", "-", "*", "/", "~~", "!~~", "avg", "count", "count_star",
                                         "sum", "min", "max", "date_part", "year", "substring", "prefix",
                                         "suffix", "starts_with", "ends_with", "contains"};
        // EXTRACT and SUBSTRING are parsed with an explicit main schema.
        if ((!fn.schema.empty() && fn.schema != DEFAULT_SCHEMA) || !fn.catalog.empty() ||
            !functions.count(fn.function_name) || fn.export_state) {
            throw BinderException("unsupported function %s.%s.%s", fn.catalog, fn.schema, fn.function_name);
        }
        auto entry = Catalog::GetEntry(context, INVALID_CATALOG, fn.schema,
                                       EntryLookupInfo(CatalogType::SCALAR_FUNCTION_ENTRY, fn.function_name),
                                       OnEntryNotFound::RETURN_NULL);
        if (!entry || (entry->type != CatalogType::SCALAR_FUNCTION_ENTRY &&
                       entry->type != CatalogType::AGGREGATE_FUNCTION_ENTRY) ||
            !entry->ParentCatalog().IsSystemCatalog()) {
            throw BinderException("expected a built-in function");
        }
    }

    void Expression(ParsedExpression &expr, const Tables &ctes, idx_t depth) {
        CheckDepth(depth);
        switch (expr.GetExpressionClass()) {
        case ExpressionClass::FUNCTION:
            Function(expr.Cast<FunctionExpression>());
            break;
        case ExpressionClass::SUBQUERY:
            Query(*expr.Cast<SubqueryExpression>().subquery->node, ctes, depth + 1);
            break;
        case ExpressionClass::CAST: {
            static const Tables types = {"INTEGER", "BIGINT", "HUGEINT", "BOOLEAN", "DOUBLE", "DECIMAL",
                                         "VARCHAR", "DATE", "INTERVAL"};
            const auto &target = expr.Cast<CastExpression>().cast_type;
            if (target.id() == LogicalTypeId::UNBOUND) {
                const auto &type = UnboundType::GetTypeExpression(target)->Cast<TypeExpression>();
                if (!type.GetCatalog().empty() || !type.GetSchema().empty() || !types.count(type.GetTypeName())) {
                    throw BinderException("unsupported cast");
                }
                for (const auto &arg : type.GetChildren()) {
                    if (arg->GetExpressionClass() != ExpressionClass::CONSTANT) {
                        throw BinderException("expected literal type parameters");
                    }
                }
            } else if (!types.count(LogicalTypeIdToString(target.id()))) {
                throw BinderException("unsupported cast");
            }
            break;
        }
        case ExpressionClass::BETWEEN:
        case ExpressionClass::CASE:
        case ExpressionClass::COLUMN_REF:
        case ExpressionClass::COMPARISON:
        case ExpressionClass::CONJUNCTION:
        case ExpressionClass::CONSTANT:
        case ExpressionClass::OPERATOR:
        case ExpressionClass::STAR:
        case ExpressionClass::POSITIONAL_REFERENCE:
            break;
        default:
            throw BinderException("unsupported expression");
        }
        ParsedExpressionIterator::EnumerateChildren(expr, [&](ParsedExpression &child) {
            Expression(child, ctes, depth + 1);
        });
    }
};
} // namespace duckdb::loom_audit
