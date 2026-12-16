#pragma once
#include "duckdb.hpp"

// A published function owns its verified plan, without a reference to the
// SQL connection. Workers only use private vectors and the immutable plan.
using LoomBatch = std::function<void(duckdb::Vector &, duckdb::Vector &, duckdb::idx_t)>;
LoomBatch BindLoomBatch(duckdb::ClientContext &context, const duckdb::string &path);
