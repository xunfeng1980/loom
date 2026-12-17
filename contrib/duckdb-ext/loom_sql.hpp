#pragma once
#include "vendor/duckdb-src/duckdb.hpp"

namespace duckdb {
unique_ptr<TableRef> BindLoomSelect(ClientContext &context, TableFunctionBindInput &input, const char *text);
void RegisterLoomSql(ExtensionLoader &loader);
} // namespace duckdb
