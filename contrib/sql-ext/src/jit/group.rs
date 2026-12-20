//! Required-key grouped aggregates. Native code owns hashing, lookup, group
//! creation, and every accumulator update; the host only supplies bounded
//! scratch words. Groups are never deleted, so zero empty slots need no
//! tombstones; probing a full table fails with the existing group limit.
use super::*;

pub(super) const GROUP_LIMIT: i32 = i32::MIN;
pub(super) const STEP_LIMIT: i32 = i32::MIN + 1;
pub(super) const METADATA: usize = 3;
pub(super) const INDEX_WORDS_PER_GROUP: usize = 2;

pub(super) fn index_offset(capacity: usize, stride: usize) -> Option<usize> {
    capacity
        .checked_mul(stride)
        .and_then(|words| words.checked_add(METADATA))
}

pub(super) fn index_words(capacity: usize) -> Option<usize> {
    capacity.checked_mul(INDEX_WORDS_PER_GROUP)
}

pub(super) fn scratch_words(capacity: usize, stride: usize) -> Option<usize> {
    index_offset(capacity, stride).and_then(|offset| offset.checked_add(index_words(capacity)?))
}

pub(super) struct Emitted {
    pub start: String,
    pub averages: Vec<usize>,
}

pub(super) fn emit(
    e: &mut Emitter,
    q: &Query,
    measures: Vec<(&str, Option<&Expression>)>,
    keys: Vec<Slot>,
    fields: &[Slot],
    live: &str,
) -> Result<Emitted> {
    ensure!(
        !keys.is_empty() && !measures.is_empty(),
        "invalid grouped aggregate"
    );
    let measure_count = measures.len();
    let stride = keys.len() + measure_count;
    let mut values = Vec::with_capacity(measure_count);
    let mut averages = Vec::new();
    for (i, (op, arg)) in measures.iter().enumerate() {
        let v = if let Some(x) = arg {
            let field = e.project(q, x, fields, live)?;
            match (*op, field.ty) {
                ("count", SlotType::RequiredBigInt) => "1".into(),
                (_, SlotType::RequiredBigInt) | ("avg", SlotType::Boolean) => {
                    return Err(Unsupported.into());
                }
                _ => field.value,
            }
        } else {
            "1".into()
        };
        if *op == "avg" {
            averages.push(i);
        }
        values.push(v);
    }
    let stride = stride + averages.len();
    let start = String::from(
        "  %group_cap = load i64, ptr %out, align 8\n\
           %group_steps_slot = getelementptr i64, ptr %out, i64 1\n\
           %group_count_slot = getelementptr i64, ptr %out, i64 2\n\
           store i64 0, ptr %group_count_slot, align 8\n",
    );
    e.body.push_str(&format!(
        "  br i1 {live}, label %group_begin, label %group_done\n\
         group_begin:\n"
    ));
    let index_data = e.temp(format!("mul i64 %group_cap, {stride}"));
    let index_base = e.temp(format!("add i64 {index_data}, {METADATA}"));
    let table_size = e.temp(format!("mul i64 %group_cap, {INDEX_WORDS_PER_GROUP}"));
    let no_capacity = e.temp(format!("icmp eq i64 {table_size}, 0"));
    e.body.push_str(&format!(
        "  br i1 {no_capacity}, label %group_no_capacity, label %group_hash\n\
         group_no_capacity:\n\
           %group_empty_steps = load i64, ptr %group_steps_slot, align 8\n\
           %group_empty_step_end = icmp eq i64 %group_empty_steps, 0\n\
           br i1 %group_empty_step_end, label %group_step_limit, label %group_no_capacity_charge\n\
         group_no_capacity_charge:\n\
           %group_empty_steps_next = sub i64 %group_empty_steps, 1\n\
           store i64 %group_empty_steps_next, ptr %group_steps_slot, align 8\n\
           br label %group_limit\n\
         group_hash:\n"
    ));
    let mut hash = "-3750763034362895579".to_owned();
    for key in &keys {
        hash = e.temp(format!("xor i64 {hash}, {}", key.value));
        hash = e.temp(format!("mul i64 {hash}, 1099511628211"));
    }
    let shifted = e.temp(format!("lshr i64 {hash}, 32"));
    let mixed = e.temp(format!("xor i64 {hash}, {shifted}"));
    let initial_slot = e.temp(format!("urem i64 {mixed}, {table_size}"));
    e.body.push_str(&format!(
        "  br label %group_loop\n\
         group_loop:\n\
           %group_slot = phi i64 [ {initial_slot}, %group_hash ], [ %group_slot_next, %group_advance ]\n\
           %group_probe = phi i64 [ 0, %group_hash ], [ %group_probe_next, %group_advance ]\n\
           %group_steps = load i64, ptr %group_steps_slot, align 8\n\
           %group_step_end = icmp eq i64 %group_steps, 0\n\
           br i1 %group_step_end, label %group_step_limit, label %group_probe_bound\n\
         group_probe_bound:\n\
           %group_table_full = icmp uge i64 %group_probe, {table_size}\n\
           br i1 %group_table_full, label %group_limit, label %group_search\n\
         group_search:\n\
           %group_steps_next = sub i64 %group_steps, 1\n\
           store i64 %group_steps_next, ptr %group_steps_slot, align 8\n"
    ));
    let table_offset = e.temp(format!("add i64 {index_base}, %group_slot"));
    let table_pointer = e.temp(format!("getelementptr i64, ptr %out, i64 {table_offset}"));
    let entry = e.temp(format!("load i64, ptr {table_pointer}, align 8"));
    let empty = e.temp(format!("icmp eq i64 {entry}, 0"));
    e.body.push_str(&format!(
        "  br i1 {empty}, label %group_new, label %group_compare\n\
         group_compare:\n"
    ));
    let group_index = e.temp(format!("sub i64 {entry}, 1"));
    let base = e.temp(format!("mul i64 {group_index}, {stride}"));
    let base = e.temp(format!("add i64 {base}, {METADATA}"));
    let mut matches = "true".to_owned();
    for (i, key) in keys.iter().enumerate() {
        let stored = load(e, &base, i);
        let same = e.test("eq", &stored, &key.value);
        matches = e.both(&matches, &same);
    }
    e.body.push_str(&format!(
        "  br i1 {matches}, label %group_found, label %group_advance\n\
         group_advance:\n"
    ));
    let advanced = e.temp("add i64 %group_slot, 1".into());
    let wrapped = e.temp(format!("icmp eq i64 {advanced}, {table_size}"));
    e.body.push_str(&format!(
        "  %group_slot_next = select i1 {wrapped}, i64 0, i64 {advanced}\n\
           %group_probe_next = add i64 %group_probe, 1\n\
           br label %group_loop\n\
         group_new:\n\
           %group_new_count = load i64, ptr %group_count_slot, align 8\n\
           %group_full = icmp uge i64 %group_new_count, %group_cap\n\
           br i1 %group_full, label %group_limit, label %group_create\n\
         group_create:\n"
    ));
    let new_base = e.temp(format!("mul i64 %group_new_count, {stride}"));
    let new_base = e.temp(format!("add i64 {new_base}, {METADATA}"));
    for (i, key) in keys.iter().enumerate() {
        store(e, &new_base, i, &key.value);
    }
    for (i, (op, _)) in measures.iter().enumerate() {
        let value = if matches!(*op, "count" | "avg") {
            "0"
        } else {
            NULL
        };
        store(e, &new_base, keys.len() + i, value);
    }
    for i in 0..averages.len() {
        store(e, &new_base, keys.len() + measure_count + i, "0");
    }
    let next = e.temp("add i64 %group_new_count, 1".into());
    e.body.push_str(&format!(
        "  store i64 {next}, ptr {table_pointer}, align 8\n\
           store i64 {next}, ptr %group_count_slot, align 8\n  br label %group_update\n\
         group_found:\n  br label %group_update\n\
         group_update:\n  %group_base = phi i64 [ {new_base}, %group_create ], [ {base}, %group_found ]\n"
    ));
    for (i, ((op, _), v)) in measures.iter().zip(values).enumerate() {
        let valid = e.test("ne", &v, NULL);
        let include = e.both(live, &valid);
        let offset = keys.len() + i;
        let acc = load(e, "%group_base", offset);
        if let Some(average) = averages.iter().position(|&j| j == i) {
            let count_offset = keys.len() + measure_count + average;
            let count = load(e, "%group_base", count_offset);
            let n = e.temp(format!("zext i1 {include} to i64"));
            let updated = e.temp(format!("add i64 {count}, {n}"));
            store(e, "%group_base", count_offset, &updated);
        }
        let update = if *op == "count" {
            e.temp(format!("add i64 {acc}, 1"))
        } else if *op == "avg" {
            let sum = e.temp(format!("bitcast i64 {acc} to double"));
            let operand = e.temp(format!("sitofp i64 {v} to double"));
            let next = e.temp(format!("fadd double {sum}, {operand}"));
            e.temp(format!("bitcast double {next} to i64"))
        } else {
            let empty = e.test("eq", &acc, NULL);
            let next = if *op == "sum" {
                e.temp(format!("add i64 {acc}, {v}"))
            } else {
                let take = e.test(if *op == "min" { "slt" } else { "sgt" }, &v, &acc);
                e.choose(&take, &v, &acc)
            };
            e.choose(&empty, &v, &next)
        };
        let result = e.choose(&include, &update, &acc);
        store(e, "%group_base", offset, &result);
    }
    e.body.push_str(&format!(
        "  br label %group_done\n\
         group_limit:\n  ret i32 {GROUP_LIMIT}\n\
         group_step_limit:\n  ret i32 {STEP_LIMIT}\n\
         group_done:\n"
    ));
    Ok(Emitted { start, averages })
}

fn pointer(e: &mut Emitter, base: &str, offset: usize) -> String {
    let index = e.temp(format!("add i64 {base}, {offset}"));
    e.temp(format!("getelementptr i64, ptr %out, i64 {index}"))
}

fn load(e: &mut Emitter, base: &str, offset: usize) -> String {
    let pointer = pointer(e, base, offset);
    e.temp(format!("load i64, ptr {pointer}, align 8"))
}

fn store(e: &mut Emitter, base: &str, offset: usize, value: &str) {
    let pointer = pointer(e, base, offset);
    e.body
        .push_str(&format!("  store i64 {value}, ptr {pointer}, align 8\n"));
}
