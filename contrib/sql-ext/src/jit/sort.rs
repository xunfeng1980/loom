//! Stable native ordering and row windows over the existing scratch layouts.
//! Adjacent swaps preserve the input order of rows with equal sort keys.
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
        let budget = w.temp(format!("add i64 {base}, 0"));
        w.body.push_str(&format!(
            "  %post_budget = getelementptr i64, ptr %out, i64 {budget}\n"
        ));
        let count = w.temp(format!("add i64 {base}, 1"));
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
    w.body
        .push_str("  br label %post_sort_outer\npost_sort_outer:\n");
    w.body.push_str(
        "  %post_outer = phi i64 [ 1, %post_sort_start ], [ %post_outer_next, %post_outer_advance ]\n\
           %post_sort_done = icmp uge i64 %post_outer, %post_count\n\
           br i1 %post_sort_done, label %post_fetch_start, label %post_inner_entry\n\
         post_inner_entry:\n  br label %post_sort_inner\n\
         post_sort_inner:\n\
           %post_inner = phi i64 [ %post_outer, %post_inner_entry ], [ %post_inner_next, %post_swap_done ]\n\
           %post_inner_done = icmp eq i64 %post_inner, 0\n\
           br i1 %post_inner_done, label %post_outer_advance, label %post_compare_charge\n\
         post_compare_charge:\n",
    );
    w.charge();
    let previous = w.temp("sub i64 %post_inner, 1");
    let previous = w.row_base(&previous, grouped, stride);
    let current = w.row_base("%post_inner", grouped, stride);
    let after = compare(
        w,
        types,
        averages,
        usize::from(!grouped),
        &previous,
        &current,
        keys,
    );
    w.body.push_str(&format!(
        "  br i1 {after}, label %post_swap_charge, label %post_outer_advance\n\
         post_swap_charge:\n"
    ));
    w.charge();
    w.body.push_str(
        "  br label %post_swap_entry\npost_swap_entry:\n  br label %post_swap\npost_swap:\n",
    );
    w.body.push_str(
        "  %post_swap_word = phi i64 [ 0, %post_swap_entry ], [ %post_swap_word_next, %post_swap_body ]\n",
    );
    let previous_pointer = w.address(&previous, 0);
    let current_pointer = w.address(&current, 0);
    let previous_pointer = w.temp(format!(
        "getelementptr i64, ptr {previous_pointer}, i64 %post_swap_word"
    ));
    let current_pointer = w.temp(format!(
        "getelementptr i64, ptr {current_pointer}, i64 %post_swap_word"
    ));
    let a = w.temp(format!("load i64, ptr {previous_pointer}, align 8"));
    let b = w.temp(format!("load i64, ptr {current_pointer}, align 8"));
    w.body.push_str(&format!(
        "  store i64 {b}, ptr {previous_pointer}, align 8\n  store i64 {a}, ptr {current_pointer}, align 8\n  br label %post_swap_body\n"
    ));
    w.body.push_str(&format!(
        "post_swap_body:\n  %post_swap_word_next = add i64 %post_swap_word, 1\n\
           %post_swap_more = icmp ult i64 %post_swap_word_next, {stride}\n\
           br i1 %post_swap_more, label %post_swap, label %post_swap_done\n\
         post_swap_done:\n  %post_inner_next = sub i64 %post_inner, 1\n\
           br label %post_sort_inner\n\
         post_outer_advance:\n  %post_outer_next = add i64 %post_outer, 1\n\
           br label %post_sort_outer\n"
    ));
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
    let raw = w.load(base, column_base + column);
    if let Some(average) = averages
        .iter()
        .position(|&column_index| column_index == column)
    {
        let count = w.load(base, column_base + types.len() + average);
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
