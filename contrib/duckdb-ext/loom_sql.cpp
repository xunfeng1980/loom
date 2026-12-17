// A SELECT is parsed by the bounded Loom frontend. Only the resulting
// verified query is passed to DuckDB's SQL binder.
#include "loom_sql.hpp"
#include "duckdb/parser/parsed_data/create_table_info.hpp"
#include "duckdb/parser/constraints/not_null_constraint.hpp"
#include "duckdb/catalog/catalog_entry/table_function_catalog_entry.hpp"

extern "C" {
#include "loom.h"
#include "loom_duckdb.h"
}

namespace duckdb {
namespace {

// Keep borrowed catalog strings alive until the next callback. Never run
// DESCRIBE, bind a table function, or open a second connection for metadata.
struct Lookup {
    explicit Lookup(ClientContext &context) : context(context) {}
    ClientContext &context;
    string catalog, schema, name;
    vector<string> names;
    vector<string> types;
    vector<LoomSqlColumn> columns;
};

const char *ReadSchema(void *opaque, const char *name, LoomSqlTable *result) noexcept {
    try {
        auto &lookup = *static_cast<Lookup *>(opaque);
        string table(name);
        string schema = INVALID_SCHEMA;
        auto dot = table.find('.');
        if (dot != string::npos) {
            schema = table.substr(0, dot);
            table.erase(0, dot + 1);
            if (schema.empty() || table.find('.') != string::npos) return "expected [schema.]table";
        }
        if (table.empty()) return "expected a named table";
        auto entry = Catalog::GetEntry(lookup.context, INVALID_CATALOG, schema,
                                       EntryLookupInfo(CatalogType::TABLE_ENTRY, table),
                                       OnEntryNotFound::RETURN_NULL);
        if (!entry || entry->type != CatalogType::TABLE_ENTRY || entry->internal ||
            !entry->ParentCatalog().IsDuckCatalog()) {
            return "expected an existing DuckDB base table";
        }
        auto info = entry->GetInfo();
        if (!info || info->type != CatalogType::TABLE_ENTRY) return "cannot inspect table schema";
        const auto &definition = static_cast<const CreateTableInfo &>(*info);
        auto &fields = definition.columns;
        if (fields.LogicalColumnCount() != fields.PhysicalColumnCount()) return "generated columns are unsupported";
        if (fields.empty() || fields.LogicalColumnCount() > 1024) return "invalid table width";

        lookup.names = fields.GetColumnNames();
        lookup.types.clear();
        lookup.columns.clear();
        lookup.types.reserve(lookup.names.size());
        for (idx_t i = 0; i < lookup.names.size(); ++i) {
            auto &type = fields.GetColumn(LogicalIndex(i)).Type();
            if (type.id() == LogicalTypeId::VARCHAR && !StringType::GetCollation(type).empty()) {
                return "column collations are unsupported";
            }
            lookup.types.push_back(type.ToString());
            lookup.columns.push_back({lookup.names[i].c_str(), lookup.types.back().c_str(), true});
        }
        for (auto &constraint : definition.constraints) {
            if (constraint->type == ConstraintType::NOT_NULL) {
                auto i = constraint->Cast<NotNullConstraint>().index.index;
                if (i >= lookup.columns.size()) return "invalid NOT NULL constraint";
                lookup.columns[i].nullable = false;
            }
        }
        lookup.catalog = entry->ParentCatalog().GetName();
        lookup.schema = definition.schema;
        lookup.name = definition.table;
        *result = {lookup.catalog.c_str(), lookup.schema.c_str(), lookup.name.c_str(),
                   lookup.columns.data(), lookup.columns.size()};
        return nullptr;
    } catch (...) {
        return "DuckDB catalog lookup failed";
    }
}

struct Translation {
    LoomSqlResult result {};
    Translation(const Translation &) = delete;
    Translation &operator=(const Translation &) = delete;
    Translation() = default;
    ~Translation() {
        if (result.bytes) loom_free_bytes(result.bytes, result.len);
        if (result.text) loom_free_cstr(result.text);
    }

