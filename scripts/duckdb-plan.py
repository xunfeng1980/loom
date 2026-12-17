# /// script
# requires-python = ">=3.10"
# dependencies = ["substrait-protobuf==0.110.0"]
# ///
"""Validate Substrait 0.110.0 binary plans and compare executable plans with DuckDB."""

import argparse
import os
from pathlib import Path
import re
import subprocess
import tempfile

from substrait import algebra_pb2 as algebra
from substrait.algebra_pb2 import Expression, Rel, SortField
from substrait.plan_pb2 import ExecutionBehavior, Plan
from substrait.type_pb2 import Type

ROOT = Path(__file__).resolve().parents[1]
CLI = ROOT / "target/release/loom"
EXTENSION = ROOT / "contrib/duckdb-ext/build/loom.duckdb_extension"
LOCAL = ROOT / ".tools/duckdb"
DUCK = os.getenv("DUCKDB_CLI") or (LOCAL if LOCAL.exists() else "duckdb")
PHASE = algebra.AGGREGATION_PHASE_INITIAL_TO_RESULT
ROWS = Expression.WindowFunction.BOUNDS_TYPE_ROWS
ASC = SortField.SORT_DIRECTION_ASC_NULLS_LAST
DESC = SortField.SORT_DIRECTION_DESC_NULLS_LAST

SETUP = (ROOT / "assets/plans/orders.sql").read_text()
SNAPSHOT = "SELECT * FROM orders ORDER BY ALL;"
OPAQUE = {"extension_leaf", "extension_single", "extension_multi"}
VALIDATION_ONLY = {"write", "update", "ddl", "exchange"} | OPAQUE


def quote(value):
    return "'" + str(value).replace("'", "''") + "'"


def run(sql):
    return subprocess.run(
        [DUCK, "-no-init", "-unsigned", "-batch", "-bail", "-csv", "-nullvalue", r"\N"],
        input=SETUP + sql,
        capture_output=True,
        text=True,
        timeout=30,
    )


def verify(file, *flags, error=None):
    result = subprocess.run(
        [CLI, "verify-plan", file, *flags], capture_output=True, text=True, timeout=30
    )
    if result.returncode != int(error is not None) or (
        error and not re.search(error, result.stderr, re.I | re.S)
    ):
        raise AssertionError(f"{file.name}: expected {error or 'success'}, got {result}")
    return result.stdout


class Suite:
    def __init__(self, work, extension):
        self.work = work
        self.load = f"LOAD {quote(extension)};\n"
        self.passed = self.rejected = 0
        self.validated = {Rel: set(), Expression: set()}
        self.executed = {Rel: set(), Expression: set()}
        self.opaque = set()
        baseline = run(SNAPSHOT)
        baseline.check_returncode()
        self.orders = baseline.stdout

    def record(self, message, branches):
        # A successful use of a oneof does not imply complete semantic coverage.
        if type(message) in branches:
            branches[type(message)].add(message.WhichOneof(message.DESCRIPTOR.oneofs[0].name))
        for field, value in message.ListFields():
            if field.message_type:
                for child in value if field.is_repeated else [value]:
                    self.record(child, branches)

    def validate(self, file, plan, root=None):
        # Never pass host grants to the specification check.
        selection = () if root is None else ("--root", str(root))
        output = verify(file, "--stage", "validate", *selection)
        self.record(plan, self.validated)
        return output

    def check_branches(self):
        assert self.opaque == OPAQUE, self.opaque ^ OPAQUE
        for message, seen in self.validated.items():
            defined = {field.name for field in message.DESCRIPTOR.oneofs[0].fields}
            assert seen == defined, (message.__name__, seen ^ defined)
            note = f" ({len(self.opaque)} opaque envelopes)" if message is Rel else ""
            print(f"{message.__name__} forms validated: {len(seen)}/{len(defined)}{note}")
            expected = defined - VALIDATION_ONLY if message is Rel else defined
            executed = self.executed[message]
            assert executed == expected, (message.__name__, executed ^ expected)
            print(f"{message.__name__} forms executed: {len(executed)}/{len(defined)}")

    def check(
        self, label, plan, sql=None, *, error=None, tables=(), path=None, root=None, ordered=False
    ):
        file = self.work / f"{label}.substrait"
        file.write_bytes(plan.SerializeToString(deterministic=True))
        args = [quote(file)]
        if tables:
            args.append(f"tables := [{', '.join(map(quote, tables))}]")
        if path is not None:
            args.append(f"input := {quote(path)}")
        if root is not None:
            args.append(f"root := {root}")
        actual = f"SELECT * FROM loom_plan({', '.join(args)})"
        if error:
            # Keep this connection alive after the error to catch a write, update
            # or drop that changed the temporary table before reporting failure.
            result = run(self.load + f".bail off\n{actual};\n{SNAPSHOT}")
            # DuckDB echoes the plan filename below the diagnostic. A matching
            # fixture name must never make an unrelated error look correct.
            diagnostic = result.stderr.partition("\nLINE ")[0]
            if (
                result.returncode != 1
                or result.stdout != self.orders
                or not re.search(error, diagnostic, re.I | re.S)
            ):
                raise AssertionError(f"{label}: expected {error!r}, got {result}")
            self.rejected += 1
            return file

        self.validate(file, plan, root)

        def query(statement, load=""):
            # DESCRIBE also checks names and widths for zero-row results.
            order = "" if ordered else " ORDER BY ALL"
            result = run(
                load + f"SELECT column_name, column_type FROM (DESCRIBE {statement});\n"
                f"{statement}{order};"
            )
            if result.returncode:
                raise AssertionError(f"{label}: {statement}\n{result.stderr}")
            return result.stdout

        expected, got = query(sql), query(actual, self.load)
        if got != expected:
            raise AssertionError(f"{label}: {sql}\nexpected:\n{expected}got:\n{got}")
        self.record(plan, self.executed)
        self.passed += 1
        return file


def new_plan():
    plan = Plan()
    plan.version.minor_number = 110
    plan.version.producer = "python"
    plan.execution_behavior.variable_eval_mode = ExecutionBehavior.VARIABLE_EVALUATION_MODE_PER_PLAN
    return plan


def root(plan, rel, *names):
    plan.relations.add(root=dict(input=rel, names=names))
    return plan


def single(rel, *names):
    return root(new_plan(), rel, *names)


