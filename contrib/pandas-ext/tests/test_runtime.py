"""Native execution without a DuckDB import, connection, CLI or subprocess."""

import gc
import os
import tempfile
import unittest
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from unittest.mock import patch

import loom
import loom.pandas as lp
import pandas as pd
import pyarrow as pa
from substrait.plan_pb2 import Plan

ROOT = Path(__file__).resolve().parents[3]
PLANS = ROOT / "conformance/v1/plans"
DATA = ROOT / "assets/program-distribution"
PACKETS = PLANS / "packets.substrait"
SAMPLE = DATA / "kaitai/packets.bin"


@unittest.skipUnless(
    os.environ.get("LOOM_FFI_LIBRARY"), "set LOOM_FFI_LIBRARY to the JIT cdylib"
)
class NativeHost(unittest.TestCase):
    def test_arrow_lifetime_and_no_database(self):
        with (
            patch.dict("sys.modules", {"duckdb": None}),
            patch("subprocess.Popen", side_effect=AssertionError),
        ):
            table = loom.run_arrow(PACKETS.read_bytes(), SAMPLE.read_bytes())
            df = loom.run(PACKETS, SAMPLE)
        gc.collect()
        self.assertIsInstance(table, pa.Table)
        self.assertEqual(
            table.to_pylist(), [{"column_1": 3, "column_2": 25.0, "column_3": 31}]
        )
        self.assertEqual(df.to_dict("records"), table.to_pylist())
        self.assertEqual([x.pyarrow_dtype for x in df.dtypes], table.schema.types)

    def test_single_file_dataset_without_a_database_or_cli(self):
        sample = ROOT / "assets/neware/first.loom.tar"
        with (
            patch.dict("sys.modules", {"duckdb": None}),
            patch("subprocess.Popen", side_effect=AssertionError),
        ):
            table = loom.run_arrow(sample)
            df = loom.run(str(sample))
        gc.collect()
        self.assertEqual(df.to_dict("records"), table.to_pylist())
        self.assertEqual(df[df.voltage_volt > 3.5].record_index.tolist(), [2, 3])
        self.assertEqual(df.current_ampere.tolist(), [-1.25, 0.0, 0.5])
        self.assertEqual(df.raw_nanoseconds.tolist(), [0, 250000000, 250000000])
        with self.assertRaisesRegex(ValueError, "supplies its own input"):
            loom.run(sample, DATA / "missing")
        with self.assertRaisesRegex(loom.LoomError, "policy_denied"):
            loom.run(sample, policy=loom.Policy(capabilities=()))
        with self.assertRaisesRegex(loom.LoomError, "input_budget"):
            loom.run(sample, limits=loom.Limits(max_input_bytes=1615))
        with self.assertRaisesRegex(loom.LoomError, "step_budget"):
            loom.run(sample, limits=loom.Limits(max_steps=0))
        with self.assertRaisesRegex(loom.LoomError, "backend_unavailable"):
            loom.run(sample, stream=loom.Stream())
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "same.loom.tar"
            original = sample.read_bytes()
            for bad in [original[:-1], original + b"!", original[:-1] + b"!"]:
                path.write_bytes(bad)
                with self.assertRaisesRegex(loom.LoomError, "invalid_dataset"):
                    loom.run_arrow(path)
            path.write_bytes(original)
            with ThreadPoolExecutor(4) as pool:
                for result in pool.map(loom.run_arrow, [path] * 8):
                    self.assertTrue(result.equals(table))

    def test_rebinding_and_concurrency(self):
        plan = (PLANS / "sensor.substrait").read_bytes()

        def run(n):
            return loom.run_arrow(plan, n.to_bytes(4, "little"))[2][0].as_py()

        with ThreadPoolExecutor(4) as pool:
            self.assertEqual(list(pool.map(run, range(20, 40))), list(range(20, 40)))

    def test_preflight_before_open_and_no_retry(self):
        missing = DATA / "does-not-exist"
        with self.assertRaisesRegex(loom.LoomError, "invalid_protobuf"):
            loom.run(PLANS / "truncated.substrait", missing)
        with self.assertRaisesRegex(loom.LoomError, "unexpected_input"):
            loom.run(PLANS / "nullable.substrait", missing)
        with self.assertRaisesRegex(loom.LoomError, "missing_input"):
            loom.run(PLANS / "sensor.substrait")
        with self.assertRaisesRegex(loom.LoomError, "incomplete"):
            loom.run(PLANS / "sensor.substrait", b"")
        with self.assertRaisesRegex(loom.LoomError, "input_budget"):
            loom.run(PACKETS, SAMPLE, limits=loom.Limits(max_input_bytes=45))
        with self.assertRaisesRegex(loom.LoomError, "step_budget"):
            loom.run(PACKETS, SAMPLE, limits=loom.Limits(max_steps=0))
        with self.assertRaises(loom.LoomError):
            loom.run(PACKETS, SAMPLE.read_bytes()[:-1])
        for value in (-1, True, 1 << 64, 1.0):
            with self.assertRaises(ValueError):
                loom.Limits(max_steps=value)
        self.assertEqual(loom.run(PACKETS, SAMPLE).iloc[0].tolist(), [3, 25.0, 31])

    def test_named_projection_filter_and_group(self):
        frame = lp.read_table("n", {"k": "i32", "v": "i32"})
        df = pd.DataFrame({"k": [2, 1, 2], "v": [11, 8, 20]}, dtype="int32")
        query = frame[frame["v"] > 10][["v", "k"]]
        self.assertEqual(
            Plan.FromString(query.to_substrait(backend="jit")).version.producer,
            "substrait-l2core/1",
        )
        with patch.dict("sys.modules", {"duckdb": None}):
            actual = query.execute(tables={"n": df})
            self.assertEqual(actual.values.tolist(), [[11, 2], [20, 2]])
            agg = frame.groupby("k", as_index=False).agg(
                total=("v", "sum"), rows=("v", "size")
            )
            expected = df.groupby("k", as_index=False).agg(
                total=("v", "sum"), rows=("v", "size")
            )
            pd.testing.assert_frame_equal(
                agg.execute(tables={"n": df}, backend="jit"),
                expected,
                check_dtype=False,
                check_exact=True,
            )
            self.assertEqual(
                frame.sort_values("v")
                .head(1)
                .execute(tables={"n": df})
                .values.tolist(),
                [[1, 8]],
            )

    def test_rebind_arrow_backed_frame(self):
        f = lp.read_table("x", {"a": "i32", "b": "i64"})
        df = pd.DataFrame({"a": pd.Series([42], dtype="int32"), "b": [2**53 + 1]})
        first = f.execute(tables={"x": df})
        second = f.execute(tables={"x": first})
        pd.testing.assert_frame_equal(second, first, check_exact=True)
        first.loc[0, "b"] = pd.NA
        with self.assertRaisesRegex(ValueError, "non-null i64"):
            f.execute(tables={"x": first})

    def test_wide_integer_does_not_pass_through_float(self):
        df = pd.DataFrame({"x": [2**53 + 1, -(2**63)]}, dtype="int64")
        f = lp.read_table("numbers", {"x": "i64"})
        self.assertEqual(
            f.execute(tables={"numbers": df})["x"].tolist(), df["x"].tolist()
        )

    def test_named_grants_limits_and_schema(self):
        f = lp.read_table("n", {"k": "i32", "v": "i32"})
        df = pd.DataFrame({"k": [20], "v": [11]}, dtype="int32")
        for binding in [
            {},
            {"wrong": df},
            {"n": df[["v", "k"]]},
            {"n": df.astype("int64")},
            {"n": df.astype("Int32").assign(k=pd.NA)},
        ]:
            with self.assertRaises(ValueError):
                f.execute(tables=binding)
        with self.assertRaisesRegex(loom.LoomError, "input_budget"):
            f.execute(tables={"n": df}, limits=loom.Limits(max_input_bytes=7))
        with self.assertRaises(ValueError):
            f.execute(object(), tables=["n"], backend="jit")
        with self.assertRaises(ValueError):
            f.execute(tables=["n"], backend="duckdb")
        with self.assertRaises(ValueError):
            f.execute(tables={"n": df}, backend="auto")
        other = lp.read_table("other", {"k": "i32"})
        with self.assertRaisesRegex(ValueError, "one named source"):
            f.merge(other, on="k").execute(tables={"n": df, "other": df[["k"]]})

    def test_same_plan_for_export_verification_and_execution(self):
        t = lp.read_table("n", {"k": "i32", "v": "i32"})
        q = t[t["v"] > 10][["k"]]
        df = pd.DataFrame({"k": [2, 1], "v": [12, 3]}, dtype="int32")
        payload = q.to_substrait()
        self.assertEqual(
            Plan.FromString(payload).version.producer, "substrait-l2core/1"
        )
        with patch(
            "loom.pandas.Builder.finish", side_effect=AssertionError("rebuilt plan")
        ):
            self.assertIn("JIT", q.verify(tables=["n"]))
            self.assertEqual(q.execute(tables={"n": df})["k"].tolist(), [2])
            self.assertIs(q.to_substrait(), payload)
        with self.assertRaises(ValueError):
            q.verify(tables=["unrelated"])
        with self.assertRaises(ValueError):
            lp.read_table("s", {"s": "string"}).verify(tables=["s"])
        for policy in (
            loom.Policy(columns=("k",)),
            loom.Policy(functions=()),
            loom.Policy(capabilities=("compare",)),
        ):
            with self.assertRaisesRegex(loom.LoomError, "policy_denied"):
                q.verify(tables=["n"], policy=policy)
            with self.assertRaisesRegex(loom.LoomError, "policy_denied"):
                q.execute(tables={"n": df}, policy=policy)
        self.assertEqual(
            q.execute(tables={"n": df}, policy=loom.Policy(columns=("k", "v")))[
                "k"
            ].tolist(),
            [2],
        )

    def test_stream_final_batch_and_denial(self):
        want = loom.run_arrow(PACKETS, SAMPLE)
        for n in [1, 7, 4096]:
            result = loom.run_arrow(PACKETS, SAMPLE, stream=loom.Stream(chunk_bytes=n))
            self.assertEqual(result, want)
        with self.assertRaises(loom.LoomError):
            loom.run(
                PACKETS, SAMPLE.read_bytes()[:-1], stream=loom.Stream(chunk_bytes=3)
            )
        for stream in (None, loom.Stream()):
            with self.assertRaisesRegex(loom.LoomError, "policy_denied"):
                loom.run(
                    PACKETS,
                    DATA / "missing",
                    stream=stream,
                    policy=loom.Policy(capabilities=()),
                )
            with self.assertRaisesRegex(loom.LoomError, "input_budget"):
                loom.run(
                    PACKETS,
                    SAMPLE,
                    stream=stream,
                    limits=loom.Limits(max_input_bytes=5),
                )
        with self.assertRaises(loom.LoomError):
            loom.run(PLANS / "sensor.substrait", DATA / "missing", stream=loom.Stream())
        self.assertEqual(loom.run_arrow(PACKETS, SAMPLE, stream=loom.Stream()), want)
