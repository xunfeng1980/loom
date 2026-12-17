#pragma once

#include "duckdb/planner/bound_statement.hpp"
#include <set>

namespace duckdb {
class ClientContext;
class ExtensionLoader;
void RegisterLoomAudit(ExtensionLoader &loader);

namespace loom_audit {
using Tables = std::set<string>;

struct Report {
    string status;
    string tables;
    string reason;
    idx_t bytes = 0;
};

// Return false for the audit controls themselves. No SQL text is requested.
bool Inspect(ClientContext &context, const BoundStatement &statement, const Tables &grants, Report &report);
} // namespace loom_audit
} // namespace duckdb
