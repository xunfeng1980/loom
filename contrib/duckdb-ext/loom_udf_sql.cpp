// The parser hook runs only after DuckDB rejects the original statement.
// DuckDB parses the ordinary CREATE FUNCTION prefix, including its expression.
#include "loom_udf_sql.hpp"
#include "duckdb/catalog/catalog_entry/duck_schema_entry.hpp"
#include "duckdb/catalog/catalog_entry/scalar_function_catalog_entry.hpp"
#include "duckdb/function/scalar_macro_function.hpp"
#include "duckdb/parser/expression/case_expression.hpp"
#include "duckdb/parser/expression/columnref_expression.hpp"
#include "duckdb/parser/expression/comparison_expression.hpp"
#include "duckdb/parser/expression/conjunction_expression.hpp"
#include "duckdb/parser/expression/function_expression.hpp"
#include "duckdb/parser/parsed_data/create_macro_info.hpp"
#include "duckdb/parser/parsed_data/create_scalar_function_info.hpp"
#include "duckdb/parser/parser.hpp"
#include "duckdb/parser/parser_extension.hpp"
#include "duckdb/parser/statement/create_statement.hpp"
extern "C" {
#include "loom_duckdb.h"
}

using namespace duckdb;

namespace {
struct Definition : ParserExtensionParseData {
    string sql, name, expression, dtype;
    idx_t arity;
    unique_ptr<ParserExtensionParseData> Copy() const override {
        return make_uniq<Definition>(*this);
    }
    string ToString() const override { return sql; }
};

// Use the existing private DuckDB expression bridge. The only strings copied
// into JSON are allowlisted operation names, types, numeric literals and argument ordinals.
string Translate(const ParsedExpression &e, const vector<string> &arguments, const string &dtype, idx_t depth = 0) {
    if (depth > 16 || e.HasAlias()) throw ParserException("USING LOOM: excessive depth or alias");
    if (e.GetExpressionClass() == ExpressionClass::COLUMN_REF) {
        auto &names = e.Cast<ColumnRefExpression>().column_names;
        for (idx_t i = 0; i < arguments.size(); ++i) {
            if (names.size() == 1 && StringUtil::CIEquals(names[0], arguments[i])) {
                return R"({"op":"col","index":)" + std::to_string(i) + "}";
            }
        }
    } else if (e.GetExpressionClass() == ExpressionClass::CONSTANT) {
        auto &v = e.Cast<ConstantExpression>().value;
        if (!v.IsNull() && (v.type() == LogicalType::INTEGER || v.type() == LogicalType::BIGINT ||
            (dtype != "BIGINT" && (v.type().id() == LogicalTypeId::DECIMAL || v.type() == LogicalType::DOUBLE)))) {
            return R"({"op":"lit","ty":")" + dtype + R"(","value":")" + v.ToString() + "\"}";
        }
    } else if (dtype == "BIGINT" && e.GetExpressionClass() == ExpressionClass::CASE) {
        const auto &choice = e.Cast<CaseExpression>();
        if (!choice.else_expr || choice.case_checks.empty()) throw ParserException("USING LOOM requires CASE with ELSE");
        string args;
        for (const auto &arm : choice.case_checks) {
            args += Translate(*arm.when_expr, arguments, dtype, depth + 1) + ",";
            args += Translate(*arm.then_expr, arguments, dtype, depth + 1) + ",";
        }
        return R"({"op":"call","ty":"BIGINT","name":"if_then","args":[)" + args +
               Translate(*choice.else_expr, arguments, dtype, depth + 1) + "]}";
    } else if (dtype == "BIGINT" && e.GetExpressionClass() == ExpressionClass::COMPARISON) {
        const auto &cmp = e.Cast<ComparisonExpression>();
        string name;
        switch (e.GetExpressionType()) {
        case ExpressionType::COMPARE_EQUAL: name = "equal"; break;
        case ExpressionType::COMPARE_NOTEQUAL: name = "not_equal"; break;
        case ExpressionType::COMPARE_LESSTHAN: name = "lt"; break;
        case ExpressionType::COMPARE_LESSTHANOREQUALTO: name = "lte"; break;
        case ExpressionType::COMPARE_GREATERTHAN: name = "gt"; break;
        case ExpressionType::COMPARE_GREATERTHANOREQUALTO: name = "gte"; break;
        default: throw ParserException("USING LOOM unsupported comparison");
        }
        return R"({"op":"call","ty":"BOOLEAN","name":")" + name + R"(","args":[)" +
               Translate(*cmp.left, arguments, dtype, depth + 1) + "," +
               Translate(*cmp.right, arguments, dtype, depth + 1) + "]}";
    } else if (dtype == "BIGINT" && e.GetExpressionClass() == ExpressionClass::CONJUNCTION) {
        string name, args;
        switch (e.GetExpressionType()) {
        case ExpressionType::CONJUNCTION_AND: name = "and"; break;
        case ExpressionType::CONJUNCTION_OR: name = "or"; break;
        default: throw ParserException("USING LOOM unsupported conjunction");
        }
        for (const auto &child : e.Cast<ConjunctionExpression>().children) {
            if (!args.empty()) args += ",";
            args += Translate(*child, arguments, dtype, depth + 1);
        }
        return R"({"op":"call","ty":"BOOLEAN","name":")" + name + R"(","args":[)" + args + "]}";
    } else if (e.GetExpressionClass() == ExpressionClass::FUNCTION) {
        auto &fn = e.Cast<FunctionExpression>();
        auto &op = fn.function_name;
        if (fn.schema.empty() && fn.catalog.empty() && fn.children.size() == 2 && !fn.filter &&
            !fn.distinct && !fn.export_state && (!fn.order_bys || fn.order_bys->orders.empty()) &&
            (op == "+" || op == "-" || op == "*" || op == "least" || op == "greatest")) {
            return R"({"op":"call","ty":")" + dtype + R"(","name":")" + op + R"(","args":[)" +
                   Translate(*fn.children[0], arguments, dtype, depth + 1) + "," +
                   Translate(*fn.children[1], arguments, dtype, depth + 1) + "]}";
        }
    }
    throw ParserException("USING LOOM expects named arguments, numbers, +, -, *, least, greatest or BIGINT CASE");
}

