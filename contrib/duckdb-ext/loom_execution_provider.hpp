#pragma once

#include "duckdb.hpp"

namespace duckdb {
unique_ptr<TableRef> TryBindLoomJit(ClientContext &context, TableFunctionBindInput &input,
                                    const uint8_t *plan_bytes, uintptr_t plan_len, const char *native_sql);
void RegisterLoomJitLimitParameters(TableFunction &function);
void RegisterLoomExecutionProvider(ExtensionLoader &loader);
} // namespace duckdb
