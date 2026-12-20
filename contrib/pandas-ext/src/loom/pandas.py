"""A deferred subset of pandas. Each operation builds standard Substrait nodes."""

from collections.abc import Callable
from dataclasses import dataclass
from functools import cached_property

from substrait import algebra_pb2 as alg

from . import _plan, runtime
from ._plan import Builder, Field, column, identifier

_DTYPES = {
    "int32": "i32",
    "Int32": "i32",
    "int32[pyarrow]": "i32",
    "int64": "i64",
    "Int64": "i64",
    "int64[pyarrow]": "i64",
    "bool": "bool",
    "boolean": "bool",
    "string": "string",
}


def read_table(name, schema):
    """Declare a named source from an ordered mapping of column names to types."""
    identifier(name)
    fields = tuple(Field(key, kind) for key, kind in schema.items())
    if any(f.kind not in _DTYPES.values() for f in fields):
        raise TypeError("Expected i32, i64, bool or string")
    return DataFrame(fields, lambda b: b.read(name, fields))


def register(connection, name, data):
    """Bind a trusted pandas DataFrame as a view. Query grants are separate."""
    import pandas as pd

    if not isinstance(data, pd.DataFrame) or not data.columns.is_unique:
        raise TypeError("Expected a pandas DataFrame with unique columns")
    if not data.index.equals(pd.RangeIndex(len(data))):
        raise ValueError("Use reset_index() before registering a labeled index")
    try:
        schema = {key: _DTYPES[str(dtype)] for key, dtype in data.dtypes.items()}
    except KeyError as exc:
        raise TypeError(
            f"Unsupported dtype {exc.args[0]}. Try convert_dtypes()"
        ) from exc
    frame = read_table(name, schema)
    connection.register(name, data)
    return frame


@dataclass(frozen=True, eq=False)
class _Predicate:
    owner: "DataFrame"
    emit: Callable

    def __bool__(self):
        raise TypeError("A deferred predicate has no Python truth value")


@dataclass(frozen=True, eq=False)
class _Column:
    owner: "DataFrame"
    index: int

    def __bool__(self):
        raise TypeError("A deferred column has no Python truth value")

    def _compare(self, name, value):
        field = self.owner._fields[self.index]
        expected = {"i32": int, "i64": int, "bool": bool, "string": str}[field.kind]
        if type(value) is not expected:
            raise TypeError(f"Expected a {field.kind} literal")
        literal = alg.Expression(literal={field.kind: value})
        return _Predicate(
            self.owner,
            lambda b: b.predicate(
                name, column(self.index), literal, nullable=field.nullable
            ),
        )

    def __eq__(self, value):
        return self._compare("equal", value)

    def __ne__(self, value):
        return self._compare("not_equal", value)

    def __gt__(self, value):
        return self._compare("gt", value)

    def __lt__(self, value):
        return self._compare("lt", value)

    def __ge__(self, value):
        return self._compare("gte", value)

    def __le__(self, value):
        return self._compare("lte", value)


