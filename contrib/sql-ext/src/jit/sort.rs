//! Stable native bottom-up merge ordering and row windows over bounded scratch.
//! Equal keys always take the left run, preserving input or first-seen group order.
use super::*;
use substrait_prost::sort_field::SortDirection;

#[derive(Clone, Copy)]
pub(super) struct Key {
    pub column: usize,
    pub direction: SortDirection,
}

#[derive(Clone, Copy)]
pub(super) struct Fetch {
    pub offset: u64,
    pub count: u64,
}

pub(super) const ROW_METADATA: usize = 2;

pub(super) fn auxiliary_words(rows: usize, stride: usize) -> Option<usize> {
    rows.checked_mul(stride)
}

pub(super) fn metadata_offset(rows: usize, stride: usize, sorted: bool) -> Option<usize> {
    let data = rows.checked_mul(stride)?;
    if sorted {
        data.checked_add(data)
    } else {
        Some(data)
    }
}

pub(super) fn emit(
    types: &[SlotType],
    averages: &[usize],
    grouped: bool,
    keys: &[Key],
    fetch: Option<Fetch>,
) -> String {
    let mut w = Writer::default();
    let width = types.len();
    let stride = if grouped {
        width + averages.len()
    } else {
        width + 1
    };
    let count_slot = if grouped {
        w.body
            .push_str("  %post_budget = getelementptr i64, ptr %out, i64 1\n");
        "%group_count_slot".to_owned()
    } else {
        let base = w.temp(format!("mul i64 %n, {stride}"));
        let budget = if keys.is_empty() {
            base.clone()
        } else {
            w.temp(format!("add i64 {base}, {base}"))
        };
        w.body.push_str(&format!(
            "  %post_budget = getelementptr i64, ptr %out, i64 {budget}\n"
        ));
        let count = w.temp(format!("add i64 {budget}, 1"));
        let slot = w.temp(format!("getelementptr i64, ptr %out, i64 {count}"));
        w.body
            .push_str(&format!("  store i64 0, ptr {slot}, align 8\n"));
        slot
    };
    if grouped {
        w.body.push_str("  br label %post_sort_start\n");
    } else {
        compact(&mut w, stride, &count_slot);
    }
    w.body.push_str(&format!(
        "post_sort_start:\n  %post_count = load i64, ptr {count_slot}, align 8\n"
    ));
    if keys.is_empty() {
        w.body.push_str("  br label %post_fetch_start\n");
    } else {
        sort(&mut w, types, averages, grouped, stride, keys);
    }
    w.body.push_str("post_fetch_start:\n");
    if let Some(fetch) = fetch {
        if grouped {
            fetch_groups(&mut w, stride, fetch);
        } else {
            fetch_rows(&mut w, stride, fetch);
        }
    }
    w.body.push_str("  br label %post_done\n");
    w.body.push_str(&format!(
        "post_step_limit:\n  ret i32 {}\npost_done:\n",
        group::STEP_LIMIT
    ));
    w.body
}

#[derive(Default)]
struct Writer {
    body: String,
    counter: usize,
}

impl Writer {
    fn temp(&mut self, expression: impl Into<String>) -> String {
        self.counter += 1;
        let name = format!("%s{}", self.counter);
        self.body
            .push_str(&format!("  {name} = {}\n", expression.into()));
        name
    }

    fn label(&mut self, prefix: &str) -> String {
        self.counter += 1;
        format!("post_{prefix}{}", self.counter)
    }

    fn charge(&mut self) {
        let next = self.label("charge_next");
        let steps = self.temp("load i64, ptr %post_budget, align 8");
        let empty = self.temp(format!("icmp eq i64 {steps}, 0"));
        self.body.push_str(&format!(
            "  br i1 {empty}, label %post_step_limit, label %{next}\n{next}:\n"
        ));
        let remaining = self.temp(format!("sub i64 {steps}, 1"));
        self.body.push_str(&format!(
            "  store i64 {remaining}, ptr %post_budget, align 8\n"
        ));
    }

    fn row_base(&mut self, row: &str, grouped: bool, stride: usize) -> String {
        let base = self.temp(format!("mul i64 {row}, {stride}"));
        if grouped {
            self.temp(format!("add i64 {base}, {}", group::METADATA))
        } else {
            base
        }
    }

    fn address(&mut self, base: &str, offset: usize) -> String {
        let index = self.temp(format!("add i64 {base}, {offset}"));
        self.temp(format!("getelementptr i64, ptr %out, i64 {index}"))
    }

    fn load(&mut self, base: &str, offset: usize) -> String {
        let pointer = self.address(base, offset);
        self.temp(format!("load i64, ptr {pointer}, align 8"))
    }

    fn load_column(&mut self, base: &str, offset: usize) -> String {
        let pointer = self.temp(format!("getelementptr i64, ptr {base}, i64 {offset}"));
        self.temp(format!("load i64, ptr {pointer}, align 8"))
    }
}