def typ(name):
    nullability = Type.NULLABILITY_NULLABLE if name.endswith("?") else Type.NULLABILITY_REQUIRED
    return Type(**{name.rstrip("?"): {"nullability": nullability}})


def schema(**columns):
    return dict(
        names=list(columns),
        struct=dict(
            types=[typ(name) for name in columns.values()], nullability=Type.NULLABILITY_REQUIRED
        ),
    )


def lit(**value):
    return Expression(literal=value)


def col(index, *, outer=None):
    field = Expression()
    ref = field.selection
    ref.direct_reference.struct_field.field = index
    if outer is None:
        ref.root_reference.SetInParent()
    else:
        ref.outer_reference.rel_reference = outer
    return field


def values(*items):
    row = schema(x="i32?")
    rows = [
        dict(fields=[lit(null=typ("i32?")) if x is None else lit(i32=x, nullable=True)])
        for x in items
    ]
    return Rel(read=dict(base_schema=row, virtual_table=dict(expressions=rows)))


def orders():
    return Rel(
        read=dict(
            base_schema=schema(customer="i32", amount="i32?", paid="bool"),
            named_table=dict(names=["orders"]),
        )
    )


def emit(*indices):
    return dict(emit=dict(output_mapping=indices))


def order(index, direction=ASC):
    return SortField(expr=col(index), direction=direction)


def function(plan, signature, output, *args):
    # Declare the actual extension overload. Zero is valid in both namespaces.
    library, name = signature.split(".", 1)
    urn = (
        "extension:io.loom:numeric"
        if library == "loom"
        else f"extension:io.substrait:functions_{library}"
    )
    for entry in plan.extension_urns:
        if entry.urn == urn:
            break
    else:
        entry = plan.extension_urns.add(extension_urn_anchor=len(plan.extension_urns), urn=urn)
    for decl in plan.extensions:
        fn = decl.extension_function
        if fn.extension_urn_reference == entry.extension_urn_anchor and fn.name == name:
            break
    else:
        anchor = len(plan.extensions)
        fn = plan.extensions.add().extension_function
        fn.extension_urn_reference = entry.extension_urn_anchor
        fn.function_anchor, fn.name = anchor, name
    return dict(
        function_reference=fn.function_anchor,
        output_type=typ(output) if isinstance(output, str) else output,
        arguments=[dict(value=e) for e in args],
    )


def scalar(plan, signature, output, *args):
    return Expression(scalar_function=function(plan, signature, output, *args))


def aggregate(plan, signature, output, *args, **options):
    return algebra.AggregateFunction(
        phase=PHASE, **function(plan, signature, output, *args), **options
    )


def numeric_extensions(check):
    def decimal(unscaled, precision, scale):
        return lit(
            decimal=dict(
                value=unscaled.to_bytes(16, "little", signed=True), precision=precision, scale=scale
            )
        )

    # Two maximum BIGINTs exceed i64. Check the schema as well as the digits.
    p = new_plan()
    wide = Type(user_defined=dict(type_reference=7, nullability=Type.NULLABILITY_NULLABLE))
    total = aggregate(p, "loom.sum:i64", wide, lit(i64=2**63 - 1))
    mean = aggregate(p, "loom.avg:dec", "fp64?", decimal(123, 15, 2))
    rel = Rel(
        aggregate=dict(
            input=values(1, 2), groupings=[{}], measures=[dict(measure=total), dict(measure=mean)]
        )
    )
    root(p, rel, "total", "mean")
    check("missing_i128", p, error="missing i128")
    p.extensions.add(extension_type=dict(extension_urn_reference=0, type_anchor=7, name="i128"))
    check(
        "native_aggregates",
        p,
        "SELECT SUM(9223372036854775807::BIGINT) AS total, "
        "AVG(1.23::DECIMAL(15,2)) AS mean FROM (VALUES (1),(2)) t(x)",
    )
    p.extensions[-1].extension_type.type_anchor = 8
    check("wrong_i128", p, error="user-defined type")

    def product(library, left, right, scale):
        p = new_plan()
        result = Type(
            decimal=dict(precision=38, scale=scale, nullability=Type.NULLABILITY_REQUIRED)
        )
        expr = scalar(p, library + ".multiply:dec_dec", result, left, right)
        return root(p, Rel(project=dict(input=values(1), expressions=[expr], common=emit(1))), "v")

    left = decimal(2986, 38, 2)
    right = decimal(1000000, 38, 10)
    check(
        "preserve_scale",
        product("loom", left, right, 12),
        "SELECT 29.86::DECIMAL(38,2) * 0.0001000000::DECIMAL(38,10) AS v",
    )
    check(
        "standard_scale",
        product("arithmetic_decimal", left, decimal(5, 38, 1), 3),
        "SELECT 29.86::DECIMAL(38,2) * 0.5::DECIMAL(38,1) AS v",
    )
    check("scale_loss", product("arithmetic_decimal", left, right, 12), error="widened decimal")
    check("wrong_scale", product("loom", left, right, 6), error="output_type mismatch")
    check(
        "overscaled_product", product("loom", left, decimal(1, 38, 37), 38), error="widened decimal"
    )
    check(
        "checked_product", product("loom", decimal(10**38 - 1, 38, 2), right, 12), error="overflow"
    )


def orders_plan():
    p = new_plan()
    source = orders()
    # Filter on a column removed by the mask. The two retained fields change order.
    source.read.filter.CopyFrom(col(2))
    for index in (1, 0):
        source.read.projection.select.struct_items.add(field=index)
    customer = Rel(
        read=dict(
            base_schema=schema(id="i32", region="string"), named_table=dict(names=["customers"])
        )
    )
    keep = scalar(
        p,
        "boolean.or:bool",
        "bool?",
        scalar(p, "comparison.gt:any_any", "bool?", col(0), lit(i32=0)),
        scalar(p, "comparison.is_null:any", "bool", col(0)),
    )
    joined = Rel(
        join=dict(
            left=source,
            right=customer,
            type=algebra.JoinRel.JOIN_TYPE_LEFT,
            expression=scalar(p, "comparison.equal:any_any", "bool", col(1), col(2)),
            post_join_filter=keep,
        )
    )
    price = scalar(p, "arithmetic.multiply:i32_i32", "i32?", col(0), lit(i32=2))
    price.scalar_function.options.add(name="overflow", preference=["ERROR"])
    projected = Rel(project=dict(input=joined, expressions=[price], common=emit(3, 4, 1)))
    total = aggregate(p, "arithmetic.sum:i32", "i64?", col(1))
    count = aggregate(
        p,
        "aggregate_generic.count:any",
        "i64",
        col(2),
        invocation=algebra.AggregateFunction.AGGREGATION_INVOCATION_DISTINCT,
    )
    grouped = Rel(
        aggregate=dict(
            input=projected,
            grouping_expressions=[col(0)],
            groupings=[dict(expression_references=[0])],
            measures=[dict(measure=total), dict(measure=count)],
        )
    )
    sorted_rows = Rel(sort=dict(input=grouped, sorts=[order(1, DESC), order(0)]))
    result = Rel(fetch=dict(input=sorted_rows, count_expr=lit(i64=3), offset_expr=lit(i64=1)))
    return root(p, result, "area", "revenue", "buyers")


