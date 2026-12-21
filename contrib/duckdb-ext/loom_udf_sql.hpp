#pragma once
#include "loom_service.hpp"

// Compile the in-memory DuckDB scalar expression for this connection.
LoomBatch BindLoomExpression(const duckdb::string &expression);
void RegisterLoomSqlUdf(duckdb::ExtensionLoader &loader);
