#pragma once
#include "loom_service.hpp"

// Compile the in-memory DuckDB scalar expression for this connection.
using LoomSqlBatch = std::function<void(duckdb::DataChunk &, duckdb::Vector &)>;
LoomSqlBatch BindLoomExpression(const duckdb::string &expression, duckdb::idx_t arity, const duckdb::LogicalType &type);
void RegisterLoomSqlUdf(duckdb::ExtensionLoader &loader);
