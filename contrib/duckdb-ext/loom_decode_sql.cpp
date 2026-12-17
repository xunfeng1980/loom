// An opt-in optimization of trusted DuckDB SQL. The strict loom_query and
// plan-only host never call this code. The original SELECT is the fallback.
#include "loom_sql.hpp"
#include "duckdb/parser/expression/columnref_expression.hpp"
#include "duckdb/parser/expression/comparison_expression.hpp"
#include "duckdb/parser/expression/constant_expression.hpp"
#include "duckdb/parser/expression/function_expression.hpp"
#include "duckdb/parser/query_node/recursive_cte_node.hpp"
#include "duckdb/parser/query_node/select_node.hpp"
#include "duckdb/parser/tableref/basetableref.hpp"
#include "duckdb/parser/tableref/joinref.hpp"
#include "duckdb/parser/tableref/subqueryref.hpp"
#include "duckdb/parser/tableref/table_function_ref.hpp"
#include <cstring>

extern "C" {
#include "loom.h"
#include "loom_duckdb.h"
}

namespace duckdb {
namespace {

// These are also ordinary DuckDB scalar functions. Exactly the same SQL can
// run without the optimizer, including on builds without LLVM.
template <LoomDecodeOp OP>
void ReadWord(DataChunk &args, ExpressionState &, Vector &out) {
    BinaryExecutor::Execute<string_t, int32_t, int32_t>(
        args.data[0], args.data[1], out, args.size(), [](string_t bytes, int32_t pos) -> int32_t {
            constexpr uint64_t width = OP == LoomReadI32LE ? 4 : 1;
            if (pos < 0 || uint64_t(pos) + width > bytes.GetSize()) {
                throw OutOfRangeException("Loom byte read out of bounds");
            }
            auto p = reinterpret_cast<const uint8_t *>(bytes.GetData()) + pos;
            if (OP == LoomReadU8) return p[0];
            if (OP == LoomReadI8) return p[0] < 128 ? p[0] : int32_t(p[0]) - 256;
            uint32_t bits = p[0] | (uint32_t(p[1]) << 8) | (uint32_t(p[2]) << 16) | (uint32_t(p[3]) << 24);
            int32_t result;
            std::memcpy(&result, &bits, sizeof(result));
            return result;
        });
}

bool Column(const ParsedExpression &e, const string &name) {
    if (e.GetExpressionClass() != ExpressionClass::COLUMN_REF || e.HasAlias()) return false;
    auto &parts = e.Cast<ColumnRefExpression>().column_names;
    return parts.size() == 1 && StringUtil::CIEquals(parts[0], name);
}

bool Int(const ParsedExpression &e, int32_t value) {
    if (e.GetExpressionClass() != ExpressionClass::CONSTANT || e.HasAlias()) return false;
    auto &v = e.Cast<ConstantExpression>().value;
    return !v.IsNull() && v.type() == LogicalType::INTEGER && v.GetValue<int32_t>() == value;
}

bool Source(const TableRef &ref, const string &name) {
    if (ref.type != TableReferenceType::BASE_TABLE || ref.sample || !ref.alias.empty() ||
        !ref.column_name_alias.empty()) return false;
    auto &table = ref.Cast<BaseTableRef>();
    return !table.at_clause && table.schema_name.empty() && table.catalog_name.empty() &&
           StringUtil::CIEquals(table.table_name, name);
}

bool Plain(const SelectNode &s, idx_t width) {
    return s.select_list.size() == width && s.from_table && !s.sample && !s.having && !s.qualify &&
           s.groups.group_expressions.empty() && s.groups.grouping_sets.empty() &&
           s.aggregate_handling == AggregateHandling::STANDARD_HANDLING &&
           s.modifiers.empty() && s.cte_map.map.empty();
}

struct Matcher {
    explicit Matcher(ClientContext &context) : context(context) {}
    ClientContext &context;
    const char *reason = "unsupported decoder CTE shape";
    string path, cursor, previous;
    vector<LoomDecodeOp> ops;
    idx_t reads = 0;