def pipeline(check):
    p = orders_plan()
    assert (
        p.SerializeToString(deterministic=True)
        == (ROOT / "assets/plans/orders.substrait").read_bytes()
    )
    file = check(
        "pipeline",
        p,
        """
        SELECT c.region AS area, sum(o.amount * 2)::BIGINT AS revenue,
               count(DISTINCT o.customer) AS buyers
        FROM orders o LEFT JOIN customers c ON o.customer = c.id
        WHERE o.paid AND (o.amount > 0 OR o.amount IS NULL)
        GROUP BY c.region ORDER BY revenue DESC NULLS LAST, area LIMIT 3 OFFSET 1
    """,
        tables=["orders", "customers"],
        ordered=True,
    )
    verify(file, "--stage", "capabilities")
    verify(file, "--stage", "authorize", error="denied.*table")
    grants = ("--table", "orders", "--table", "customers")
    verify(file, "--stage", "authorize", *grants)
    verify(file, "--stage", "all", *grants)
    verify(file, "--table", "orders", error="denied.*table")
    check("ungranted_right", p, tables=["orders"], error="denied.*table")


def expressions(check):
    p = new_plan()
    p.parameter_bindings.add(parameter_anchor=7, value=dict(i32=4))
    param = Expression(dynamic_parameter=dict(parameter_reference=7, type=typ("i32")))
    x = col(0)
    adjusted = scalar(p, "arithmetic.add:i32_i32", "i32?", x, param)
    missing = scalar(p, "comparison.is_null:any", "bool", x)
    positive = scalar(p, "comparison.gt:any_any", "bool?", x, lit(i32=0))
    choose = Expression(
        if_then={"ifs": [{"if": missing, "then": lit(string="none")}], "else": lit(string="some")}
    )
    switch = Expression(
        switch_expression={
            "match": x,
            "ifs": [{"if": {"i32": 1}, "then": lit(i32=11)}],
            "else": lit(i32=0),
        }
    )
    member = Expression(
        singular_or_list=dict(value=x, options=[lit(i32=1, nullable=True), lit(null=typ("i32?"))])
    )
    items = [
        adjusted,
        scalar(p, "comparison.coalesce:any", "i32?", adjusted, lit(i32=0)),
        scalar(p, "comparison.least:any", "i32?", x, lit(i32=1)),
        scalar(p, "comparison.least_skip_null:any", "i32?", x, lit(i32=1)),
        scalar(p, "comparison.is_not_distinct_from:any_any", "bool", x, lit(null=typ("i32?"))),
        scalar(p, "boolean.and:bool", "bool?", positive, missing),
        scalar(p, "string.upper:str", "string", choose),
        switch,
        member,
        Expression(
            cast=dict(
                input=adjusted,
                type=typ("i64?"),
                failure_behavior=Expression.Cast.FAILURE_BEHAVIOR_THROW_EXCEPTION,
            )
        ),
        Expression(
            cast=dict(
                input=lit(string="bad"),
                type=typ("i32?"),
                failure_behavior=Expression.Cast.FAILURE_BEHAVIOR_RETURN_NULL,
            )
        ),
    ]
    projection = Rel(project=dict(input=values(-2, 1, 3, None), expressions=items))
    root(p, projection, "x", "a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k")
    check(
        "scalars",
        p,
        """
        SELECT x, x+4 a, coalesce(x+4,0) b, CASE WHEN x IS NOT NULL THEN least(x,1) END c,
               least(x,1) d, (x IS NOT DISTINCT FROM NULL) e, ((x>0) AND x IS NULL) f,
               upper(CASE WHEN x IS NULL THEN 'none' ELSE 'some' END) g,
               CASE x WHEN 1 THEN 11 ELSE 0 END h, (x IN (1,NULL)) i,
               (x+4)::BIGINT j, try_cast('bad' AS INTEGER) k
        FROM (VALUES (-2),(1),(3),(NULL)) t(x)
    """,
    )
    p.ClearField("parameter_bindings")
    check("unbound_parameter", p, error="parameter")
    p.parameter_bindings.add(parameter_anchor=7, value=dict(i64=4))
    check("parameter_type", p, error="parameter")

    # Type aliases inherit nullability from the reference. Dereference a
    # struct containing a list to check both zero-based field and item offsets.
    p = new_plan()
    p.type_aliases.add(type_alias_anchor=9, type=typ("i32"))
    source = values(8, None)
    source.read.base_schema.struct.types[0].CopyFrom(
        Type(alias=dict(type_alias_reference=9, nullability=Type.NULLABILITY_NULLABLE))
    )
    pair = Expression(nested=dict(list=dict(values=[lit(i32=42, nullable=True), x])))
    record = Expression(nested=dict(struct=dict(fields=[lit(string="key"), pair])))
    selected = Expression(
        selection=dict(
            expression=record,
            direct_reference=dict(
                struct_field=dict(field=1, child=dict(list_element=dict(offset=1)))
            ),
        )
    )
    tuple_in = Expression(
        multi_or_list=dict(
            value=[x, x], options=[dict(fields=[lit(i32=8, nullable=True), lit(null=typ("i32?"))])]
        )
    )
    shortcut = Expression(
        if_then={
            "ifs": [{"if": lit(boolean=True), "then": lit(i32=8)}],
            "else": Expression(
                cast=dict(
                    input=lit(string="bad"),
                    type=typ("i32"),
                    failure_behavior=Expression.Cast.FAILURE_BEHAVIOR_THROW_EXCEPTION,
                )
            ),
        }
    )
    record = Rel(project=dict(input=source, expressions=[selected, tuple_in, shortcut]))
    check(
        "nested",
        root(p, record, "x", "y", "z", "v"),
        """
        SELECT x, x y, (x=8 AND x=NULL) z, 8 v FROM (VALUES (8),(NULL)) t(x)
    """,
    )
    p.ClearField("type_aliases")
    check("unknown_alias", p, error="unknown type alias")

    decimal = dict(precision=8, scale=2, value=(-475).to_bytes(16, "little", signed=True))
    literals = [
        lit(decimal=decimal),
        lit(binary=b"\x00\xff"),
        lit(date=-1),
        lit(precision_timestamp=dict(precision=3, value=1234)),
        lit(uuid=bytes(range(16))),
        lit(list=dict(values=[dict(i32=1), dict(i32=2)])),
        lit(string="O'Brien'); SELECT 99; --"),
    ]
    rel = Rel(
        project=dict(input=values(1), expressions=literals, common=emit(7, 1, 2, 3, 4, 5, 6, 1))
    )
    check(
        "quoted_literals",
        single(rel, 'a"b', "n", "b", "d", "ts", "u", "l", "copy_n"),
        """
        SELECT 'O''Brien''); SELECT 99; --' AS "a""b", -4.75::DECIMAL(8,2) n, from_hex('00ff') b,
               DATE '1969-12-31' d, '1970-01-01 00:00:01.234'::TIMESTAMP_MS ts,
               '00010203-0405-0607-0809-0a0b0c0d0e0f'::UUID u, [1,2] l, -4.75::DECIMAL(8,2) copy_n
    """,
    )