fn compact(w: &mut Writer, stride: usize, count_slot: &str) {
    w.body.push_str(
        "  br label %post_compact_entry\n\
         post_compact_entry:\n  br label %post_compact\n\
         post_compact:\n\
           %post_compact_i = phi i64 [ 0, %post_compact_entry ], [ %post_compact_next_i, %post_compact_next ]\n\
           %post_compact_done = icmp uge i64 %post_compact_i, %n\n\
           br i1 %post_compact_done, label %post_sort_start, label %post_compact_charge\n\
         post_compact_charge:\n",
    );
    w.charge();
    let base = w.row_base("%post_compact_i", false, stride);
    let keep = w.load(&base, 0);
    let live = w.temp(format!("icmp ne i64 {keep}, 0"));
    w.body.push_str(&format!(
        "  br i1 {live}, label %post_compact_copy, label %post_compact_next\n\
         post_compact_copy:\n  %post_compact_count = load i64, ptr {count_slot}, align 8\n"
    ));
    let destination = w.row_base("%post_compact_count", false, stride);
    w.body
        .push_str("  br label %post_compact_copy_loop\npost_compact_copy_loop:\n");
    w.body.push_str(
        "  %post_compact_word = phi i64 [ 0, %post_compact_copy ], [ %post_compact_word_next, %post_compact_copy_body ]\n",
    );
    let source_pointer = w.address(&base, 0);
    let source_pointer = w.temp(format!(
        "getelementptr i64, ptr {source_pointer}, i64 %post_compact_word"
    ));
    let destination_pointer = w.address(&destination, 0);
    let destination_pointer = w.temp(format!(
        "getelementptr i64, ptr {destination_pointer}, i64 %post_compact_word"
    ));
    let value = w.temp(format!("load i64, ptr {source_pointer}, align 8"));
    w.body.push_str(&format!(
        "  store i64 {value}, ptr {destination_pointer}, align 8\n  br label %post_compact_copy_body\n\
         post_compact_copy_body:\n  %post_compact_word_next = add i64 %post_compact_word, 1\n\
           %post_compact_more = icmp ult i64 %post_compact_word_next, {stride}\n\
           br i1 %post_compact_more, label %post_compact_copy_loop, label %post_compact_copy_done\n\
         post_compact_copy_done:\n  %post_compact_count_next = add i64 %post_compact_count, 1\n\
           store i64 %post_compact_count_next, ptr {count_slot}, align 8\n\
           br label %post_compact_next\n\
         post_compact_next:\n  %post_compact_next_i = add i64 %post_compact_i, 1\n\
           br label %post_compact\n"
    ));
}