    void Prepare(ClientContext &context, TableFunctionBindInput &input, bool export_plan) {
        if (input.inputs.empty() || input.inputs[0].IsNull()) throw BinderException("Loom requires a SELECT");
        auto &sql = StringValue::Get(input.inputs[0]);
        if (sql.empty() || sql.size() > LOOM_SQL_MAX_BYTES || sql.find('\0') != string::npos) {
            throw BinderException("Loom requires a SELECT up to 16 KiB without NULs");
        }
        vector<const char *> tables;
        auto grants = input.named_parameters.find("tables");
        if (grants != input.named_parameters.end()) {
            if (grants->second.IsNull()) throw BinderException("loom_query requires non-null tables");
            for (auto &name : ListValue::GetChildren(grants->second)) {
                if (name.IsNull() || StringValue::Get(name).empty() ||
                    StringValue::Get(name).find('\0') != string::npos) {
                    throw BinderException("loom_query requires non-empty table names without NULs");
                }
                tables.push_back(StringValue::Get(name).c_str());
            }
        }
        Lookup lookup(context);
        auto rc = loom_sql_prepare(sql.c_str(), ReadSchema, &lookup, export_plan, tables.data(), tables.size(), &result);
        if (rc || (export_plan ? !result.bytes || !result.len : !result.text)) {
            throw BinderException("Loom rejected SELECT (code %d): %s", rc,
                                  result.text ? result.text : "translation failed");
        }
    }
};

unique_ptr<TableRef> QueryBind(ClientContext &context, TableFunctionBindInput &input) {
    Translation translation;
    translation.Prepare(context, input, false);
    return BindLoomSelect(context, input, translation.result.text);
}

struct ExportData : TableFunctionData {
    string path;
    Translation translation;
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
    data->translation.Prepare(context, input, true);
    names = {"path", "bytes"};
    types = {LogicalType::VARCHAR, LogicalType::UBIGINT};
    return data;
}

void ExportExecute(ClientContext &context, TableFunctionInput &input, DataChunk &out) {
    auto &state = input.global_state->Cast<ExportState>();
    if (state.done) return;
    state.done = true;
    auto &data = input.bind_data->Cast<ExportData>();
    auto &result = data.translation.result;
    // Never create files on EXPLAIN or PREPARE. Open in the caller's
    // filesystem at execution time and never truncate a pre-existing path.
    auto &fs = FileSystem::GetFileSystem(context);
    auto file = fs.OpenFile(data.path, FileFlags::FILE_FLAGS_WRITE | FileFlags::FILE_FLAGS_FILE_CREATE |
                                       FileFlags::FILE_FLAGS_EXCLUSIVE_CREATE | FileFlags::FILE_FLAGS_PRIVATE);
    try {
        if (file->GetType() != FileType::FILE_TYPE_REGULAR) {
            throw IOException("loom_compile requires a regular output file");
        }
        file->Write(QueryContext(context), result.bytes, result.len, 0);
        file->Close();
    } catch (...) {
        file.reset();
        fs.TryRemoveFile(data.path);
        throw;
    }
    out.SetValue(0, 0, Value(data.path));
    out.SetValue(1, 0, Value::UBIGINT(result.len));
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

void RegisterLoomSql(ExtensionLoader &loader) {
    TableFunction query("loom_query", {LogicalType::VARCHAR}, nullptr);
    query.named_parameters["tables"] = LogicalType::LIST(LogicalType::VARCHAR);
    query.bind_replace = QueryBind;
    loader.RegisterFunction(query);

    TableFunction compile("loom_compile", {LogicalType::VARCHAR, LogicalType::VARCHAR}, ExportExecute, ExportBind,
                          [](ClientContext &, TableFunctionInitInput &) -> unique_ptr<GlobalTableFunctionState> {
                              return make_uniq<ExportState>();
                          });
    loader.RegisterFunction(compile);
}
} // namespace duckdb