@dataclass(frozen=True, eq=False)
class DataFrame:
    _fields: tuple[Field, ...]
    _emit: Callable[[Builder], alg.Rel]
    # None for unordered input, () for order already emitted by a child,
    # otherwise the requested ordering awaiting a consuming operation.
    _order: tuple[tuple[int, bool], ...] | None = None

    def __post_init__(self):
        folded = {identifier(n).casefold() for n in self.columns}
        if not 0 < len(folded) == len(self._fields) <= 1024:
            raise ValueError("Expected 1..1024 distinct column names ignoring case")

    def __bool__(self):
        raise TypeError("A deferred DataFrame has no Python truth value")

    @property
    def columns(self):
        return tuple(f.name for f in self._fields)

    def _index(self, name):
        try:
            return self.columns.index(identifier(name))
        except ValueError as exc:
            raise KeyError(name) from exc

    def __getitem__(self, key):
        if isinstance(key, str):
            return _Column(self, self._index(key))
        if isinstance(key, list):
            indices = [self._index(n) for n in key]
            fields = tuple(self._fields[i] for i in indices)

            def project(b):
                child = b.lower(self)
                mapping = indices
                expressions = []
                if b.jit:
                    expressions = [column(i) for i in indices]
                    start = len(self.columns)
                    mapping = range(start, start + len(indices))
                return alg.Rel(
                    project={
                        "input": child,
                        "expressions": expressions,
                        "common": {"emit": {"output_mapping": mapping}},
                    }
                )

            return DataFrame(fields, project, () if self._order is not None else None)
        if not isinstance(key, (_Column, _Predicate)) or key.owner is not self:
            raise ValueError("A filter must use a boolean expression from this frame")
        if isinstance(key, _Column) and self._fields[key.index].kind != "bool":
            raise TypeError("A filter requires a boolean column")

        def emit(b):
            child = b.lower(self)
            condition = column(key.index) if isinstance(key, _Column) else key.emit(b)
            return alg.Rel(filter={"input": child, "condition": condition})

        return DataFrame(self._fields, emit, () if self._order is not None else None)

    def merge(self, right, *, on=None, left_on=None, right_on=None, how="inner"):
        if how not in ("inner", "left"):
            raise ValueError("Only inner and left merges are supported")
        if on is not None:
            if left_on is not None or right_on is not None:
                raise ValueError("Use on or a left_on/right_on pair")
            left_on = right_on = on
        left_idx, right_idx = self._index(left_on), right._index(right_on)
        if self._fields[left_idx].kind != right._fields[right_idx].kind:
            raise TypeError("Merge key types must agree")
        fields = list(self._fields)
        indices = list(range(len(fields)))
        for i, f in enumerate(right._fields):
            if i == right_idx and left_on == right_on:
                continue
            fields.append(Field(f.name, f.kind, how == "left" or f.nullable))
            indices.append(len(self._fields) + i)

        def emit(b):
            lhs, rhs = b.lower(self), b.lower(right)
            # Like pandas.merge, match missing keys on both inputs.
            test = b.predicate(
                "is_not_distinct_from",
                column(left_idx),
                column(len(self._fields) + right_idx),
            )
            return alg.Rel(
                join={
                    "left": lhs,
                    "right": rhs,
                    "expression": test,
                    "type": (
                        alg.JoinRel.JOIN_TYPE_INNER
                        if how == "inner"
                        else alg.JoinRel.JOIN_TYPE_LEFT
                    ),
                    "common": {"emit": {"output_mapping": indices}},
                }
            )

        return DataFrame(tuple(fields), emit)

    def groupby(self, by, *, as_index, dropna=True):
        if as_index is not False or type(dropna) is not bool:
            raise ValueError("Use as_index=False and a boolean dropna")
        return _Group(self, self._index(by), dropna)

    def sort_values(self, by, *, ascending=True):
        keys = [by] if isinstance(by, str) else list(by)
        directions = (
            [ascending] * len(keys) if isinstance(ascending, bool) else list(ascending)
        )
        if (
            not keys
            or len(keys) != len(directions)
            or not all(type(i) is bool for i in directions)
        ):
            raise ValueError("Supply one boolean direction per sort column")
        # An explicit sort supersedes the default group-key order. Keep
        # earlier keys as tie breakers, without moving a sort past a fetch.
        order = {}
        for k, asc in zip(keys, directions):
            order.setdefault(self._index(k), asc)
        for index, asc in self._order or ():
            order.setdefault(index, asc)
        return DataFrame(self._fields, self._emit, tuple(order.items()))

    def head(self, n=5):
        if type(n) is not int or not 0 <= n < 2**63 or self._order is None:
            raise ValueError("Use a nonnegative head after sorting")
        return DataFrame(
            self._fields,
            lambda b: alg.Rel(
                fetch={"input": b.lower(self), "count_expr": {"literal": {"i64": n}}}
            ),
            (),
        )

    def explain(self):
        return _plan.describe(Builder().finish(self).relations[0].root.input)

    @cached_property
    def _jit(self):
        builder = Builder(backend="jit")
        payload = builder.finish(self).SerializeToString(deterministic=True)
        return payload, builder.binding

    @cached_property
    def _duckdb(self):
        return (
            Builder(backend="duckdb").finish(self).SerializeToString(deterministic=True)
        )

    def to_substrait(self, *, backend="jit"):
        if backend == "jit":
            return self._jit[0]
        if backend == "duckdb":
            return self._duckdb
        raise ValueError("Use jit or duckdb")

    def verify(self, *, tables=(), cli="loom", backend="jit", policy=None):
        data = self.to_substrait(backend=backend)
        if backend == "duckdb":
            if policy is not None:
                raise ValueError("JIT policy cannot be delegated to DuckDB")
            return _plan.verify(data, cli, tables)
        name, _ = self._jit[1]
        if _plan.grants(tables) != [name]:
            raise ValueError(f"JIT requires a single grant for {name}")
        return runtime._execute(
            data, None, runtime.Limits(), table=name, policy=policy, verify=True
        )

    def execute(
        self, connection=None, *, tables=(), backend=None, limits=None, policy=None
    ):
        """Bind a named DataFrame for JIT or explicitly delegate via a connection."""
        if backend is None:
            backend = "duckdb" if connection is not None else "jit"
        if backend == "duckdb":
            if (
                connection is None
                or limits is not None
                or policy is not None
                or isinstance(tables, dict)
            ):
                raise ValueError(
                    "DuckDB requires a connection and table grants, without JIT limits or policy"
                )
            return _plan.execute(
                self.to_substrait(backend="duckdb"), connection, tables
            )
        if backend != "jit" or connection is not None:
            raise ValueError("Use jit without a connection or duckdb with one")
        plan, (name, fields) = self._jit
        if not isinstance(tables, dict) or set(tables) != {name}:
            raise ValueError(
                f"JIT requires a single explicit DataFrame binding for {name}"
            )
        if limits is None:
            limits = runtime.Limits()
        # Defer reading the frame until the Rust host accepts the entire plan.
        result = runtime._execute(
            plan,
            lambda cap: _pack(tables[name], fields, cap),
            limits,
            table=name,
            policy=policy,
        )
        return runtime._pandas(result)