fn sort(
    w: &mut Writer,
    types: &[SlotType],
    averages: &[usize],
    grouped: bool,
    stride: usize,
    keys: &[Key],
) {
    let initial = if grouped {
        w.temp(format!(
            "getelementptr i64, ptr %out, i64 {}",
            group::METADATA
        ))
    } else {
        "%out".to_owned()
    };
    let auxiliary = if grouped {
        let data = w.temp(format!("mul i64 %group_cap, {stride}"));
        let data = w.temp(format!("add i64 {data}, {}", group::METADATA));
        let index = w.temp(format!(
            "mul i64 %group_cap, {}",
            group::INDEX_WORDS_PER_GROUP
        ));
        let base = w.temp(format!("add i64 {data}, {index}"));
        w.temp(format!("getelementptr i64, ptr %out, i64 {base}"))
    } else {
        let rows = w.temp(format!("mul i64 %n, {stride}"));
        w.temp(format!("getelementptr i64, ptr %out, i64 {rows}"))
    };
    w.body.push_str(
        "  br label %post_sort_entry\n\
         post_sort_entry:\n\
           %post_sort_small = icmp ult i64 %post_count, 2\n\
           br i1 %post_sort_small, label %post_fetch_start, label %post_sort_pass\n\
         post_sort_pass:\n\
           %post_sort_width = phi i64 [ 1, %post_sort_entry ], [ %post_sort_width_next, %post_sort_pass_advance ]\n",
    );
    w.body.push_str(&format!(
        "  %post_sort_source = phi ptr [ {initial}, %post_sort_entry ], [ %post_sort_destination, %post_sort_pass_advance ]\n\
           %post_sort_destination = phi ptr [ {auxiliary}, %post_sort_entry ], [ %post_sort_source, %post_sort_pass_advance ]\n\
           br label %post_sort_run\n\
         post_sort_run:\n\
           %post_sort_run_start = phi i64 [ 0, %post_sort_pass ], [ %post_sort_run_end, %post_sort_merge_left_done ]\n\
           %post_sort_run_done = icmp uge i64 %post_sort_run_start, %post_count\n\
           br i1 %post_sort_run_done, label %post_sort_pass_advance, label %post_sort_run_bounds\n\
         post_sort_run_bounds:\n"
    ));
    let left_remaining = w.temp("sub i64 %post_count, %post_sort_run_start");
    let left_clamped = w.temp(format!("icmp ugt i64 %post_sort_width, {left_remaining}"));
    let left_length = w.temp(format!(
        "select i1 {left_clamped}, i64 {left_remaining}, i64 %post_sort_width"
    ));
    w.body.push_str(&format!(
        "  %post_sort_middle = add i64 %post_sort_run_start, {left_length}\n"
    ));
    let right_remaining = w.temp("sub i64 %post_count, %post_sort_middle");
    let right_clamped = w.temp(format!("icmp ugt i64 %post_sort_width, {right_remaining}"));
    let right_length = w.temp(format!(
        "select i1 {right_clamped}, i64 {right_remaining}, i64 %post_sort_width"
    ));
    w.body.push_str(&format!(
        "  %post_sort_run_end = add i64 %post_sort_middle, {right_length}\n\
           br label %post_sort_merge\n\
         post_sort_merge:\n\
           %post_sort_left = phi i64 [ %post_sort_run_start, %post_sort_run_bounds ], [ %post_sort_left_selected, %post_sort_copy_done ]\n\
           %post_sort_right = phi i64 [ %post_sort_middle, %post_sort_run_bounds ], [ %post_sort_right_selected, %post_sort_copy_done ]\n\
           %post_sort_output = phi i64 [ %post_sort_run_start, %post_sort_run_bounds ], [ %post_sort_output_next, %post_sort_copy_done ]\n\
           %post_sort_left_done = icmp uge i64 %post_sort_left, %post_sort_middle\n\
           %post_sort_right_done = icmp uge i64 %post_sort_right, %post_sort_run_end\n\
           br i1 %post_sort_left_done, label %post_sort_merge_left_done, label %post_sort_merge_right_check\n\
         post_sort_merge_left_done:\n\
           br i1 %post_sort_right_done, label %post_sort_run, label %post_sort_take_right\n\
         post_sort_merge_right_check:\n\
           br i1 %post_sort_right_done, label %post_sort_take_left, label %post_sort_compare_charge\n\
         post_sort_compare_charge:\n"
    ));
    w.charge();
    let compare_left = sort_row(w, "%post_sort_source", "%post_sort_left", stride);
    let compare_right = sort_row(w, "%post_sort_source", "%post_sort_right", stride);
    let after = compare(
        w,
        types,
        averages,
        usize::from(!grouped),
        &compare_left,
        &compare_right,
        keys,
    );
    w.body.push_str(&format!(
        "  br i1 {after}, label %post_sort_take_right, label %post_sort_take_left\n\
         post_sort_take_left:\n"
    ));
    let take_left = sort_row(w, "%post_sort_source", "%post_sort_left", stride);
    w.body.push_str(
        "  %post_sort_left_next = add i64 %post_sort_left, 1\n\
           br label %post_sort_copy\n\
         post_sort_take_right:\n",
    );
    let take_right = sort_row(w, "%post_sort_source", "%post_sort_right", stride);
    w.body.push_str(&format!(
        "  %post_sort_right_next = add i64 %post_sort_right, 1\n\
           br label %post_sort_copy\n\
         post_sort_copy:\n\
           %post_sort_copy_source = phi ptr [ {take_left}, %post_sort_take_left ], [ {take_right}, %post_sort_take_right ]\n\
           %post_sort_left_selected = phi i64 [ %post_sort_left_next, %post_sort_take_left ], [ %post_sort_left, %post_sort_take_right ]\n\
           %post_sort_right_selected = phi i64 [ %post_sort_right, %post_sort_take_left ], [ %post_sort_right_next, %post_sort_take_right ]\n"
    ));
    w.charge();
    let output_row = sort_row(w, "%post_sort_destination", "%post_sort_output", stride);
    w.body.push_str(
        "  br label %post_sort_copy_entry\n\
         post_sort_copy_entry:\n  br label %post_sort_copy_loop\n\
         post_sort_copy_loop:\n\
           %post_sort_copy_word = phi i64 [ 0, %post_sort_copy_entry ], [ %post_sort_copy_word_next, %post_sort_copy_body ]\n",
    );
    let source_pointer = w.temp(
        "getelementptr i64, ptr %post_sort_copy_source, i64 %post_sort_copy_word".to_string(),
    );
    let destination_pointer = w.temp(format!(
        "getelementptr i64, ptr {output_row}, i64 %post_sort_copy_word"
    ));
    let value = w.temp(format!("load i64, ptr {source_pointer}, align 8"));
    w.body.push_str(&format!(
        "  store i64 {value}, ptr {destination_pointer}, align 8\n  br label %post_sort_copy_body\n\
         post_sort_copy_body:\n  %post_sort_copy_word_next = add i64 %post_sort_copy_word, 1\n\
           %post_sort_copy_more = icmp ult i64 %post_sort_copy_word_next, {stride}\n\
           br i1 %post_sort_copy_more, label %post_sort_copy_loop, label %post_sort_copy_done\n\
         post_sort_copy_done:\n\
           %post_sort_output_next = add i64 %post_sort_output, 1\n\
           br label %post_sort_merge\n\
         post_sort_pass_advance:\n\
           %post_sort_width_next = mul i64 %post_sort_width, 2\n\
           %post_sort_pass_done = icmp uge i64 %post_sort_width_next, %post_count\n\
           br i1 %post_sort_pass_done, label %post_sort_finish, label %post_sort_pass\n\
         post_sort_finish:\n\
           %post_sort_in_place = icmp eq ptr %post_sort_destination, {initial}\n\
           br i1 %post_sort_in_place, label %post_fetch_start, label %post_sort_final\n\
         post_sort_final:\n\
           %post_sort_final_row = phi i64 [ 0, %post_sort_finish ], [ %post_sort_final_next, %post_sort_final_copy_done ]\n\
           %post_sort_final_done = icmp uge i64 %post_sort_final_row, %post_count\n\
           br i1 %post_sort_final_done, label %post_fetch_start, label %post_sort_final_charge\n\
         post_sort_final_charge:\n"
    ));
    w.charge();
    let final_source = sort_row(w, "%post_sort_destination", "%post_sort_final_row", stride);
    let final_destination = sort_row(w, &initial, "%post_sort_final_row", stride);
    w.body.push_str(
        "  br label %post_sort_final_copy_entry\n\
         post_sort_final_copy_entry:\n  br label %post_sort_final_copy\n\
         post_sort_final_copy:\n\
           %post_sort_final_word = phi i64 [ 0, %post_sort_final_copy_entry ], [ %post_sort_final_word_next, %post_sort_final_copy_body ]\n",
    );
    let source_pointer = w.temp(format!(
        "getelementptr i64, ptr {final_source}, i64 %post_sort_final_word"
    ));
    let destination_pointer = w.temp(format!(
        "getelementptr i64, ptr {final_destination}, i64 %post_sort_final_word"
    ));
    let value = w.temp(format!("load i64, ptr {source_pointer}, align 8"));
    w.body.push_str(&format!(
        "  store i64 {value}, ptr {destination_pointer}, align 8\n  br label %post_sort_final_copy_body\n\
         post_sort_final_copy_body:\n  %post_sort_final_word_next = add i64 %post_sort_final_word, 1\n\
           %post_sort_final_more = icmp ult i64 %post_sort_final_word_next, {stride}\n\
           br i1 %post_sort_final_more, label %post_sort_final_copy, label %post_sort_final_copy_done\n\
         post_sort_final_copy_done:\n  %post_sort_final_next = add i64 %post_sort_final_row, 1\n\
           br label %post_sort_final\n"
    ));
}