def analytics(check):
    p = new_plan()
    stats = Rel(
        aggregate=dict(
            input=values(-3, 0, None),
            measures=[
                dict(measure=aggregate(p, "aggregate_generic.count:", "i64")),
                dict(measure=aggregate(p, "arithmetic.avg:i32", "i32?", col(0))),
                dict(
                    measure=aggregate(p, "arithmetic.sum:i32", "i64?", col(0)),
                    filter=scalar(p, "comparison.gt:any_any", "bool?", col(0), lit(i32=0)),
                ),
            ],
        )
    )
    root(p, stats, "n", "mean", "pos")
    check(
        "global_stats",
        p,
        """
        SELECT count(*) n, (sum(x) // count(x))::INTEGER AS mean,
               (sum(x) FILTER (WHERE x>0))::BIGINT pos
        FROM (VALUES (-3),(0),(NULL)) t(x)
    """,
    )
    p.relations[0].root.input.aggregate.measures[1].measure.phase = 0
    check("intermediate_phase", p, error="phase|intermediate")
    p = new_plan()
    groups = Rel(
        aggregate=dict(
            input=values(1, 1, 2, None),
            grouping_expressions=[col(0)],
            groupings=[dict(expression_references=[0]), {}],
            measures=[dict(measure=aggregate(p, "aggregate_generic.count:", "i64"))],
        )
    )
    check(
        "grouping_sets",
        root(p, groups, "x", "n", "idx"),
        """
        SELECT x, count(*) n, grouping(x)::INTEGER idx FROM (VALUES (1),(1),(2),(NULL)) t(x)
        GROUP BY GROUPING SETS ((x),())
    """,
    )

    p = new_plan()
    window = Rel(window=dict(input=orders(), sorts=[order(1)], partition_expressions=[col(0)]))
    funcs = window.window.window_functions
    funcs.add(phase=PHASE, bounds_type=ROWS, **function(p, "arithmetic.row_number:", "i64?"))
    funcs.add(
        phase=PHASE,
        bounds_type=ROWS,
        lower_bound=dict(preceding=dict(offset_expr=lit(i64=1))),
        upper_bound=dict(current_row={}),
        **function(p, "arithmetic.sum:i32", "i64?", col(1)),
    )
    # Omitted bounds span the whole partition even when sorts are present.
    funcs.add(phase=PHASE, bounds_type=ROWS, **function(p, "arithmetic.sum:i32", "i64?", col(1)))
    root(p, window, "customer", "amount", "paid", "rn", "rolling", "total")
    check(
        "window",
        p,
        """
        SELECT *, row_number() OVER w AS rn,
               (sum(amount) OVER (w ROWS BETWEEN 1 PRECEDING AND CURRENT ROW))::BIGINT rolling,
               (sum(amount) OVER (PARTITION BY customer))::BIGINT total
        FROM orders WINDOW w AS (PARTITION BY customer ORDER BY amount NULLS LAST)
    """,
        tables=["orders"],
    )
    p.relations[0].root.input.window.window_functions[1].ClearField("bounds_type")
    check("missing_bounds", p, tables=["orders"], error="bounds_type")

    p = new_plan()
    peers = Expression(
        window_function=dict(
            phase=PHASE,
            bounds_type=Expression.WindowFunction.BOUNDS_TYPE_RANGE,
            sorts=[order(0)],
            upper_bound=dict(current_row={}),
            **function(p, "arithmetic.sum:i32", "i64?", col(0)),
        )
    )
    result = Rel(project=dict(input=values(2, 1, 2, None), expressions=[peers]))
    check(
        "range_peers",
        root(p, result, "x", "running"),
        """
        SELECT x, (sum(x) OVER (ORDER BY x NULLS LAST RANGE UNBOUNDED PRECEDING))::BIGINT running
        FROM (VALUES (2),(1),(2),(NULL)) t(x)
    """,
    )


