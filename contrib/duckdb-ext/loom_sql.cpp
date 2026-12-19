// Both explicit SQL entry points use the same bound-plan producer as audit.
#include "loom_sql.hpp"
#include "sql_preflight.hpp"
#ifdef LOOM_UDF_JIT
#include "loom_execution_provider.hpp"
#endif
#include "duckdb/parser/parser.hpp"
#include "duckdb/catalog/catalog_entry/table_function_catalog_entry.hpp"

extern "C" {
#include "loom.h"
#include "loom_duckdb.h"
}

namespace duckdb {
namespace {

loom_audit::Compiled Prepare(ClientContext &context, TableFunctionBindInput &input, bool exporting) {
    if (input.inputs.empty() || input.inputs[0].IsNull()) throw BinderException("Loom requires a SELECT");
    auto &sql = StringValue::Get(input.inputs[0]);
    if (sql.empty() || sql.size() > LOOM_SQL_MAX_BYTES || sql.find('\0') != string::npos) {
        throw BinderException("Loom requires a SELECT up to 16 KiB without NULs");
    }
    loom_audit::Tables tables;
    auto grants = input.named_parameters.find("tables");
    if (grants != input.named_parameters.end()) {
        if (grants->second.IsNull()) throw BinderException("loom_query requires non-null tables");
        auto &names = ListValue::GetChildren(grants->second);
        if (names.size() > 2048) throw BinderException("too many table grants");
        for (auto &name : names) {
            if (name.IsNull() || StringValue::Get(name).empty() || StringValue::Get(name).find('\0') != string::npos) {
                throw BinderException("loom_query requires non-empty table names without NULs");
            }
            tables.insert(StringValue::Get(name));
        }
    }
    try {
        auto options = context.GetParserOptions();
        options.extensions = nullptr;
        options.max_expression_depth = MinValue<idx_t>(options.max_expression_depth, 128);
        Parser parser(options);
        parser.ParseQuery(sql);
        if (parser.statements.size() != 1 || parser.statements[0]->type != StatementType::SELECT_STATEMENT) {
            throw BinderException("expected exactly one SELECT");
        }
        auto statement = std::move(parser.statements[0]);
        loom_audit::Preflight guard {context, tables, exporting, {}, {}};
        guard.Query(*statement->Cast<SelectStatement>().node);
        return loom_audit::CompileBound(context, std::move(statement), guard.resolved, exporting, guard.exports);
    } catch (const std::exception &ex) {
        throw BinderException("Loom rejected SELECT: %s", ErrorData(ex).RawMessage());
    }
}

unique_ptr<TableRef> QueryBind(ClientContext &context, TableFunctionBindInput &input) {
    auto compiled = Prepare(context, input, false);
    vector<const char *> names;
    for (auto &table : compiled.tables) names.push_back(table.c_str());
    char *text = nullptr;
    auto rc = loom_plan_compile(compiled.bytes.data(), compiled.bytes.size(), names.data(), names.size(),
                                nullptr, 0, &text);
    std::unique_ptr<char, decltype(&loom_free_cstr)> result(text, &loom_free_cstr);
    if (rc || !text) throw BinderException("Loom rejected SELECT: %s", text ? text : "plan compilation failed");
    return BindLoomSelectOrJit(context, input, compiled.bytes.data(), compiled.bytes.size(), text);
}

struct ExportData : TableFunctionData {
    string path;
    vector<uint8_t> bytes;
};

struct ExportState : GlobalTableFunctionState {
    bool done = false;
};

unique_ptr<FunctionData> ExportBind(ClientContext &context, TableFunctionBindInput &input,
                                    vector<LogicalType> &types, vector<string> &names) {
    if (input.inputs[1].IsNull()) throw BinderException("loom_compile requires a local output file");
    auto data = make_uniq<ExportData>();
    data->path = StringValue::Get(input.inputs[1]);
    auto &path = data->path;
    if (path.empty() || path.find('\0') != string::npos || path.find("://") != string::npos ||
        FileSystem::IsRemoteFile(path)) {
        throw BinderException("loom_compile requires a local output file");
    }
    data->bytes = Prepare(context, input, true).bytes;
    names = {"path", "bytes"};
    types = {LogicalType::VARCHAR, LogicalType::UBIGINT};
    return data;
}

void ExportExecute(ClientContext &context, TableFunctionInput &input, DataChunk &out) {
    auto &state = input.global_state->Cast<ExportState>();
    if (state.done) return;
    state.done = true;
    auto &data = input.bind_data->Cast<ExportData>();
    // Never create files on EXPLAIN or PREPARE. Open in the caller's
    // filesystem at execution time and never truncate a pre-existing path.
    auto &fs = FileSystem::GetFileSystem(context);
    auto file = fs.OpenFile(data.path, FileFlags::FILE_FLAGS_WRITE | FileFlags::FILE_FLAGS_FILE_CREATE |
                                       FileFlags::FILE_FLAGS_EXCLUSIVE_CREATE | FileFlags::FILE_FLAGS_PRIVATE);
    try {
        if (file->GetType() != FileType::FILE_TYPE_REGULAR) {
            throw IOException("loom_compile requires a regular output file");
        }
        file->Write(QueryContext(context), const_cast<uint8_t *>(data.bytes.data()), data.bytes.size(), 0);
        file->Close();
    } catch (...) {
        file.reset();
        fs.TryRemoveFile(data.path);
        throw;
    }
    out.SetValue(0, 0, Value(data.path));
    out.SetValue(1, 0, Value::UBIGINT(data.bytes.size()));
    out.SetCardinality(1);
}
} // namespace

unique_ptr<TableRef> BindLoomSelect(ClientContext &context, TableFunctionBindInput &input, const char *text) {
    auto &catalog = Catalog::GetSystemCatalog(context);
    auto &query = catalog.GetEntry<TableFunctionCatalogEntry>(context, DEFAULT_SCHEMA, "query");
    for (auto &fn : query.functions.functions) {
        if (fn.bind_replace && fn.arguments.size() == 1 && fn.arguments[0] == LogicalType::VARCHAR) {
            vector<Value> values {Value(text)};
            named_parameter_map_t named;
            TableFunctionBindInput replacement(values, named, input.input_table_types, input.input_table_names,
                                               fn.function_info, input.binder, fn, input.ref);
            return fn.bind_replace(context, replacement);
        }
    }
    throw BinderException("Loom requires DuckDB's built-in query(VARCHAR) binder");
}

unique_ptr<TableRef> BindLoomSelectOrJit(ClientContext &context, TableFunctionBindInput &input,
                                         const uint8_t *plan_bytes, uintptr_t plan_len, const char *native_sql) {
#ifdef LOOM_UDF_JIT
    return TryBindLoomJit(context, input, plan_bytes, plan_len, native_sql);
#else
    return BindLoomSelect(context, input, native_sql);
#endif
}

void RegisterLoomDecodeSql(ExtensionLoader &loader);

void RegisterLoomSql(ExtensionLoader &loader) {
    RegisterLoomDecodeSql(loader);
    TableFunction query("loom_query", {LogicalType::VARCHAR}, nullptr);
    query.named_parameters["tables"] = LogicalType::LIST(LogicalType::VARCHAR);
#ifdef LOOM_UDF_JIT
    RegisterLoomJitLimitParameters(query);
#endif
    query.bind_replace = QueryBind;
    loader.RegisterFunction(query);

    TableFunction compile("loom_compile", {LogicalType::VARCHAR, LogicalType::VARCHAR}, ExportExecute, ExportBind,
                          [](ClientContext &, TableFunctionInitInput &) -> unique_ptr<GlobalTableFunctionState> {
                              return make_uniq<ExportState>();
                          });
    loader.RegisterFunction(compile);
}
} // namespace duckdb