fn sort_row(w: &mut Writer, buffer: &str, row: &str, stride: usize) -> String {
    let offset = w.temp(format!("mul i64 {row}, {stride}"));
    w.temp(format!("getelementptr i64, ptr {buffer}, i64 {offset}"))
}

struct Value {
    raw: String,
    null: String,
    double: bool,
}

fn value(
    w: &mut Writer,
    base: &str,
    column_base: usize,
    column: usize,
    types: &[SlotType],
    averages: &[usize],
) -> Value {
    let raw = w.load_column(base, column_base + column);
    if let Some(average) = averages
        .iter()
        .position(|&column_index| column_index == column)
    {
        let count = w.load_column(base, column_base + types.len() + average);
        let null = w.temp(format!("icmp eq i64 {count}, 0"));
        let sum = w.temp(format!("bitcast i64 {raw} to double"));
        let count = w.temp(format!("sitofp i64 {count} to double"));
        let raw = w.temp(format!("fdiv double {sum}, {count}"));
        return Value {
            raw,
            null,
            double: true,
        };
    }
    let null = if matches!(types[column], SlotType::Integer | SlotType::Boolean) {
        w.temp(format!("icmp eq i64 {raw}, {NULL}"))
    } else {
        "false".into()
    };
    Value {
        raw,
        null,
        double: false,
    }
}

fn compare(
    w: &mut Writer,
    types: &[SlotType],
    averages: &[usize],
    column_base: usize,
    previous: &str,
    current: &str,
    keys: &[Key],
) -> String {
    let mut decided = "false".to_owned();
    let mut result = "false".to_owned();
    for key in keys {
        let previous_value = value(w, previous, column_base, key.column, types, averages);
        let current_value = value(w, current, column_base, key.column, types, averages);
        let (greater, less, different) = if previous_value.double {
            (
                w.temp(format!(
                    "fcmp ogt double {}, {}",
                    previous_value.raw, current_value.raw
                )),
                w.temp(format!(
                    "fcmp olt double {}, {}",
                    previous_value.raw, current_value.raw
                )),
                w.temp(format!(
                    "fcmp one double {}, {}",
                    previous_value.raw, current_value.raw
                )),
            )
        } else {
            (
                w.temp(format!(
                    "icmp sgt i64 {}, {}",
                    previous_value.raw, current_value.raw
                )),
                w.temp(format!(
                    "icmp slt i64 {}, {}",
                    previous_value.raw, current_value.raw
                )),
                w.temp(format!(
                    "icmp ne i64 {}, {}",
                    previous_value.raw, current_value.raw
                )),
            )
        };
        let ascending = matches!(
            key.direction,
            SortDirection::AscNullsFirst | SortDirection::AscNullsLast
        );
        let nulls_first = matches!(
            key.direction,
            SortDirection::AscNullsFirst | SortDirection::DescNullsFirst
        );
        let value_after = if ascending { greater } else { less };
        let either_null = w.temp(format!(
            "or i1 {}, {}",
            previous_value.null, current_value.null
        ));
        let one_null = w.temp(format!(
            "xor i1 {}, {}",
            previous_value.null, current_value.null
        ));
        let null_after = if nulls_first {
            current_value.null.clone()
        } else {
            previous_value.null.clone()
        };
        let null_after = w.temp(format!("select i1 {one_null}, i1 {null_after}, i1 false"));
        let key_after = w.temp(format!(
            "select i1 {either_null}, i1 {null_after}, i1 {value_after}"
        ));
        let key_different = w.temp(format!(
            "select i1 {either_null}, i1 {one_null}, i1 {different}"
        ));
        result = w.temp(format!("select i1 {decided}, i1 {result}, i1 {key_after}"));
        decided = w.temp(format!("or i1 {decided}, {key_different}"));
    }
    result
}