def relations(check):
    p = new_plan()
    p.relations.add(rel=values(1, None, 1))
    ref = Rel(reference=dict(subtree_ordinal=0))
    both = Rel(set=dict(inputs=[ref, ref, values(3)], op=algebra.SetRel.SET_OP_UNION_ALL))
    root(p, both, "v")
    selected = Rel(
        filter=dict(
            input=Rel(detached_rel_ordinal=0), condition=Expression(detached_expression_ordinal=0)
        )
    )
    root(p, selected, "z")
    record = p.relations[2]
    record.detached_rels.add().reference.subtree_ordinal = 1
    record.detached_expressions.append(
        scalar(p, "comparison.gt:any_any", "bool?", col(0), lit(i32=1))
    )
    check("shared", p, "SELECT * FROM (VALUES (1),(NULL),(1),(1),(NULL),(1),(3)) t(v)")
    check("detached", p, "SELECT 3 AS z", root=1)
    check("wrong_root", p, root=2, error="root")
    record.root.input.filter.condition.detached_expression_ordinal = 5
    check("bad_other_root", p, error=r"relations\[2\].*detached_expression_ordinal")
    for op, sql in [
        (algebra.SetRel.SET_OP_UNION_DISTINCT, "UNION"),
        (algebra.SetRel.SET_OP_MINUS_PRIMARY_ALL, "EXCEPT ALL"),
        (algebra.SetRel.SET_OP_INTERSECTION_MULTISET_ALL, "INTERSECT ALL"),
    ]:
        result = Rel(set=dict(op=op, inputs=[values(1, 1, 2, None), values(1, None, 3)]))
        check(
            f"set_{op}",
            single(result, "x"),
            f"""
            SELECT * FROM (VALUES (1),(1),(2),(NULL)) t(x)
            {sql} SELECT * FROM (VALUES (1),(NULL),(3)) u(x)
        """,
        )
    tied = Rel(
        top_n=dict(
            input=values(2, None, 5, 3, 3, 0),
            sorts=[order(0, DESC)],
            count=lit(i64=1),
            offset=lit(i64=1),
            mode=algebra.FETCH_MODE_WITH_TIES,
        )
    )
    check("top_n_ties", single(tied, "x"), "SELECT * FROM (VALUES (3),(3)) t(x)")
    dup = Rel(
        expand=dict(
            input=values(1, 2),
            fields=[dict(switching_field=dict(duplicates=[col(0), lit(null=typ("i32?"))]))],
        )
    )
    check(
        "expand",
        single(dup, "x", "idx"),
        """
        SELECT x, 0::BIGINT idx FROM (VALUES (1),(2)) t(x)
        UNION ALL SELECT NULL, 1::BIGINT FROM range(2)
    """,
    )
    check("empty", single(values(), "x"), "SELECT NULL::INTEGER x WHERE false")

    key = dict(
        left=col(0).selection,
        right=col(0).selection,
        comparison=dict(
            simple=algebra.ComparisonJoinKey.SIMPLE_COMPARISON_TYPE_IS_NOT_DISTINCT_FROM
        ),
    )
    for name, kind in [
        ("hash_join", algebra.HashJoinRel.JOIN_TYPE_INNER),
        ("merge_join", algebra.MergeJoinRel.JOIN_TYPE_INNER),
    ]:
        left = Rel(sort=dict(input=values(1, 1, 2, None), sorts=[order(0)]))
        right = Rel(sort=dict(input=values(1, 3, None), sorts=[order(0)]))
        join = Rel(**{name: dict(type=kind, left=left, right=right, keys=[key])})
        check(
            name,
            single(join, "l", "r"),
            """
            SELECT * FROM (VALUES (1),(1),(2),(NULL)) t(l)
            JOIN (VALUES (1),(3),(NULL)) u(r) ON l IS NOT DISTINCT FROM r
        """,
        )


def subqueries(check):
    p = new_plan()
    outer = col(0, outer=42)
    condition = scalar(p, "comparison.equal:any_any", "bool?", col(0), outer)
    matches = Rel(filter=dict(input=values(2, 3), condition=condition))
    exists = Expression(
        subquery=dict(
            set_predicate=dict(
                predicate_op=Expression.Subquery.SetPredicate.PREDICATE_OP_EXISTS, tuples=matches
            )
        )
    )
    lookup = Expression(subquery=dict(scalar=dict(input=matches)))
    member = Expression(
        subquery=dict(in_predicate=dict(needles=[col(0)], haystack=values(2, None)))
    )
    rel = Rel(
        project=dict(
            input=values(1, 2, None),
            common=dict(rel_anchor=42),
            expressions=[exists, lookup, member],
        )
    )
    root(p, rel, "x", "found", "y", "member")
    check(
        "correlated",
        p,
        """
        SELECT x, EXISTS (SELECT 1 FROM (VALUES (2),(3)) u(y) WHERE x=y) AS found,
               (SELECT y FROM (VALUES (2),(3)) u(y) WHERE x=y) y,
               x IN (SELECT * FROM (VALUES (2),(NULL)) v(z)) AS member
        FROM (VALUES (1),(2),(NULL)) t(x)
    """,
    )
    p.relations[0].root.input.project.common.rel_anchor = 9
    check("out_of_scope", p, error="outer.*reference")
    p.ClearField("relations")
    lateral = Rel(
        lateral_join=dict(
            left=values(2, 7),
            right=matches,
            expression=lit(boolean=True),
            common=dict(rel_anchor=42),
            type=algebra.JoinRel.JOIN_TYPE_LEFT,
        )
    )
    check(
        "lateral",
        root(p, lateral, "x", "y"),
        """
        SELECT * FROM (VALUES (2),(7)) t(x)
        LEFT JOIN LATERAL (SELECT y FROM (VALUES (2),(3)) u(y) WHERE y=x) v ON TRUE
    """,
    )
    p = new_plan()
    equality = scalar(p, "comparison.equal:any_any", "bool?", col(0), col(1))
    rel = Rel(
        join=dict(
            left=values(1, 2, None),
            right=values(2, 3),
            expression=equality,
            type=algebra.JoinRel.JOIN_TYPE_LEFT_MARK,
        )
    )
    root(p, rel, "x", "y")
    check(
        "mark",
        p,
        """
        SELECT x, x IN (2, 3) y FROM (VALUES (1),(2),(NULL)) t(x)
    """,
    )
    join = p.relations[0].root.input.join
    join.type = algebra.JoinRel.JOIN_TYPE_LEFT_SINGLE
    check(
        "single",
        p,
        """
        SELECT x, (SELECT y FROM (VALUES (2),(3)) u(y) WHERE x=y) y FROM (VALUES (1),(2),(NULL)) t(x)
    """,
    )
    join.right.CopyFrom(values(2, 2))
    check("nonunique_single", p, error="single join matched multiple rows")