ParserExtensionParseResult Parse(ParserExtensionInfo *, const string &sql) {
    if (sql.size() > LOOM_SQL_MAX_BYTES || sql.find('\0') != string::npos) return {};
    auto tokens = Parser::Tokenize(sql);
    auto word = [&](idx_t i) {
        auto end = i + 1 < tokens.size() ? tokens[i + 1].start : sql.size();
        auto text = sql.substr(tokens[i].start, end - tokens[i].start);
        StringUtil::Trim(text);
        return StringUtil::Lower(text);
    };
    auto n = tokens.size();
    if (n && word(n - 1) == ";") --n;
    if (n < 5 || word(n - 2) != "using" || word(n - 1) != "loom") return {};
    idx_t first = 0;
    while (first < n && tokens[first].type == SimplifiedTokenType::SIMPLIFIED_TOKEN_COMMENT) ++first;
    if (first + 2 >= n || word(first) != "create" || word(first + 1) != "function") return {};

    ParserOptions options;
    options.extensions = nullptr;
    options.max_expression_depth = 64;
    Parser parser(options);
    parser.ParseQuery(sql.substr(0, tokens[n - 2].start));
    if (parser.statements.size() != 1 || parser.statements[0]->type != StatementType::CREATE_STATEMENT) return {};
    auto &info = *parser.statements[0]->Cast<CreateStatement>().info;
    if (info.type != CatalogType::MACRO_ENTRY) return {};
    auto &create = info.Cast<CreateMacroInfo>();
    if (!create.schema.empty() || !create.catalog.empty() || create.macros.size() != 1 ||
        create.on_conflict != OnCreateConflict::ERROR_ON_CONFLICT || create.name.empty()) {
        throw ParserException("USING LOOM requires one unqualified function name");
    }
    auto &macro = create.macros[0]->Cast<ScalarMacroFunction>();
    // Parameter types are UNBOUND at this point. Accept built-in names only.
    const auto arity = macro.parameters.size();
    if (!arity || arity > LOOM_UDF_MAX_ARGS || macro.types.size() != arity || !macro.default_parameters.empty()) {
        throw ParserException("USING LOOM requires 1 to 16 named arguments without defaults");
    }
    vector<string> arguments;
    string dtype;
    for (idx_t i = 0; i < arity; ++i) {
        auto name = UnboundType::TryDefaultBind(macro.types[i]).ToString();
        if (i == 0) dtype = name;
        if (name != dtype || (name != "BIGINT" && name != "FLOAT" && name != "DOUBLE")) {
            throw ParserException("USING LOOM requires arguments of the same type (BIGINT, FLOAT or DOUBLE), got %s", name);
        }
        const auto &arg = macro.parameters[i]->Cast<ColumnRefExpression>().column_names;
        if (arg.size() != 1) throw ParserException("USING LOOM requires named arguments");
        for (const auto &previous : arguments) {
            if (StringUtil::CIEquals(previous, arg[0])) throw ParserException("USING LOOM requires distinct argument names");
        }
        arguments.push_back(arg[0]);
    }
    auto data = make_uniq<Definition>();
    data->name = create.name;
    data->sql = sql;
    data->arity = arity;
    data->dtype = dtype;
    data->expression = Translate(*macro.expression, arguments, dtype);
    return ParserExtensionParseResult(std::move(data));
}