def _pack(data, fields, cap):
    import numpy as np
    import pandas as pd

    if not isinstance(data, pd.DataFrame) or not data.index.equals(
        pd.RangeIndex(len(data))
    ):
        raise ValueError("Expected a DataFrame with a positional index")
    if tuple(data.columns) != tuple(f.name for f in fields):
        raise ValueError("JIT input columns must match the declared names and order")
    # The NamedTable ABI uses packed little-endian rows, with no validity
    # bits. Check the entire binding and budget before allocating the copy.
    dtype = np.dtype([(f.name, "<i4" if f.kind == "i32" else "<i8") for f in fields])
    if dtype.itemsize * len(data) > cap:
        raise runtime.LoomError("input_budget exceeded")
    for f in fields:
        series = data[f.name]
        if _DTYPES.get(str(series.dtype)) != f.kind or series.hasnans:
            raise ValueError(f"Expected a non-null {f.kind} column for {f.name}")
    packed = np.empty(len(data), dtype=dtype)
    for f in fields:
        packed[f.name] = data[f.name].to_numpy(dtype=dtype[f.name])
    return packed.view("uint8")


@dataclass(frozen=True)
class _Group:
    frame: DataFrame
    index: int
    dropna: bool

    def agg(self, **named):
        if not named:
            raise ValueError("Specify at least one named aggregation")
        key = self.frame._fields[self.index]
        specs = []
        for name, pair in named.items():
            if not isinstance(pair, tuple) or len(pair) != 2:
                raise TypeError("Expected (column, aggregate)")
            source, op = pair
            index = self.frame._index(source)
            kind = self.frame._fields[index].kind
            if op == "size":
                signature, args = "aggregate_generic.count:", ()
            elif op == "count":
                signature, args = "aggregate_generic.count:any", (column(index),)
            elif op == "sum" and kind in ("i32", "i64"):
                # pandas defaults to min_count=0, even for an all-null group.
                signature, args = f"arithmetic.sum0:{kind}", (column(index),)
            else:
                raise TypeError("Supported reductions are size, count and integer sum")
            specs.append((Field(name, "i64", False), signature, args))

        def emit(b):
            child = b.lower(self.frame)
            if self.dropna and key.nullable and not b.jit:
                child = alg.Rel(
                    filter={
                        "input": child,
                        "condition": b.predicate("is_not_null", column(self.index)),
                    }
                )
            measures = []
            for output, signature, args in specs:
                if b.jit and signature.startswith("arithmetic.sum0:"):
                    # Every row is required and a group always has a row.
                    signature = signature.replace("sum0:", "sum:")
                    output = Field(output.name, "i64", True)
                measure = alg.AggregateFunction(
                    **b.call(signature, output, *args),
                    phase=alg.AGGREGATION_PHASE_INITIAL_TO_RESULT,
                )
                if not b.jit:
                    measure.invocation = (
                        alg.AggregateFunction.AGGREGATION_INVOCATION_ALL
                    )
                measures.append({"measure": measure})
            extra = {}
            if b.jit:
                extra["common"] = {"emit": {"output_mapping": range(len(measures) + 1)}}
            return alg.Rel(
                aggregate=dict(
                    input=child,
                    grouping_expressions=[column(self.index)],
                    groupings=[{"expression_references": [0]}],
                    measures=measures,
                    **extra,
                )
            )

        result = DataFrame((key, *(f for f, _, _ in specs)), emit)
        return result.sort_values(key.name)