def files(check, work):
    path = work / "client's orders.parquet"
    result = run(f"COPY orders TO {quote(path)} (FORMAT parquet);")
    if result.returncode:
        raise AssertionError(result.stderr)
    source = orders()
    source.read.local_files.items.add(uri_file=str(path), parquet={})
    p = single(source, "customer", "amount", "paid")
    file = check("parquet", p, "SELECT * FROM orders", path=path)
    verify(file, "--stage", "capabilities")
    verify(file, "--stage", "authorize", error="denied.*input")
    verify(file, "--stage", "authorize", "--input", path)
    check("no_input", p, error="denied.*input")
    check("different_file", p, path=work / "other.parquet", error="denied.*URI")
    item = p.relations[0].root.input.read.local_files.items[0]
    item.uri_path_glob = str(work / "*.parquet")
    check("glob", p, path=path, error="denied.*glob")

    # The grant is valid even for an unsupported encoding. Neither stage
    # should need the file to exist.
    orc = work / "unopened.orc"
    item.uri_file = str(orc)
    item.orc.SetInParent()
    unsupported = r"^(?!.*denied).*unsupported"
    file = check("orc", p, path=orc, error=unsupported)
    verify(file, "--stage", "validate")
    verify(file, "--stage", "authorize", "--input", orc)
    verify(file, "--stage", "capabilities", error=unsupported)
    verify(file, "--input", orc, error=unsupported)
    assert not orc.exists()

    item.extension.type_url = "malformed"
    check("invalid_format_extension", p, path=orc, error="invalid Any.type_url")
    item.extension.type_url = "type.googleapis.com/example.Reader"
    file = check("format_extension", p, path=orc, error="unsupported.*denied")
    assert "opaque" in verify(file, "--stage", "validate").lower()
    verify(file, "--stage", "authorize", "--input", orc, error="denied.*opaque")

    source = orders()
    source.read.iceberg_table.direct.metadata_uri = "s3://example/metadata.json"
    iceberg = single(source, "customer", "amount", "paid")
    file = check("iceberg", iceberg, error="unsupported.*Iceberg.*denied")
    verify(file, "--stage", "validate")
    verify(file, "--stage", "capabilities", error="unsupported.*Iceberg")

    source.read.extension_table.detail.type_url = "type.googleapis.com/example.Source"
    other = single(source, "customer", "amount", "paid")
    file = check("custom_table", other, error="unsupported.*denied")
    assert "opaque" in verify(file, "--stage", "validate").lower()

    csv = work / "values.csv"
    csv.write_text('key|value\na|NA\nb|"x|y"\n')
    source = Rel(read=dict(base_schema=schema(k="string?", v="string?")))
    source.read.local_files.items.add(
        uri_file=str(csv),
        text=dict(
            field_delimiter="|",
            quote='"',
            escape='"',
            header_lines_to_skip=1,
            value_treated_as_null="NA",
            max_line_size=2048,
        ),
    )
    check(
        "text",
        single(source, "k", "v"),
        "SELECT * FROM (VALUES ('a',NULL),('b','x|y')) t(k,v)",
        path=csv,
    )
    # Later items are checked even when the backend supports one file only.
    source.read.local_files.items.add(uri_file=str(csv), text={})
    check("invalid_later_csv", single(source, "k", "v"), path=csv, error="invalid CSV")


def edge_cases(check):
    p = new_plan()
    expressions = [
        scalar(p, "arithmetic.sign:fp64", "fp64", lit(fp64=float("nan"))),
        scalar(p, "arithmetic.sign:fp64", "fp64", lit(fp64=-0.0)),
        scalar(p, "rounding.round:i64_i32", "i64?", lit(i64=2**63 - 1), lit(i32=-2)),
        scalar(p, "arithmetic.divide:i32_i32", "i32?", lit(null=typ("i32?")), lit(i32=0)),
    ]
    for micros in [-1, 253370764800999999]:
        extraction = scalar(
            p,
            "datetime.extract:req_pts",
            "i64",
            lit(precision_timestamp=dict(precision=6, value=micros)),
        )
        extraction.scalar_function.arguments.insert(0, algebra.FunctionArgument(enum="UNIX_TIME"))
        expressions.append(extraction)

    def decimal(x):
        return lit(decimal=dict(precision=18, scale=0, value=x.to_bytes(16, "little", signed=True)))

    wide = scalar(p, "arithmetic_decimal.add:dec_dec", "i32", decimal(10**18 - 1), decimal(1))
    wide.scalar_function.output_type.decimal.CopyFrom(
        Type.Decimal(precision=19, scale=0, nullability=Type.NULLABILITY_REQUIRED)
    )
    expressions.append(wide)
    project = Rel(project=dict(input=values(0), expressions=expressions, common=emit(*range(1, 8))))
    root(p, project, "n", "z", "big", "q", "before_epoch", "far_future", "widened")
    check(
        "edge_cases",
        p,
        """
        SELECT 'NaN'::DOUBLE n, '-0'::DOUBLE z, 9223372036854775800::BIGINT big,
            NULL::INTEGER q, -1::BIGINT before_epoch, 253370764800::BIGINT far_future,
            1000000000000000000::DECIMAL(19,0) widened
    """,
    )


def table_functions(check):
    p = new_plan()
    call = function(
        p, "table.generate_series:i32_i32_i32", "i32", lit(i32=5), lit(i32=0), lit(i32=-2)
    )
    call["schema"] = dict(types=[call.pop("output_type")], nullability=Type.NULLABILITY_REQUIRED)
    root(p, Rel(table_function=dict(function=call)), "v")
    check("series", p, "SELECT * FROM (VALUES (5),(3),(1)) t(v)")
    f = p.relations[0].root.input.table_function.function
    f.arguments[0].value.CopyFrom(lit(null=typ("i32?")))
    check("series_null", p, "SELECT 1 v WHERE FALSE")
    f.arguments[2].value.CopyFrom(lit(i64=1))
    check("wrong_step", p, error="incompatible column types")


def lambdas(check):
    p = new_plan()
    param = col(0)
    param.selection.lambda_parameter_reference.SetInParent()
    definition = p.named_lambdas.add(lambda_anchor=7)
    body = getattr(definition, "lambda")
    body.parameters.nullability = Type.NULLABILITY_REQUIRED
    body.parameters.types.append(typ("i32?"))
    body.body.CopyFrom(scalar(p, "arithmetic.multiply:i32_i32", "i32?", param, lit(i32=2)))
    call = Expression(
        lambda_invocation=dict(
            named_lambda=dict(lambda_reference=7), arguments=dict(fields=[col(0)])
        )
    )
    root(p, Rel(project=dict(input=values(-2, 0, 6, None), expressions=[call])), "x", "doubled")
    check("named_lambda", p, "SELECT x, x*2 AS doubled FROM (VALUES(-2),(0),(6),(NULL)) t(x)")
    # Named and inline callbacks use the same nullable i32 parameter.
    project = p.relations[0].root.input.project
    items = lit(list=dict(values=[dict(i32=4, nullable=True), dict(null=typ("i32?"))]))
    for target in [
        Expression(named_lambda_reference=dict(lambda_reference=7)),
        Expression(**{"lambda": body}),
    ]:
        transformed = scalar(p, "list.transform:list_func", "i32", items, target)
        result_type = transformed.scalar_function.output_type.list
        result_type.nullability = Type.NULLABILITY_REQUIRED
        result_type.type.CopyFrom(typ("i32?"))
        project.expressions.append(transformed)
    p.relations[0].root.names.extend(["by_name", "inline_value"])
    check(
        "list_callbacks",
        p,
        "SELECT x,x*2 AS doubled,[8,NULL] AS by_name,[8,NULL] AS inline_value FROM (VALUES(-2),(0),(6),(NULL)) t(x)",
    )
    body.body.CopyFrom(call)
    body.body.lambda_invocation.arguments.fields[0].CopyFrom(param)
    check("recursive_lambda", p, error="cyclic named lambda")