fn fetch_rows(w: &mut Writer, stride: usize, fetch: Fetch) {
    let start = window(w, fetch);
    w.body
        .push_str("  br label %post_fetch_rows\npost_fetch_rows:\n");
    w.body.push_str(
        "  %post_fetch_i = phi i64 [ 0, %post_fetch_start ], [ %post_fetch_next_i, %post_fetch_next ]\n\
           %post_fetch_done = icmp uge i64 %post_fetch_i, %post_count\n\
           br i1 %post_fetch_done, label %post_done, label %post_fetch_charge\n\
         post_fetch_charge:\n",
    );
    w.charge();
    let above = w.temp(format!("icmp uge i64 %post_fetch_i, {}", start.offset));
    let below = w.temp(format!("icmp ult i64 %post_fetch_i, {}", start.end));
    let include = w.temp(format!("and i1 {above}, {below}"));
    let base = w.row_base("%post_fetch_i", false, stride);
    let pointer = w.address(&base, 0);
    let keep = w.temp(format!("zext i1 {include} to i64"));
    w.body.push_str(&format!(
        "  store i64 {keep}, ptr {pointer}, align 8\n  br label %post_fetch_next\n\
         post_fetch_next:\n  %post_fetch_next_i = add i64 %post_fetch_i, 1\n\
           br label %post_fetch_rows\n"
    ));
}

fn fetch_groups(w: &mut Writer, stride: usize, fetch: Fetch) {
    let start = window(w, fetch);
    w.body
        .push_str("  br label %post_fetch_groups\npost_fetch_groups:\n");
    w.body.push_str(&format!(
        "  %post_fetch_i = phi i64 [ 0, %post_fetch_start ], [ %post_fetch_i_next, %post_fetch_group_next ]\n\
           %post_fetch_done = icmp uge i64 %post_fetch_i, {}\n\
           br i1 %post_fetch_done, label %post_fetch_groups_done, label %post_fetch_group_charge\n\
         post_fetch_group_charge:\n",
        start.count
    ));
    w.charge();
    let source = w.temp(format!("add i64 %post_fetch_i, {}", start.offset));
    let source = w.row_base(&source, true, stride);
    let destination = w.row_base("%post_fetch_i", true, stride);
    w.body.push_str(
        "  br label %post_fetch_group_entry\npost_fetch_group_entry:\n  br label %post_fetch_group_copy\npost_fetch_group_copy:\n",
    );
    w.body.push_str(
        "  %post_fetch_word = phi i64 [ 0, %post_fetch_group_entry ], [ %post_fetch_word_next, %post_fetch_group_copy_body ]\n",
    );
    let source_pointer = w.address(&source, 0);
    let destination_pointer = w.address(&destination, 0);
    let source_pointer = w.temp(format!(
        "getelementptr i64, ptr {source_pointer}, i64 %post_fetch_word"
    ));
    let destination_pointer = w.temp(format!(
        "getelementptr i64, ptr {destination_pointer}, i64 %post_fetch_word"
    ));
    let value = w.temp(format!("load i64, ptr {source_pointer}, align 8"));
    w.body.push_str(&format!(
        "  store i64 {value}, ptr {destination_pointer}, align 8\n  br label %post_fetch_group_copy_body\n"
    ));
    w.body.push_str(&format!(
        "post_fetch_group_copy_body:\n  %post_fetch_word_next = add i64 %post_fetch_word, 1\n\
           %post_fetch_more = icmp ult i64 %post_fetch_word_next, {stride}\n\
           br i1 %post_fetch_more, label %post_fetch_group_copy, label %post_fetch_group_next\n\
         post_fetch_group_next:\n  %post_fetch_i_next = add i64 %post_fetch_i, 1\n\
           br label %post_fetch_groups\n\
         post_fetch_groups_done:\n  store i64 {}, ptr %group_count_slot, align 8\n",
        start.count
    ));
}

struct Window {
    offset: String,
    end: String,
    count: String,
}

fn window(w: &mut Writer, fetch: Fetch) -> Window {
    let beyond = w.temp(format!("icmp ugt i64 {}, %post_count", fetch.offset));
    let offset = w.temp(format!(
        "select i1 {beyond}, i64 %post_count, i64 {}",
        fetch.offset
    ));
    let remaining = w.temp(format!("sub i64 %post_count, {offset}"));
    let over = w.temp(format!("icmp ugt i64 {}, {remaining}", fetch.count));
    let count = w.temp(format!(
        "select i1 {over}, i64 {remaining}, i64 {}",
        fetch.count
    ));
    let end = w.temp(format!("add i64 {offset}, {count}"));
    Window { offset, end, count }
}

