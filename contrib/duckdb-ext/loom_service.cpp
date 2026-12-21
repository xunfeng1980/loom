// Connection-local SQL control plane. HTTP invokes only compiled L2S1 JIT plans.
#include "loom_service.hpp"
extern "C" {
#include "loom_duckdb.h"
}
#include <algorithm>
#include <map>

using namespace duckdb;

namespace {
constexpr auto BACKEND = "LOOM_L2S1_JIT";

struct Service {
    LoomBatch apply;
    uint64_t calls = 0;
};

struct Registry {
    mutex lock;
    std::map<string, Service> entries;
};

struct ServiceState : ClientContextState {
    mutex control;
    Registry registry;
    LoomHttp *server = nullptr;
    uint16_t port = 0;

    bool Stop() {
        if (!server) return false;
        // The worker never acquires the control mutex. Never join with
        // registry.lock held, and always join before destroying the plans.
        loom_http_stop(server);
        server = nullptr;
        port = 0;
        return true;
    }
    ~ServiceState() override { Stop(); }
};

extern "C" int32_t InvokeLoomBatch(void *context, const char *name, int64_t *src, int64_t *dst,
                                   uintptr_t count) noexcept {
    try {
        auto &registry = *static_cast<Registry *>(context);
        lock_guard<mutex> guard(registry.lock);
        auto it = registry.entries.find(name);
        if (it == registry.entries.end()) return 1;
        if (count > STANDARD_VECTOR_SIZE) return 3;
        if (count) {
            Vector input(LogicalTypeId::BIGINT, reinterpret_cast<data_ptr_t>(src));
            Vector output(LogicalTypeId::BIGINT);
            it->second.apply(input, output, count);
            std::copy_n(FlatVector::GetData<int64_t>(output), count, dst);
        }
        ++it->second.calls;
        return 0;
    } catch (const OutOfRangeException &) {
        return 2;
    } catch (...) {
        return 3;
    }
}

struct Control : TableFunctionData {
    string command;
    vector<Value> args;
};

struct Invocation : GlobalTableFunctionState {
    bool done = false;
};

// Bind only the schema. EXPLAIN and PREPARE must never start a listener.
unique_ptr<FunctionData> Bind(ClientContext &, TableFunctionBindInput &input, vector<LogicalType> &types,
                              vector<string> &names) {
    auto data = make_uniq<Control>();
    data->command = input.table_function.name;
    data->args = input.inputs;
    for (auto &arg : data->args) {
        if (arg.IsNull()) throw BinderException("Loom service arguments cannot be NULL");
    }
    if (data->command == "loom_serve") {
        names = {"url", "token"};
        types = {LogicalTypeId::VARCHAR, LogicalTypeId::VARCHAR};
    } else if (data->command == "loom_stop") {
        names = {"stopped"};
        types = {LogicalTypeId::BOOLEAN};
    } else {
        names = {"name", "backend", "running", "port", "calls"};
        types = {LogicalTypeId::VARCHAR, LogicalTypeId::VARCHAR, LogicalTypeId::BOOLEAN,
                 LogicalTypeId::INTEGER, LogicalTypeId::UBIGINT};
    }
    return data;
}

void ShowService(DataChunk &out, idx_t row, ServiceState &state, const string &name, uint64_t calls) {
    out.SetValue(0, row, Value(name));
    out.SetValue(1, row, Value(BACKEND));
    out.SetValue(2, row, Value::BOOLEAN(state.server != nullptr));
    out.SetValue(3, row, state.server ? Value::INTEGER(state.port) : Value(LogicalTypeId::INTEGER));
    out.SetValue(4, row, Value::UBIGINT(calls));
}

void Execute(ClientContext &context, TableFunctionInput &input, DataChunk &out) {
    auto &invocation = input.global_state->Cast<Invocation>();
    if (invocation.done) return;
    invocation.done = true;
    auto &command = input.bind_data->Cast<Control>();
    auto state = context.registered_state->GetOrCreate<ServiceState>("loom.service.v1");
    lock_guard<mutex> control(state->control);
    if (command.command == "loom_services") {
        lock_guard<mutex> guard(state->registry.lock);
        idx_t row = 0;
        for (auto &item : state->registry.entries) {
            ShowService(out, row++, *state, item.first, item.second.calls);
        }
        out.SetCardinality(row);
        return;
    }
    if (command.command == "loom_stop") {
        out.SetValue(0, 0, Value::BOOLEAN(state->Stop()));
        out.SetCardinality(1);
        return;
    }

#ifndef LOOM_UDF_JIT
    throw BinderException("backend_unavailable: LOOM_L2S1_JIT is required; rebuild with LOOM_UDF_JIT=ON");
#endif

    Value external;
    if (!context.TryGetCurrentSetting("enable_external_access", external) || !external.GetValue<bool>()) {
        throw PermissionException("Loom service requires external access");
    }
    if (command.command == "loom_register") {
        auto name = command.args[0].GetValue<string>();
        if (name.empty() || name.size() > 64 ||
            name.find_first_not_of("abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_") != string::npos) {
            throw InvalidInputException("expected a service name of 1 to 64 ASCII letters, digits or underscores");
        }
        auto &registry = state->registry;
        {
            lock_guard<mutex> guard(registry.lock);
            if (registry.entries.count(name)) throw InvalidInputException("Loom service already registered");
            if (registry.entries.size() >= 32) throw InvalidInputException("Loom service registry full");
        }
        // Hold only the control lock during file I/O, normalization and JIT.
        auto apply = BindLoomBatch(context, command.args[1].GetValue<string>());
        lock_guard<mutex> guard(registry.lock);
        registry.entries.emplace(name, Service {std::move(apply)});
        ShowService(out, 0, *state, name, 0);
    } else {
        if (state->server) throw InvalidInputException("Loom service already running");
        if (command.args[0].GetValue<string>() != "127.0.0.1") {
            throw InvalidInputException("loom_serve only accepts 127.0.0.1");
        }
        auto port = command.args[1].GetValue<int32_t>();
        if (port < 0 || port > 65535) throw InvalidInputException("invalid Loom service port");
        LoomHttpEndpoint endpoint {};
        state->server = loom_http_start(static_cast<uint16_t>(port), InvokeLoomBatch, &state->registry, &endpoint);
        if (!state->server) throw IOException("Cannot start Loom HTTP listener on 127.0.0.1:%d", port);
        state->port = endpoint.port;
        out.SetValue(0, 0, Value("http://127.0.0.1:" + std::to_string(state->port)));
        out.SetValue(1, 0, Value(string(reinterpret_cast<char *>(endpoint.token), sizeof(endpoint.token))));
    }
    out.SetCardinality(1);
}
} // namespace

void RegisterLoomService(ExtensionLoader &loader) {
    auto add = [&](const char *name, vector<LogicalType> args) {
        loader.RegisterFunction(TableFunction(name, args, Execute, Bind,
            [](ClientContext &, TableFunctionInitInput &) -> unique_ptr<GlobalTableFunctionState> {
                return make_uniq<Invocation>();
            }));
    };
    add("loom_register", {LogicalTypeId::VARCHAR, LogicalTypeId::VARCHAR});
    add("loom_serve", {LogicalTypeId::VARCHAR, LogicalTypeId::INTEGER});
    add("loom_services", {});
    add("loom_stop", {});
}