def nested_names(check):
    pair = Type(
        struct=dict(types=[typ("i32"), typ("string")], nullability=Type.NULLABILITY_REQUIRED)
    )
    source = Rel(
        read=dict(
            base_schema=dict(
                names=["payload", "a", "b"],
                struct=dict(types=[pair], nullability=Type.NULLABILITY_REQUIRED),
            ),
            virtual_table=dict(
                expressions=[
                    dict(fields=[lit(struct=dict(fields=[dict(i32=3), dict(string="test")]))])
                ]
            ),
        )
    )
    p = single(source, "payload", "count", "name")
    check("named_struct", p, "SELECT struct_pack(count := 3, name := 'test') AS payload")
    p.relations[0].root.names.pop()
    check("missing_nested_name", p, error="root.names")

    # Substrait maps compare by key and value, independent of entry order.
    def mapping(keys):
        pairs = [dict(key=dict(i32=k), value=dict(string=str(k))) for k in keys]
        return lit(map=dict(key_values=pairs))

    p = new_plan()
    eq = scalar(p, "comparison.equal:any_any", "bool", mapping([1, 2]), mapping([2, 1]))
    root(p, Rel(project=dict(input=values(0), expressions=[eq], common=emit(1))), "same_map")
    check("unordered_map", p, "SELECT TRUE AS same_map")
    key = p.relations[0].root.input.project.expressions[0].scalar_function.arguments[0].value
    key.literal.map.key_values[0].key.CopyFrom(Expression.Literal(null=typ("i32?")))
    check("null_map_key", p, error="null map key")


def remaining_forms(check):
    p = new_plan()
    source = Rel(cross=dict(left=values(1, 2), right=values(3, 4)))
    reference = "SELECT * FROM (VALUES (1,3),(1,4),(2,3),(2,4)) t(a,b)"
    check("cross", single(source, "a", "b"), reference)
    loop = Rel(
        nested_loop_join=dict(
            left=values(1, 2), right=values(3, 4), type=algebra.NestedLoopJoinRel.JOIN_TYPE_INNER
        )
    )
    check("nested_loop", single(loop, "a", "b"), reference)
    current = Expression(execution_context_variable=dict(current_date=typ("date").date))
    root(p, Rel(project=dict(input=values(1), expressions=[current], common=emit(1))), "today")
    check("per_plan", p, "SELECT current_date AS today")
    p.execution_behavior.variable_eval_mode = ExecutionBehavior.VARIABLE_EVALUATION_MODE_PER_RECORD
    check("per_record", p, error="per-plan")


def insert_orders():
    return Rel(
        write=dict(
            named_table=dict(names=["orders"]),
            table_schema=orders().read.base_schema,
            input=orders(),
            op=algebra.WriteRel.WRITE_OP_INSERT,
            output=algebra.WriteRel.OUTPUT_MODE_NO_OUTPUT,
        )
    )


def validation_only(suite):
    table = dict(names=["orders"])
    write = insert_orders()
    assert (
        single(write).SerializeToString(deterministic=True)
        == (ROOT / "assets/plans/insert-orders.substrait").read_bytes()
    )
    update = Rel(
        update=dict(
            named_table=table,
            table_schema=orders().read.base_schema,
            condition=col(2),
            transformations=[dict(column_target=0, transformation=lit(i32=0))],
        )
    )
    drop = Rel(
        ddl=dict(
            named_object=table,
            object=algebra.DdlRel.DDL_OBJECT_TABLE,
            op=algebra.DdlRel.DDL_OP_DROP,
        )
    )
    target = suite.work / "exchange.bin"
    exchange = Rel(
        exchange=dict(
            input=values(1),
            partition_count=2,
            broadcast={},
            targets=[dict(partition_id=[0, 1], uri=target.as_uri())],
        )
    )
    detail = dict(type_url="type.googleapis.com/example.Relation", value=b"\x08\x01")
    blocked = r"^(?=.*\bunsupported\b)(?=.*\bdenied\b)"
    for rel, *names in [
        (write,),
        (update, "modified"),
        (drop,),
        (exchange, "x"),
        (Rel(extension_leaf=dict(detail=detail)),),
        (Rel(extension_single=dict(input=values(1), detail=detail)),),
        (Rel(extension_multi=dict(inputs=[values(1), values(2)], detail=detail)),),
    ]:
        op = rel.WhichOneof("rel_type")
        plan = single(rel, *names)
        file = suite.check(op, plan, tables=["orders"], error=blocked)
        output = suite.validate(file, plan)
        if "opaque" in output.lower():
            suite.opaque.add(op)
        # Independent stages must report only their own finding.
        verify(file, "--stage", "capabilities", error=r"^(?!.*denied).*unsupported")
        verify(
            file, "--stage", "authorize", "--table", "orders", error=r"^(?!.*unsupported).*denied"
        )
        verify(file, "--table", "orders", error=blocked)

        malformed = single(Rel(**{op: {}}))
        invalid = r"^(?!.*denied).*invalid plan:"
        file = suite.check("empty_" + op, malformed, error=invalid)
        verify(file, "--stage", "validate", error=invalid)

    assert not target.exists(), "exchange opened its target"

    leaf = Rel(extension_leaf=dict(detail=detail))
    unresolved = single(Rel(project=dict(input=leaf, expressions=[col(0)])), "x")
    incomplete = "incomplete validation:.*extension validator"
    file = suite.check("depends_on_opaque", unresolved, error=incomplete)
    verify(file, "--stage", "validate", error=incomplete)
    root(unresolved, Rel(filter=dict(input=values(1), condition=col(0))), "x")
    file = suite.check(
        "opaque_then_broken", unresolved, error=r"invalid plan:.*relations\[1\].*boolean"
    )
    verify(file, "--stage", "validate", error=r"invalid plan:.*relations\[1\].*boolean")

    for statement in (drop, write):
        bad = single(Rel(project=dict(input=statement, expressions=[lit(i32=1)])), "x")
        suite.check("statement_as_input", bad, error="invalid plan:.*no output")

    # The first root is unsupported and its named read lacks a grant. A broken
    # later root must still be diagnosed at its own field in every stage.
    plan = single(write)
    root(plan, Rel(filter=dict(input=values(1), condition=col(0))), "x")
    error = r"invalid plan:.*relations\[1\].*boolean"
    file = suite.check("later_root", plan, error=error)
    for stage in ("validate", "capabilities", "authorize", "all"):
        verify(file, "--stage", stage, error=error)


