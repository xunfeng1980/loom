#pragma once

#include "duckdb.hpp"

bool ArrowFormatToLogicalType(const ArrowSchema &schema, duckdb::LogicalType &out);
void FillVector(duckdb::Vector &vec, const duckdb::LogicalType &type, const ArrowArray *child,
                int64_t src_row, duckdb::idx_t n);