    // Reject shadowed functions, casts, aliases and extra clauses. In those
    // cases the native binder remains responsible for their actual meaning.
    const FunctionExpression *Call(const ParsedExpression &e, const string &name, idx_t arity,
                                   CatalogType type = CatalogType::SCALAR_FUNCTION_ENTRY) const {
        if (e.GetExpressionClass() != ExpressionClass::FUNCTION || e.HasAlias()) return nullptr;
        auto &fn = e.Cast<FunctionExpression>();
        if (fn.function_name != name || !fn.catalog.empty() || !fn.schema.empty() ||
            fn.children.size() != arity || fn.filter || fn.distinct || fn.export_state ||
            (fn.order_bys && !fn.order_bys->orders.empty())) return nullptr;
        auto entry = Catalog::GetEntry(context, INVALID_CATALOG, INVALID_SCHEMA,
                                       EntryLookupInfo(type, name), OnEntryNotFound::RETURN_NULL);
        return entry && entry->type == type && entry->ParentCatalog().IsSystemCatalog() ? &fn : nullptr;
    }

    bool Input(const SelectNode &s) {
        if (!Plain(s, 1) || s.where_clause || !Column(*s.select_list[0], "content") ||
            s.from_table->type != TableReferenceType::TABLE_FUNCTION) return false;
        auto &ref = s.from_table->Cast<TableFunctionRef>();
        if (ref.sample || ref.subquery || !ref.alias.empty() || !ref.column_name_alias.empty() ||
            ref.with_ordinality != OrdinalityType::WITHOUT_ORDINALITY) return false;
        auto fn = Call(*ref.function, "read_blob", 1, CatalogType::TABLE_FUNCTION_ENTRY);
        if (!fn || fn->children[0]->GetExpressionClass() != ExpressionClass::CONSTANT ||
            fn->children[0]->HasAlias()) return false;
        auto &file = fn->children[0]->Cast<ConstantExpression>().value;
        if (file.IsNull() || file.type() != LogicalType::VARCHAR) return false;
        path = StringValue::Get(file);
        return !path.empty() && path.find('\0') == string::npos && !FileSystem::IsRemoteFile(path) &&
               !FileSystem::HasGlob(path) && path.find("://") == string::npos && path.front() != '~';
    }

    // Lower the typed integer recurrence in evaluation order. Exactly one
    // byte must be consumed per step. A second read at pos cannot be fused.
    bool Body(const ParsedExpression &e, idx_t depth = 0) {
        if (depth >= LOOM_DECODE_MAX_OPS || ops.size() >= LOOM_DECODE_MAX_OPS) return false;
        if (Column(e, previous)) {
            ops.push_back(LoomPrevious);
            return true;
        }
        if (e.GetExpressionClass() != ExpressionClass::FUNCTION) return false;
        const auto &name = e.Cast<FunctionExpression>().function_name;
        if (name != "loom_i8" && name != "loom_u8" && name != "+" && name != "-" && name != "xor") return false;
        auto fn = Call(e, name, 2);
        if (!fn) return false;
        auto &args = fn->children;
        if (name == "loom_i8" || name == "loom_u8") {
            if (!Column(*args[0], "content") || !Column(*args[1], cursor) || ++reads != 1) return false;
            ops.push_back(name == "loom_i8" ? LoomReadI8 : LoomReadU8);
            return true;
        }
        if (!Body(*args[0], depth + 1) || !Body(*args[1], depth + 1) || ops.size() >= LOOM_DECODE_MAX_OPS) return false;
        ops.push_back(name == "+" ? LoomAddI32 : name == "-" ? LoomSubI32 : LoomXorI32);
        return true;
    }