def invalid(check):
    behavior = single(values(1), "x")
    behavior.ClearField("execution_behavior")
    check("missing_behavior", behavior, error="execution_behavior")
    x, one = col(0), lit(i32=1)
    for label, signature, output, args, error in [
        ("wrong_urn", "comparison.add:i32_i32", "i32?", [x, one], "signature"),
        ("bad_signature", "comparison.gt:i32_i32", "bool?", [x, one], "signature"),
        (
            "function_injection",
            "arithmetic.add:i32_i32); SELECT 99; --",
            "i32?",
            [x, one],
            "signature",
        ),
        ("bad_arity", "arithmetic.add:i32_i32", "i32?", [x], "arity"),
        ("bad_input", "arithmetic.add:i32_i32", "i32?", [x, lit(i64=1)], r"argument\[1\]"),
        ("bad_return", "arithmetic.add:i32_i32", "i64?", [x, one], "output_type"),
        ("bad_nullability", "arithmetic.add:i32_i32", "i32", [x, one], "output_type"),
    ]:
        p = new_plan()
        call = scalar(p, signature, output, *args)
        rel = Rel(project=dict(input=values(1), expressions=[call]))
        check(label, root(p, rel, "x", "y"), error=error)

    p = new_plan()
    test = scalar(p, "comparison.equal:any_any", "bool?", x, one)
    root(p, Rel(filter=dict(input=values(1), condition=test)), "x")
    p.extensions.append(p.extensions[0])
    check("duplicate_anchor", p, error="duplicate function anchor")
    del p.extensions[1]
    p.extensions[0].extension_function.extension_urn_reference = 9
    check("unknown_urn", p, error="unknown extension URN")
    p.ClearField("extensions")
    check("missing_anchor", p, error="unknown function reference")

    for label, expr, error in [
        ("null_type", lit(null=typ("i32")), "typed null"),
        ("range", lit(i8=128), "out of range"),
        ("bad_field", col(1), "field 1"),
        ("bad_in", Expression(singular_or_list=dict(value=x, options=[one])), "IN operand"),
        (
            "bad_cast",
            Expression(
                cast=dict(
                    input=x,
                    type=typ("i64"),
                    failure_behavior=Expression.Cast.FAILURE_BEHAVIOR_RETURN_NULL,
                )
            ),
            "cast.*null",
        ),
    ]:
        rel = Rel(project=dict(input=values(1), expressions=[expr], common=emit(1)))
        check(label, single(rel, "x"), error=error)

    p = single(values(1), "x")
    p.advanced_extensions.optimization.add(type_url="type.googleapis.com/example.Hint")
    check("ignorable_hint", p, "SELECT 1 AS x")
    p.advanced_extensions.enhancement.type_url = "type.googleapis.com/example.Mandatory"
    check("plan_enhancement", p, error="enhancement")
    p = single(values(1), "x")
    extra = p.relations.add().rel
    extra.read.CopyFrom(values(1).read)
    extra.read.common.advanced_extension.enhancement.type_url = (
        "type.googleapis.com/example.Mandatory"
    )
    check("unused_enhancement", p, error=r"relations\[1\].*enhancement")
    extra.reference.subtree_ordinal = 1
    check("unused_cycle", p, error=r"relations\[1\].*cyclic")
    extra.reference.subtree_ordinal = 2
    check("unknown_reference", p, error="reference.*range")
    extra.CopyFrom(insert_orders())
    check("unused_write", p, tables=["orders"], error=r"relations\[1\].*denied")

    bad = Rel(filter=dict(input=values(2), condition=col(0)))
    union = Rel(set=dict(op=algebra.SetRel.SET_OP_UNION_ALL, inputs=[values(1), bad]))
    check("nonboolean", single(union, "x"), error=r"set.inputs\[1\].*boolean")
    bad = Rel(cross=dict(left=values(1)))
    check("missing_child", single(bad, "x"), error="missing input relation")
    bad = Rel(project=dict(input=values(1), common=emit(2)))
    check("bad_emit", single(bad, "x"), error="emit")
    check("wrong_width", single(values(1), "x", "y"), error="root.names")
    repeated = Rel(project=dict(input=values(1), common=emit(0, 0)))
    check("ambiguous", single(repeated, "X", "x"), error="root.names")
    source = orders()
    source.read.named_table.names[0] = 'orders" UNION ALL SELECT 1, 2, true --'
    check("table_injection", single(source, "c", "a", "p"), tables=["orders"], error="denied")
    source = orders()
    source.read.base_schema.struct.types[1].CopyFrom(typ("i64?"))
    check("stale_schema", single(source, "c", "a", "p"), tables=["orders"], error="schema mismatch")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--extension", type=Path, default=EXTENSION)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="loom-plan-") as directory:
        suite = Suite(Path(directory), args.extension.resolve())
        pipeline(suite.check)
        numeric_extensions(suite.check)
        expressions(suite.check)
        analytics(suite.check)
        relations(suite.check)
        subqueries(suite.check)
        files(suite.check, suite.work)
        edge_cases(suite.check)
        table_functions(suite.check)
        lambdas(suite.check)
        nested_names(suite.check)
        remaining_forms(suite.check)
        validation_only(suite)
        invalid(suite.check)
        suite.check_branches()
        print(f"Substrait plans: {suite.passed} SQL comparisons, {suite.rejected} expected errors")


if __name__ == "__main__":
    main()