struct CreateData : TableFunctionData {
    string name;
    idx_t arity;
    LogicalType dtype;
    LoomSqlBatch batch;
};
struct Invocation : GlobalTableFunctionState {
    bool done = false;
};

unique_ptr<FunctionData> Bind(ClientContext &, TableFunctionBindInput &input,
                              vector<LogicalType> &types, vector<string> &names) {
    auto data = make_uniq<CreateData>();
    data->name = StringValue::Get(input.inputs[0]);
    data->arity = input.inputs[2].GetValue<uint64_t>();
    auto &name = StringValue::Get(input.inputs[3]);
    data->dtype = name == "FLOAT" ? LogicalType::FLOAT : name == "DOUBLE" ? LogicalType::DOUBLE : LogicalType::BIGINT;
    data->batch = BindLoomExpression(StringValue::Get(input.inputs[1]), data->arity, data->dtype);
    types = {LogicalType::VARCHAR, LogicalType::VARCHAR};
    names = {"function_name", "backend"};
    return data;
}

// Publish only during execution, in the calling connection's temporary catalog.
void Execute(ClientContext &context, TableFunctionInput &input, DataChunk &out) {
    auto &state = input.global_state->Cast<Invocation>();
    if (state.done) return;
    state.done = true;
    auto &data = input.bind_data->Cast<CreateData>();
    if (Catalog::GetEntry(context, INVALID_CATALOG, INVALID_SCHEMA,
                          EntryLookupInfo(CatalogType::SCALAR_FUNCTION_ENTRY, data.name),
                          OnEntryNotFound::RETURN_NULL)) {
        throw CatalogException("USING LOOM function %s already exists", data.name);
    }
    ScalarFunction function(data.name, vector<LogicalType>(data.arity, data.dtype), data.dtype,
        [batch = data.batch](DataChunk &args, ExpressionState &, Vector &result) {
            batch(args, result);
        });
    function.SetFallible();
    CreateScalarFunctionInfo info(std::move(function));
    info.temporary = true;
    info.internal = false;
    info.schema = DEFAULT_SCHEMA;
    // DuckDB 1.5.3 FunctionEntry copies internal but skips temporary.
    // Set the flag on the entry before inserting into the temp catalog.
    auto &catalog = Catalog::GetCatalog(context, TEMP_CATALOG);
    auto &schema = catalog.GetSchema(context, DEFAULT_SCHEMA).Cast<DuckSchemaEntry>();
    auto entry = make_uniq<ScalarFunctionCatalogEntry>(catalog, schema, info);
    entry->temporary = true;
    schema.AddEntry(catalog.GetCatalogTransaction(context), std::move(entry), OnCreateConflict::ERROR_ON_CONFLICT);
    out.SetValue(0, 0, Value(data.name));
    out.SetValue(1, 0, Value("LOOM_L2S1_JIT"));
    out.SetCardinality(1);
}

ParserExtensionPlanResult Plan(ParserExtensionInfo *, ClientContext &, unique_ptr<ParserExtensionParseData> data) {
    auto &def = static_cast<Definition &>(*data);
    ParserExtensionPlanResult result;
    result.function = TableFunction("loom_create_function",
        {LogicalType::VARCHAR, LogicalType::VARCHAR, LogicalType::UBIGINT, LogicalType::VARCHAR},
        Execute, Bind, [](ClientContext &, TableFunctionInitInput &) -> unique_ptr<GlobalTableFunctionState> {
            return make_uniq<Invocation>();
        });
    result.parameters = {Value(def.name), Value(def.expression), Value::UBIGINT(def.arity), Value(def.dtype)};
    result.return_type = StatementReturnType::QUERY_RESULT;
    return result;
}
} // namespace

void RegisterLoomSqlUdf(ExtensionLoader &loader) {
    ParserExtension extension;
    extension.parse_function = Parse;
    extension.plan_function = Plan;
    ParserExtension::Register(DBConfig::GetConfig(loader.GetDatabaseInstance()), std::move(extension));
}