    bool Match(QueryNode &root) {
        auto &ctes = root.cte_map.map;
        if (root.type != QueryNodeType::SELECT_NODE || ctes.size() != 2) return false;
        auto &source = *ctes.begin();
        auto &fold = *ctes.rbegin();
        auto &outer = root.Cast<SelectNode>();
        if (!outer.from_table || !Source(*outer.from_table, fold.first) ||
            !source.second->aliases.empty() || !source.second->key_targets.empty() ||
            source.second->query->node->type != QueryNodeType::SELECT_NODE ||
            !Input(source.second->query->node->Cast<SelectNode>()) ||
            fold.second->query->node->type != QueryNodeType::RECURSIVE_CTE_NODE ||
            fold.second->aliases.size() != 2 || !fold.second->key_targets.empty()) return false;
        auto &loop = fold.second->query->node->Cast<RecursiveCTENode>();
        if (!loop.union_all || !loop.key_targets.empty() || !loop.modifiers.empty() ||
            !loop.cte_map.map.empty() || loop.left->type != QueryNodeType::SELECT_NODE ||
            loop.right->type != QueryNodeType::SELECT_NODE || loop.aliases != fold.second->aliases) return false;
        cursor = loop.aliases[0];
        previous = loop.aliases[1];
        if (StringUtil::CIEquals(cursor, previous) || StringUtil::CIEquals(cursor, "content") ||
            StringUtil::CIEquals(previous, "content")) return false;
        auto &seed = loop.left->Cast<SelectNode>();
        auto &step = loop.right->Cast<SelectNode>();
        if (!Plain(seed, 2) || seed.where_clause || !Source(*seed.from_table, source.first) ||
            !Int(*seed.select_list[0], 4) || !Plain(step, 2) || !step.where_clause ||
            step.from_table->type != TableReferenceType::JOIN) return false;
        auto head = Call(*seed.select_list[1], "loom_i32le", 2);
        if (!head || !Column(*head->children[0], "content") || !Int(*head->children[1], 0)) return false;
        auto &join = step.from_table->Cast<JoinRef>();
        if (join.ref_type != JoinRefType::CROSS || join.type != JoinType::INNER || join.condition ||
            join.sample || !join.alias.empty() || !join.column_name_alias.empty() || !join.using_columns.empty() ||
            !Source(*join.left, fold.first) || !Source(*join.right, source.first)) return false;
        reason = "unproven byte cursor or termination bound";
        auto advance = Call(*step.select_list[0], "+", 2);
        if (!advance || !Column(*advance->children[0], cursor) || !Int(*advance->children[1], 1) ||
            step.where_clause->GetExpressionType() != ExpressionType::COMPARE_LESSTHAN) return false;
        auto &test = step.where_clause->Cast<ComparisonExpression>();
        auto length = Call(*test.right, "octet_length", 1);
        if (!Column(*test.left, cursor) || !length || !Column(*length->children[0], "content")) return false;
        reason = "unsupported step expression or byte consumption";
        return Body(*step.select_list[1]) && reads == 1;
    }
};

struct Decision : TableFunctionData {
    string route = "duckdb";
    string reason;
    string path;
    Value plan = Value(LogicalType::BLOB);
};

unique_ptr<Decision> Decide(ClientContext &context, QueryNode &node) {
    auto result = make_uniq<Decision>();
    Matcher match(context);
    if (!match.Match(node)) {
        result->reason = match.reason;
        return result;
    }
    auto &fs = FileSystem::GetFileSystem(context);
    // read_blob allows empty matches, including missing paths. Preserve that
    // behavior while propagating any permission errors from DuckDB.
    if (!fs.FileExists(match.path)) {
        result->reason = "no local file match";
        return result;
    }
    auto file = fs.OpenFile(match.path, FileFlags::FILE_FLAGS_READ);
    if (file->GetType() != FileType::FILE_TYPE_REGULAR) {
        result->reason = "not a regular file";
        return result;
    }
    auto size = file->GetFileSize();
    if (size < 4) throw BinderException("Loom byte read out of bounds: truncated seed");
    if (size > LOOM_SQL_DECODE_MAX_INPUT) {
        result->reason = "outside DecodeScan row budget";
        return result;
    }
    vector<uint8_t> data(size);
    file->Read(data.data(), size, 0);
    LoomSqlResult plan {};
    auto rc = loom_duckdb_decode_plan(data.data(), size, match.ops.data(), match.ops.size(), &plan);
    auto release = [&](uint8_t *p) { loom_free_bytes(p, plan.len); };
    std::unique_ptr<uint8_t, decltype(release)> bytes(plan.bytes, release);
    if (rc || !bytes || !plan.len) throw BinderException("Loom rejected the generated decoder");
    result->plan = Value::BLOB(bytes.get(), plan.len);
    result->path = match.path;
#ifdef LOOM_UDF_JIT
    result->route = "loom_jit";
    result->reason = "verified DecodeScan";
#else
    result->reason = "LLVM unavailable";
#endif
    return result;
}

unique_ptr<TableRef> Parse(ClientContext &context, TableFunctionBindInput &input) {
    if (input.inputs.empty() || input.inputs[0].IsNull()) throw BinderException("expected a decoder SELECT");
    auto &sql = StringValue::Get(input.inputs[0]);
    if (sql.empty() || sql.size() > LOOM_SQL_MAX_BYTES || sql.find('\0') != string::npos) {
        throw BinderException("expected one SELECT up to 16 KiB without NULs");
    }
    return BindLoomSelect(context, input, sql.c_str());
}

unique_ptr<TableRef> DecodeSql(ClientContext &context, TableFunctionBindInput &input) {
    auto query = Parse(context, input);
#ifdef LOOM_UDF_JIT
    auto &node = *query->Cast<SubqueryRef>().subquery->node;
    auto decision = Decide(context, node);
    if (decision->route == "loom_jit") {
        // Retain the user's outer SELECT, CTE aliases, filters and ordering.
        // The scan checks the embedded digest against the file before JIT.
        auto replacement = "SELECT (ordinality + 3)::INTEGER, value FROM system.main.loom_scan(" +
                           Value(decision->path).ToSQLString() + ", substrait_bytes := " +
                           decision->plan.ToSQLString() + ") WITH ORDINALITY";
        auto optimized = BindLoomSelect(context, input, replacement.c_str());
        node.cte_map.map.rbegin()->second->query = std::move(optimized->Cast<SubqueryRef>().subquery);
    }
#endif
    return query;
}

unique_ptr<FunctionData> BindDecodeInfo(ClientContext &context, TableFunctionBindInput &input,
                                        vector<LogicalType> &types, vector<string> &names) {
    auto query = Parse(context, input);
    names = {"route", "reason", "plan"};
    types = {LogicalType::VARCHAR, LogicalType::VARCHAR, LogicalType::BLOB};
    return Decide(context, *query->Cast<SubqueryRef>().subquery->node);
}

struct InfoState : GlobalTableFunctionState {
    bool done = false;
};

void Info(ClientContext &, TableFunctionInput &input, DataChunk &out) {
    auto &state = input.global_state->Cast<InfoState>();
    if (state.done) return;
    state.done = true;
    auto &result = input.bind_data->Cast<Decision>();
    out.SetValue(0, 0, Value(result.route));
    out.SetValue(1, 0, Value(result.reason));
    out.SetValue(2, 0, result.plan);
    out.SetCardinality(1);
}
} // namespace

void RegisterLoomDecodeSql(ExtensionLoader &loader) {
    auto add_reader = [&](const string &name, scalar_function_t read) {
        ScalarFunction fn(name, {LogicalType::BLOB, LogicalType::INTEGER}, LogicalType::INTEGER, std::move(read));
        fn.SetFallible();
        loader.RegisterFunction(fn);
    };
    add_reader("loom_i32le", ReadWord<LoomReadI32LE>);
    add_reader("loom_i8", ReadWord<LoomReadI8>);
    add_reader("loom_u8", ReadWord<LoomReadU8>);
    TableFunction decode("loom_decode_sql", {LogicalType::VARCHAR}, nullptr);
    decode.bind_replace = DecodeSql;
    loader.RegisterFunction(decode);
    TableFunction info("loom_decode_info", {LogicalType::VARCHAR}, Info, BindDecodeInfo,
                       [](ClientContext &, TableFunctionInitInput &) -> unique_ptr<GlobalTableFunctionState> {
                           return make_uniq<InfoState>();
                       });
    loader.RegisterFunction(info);
}
} // namespace duckdb
