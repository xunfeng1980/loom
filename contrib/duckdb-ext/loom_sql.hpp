#pragma once
#include "duckdb.hpp"

namespace duckdb {
unique_ptr<TableRef> BindLoomSelect(ClientContext &context, TableFunctionBindInput &input, const char *text);
unique_ptr<TableRef> BindLoomSelectOrJit(ClientContext &context, TableFunctionBindInput &input,
                                         const uint8_t *plan_bytes, uintptr_t plan_len, const char *native_sql);
void RegisterLoomSql(ExtensionLoader &loader);
} // namespace duckdb
