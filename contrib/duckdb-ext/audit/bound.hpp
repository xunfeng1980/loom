#pragma once

#include "duckdb/planner/bound_statement.hpp"
#include <map>
#include <set>

namespace duckdb {
class ClientContext;
class ExtensionLoader;
class SQLStatement;
void RegisterLoomAudit(ExtensionLoader &loader);

namespace loom_audit {
using Tables = std::set<string>;
using ExportNames = std::map<string, vector<string>>;

struct Compiled {
    vector<uint8_t> bytes;
    Tables tables;
};

// Bind a preflighted SELECT without executing it. Grants and returned tables
// use catalog.schema.table. Only trusted export can shorten plan identifiers
// to the original names resolved by preflight and derive grants from the reads.
Compiled CompileBound(ClientContext &context, unique_ptr<SQLStatement> statement, const Tables &grants,
                      bool export_plan, const ExportNames &exports = {});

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