#[cfg(all(test, feature = "frontend"))]
mod tests {
    use super::*;
    use crate::{compile, Execution, Limits};
    use anyhow::{ensure, Result};
    use prost::Message;
    use serde_json::{json, Value as Json};
    use substrait_prost::{
        expression::{literal::LiteralType, Literal, RexType},
        plan_rel::RelType as PlanRelation,
        rel::RelType as R,
        Expression, Plan, Rel,
    };

    fn run_with_scratch(q: &Query, limits: &Limits) -> Result<Execution> {
        let kernel = preflight(q)?;
        let (source, rows) = bind(q, &kernel.layout, limits, true)?;
        ensure!(rows > 0 && rows <= limits.max_steps, "step budget exceeded");
        ensure!(
            !kernel.sorted
                || (kernel.aggregate && kernel.group_keys == 0)
                || rows <= limits.max_sort_rows,
            "sort row budget exceeded"
        );
        let grouped = kernel.group_keys != 0;
        ensure!(
            !kernel.aggregate || grouped,
            "test helper expects rows or groups"
        );
        let stride = if grouped {
            kernel.width + kernel.averages.len()
        } else {
            kernel.width + 1
        };
        let capacity = rows.min(limits.max_groups);
        let mut size = if grouped {
            group::scratch_words(capacity, stride).context("group scratch size overflow")?
        } else {
            rows.checked_mul(stride)
                .and_then(|words| words.checked_add(ROW_METADATA))
                .context("row scratch size overflow")?
        };
        if kernel.sorted {
            size = size
                .checked_add(
                    auxiliary_words(if grouped { capacity } else { rows }, stride)
                        .context("sort scratch size overflow")?,
                )
                .context("scratch size overflow")?;
        }
        let source_bytes = match &source {
            Source::Values(values) => values.len() * 8,
            _ => 0,
        };
        let scratch = size
            .checked_mul(8)
            .and_then(|bytes| bytes.checked_add(source_bytes))
            .context("scratch byte size overflow")?;
        ensure!(
            scratch <= limits.max_bytes,
            "materialization byte budget exceeded"
        );
        let mut out = vec![0_i64; size];
        if grouped {
            out[0] = capacity as i64;
            out[1] = (limits.max_steps - rows).min(i64::MAX as usize) as i64;
        } else {
            let metadata = metadata_offset(rows, stride, kernel.sorted)
                .context("row metadata offset overflow")?;
            out[metadata] = (limits.max_steps - rows).min(i64::MAX as usize) as i64;
        }
        let hit = engine::invoke(&kernel, &source, rows, &mut out, 0)?;
        finish(&kernel, limits, scratch, &out, hit)
    }

    fn rows(execution: &Execution) -> Json {
        json!(execution.rows)
    }

    fn compile_with_offset(sql: &str, offset: i64) -> Result<Query<'static>> {
        fn inject(rel: &mut Rel, offset: i64) -> bool {
            let input = match rel.rel_type.as_mut() {
                Some(R::Fetch(fetch)) => {
                    fetch.offset_expr = Some(Box::new(Expression {
                        rex_type: Some(RexType::Literal(Literal {
                            literal_type: Some(LiteralType::I64(offset)),
                            ..Default::default()
                        })),
                        ..Default::default()
                    }));
                    return true;
                }
                Some(R::Project(project)) => project.input.as_deref_mut(),
                Some(R::Sort(sort)) => sort.input.as_deref_mut(),
                Some(R::Aggregate(aggregate)) => aggregate.input.as_deref_mut(),
                Some(R::Filter(filter)) => filter.input.as_deref_mut(),
                _ => None,
            };
            input.is_some_and(|input| inject(input, offset))
        }

