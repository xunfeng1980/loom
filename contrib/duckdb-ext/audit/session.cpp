// Observe one connection's planning events. This is deliberately not an
// execution gate. A failed audit must never change DuckDB's plan or result.
#include "bound.hpp"
#include "duckdb.hpp"
#include "duckdb/catalog/catalog_entry/schema_catalog_entry.hpp"
#include "duckdb/main/client_context_state.hpp"
#include "duckdb/main/extension/extension_loader.hpp"
#include "duckdb/planner/binder.hpp"
#include "duckdb/planner/planner_extension.hpp"
#include <chrono>
#include <deque>

namespace duckdb {
namespace loom_audit {

static constexpr const char *STATE = "loom.duckdb.audit";
static constexpr idx_t MAX_RECORDS = 128;

struct Event : Report {
    uint64_t id = 0;
    uint64_t micros = 0;
};

struct Session : ClientContextState {
    mutex lock;
    bool enabled = false;
    Tables grants;
    uint64_t next_id = 1;
    std::deque<Event> events;
};

static void Observe(PlannerExtensionInput &input, BoundStatement &statement) noexcept {
    try {
        if (!statement.plan) return;
        auto session = input.context.registered_state->Get<Session>(STATE);
        if (!session) return;
        lock_guard<mutex> guard(session->lock);
        if (!session->enabled) return;
        auto &properties = input.binder.GetStatementProperties();
        if (!properties.IsReadOnly() || properties.return_type != StatementReturnType::QUERY_RESULT) return;

        using Clock = std::chrono::steady_clock;
        auto start = Clock::now();
        Event event;
        try {
            if (!Inspect(input.context, statement, session->grants, event)) return;
        } catch (...) {
            event.status = "error";
            event.reason = "bound tree inspection failed";
        }
        event.id = session->next_id++;
        event.micros = std::chrono::duration_cast<std::chrono::microseconds>(Clock::now() - start).count();
        if (session->events.size() == MAX_RECORDS) session->events.pop_front();
        session->events.push_back(std::move(event));
    } catch (...) {
        // Best effort, including when recording a diagnostic fails.
    }
}

// Resolve short grants once against the current catalog. A table shadowed in
// another schema or database must not inherit a grant for the original object.
static string Resolve(ClientContext &context, const string &name) {
    auto parts = StringUtil::Split(name, '.');
    if (parts.empty() || parts.size() > 3 || name.back() == '.') {
        throw BinderException("loom_audit expects [catalog.][schema.]table");
    }
    for (auto &part : parts) {
        if (part.empty() || part.size() > 256 || part.find('\0') != string::npos) {
            throw BinderException("loom_audit expects nonempty identifier parts of at most 256 bytes");
        }
    }
    auto entry =
        Catalog::GetEntry(context, parts.size() == 3 ? parts[0] : INVALID_CATALOG,
                          parts.size() >= 2 ? parts[parts.size() - 2] : INVALID_SCHEMA,
                          EntryLookupInfo(CatalogType::TABLE_ENTRY, parts.back()), OnEntryNotFound::RETURN_NULL);
    if (!entry || entry->type != CatalogType::TABLE_ENTRY || entry->internal ||
        !entry->ParentCatalog().IsDuckCatalog()) {
        throw BinderException("loom_audit grants require existing DuckDB base tables");
    }
    return entry->ParentCatalog().GetName() + "." + entry->ParentSchema().name + "." + entry->name;
}

struct Settings : TableFunctionData {
    bool enabled = false;
    Tables grants;
};

static unique_ptr<FunctionData> BindSettings(ClientContext &context, TableFunctionBindInput &input,
                                             vector<LogicalType> &types, vector<string> &names) {
    auto settings = make_uniq<Settings>();
    auto mode = input.inputs[0].IsNull() ? string() : StringValue::Get(input.inputs[0]);
    if (mode != "off" && mode != "audit") throw BinderException("loom_audit accepts 'off' or 'audit'");
    settings->enabled = mode == "audit";
    auto found = input.named_parameters.find("tables");
    if (found != input.named_parameters.end()) {
        if (!settings->enabled || found->second.IsNull()) throw BinderException("unexpected loom_audit tables");
        const auto &grants = ListValue::GetChildren(found->second);
        if (grants.size() > 2048) throw BinderException("too many loom_audit grants");
        for (auto &value : grants) {
            if (value.IsNull() || StringValue::Get(value).empty()) throw BinderException("empty loom_audit grant");
            settings->grants.insert(Resolve(context, StringValue::Get(value)));
        }
    }
    types = {LogicalType::VARCHAR, LogicalType::UBIGINT};
    names = {"mode", "grants"};
    return std::move(settings);
}

struct Once : GlobalTableFunctionState {
    bool done = false;
};

static void Configure(ClientContext &context, TableFunctionInput &input, DataChunk &out) {
    auto &state = input.global_state->Cast<Once>();
    if (state.done) return;
    state.done = true;
    auto &settings = input.bind_data->Cast<Settings>();
    auto session = context.registered_state->GetOrCreate<Session>(STATE);
    lock_guard<mutex> guard(session->lock);
    session->grants = settings.grants;
    session->enabled = settings.enabled;
    out.SetValue(0, 0, Value(settings.enabled ? "audit" : "off"));
    out.SetValue(1, 0, Value::UBIGINT(settings.grants.size()));
    out.SetCardinality(1);
}

struct Snapshot : GlobalTableFunctionState {
    std::deque<Event> events;
};

static unique_ptr<GlobalTableFunctionState> TakeSnapshot(ClientContext &context, TableFunctionInitInput &) {
    auto snapshot = make_uniq<Snapshot>();
    auto session = context.registered_state->Get<Session>(STATE);
    if (session) {
        lock_guard<mutex> guard(session->lock);
        snapshot->events = session->events;
    }
    return std::move(snapshot);
}

static void ReadLog(ClientContext &, TableFunctionInput &input, DataChunk &out) {
    auto &events = input.global_state->Cast<Snapshot>().events;
    idx_t n = 0;
    while (!events.empty() && n < STANDARD_VECTOR_SIZE) {
        auto &e = events.front();
        out.SetValue(0, n, Value::UBIGINT(e.id));
        out.SetValue(1, n, Value(e.status));
        out.SetValue(2, n, Value(e.tables));
        out.SetValue(3, n, Value(e.reason));
        out.SetValue(4, n, Value::UBIGINT(e.bytes));
        out.SetValue(5, n, Value::UBIGINT(e.micros));
        events.pop_front();
        ++n;
    }
    out.SetCardinality(n);
}
} // namespace loom_audit

void RegisterLoomAudit(ExtensionLoader &loader) {
    using namespace loom_audit;
    TableFunction mode("loom_audit", {LogicalType::VARCHAR}, Configure, BindSettings,
                       [](ClientContext &, TableFunctionInitInput &) -> unique_ptr<GlobalTableFunctionState> {
                           return make_uniq<Once>();
                       });
    mode.named_parameters["tables"] = LogicalType::LIST(LogicalType::VARCHAR);
    loader.RegisterFunction(mode);
    TableFunction log(
        "loom_audit_log", {}, ReadLog,
        [](ClientContext &, TableFunctionBindInput &, vector<LogicalType> &types,
           vector<string> &names) -> unique_ptr<FunctionData> {
            names = {"id", "status", "tables", "reason", "plan_bytes", "audit_us"};
            types = {LogicalType::UBIGINT, LogicalType::VARCHAR, LogicalType::VARCHAR,
                     LogicalType::VARCHAR, LogicalType::UBIGINT, LogicalType::UBIGINT};
            return nullptr;
        },
        TakeSnapshot);
    loader.RegisterFunction(log);

    PlannerExtension extension;
    extension.post_bind_function = Observe;
    PlannerExtension::Register(DBConfig::GetConfig(loader.GetDatabaseInstance()), std::move(extension));
}
} // namespace duckdb
