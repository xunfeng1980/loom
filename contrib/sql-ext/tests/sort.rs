#![cfg(all(feature = "frontend", feature = "jit"))]

use anyhow::{ensure, Result};
mod support;
use loom_jit::{Execution, Limits, Query};
use prost::Message;
use serde_json::{json, Value as Json};
use substrait_prost::{
    expression::{literal::LiteralType, Literal, RexType},
    plan_rel::RelType as PlanRelation,
    rel::RelType as R,
    Expression, Plan, Rel,
};
use support::compile;

fn run_jit(q: &Query, limits: &Limits) -> Result<Execution> {
    q.run(limits)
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
    let checked =
        loom_substrait_scan::validate_plan(&plan.encode_to_vec(), 0).map_err(anyhow::Error::msg)?;
    Ok(Query::from_checked(checked.into(), None, None))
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
    assert!(run_jit(&q, &tight)
        .unwrap_err()
        .to_string()
        .contains("step budget"));
    let exact = Limits {
        max_steps: 60,
        ..tight
    };
    assert_eq!(
        rows(&run_jit(&q, &exact)?),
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
    assert!(run_jit(
        &q,
        &Limits {
            max_steps: 703,
            ..Limits::default()
        }
    )
    .is_err());
    assert_eq!(
        rows(&run_jit(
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
        rows(&run_jit(&q, &Limits::default())?),
        json!([[0], [1], [2], [3], [4], [5], [6]])
    );
    let q = compile_with_offset(
        "SELECT x FROM (VALUES(7),(6),(5),(4),(3),(2),(1),(0)) AS t(x) ORDER BY x LIMIT 2",
        1,
    )?;
    assert!(run_jit(
        &q,
        &Limits {
            max_steps: 67,
            ..Limits::default()
        }
    )
    .is_err());
    assert_eq!(
        rows(&run_jit(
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
        rows(&run_jit(&q, &Limits::default())?),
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
        assert_eq!(rows(&run_jit(&q, &Limits::default())?), expected);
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
        rows(&run_jit(&q, &Limits::default())?),
        json!([[2, 7.0 / 3.0, 3], [1, 0.0, 2], [3, null, 1]])
    );
    let q = compile_with_offset(
        "SELECT x,avg(y) AS a FROM (VALUES(2,1),(1,100000000),(2,2),(3,NULL),(1,-100000000),(2,4)) AS t(x,y) GROUP BY x ORDER BY a DESC NULLS LAST LIMIT 2",
        1,
    )?;
    assert_eq!(
        rows(&run_jit(&q, &Limits::default())?),
        json!([[1, 0.0], [3, null]])
    );
    Ok(())
}

fn unique_group_probes(keys: &[i64]) -> usize {
    let mut table = vec![None; keys.len() * 2];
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
    assert!(run_jit(
        &q,
        &Limits {
            max_steps: exact_steps - 1,
            ..Limits::default()
        }
    )
    .is_err());
    let execution = run_jit(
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
    assert!(run_jit(
        &q,
        &Limits {
            max_steps: 15,
            ..Limits::default()
        }
    )
    .is_err());
    assert_eq!(
        rows(&run_jit(
            &q,
            &Limits {
                max_steps: 16,
                ..Limits::default()
            }
        )?),
        json!([[2, 8]])
    );
    assert!(run_jit(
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
    assert!(run_jit(
        &q,
        &Limits {
            max_steps: 9,
            ..Limits::default()
        }
    )
    .is_err());
    assert_eq!(
        rows(&run_jit(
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
        assert!(run_jit(&q, &Limits::default())
            .unwrap_err()
            .to_string()
            .contains("overflow"));
    }
    assert_eq!(i32::MAX.checked_sub(1), Some(2_147_483_646));
    let q = compile(
        "SELECT x+1 FROM (VALUES(2147483646)) AS t(x) ORDER BY 1",
        None,
    )?;
    assert_eq!(rows(&run_jit(&q, &Limits::default())?), json!([[i32::MAX]]));
    Ok(())
}

#[test]
fn scratch_is_bounded_and_accounted_in_max_bytes() -> Result<()> {
    let q = compile("SELECT x FROM (VALUES(2),(1)) AS t(x) ORDER BY x", None)?;
    let exact = Limits {
        max_bytes: 4 * 2 * 8 + 2 * 2 * 8 + 2 * 8 + 2 * (64 + 16),
        ..Limits::default()
    };
    assert_eq!(rows(&run_jit(&q, &exact)?), json!([[1], [2]]));
    let tight = Limits {
        max_bytes: exact.max_bytes - 1,
        ..exact
    };
    assert!(run_jit(&q, &tight)
        .unwrap_err()
        .to_string()
        .contains("budget"));
    Ok(())
}