        let template = compile(sql, None)?;
        let mut plan = Plan::decode(&template.to_substrait()[..])?;
        let mut injected = false;
        for relation in &mut plan.relations {
            let input = match relation.rel_type.as_mut() {
                Some(PlanRelation::Root(root)) => root.input.as_mut(),
                Some(PlanRelation::Rel(rel)) => Some(rel),
                None => None,
            };
            injected |= input.is_some_and(|input| inject(input, offset));
        }
        ensure!(injected, "missing FetchRel");
        let checked = loom_substrait_scan::validate_plan(&plan.encode_to_vec(), 0)
            .map_err(anyhow::Error::msg)?;
        Ok(Query {
            checked: checked.into(),
            decoder: None,
            indexed: None,
            kernel: None,
            #[cfg(feature = "duckdb-native")]
            native: None,
            input: None,
        })
    }

    #[test]
    fn reverse_merge_sort_and_exact_copy_budget() -> Result<()> {
        let values = (0..8).rev().map(|v| format!("({v})")).collect::<Vec<_>>();
        let q = compile(
            &format!(
                "SELECT x FROM (VALUES{}) AS t(x) ORDER BY x",
                values.join(",")
            ),
            None,
        )?;
        let tight = Limits {
            max_steps: 59,
            ..Limits::default()
        };
        assert!(run_with_scratch(&q, &tight)
            .unwrap_err()
            .to_string()
            .contains("step budget"));
        let exact = Limits {
            max_steps: 60,
            ..tight
        };
        assert_eq!(
            rows(&run_with_scratch(&q, &exact)?),
            json!((0..8).map(|v| [v]).collect::<Vec<_>>())
        );

        let values = (0..64).rev().map(|v| format!("({v})")).collect::<Vec<_>>();
        let q = compile(
            &format!(
                "SELECT x FROM (VALUES{}) AS t(x) ORDER BY x",
                values.join(",")
            ),
            None,
        )?;
        assert!(run_with_scratch(
            &q,
            &Limits {
                max_steps: 703,
                ..Limits::default()
            }
        )
        .is_err());
        assert_eq!(
            rows(&run_with_scratch(
                &q,
                &Limits {
                    max_steps: 704,
                    ..Limits::default()
                }
            )?),
            json!((0..64).map(|v| [v]).collect::<Vec<_>>())
        );

        let q = compile(
            "SELECT x FROM (VALUES(6),(5),(4),(3),(2),(1),(0)) AS t(x) ORDER BY x",
            None,
        )?;
        assert_eq!(
            rows(&run_with_scratch(&q, &Limits::default())?),
            json!([[0], [1], [2], [3], [4], [5], [6]])
        );
        let q = compile_with_offset(
            "SELECT x FROM (VALUES(7),(6),(5),(4),(3),(2),(1),(0)) AS t(x) ORDER BY x LIMIT 2",
            1,
        )?;
        assert!(run_with_scratch(
            &q,
            &Limits {
                max_steps: 67,
                ..Limits::default()
            }
        )
        .is_err());
        assert_eq!(
            rows(&run_with_scratch(
                &q,
                &Limits {
                    max_steps: 68,
                    ..Limits::default()
                }
            )?),
            json!([[1], [2]])
        );
        Ok(())
    }

    #[test]
    fn stable_multi_key_null_directions_and_fetch() -> Result<()> {
        let input = "(0,2,NULL),(1,1,5),(2,2,7),(3,NULL,1),(4,1,NULL),(5,NULL,1),(6,2,7),(7,1,5)";
        let q = compile_with_offset(
            &format!("SELECT id,a,b FROM (VALUES{input}) AS t(id,a,b) ORDER BY a DESC NULLS LAST, b ASC NULLS FIRST LIMIT 5"),
            1,
        )?;
        assert_eq!(
            rows(&run_with_scratch(&q, &Limits::default())?),
            json!([[2, 2, 7], [6, 2, 7], [4, 1, null], [1, 1, 5], [7, 1, 5]])
        );
        for (direction, expected) in [
            (
                "ASC NULLS FIRST",
                json!([
                    [3, null],
                    [5, null],
                    [1, 1],
                    [4, 1],
                    [7, 1],
                    [0, 2],
                    [2, 2],
                    [6, 2]
                ]),
            ),
            (
                "ASC NULLS LAST",
                json!([
                    [1, 1],
                    [4, 1],
                    [7, 1],
                    [0, 2],
                    [2, 2],
                    [6, 2],
                    [3, null],
                    [5, null]
                ]),
            ),
            (
                "DESC NULLS FIRST",
                json!([
                    [3, null],
                    [5, null],
                    [0, 2],
                    [2, 2],
                    [6, 2],
                    [1, 1],
                    [4, 1],
                    [7, 1]
                ]),
            ),
            (
                "DESC NULLS LAST",
                json!([
                    [0, 2],
                    [2, 2],
                    [6, 2],
                    [1, 1],
                    [4, 1],
                    [7, 1],
                    [3, null],
                    [5, null]
                ]),
            ),
        ] {
            let q = compile(
                &format!("SELECT id,a FROM (VALUES{input}) AS t(id,a,b) ORDER BY a {direction}"),
                None,
            )?;
            assert_eq!(rows(&run_with_scratch(&q, &Limits::default())?), expected);
        }
        Ok(())
    }

    #[test]
    fn hash_groups_preserve_first_seen_order_and_avg_addition_order() -> Result<()> {
        let q = compile(
            "SELECT x,avg(y),count(*) FROM (VALUES(2,1),(1,100000000),(2,2),(3,NULL),(1,-100000000),(2,4)) AS t(x,y) GROUP BY x",
            None,
        )?;
        assert_eq!(
            rows(&run_with_scratch(&q, &Limits::default())?),
            json!([[2, 7.0 / 3.0, 3], [1, 0.0, 2], [3, null, 1]])
        );
        let q = compile_with_offset(
            "SELECT x,avg(y) AS a FROM (VALUES(2,1),(1,100000000),(2,2),(3,NULL),(1,-100000000),(2,4)) AS t(x,y) GROUP BY x ORDER BY a DESC NULLS LAST LIMIT 2",
            1,
        )?;
        assert_eq!(
            rows(&run_with_scratch(&q, &Limits::default())?),
            json!([[1, 0.0], [3, null]])
        );
        Ok(())
    }

    fn unique_group_probes(keys: &[i64]) -> usize {
        let mut table = vec![None; keys.len() * group::INDEX_WORDS_PER_GROUP];
        let mut probes = 0;
        for (index, &key) in keys.iter().enumerate() {
            let mut hash = 0xcbf29ce484222325_u64 ^ key as u64;
            hash = hash.wrapping_mul(0x100000001b3);
            hash ^= hash >> 32;
            let mut slot = hash as usize % table.len();
            loop {
                probes += 1;
                match table[slot] {
                    None => {
                        table[slot] = Some((index, key));
                        break;
                    }
                    Some((_, stored)) if stored == key => break,
                    Some(_) => slot = (slot + 1) % table.len(),
                }
            }
        }
        probes
    }

    #[test]
    fn high_cardinality_repeated_keys_and_probe_budget() -> Result<()> {
        let keys = (0..64).collect::<Vec<_>>();
        let values = keys
            .iter()
            .map(|key| format!("({key})"))
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!("SELECT x,count(*) FROM (VALUES{values}) AS t(x) GROUP BY x");
        let q = compile(&sql, None)?;
        let exact_steps = keys.len() + unique_group_probes(&keys);
        assert_eq!(exact_steps, 128);
        assert!(run_with_scratch(
            &q,
            &Limits {
                max_steps: exact_steps - 1,
                ..Limits::default()
            }
        )
        .is_err());
        let execution = run_with_scratch(
            &q,
            &Limits {
                max_steps: exact_steps,
                ..Limits::default()
            },
        )?;
        let expected = keys.iter().map(|key| json!([key, 1])).collect::<Vec<_>>();
        assert_eq!(rows(&execution), json!(expected));

        let q = compile(
            "SELECT x,count(*) FROM (VALUES(2),(2),(2),(2),(2),(2),(2),(2)) AS t(x) GROUP BY x",
            None,
        )?;
        assert!(run_with_scratch(
            &q,
            &Limits {
                max_steps: 15,
                ..Limits::default()
            }
        )
        .is_err());
        assert_eq!(
            rows(&run_with_scratch(
                &q,
                &Limits {
                    max_steps: 16,
                    ..Limits::default()
                }
            )?),
            json!([[2, 8]])
        );
        assert!(run_with_scratch(
            &q,
            &Limits {
                max_groups: 0,
                ..Limits::default()
            }
        )
        .unwrap_err()
        .to_string()
        .contains("group or materialization byte budget"));

        let q = compile(
            "SELECT x,count(*) FROM (VALUES(0),(8),(0),(8)) AS t(x) GROUP BY x",
            None,
        )?;
        assert!(run_with_scratch(
            &q,
            &Limits {
                max_steps: 9,
                ..Limits::default()
            }
        )
        .is_err());
        assert_eq!(
            rows(&run_with_scratch(
                &q,
                &Limits {
                    max_steps: 10,
                    ..Limits::default()
                }
            )?),
            json!([[0, 2], [8, 2]])
        );
        Ok(())
    }

    #[test]
    fn integer_overflow_matches_checked_arithmetic_before_and_after_hashing() -> Result<()> {
        assert_eq!(i32::MAX.checked_add(1), None);
        for sql in [
            "SELECT x+1 FROM (VALUES(2147483647)) AS t(x) ORDER BY 1",
            "SELECT x+1,count(*) FROM (VALUES(2147483647)) AS t(x) GROUP BY x+1",
        ] {
            let q = compile(sql, None)?;
            assert!(run_with_scratch(&q, &Limits::default())
                .unwrap_err()
                .to_string()
                .contains("overflow"));
        }
        assert_eq!(i32::MAX.checked_sub(1), Some(2_147_483_646));
        let q = compile(
            "SELECT x+1 FROM (VALUES(2147483646)) AS t(x) ORDER BY 1",
            None,
        )?;
        assert_eq!(
            rows(&run_with_scratch(&q, &Limits::default())?),
            json!([[i32::MAX]])
        );
        assert!(group::scratch_words(usize::MAX, 2).is_none());
        assert!(auxiliary_words(usize::MAX, 2).is_none());
        Ok(())
    }

    #[test]
    fn scratch_is_bounded_and_accounted_in_max_bytes() -> Result<()> {
        assert_eq!(group::index_offset(4, 3), Some(15));
        assert_eq!(group::index_words(4), Some(8));
        assert_eq!(group::scratch_words(4, 3), Some(23));
        assert_eq!(auxiliary_words(4, 3), Some(12));
        let q = compile("SELECT x FROM (VALUES(2),(1)) AS t(x) ORDER BY x", None)?;
        let exact = Limits {
            max_bytes: 4 * 2 * 8 + 2 * 2 * 8 + 2 * 8 + 2 * (64 + 16),
            ..Limits::default()
        };
        assert_eq!(rows(&run_with_scratch(&q, &exact)?), json!([[1], [2]]));
        let tight = Limits {
            max_bytes: exact.max_bytes - 1,
            ..exact
        };
        assert!(run_with_scratch(&q, &tight)
            .unwrap_err()
            .to_string()
            .contains("budget"));
        Ok(())
    }
}
