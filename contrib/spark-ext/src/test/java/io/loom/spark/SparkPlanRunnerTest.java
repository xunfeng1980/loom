package io.loom.spark;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertSame;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import com.google.protobuf.Any;
import com.google.protobuf.ByteString;
import io.substrait.proto.JoinRel;
import io.substrait.proto.Plan;
import io.substrait.proto.PlanRel;
import io.substrait.proto.ReadRel;
import io.substrait.proto.Rel;
import io.substrait.proto.RelRoot;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.Arrays;
import java.util.Base64;
import java.util.List;
import org.apache.arrow.memory.RootAllocator;
import org.apache.spark.api.java.JavaSparkContext;
import org.apache.spark.sql.Dataset;
import org.apache.spark.sql.Row;
import org.apache.spark.sql.RowFactory;
import org.apache.spark.sql.SparkSession;
import org.apache.spark.sql.functions;
import org.apache.spark.sql.types.DataTypes;
import org.apache.spark.sql.types.StructType;
import org.junit.jupiter.api.AfterAll;
import org.junit.jupiter.api.BeforeAll;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

class SparkPlanRunnerTest {
    private static final String VIEW = "loom_input";
    private static SparkSession spark;

    private SparkPlanRunner runner;

    @TempDir
    Path tempDir;

    @BeforeAll
    static void startSpark() {
        spark = SparkSession.builder()
                .master("local[1]")
                .appName("loom-spark-plan-test")
                .config("spark.ui.enabled", "false")
                .config("spark.sql.shuffle.partitions", "1")
                .getOrCreate();
    }

    @AfterAll
    static void stopSpark() {
        if (spark != null) {
            spark.stop();
        }
    }

    @BeforeEach
    void createInput() {
        runner = new SparkPlanRunner(spark);
        input().createOrReplaceTempView(VIEW);
    }

    @Test
    void optimizedProjectFilterRoundTripMatchesSchemaRowsAndOrder() throws Exception {
        String jitView = "loom_project_filter_input";
        integerInput().createOrReplaceTempView(jitView);
        Dataset<Row> query = spark.table(jitView)
                .filter(functions.col("id").geq(2))
                .select(
                        functions.col("id"),
                        functions.lit(1).as("one"));

        SparkPlanRunner.Execution execution = runner.run(query, jitView, RunLimits.defaults());

        Plan plan = Plan.parseFrom(execution.protobuf());
        assertEquals(ReadRel.ReadTypeCase.NAMED_TABLE, leaf(plan).getReadTypeCase());
        assertEquals(jitView, leaf(plan).getNamedTable().getNames(0));
        assertNotNull(execution.arrowIpc(), execution.explain());
        assertTrue(execution.arrowIpc().length > 0);
        assertEquals(SparkPlanRunner.Provider.LOOM_JIT, execution.provider(), execution.explain());
        assertSame(execution.loom(), execution.result());
        assertTrue(execution.explain().contains("Loom JIT"));

        assertEquals(query.schema(), execution.sparkNative().schema());
        assertEquals(query.schema(), execution.loom().schema());
        List<Row> expected = query.collectAsList();
        assertEquals(expected, execution.sparkNative().collectAsList());
        assertEquals(expected, execution.loom().collectAsList());
        assertEquals(List.of(2, 3, 4), execution.loom().collectAsList().stream()
                .map(row -> row.getInt(0))
                .toList());
        assertEquals(List.of(1, 1, 1), execution.loom().collectAsList().stream()
                .map(row -> row.getInt(1))
                .toList());
    }

    @Test
    void readOnlyRoundTripPreservesRowsAndOrder() throws Exception {
        String jitView = "loom_read_only_input";
        integerInput().createOrReplaceTempView(jitView);
        Dataset<Row> query = spark.table(jitView);

        SparkPlanRunner.Execution execution = runner.run(query, jitView, RunLimits.defaults());

        assertEquals(SparkPlanRunner.Provider.LOOM_JIT, execution.provider());
        assertEquals(query.schema(), execution.sparkNative().schema());
        assertEquals(query.schema(), execution.loom().schema());
        assertEquals(query.collectAsList(), execution.sparkNative().collectAsList());
        assertEquals(query.collectAsList(), execution.loom().collectAsList());
        assertEquals(
                List.of(1, 2, 3, 4),
                execution.loom().collectAsList().stream().map(row -> row.getInt(0)).toList());
    }

    @Test
    void aggregateAndGroupedAggregateLoomResultsMatchSpark() throws Exception {
        String jitView = "loom_aggregate_input";
        integerInput().createOrReplaceTempView(jitView);
        Dataset<Row> aggregate = spark.table(jitView).agg(
                functions.sum("id").as("total"),
                functions.count("id").as("rows"));
        Dataset<Row> grouped = spark.table(jitView)
                .groupBy("id")
                .agg(functions.sum("id").as("total"))
                .sort(functions.col("id"));

        for (Dataset<Row> query : List.of(aggregate, grouped)) {
            SparkPlanRunner.Execution execution = runner.run(query, jitView, RunLimits.defaults());
            assertTrue(containsAggregate(Plan.parseFrom(execution.protobuf())));
            assertEquals(query.schema(), execution.result().schema());
            assertEquals(query.collectAsList(), execution.sparkNative().collectAsList());
            assertEquals(query.collectAsList(), execution.result().collectAsList());
            assertEquals(SparkPlanRunner.Provider.LOOM_JIT, execution.provider());
            assertEquals(query.collectAsList(), execution.loom().collectAsList());
        }
    }

    @Test
    void sortFallsBackToSparkNativeAndMatchesOrder() throws Exception {
        Dataset<Row> query = spark.table(VIEW).sort(functions.col("amount").desc());
        SparkPlanRunner.Execution execution = runner.run(query, VIEW, RunLimits.defaults());

        assertTrue(Plan.parseFrom(execution.protobuf())
                .getRelations(0)
                .getRoot()
                .getInput()
                .hasSort());
        assertNativeFallback(query, execution);
        assertEquals(query.collectAsList(), execution.result().collectAsList());
        assertEquals(
                List.of(4, 3, 2, 1),
                execution.result().collectAsList().stream().map(row -> row.getInt(0)).toList());
    }

    @Test
    void explicitJitMatchesSparkAndUnsupportedPlansDoNotFallBack() throws Exception {
        String jitView = "loom_jit_input";
        integerInput().createOrReplaceTempView(jitView);
        Dataset<Row> aggregate = spark.table(jitView).agg(functions.sum("id").as("total"));
        SparkPlanRunner.Execution execution = runner.run(
                aggregate, jitView, RunLimits.defaults(), NativeProgram.Backend.JIT);
        assertEquals(aggregate.collectAsList(), execution.loom().collectAsList());

        String unsupportedView = "loom_jit_unsupported_input";
        stringInput().createOrReplaceTempView(unsupportedView);
        Dataset<Row> unsupportedQuery = spark.table(unsupportedView);
        LoomException unsupported = assertThrows(
                LoomException.class,
                () -> runner.run(
                        unsupportedQuery,
                        unsupportedView,
                        RunLimits.defaults(),
                        NativeProgram.Backend.JIT));
        assertTrue(
                unsupported.getMessage().contains("supports only Bool/I32/I64/Fp32/Fp64"),
                unsupported.getMessage());
        assertEquals(SupportComponent.PHYSICAL_INPUT, unsupported.supportComponent());

        SparkPlanRunner.Execution fallback = runner.run(
                unsupportedQuery, unsupportedView, RunLimits.defaults(), NativeProgram.Backend.AUTO);
        assertEquals(SupportComponent.PHYSICAL_INPUT, fallback.fallbackComponent());
        assertNativeFallback(unsupportedQuery, fallback);
    }

    @Test
    void autoRequiresDefaultLimitsAndPositiveSupportFailure() throws Exception {
        String view = "loom_restricted_input";
        stringInput().createOrReplaceTempView(view);
        Dataset<Row> query = spark.table(view);
        RunLimits restricted = new RunLimits(8_388_608, 64L << 20, 1L << 20, 128L << 20, 0);
        byte[] plan = runner.toProtobuf(query, view);
        assertEquals("unsupported", assertThrows(LoomException.class,
                () -> runner.run(query, view, restricted)).code());
        assertThrows(LoomException.class, () -> runner.runLoom(plan, restricted));
        assertThrows(UnsupportedOperationException.class,
                () -> runner.run(query.limit(1), view, restricted));

        // Spark accepts the relation shape even though the L2S1 loader rejects the producer.
        Plan malformed = Plan.parseFrom(plan).toBuilder().clearVersion().build();
        LoomException load = assertThrows(LoomException.class,
                () -> runner.runLoom(malformed.toByteArray(), RunLimits.DEFAULT));
        assertTrue(load.getMessage().contains("loom_l2s1_load"), load.getMessage());
    }

    @Test
    void namedTableConversionDoesNotCollectInputBeforePreflight() {
        String view = "loom_schema_only_input";
        integerInput().createOrReplaceTempView(view);
        Dataset<Row> query = spark.table(view).agg(functions.sum("id").as("total"));
        JavaSparkContext context = JavaSparkContext.fromSparkContext(spark.sparkContext());
        String group = "loom-schema-only";
        context.setJobGroup(group, "Convert the plan without reading the input");
        try {
            runner.toProtobuf(query, view);
            assertEquals(0, context.statusTracker().getJobIdsForGroup(group).length);
        } finally {
            context.clearJobGroup();
        }
    }

    @Test
    void namedTableChecksWholeRowsAndZeroBeforePacking() {
        String view = "loom_bounded_input";
        integerInput().createOrReplaceTempView(view);
        Dataset<Row> query = spark.table(view);
        for (long bytes : List.of(0L, 3L, 15L)) {
            RunLimits limits = new RunLimits(8_388_608, bytes, 1024, 1024, 1024);
            IllegalArgumentException error = assertThrows(IllegalArgumentException.class,
                    () -> runner.run(query, view, limits));
            assertTrue(error.getMessage().contains("maxInputBytes"));
        }
        RunLimits exact = new RunLimits(8_388_608, 16, 1024, 1024, 1024);
        assertEquals(query.collectAsList(), runner.run(query, view, exact).result().collectAsList());
    }

    @Test
    void jitExecutionFailureIsNotRetriedBySparkNativeFallback() {
        String jitView = "loom_jit_failure_input";
        integerInput().createOrReplaceTempView(jitView);
        Dataset<Row> aggregate = spark.table(jitView).agg(functions.sum("id").as("total"));
        RunLimits tooFewSteps = new RunLimits(1, 64L << 20, 1L << 20, 128L << 20, 0);

        assertThrows(
                LoomException.class,
                () -> runner.run(aggregate, jitView, tooFewSteps, NativeProgram.Backend.JIT));
        assertThrows(
                LoomException.class,
                () -> runner.run(aggregate, jitView, tooFewSteps, NativeProgram.Backend.AUTO));
    }

    @Test
    void unsupportedSparkPlanUsesOriginalDatasetWithoutLoomInputCollection() {
        Dataset<Row> left = spark.table(VIEW).select("id", "amount");
        Dataset<Row> right = spark.table(VIEW).select(functions.col("id").as("right_id"));
        Dataset<Row> joined = left.join(right, functions.col("id").equalTo(functions.col("right_id")));

        SparkPlanRunner.Execution execution = runner.run(joined, VIEW, RunLimits.defaults());

        assertNativeFallback(joined, execution);
        assertEquals(SupportComponent.NORMALIZER, execution.fallbackComponent());
        assertTrue(execution.explain().contains("normalizer"));
        assertNull(execution.protobuf());
        assertEquals(joined.collectAsList(), execution.result().collectAsList());
    }

    @Test
    void emptyInputUsesJitAndMatchesSpark() {
        String emptyView = "loom_empty_input";
        integerInput().limit(0).createOrReplaceTempView(emptyView);
        Dataset<Row> query = spark.table(emptyView).select("id");

        SparkPlanRunner.Execution execution = runner.run(query, emptyView, RunLimits.defaults());

        assertEquals(SparkPlanRunner.Provider.LOOM_JIT, execution.provider());
        assertTrue(execution.result().collectAsList().isEmpty());
        assertEquals(query.collectAsList(), execution.result().collectAsList());
    }

    @Test
    void autoDoesNotFallbackOnAuthorizationOrInterpreterRequest() {
        Dataset<Row> query = spark.table(VIEW).select("id");
        assertThrows(
                IllegalArgumentException.class,
                () -> runner.run(query, "unauthorized_view", RunLimits.defaults()));
        LoomException interpreter = assertThrows(
                LoomException.class,
                () -> runner.run(
                        query, VIEW, RunLimits.defaults(), NativeProgram.Backend.INTERPRETER));
        assertEquals("backend_unavailable", interpreter.code());
    }

    @Test
    void streamPublishesFinalGlobalAggregateAndEndMetadata() throws Exception {
        String streamView = "loom_stream_input";
        integerInput().createOrReplaceTempView(streamView);
        Dataset<Row> query = spark.table(streamView).agg(functions.sum("id").as("total"));
        byte[] protobuf = runner.toProtobuf(query, streamView);
        NativeStream.Options options = new NativeStream.Options(7, 1024, 1024, 0);

        SparkPlanRunner.StreamResult result = runner.runLoomStream(
                protobuf, RunLimits.defaults(), options);

        assertEquals(1, result.windowCount());
        assertEquals(4, result.sourceRows());
        assertEquals(1, result.windows().size());
        assertEquals(0, result.windows().get(0).windowId());
        assertEquals(0, result.windows().get(0).first());
        assertEquals(4, result.windows().get(0).last());
        assertEquals(10L, result.windows().get(0).loom().collectAsList().get(0).getLong(0));
        assertTrue(result.windows().stream()
                .allMatch(window -> window.backend() == NativeProgram.Backend.JIT
                        && window.arrowIpc().length > 0));
    }

    @Test
    void cDataResultCanBeReusedAndMatchesSpark() throws Exception {
        String jitView = "loom_cdata_input";
        integerInput().createOrReplaceTempView(jitView);
        Dataset<Row> query = spark.table(jitView).filter(functions.col("id").geq(2));
        byte[] protobuf = runner.toProtobuf(query, jitView);

        try (RootAllocator allocator = new RootAllocator(Long.MAX_VALUE);
                NativeArrowBatch batch = runner.runLoomCData(protobuf, RunLimits.defaults(), allocator)) {
            Dataset<Row> first = runner.fromArrowCData(batch);
            Dataset<Row> second = runner.fromArrowCData(batch);

            assertFalse(batch.isClosed());
            assertEquals(query.schema(), first.schema());
            assertEquals(query.collectAsList(), first.collectAsList());
            assertEquals(query.collectAsList(), second.collectAsList());
        }
    }

    @Test
    void rejectsLocalFilesBeforeResolvingAnyPath() throws Exception {
        Plan source = Plan.parseFrom(runner.toProtobuf(spark.table(VIEW), VIEW));
        ReadRel read = source.getRelations(0).getRoot().getInput().getRead();
        ReadRel localRead = read.toBuilder()
                .clearNamedTable()
                .setLocalFiles(ReadRel.LocalFiles.newBuilder()
                        .addItems(ReadRel.LocalFiles.FileOrFiles.newBuilder()
                                .setUriPath("/tmp/unauthorized-loom-input.parquet")
                                .setPartitionIndex(0)
                                .setStart(0)
                                .setLength(0)))
                .build();
        Plan localPlan = replaceRootInput(
                source, Rel.newBuilder().setRead(localRead).build());

        IllegalArgumentException error = assertThrows(
                IllegalArgumentException.class,
                () -> runner.toSparkDataset(localPlan.toByteArray()));
        assertTrue(error.getMessage().contains("LocalFiles"));
    }

    @Test
    void authorizedLocalFileExecutesAndRequiresAnExactGrant() throws Exception {
        byte[] data = new byte[] {3, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0};
        Path path = tempDir.resolve("input.bin");
        Files.write(path, data);
        String uri = path.toUri().toString();
        Plan plan = localRecordPlan(uri);
        SparkPlanRunner.LocalFilePolicy policy = new SparkPlanRunner.LocalFilePolicy(
                uri,
                path,
                data.length,
                "b5c9ba865fbf8b6a96f38f11c1cbaf357bfe5ecd6ebada9c3a3a7cc54d413f2b");

        Dataset<Row> result = runner.runLoom(plan.toByteArray(), RunLimits.defaults(), policy);

        assertEquals(
                DataTypes.createStructType(List.of(
                        DataTypes.createStructField("n", DataTypes.IntegerType, false))),
                result.schema());
        assertEquals(
                List.of(RowFactory.create(3), RowFactory.create(1), RowFactory.create(2)),
                result.collectAsList());
        assertThrows(
                IllegalArgumentException.class,
                () -> runner.runLoom(plan.toByteArray(), RunLimits.defaults()));

        Plan other = localRecordPlan(tempDir.resolve("other.bin").toUri().toString());
        IllegalArgumentException denied = assertThrows(
                IllegalArgumentException.class,
                () -> runner.runLoom(other.toByteArray(), RunLimits.defaults(), policy));
        assertTrue(denied.getMessage().contains("not authorized"));
    }

    @Test
    void localFileRejectsDigestMismatchDirectoryGlobSchemeAndMultipleItems() throws Exception {
        byte[] data = new byte[] {3, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0};
        Path path = tempDir.resolve("input.bin");
        Files.write(path, data);
        String uri = path.toUri().toString();
        Plan plan = localRecordPlan(uri);
        SparkPlanRunner.LocalFilePolicy policy = new SparkPlanRunner.LocalFilePolicy(
                uri, path, data.length, "0".repeat(64));
        RunLimits zero = new RunLimits(8_388_608, 0, 1024, 1024, 1024);
        IllegalArgumentException budget = assertThrows(IllegalArgumentException.class,
                () -> runner.runLoom(plan.toByteArray(), zero, policy));
        assertTrue(budget.getMessage().contains("maxInputBytes"));
        IllegalArgumentException digest = assertThrows(
                IllegalArgumentException.class,
                () -> runner.runLoom(plan.toByteArray(), RunLimits.defaults(), policy));
        assertTrue(digest.getMessage().contains("digest"));

        Path directory = Files.createDirectory(tempDir.resolve("directory"));
        String directoryUri = directory.toUri().toString().replaceFirst("/$", "");
        SparkPlanRunner.LocalFilePolicy directoryPolicy = new SparkPlanRunner.LocalFilePolicy(
                directoryUri,
                directory,
                0,
                "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262");
        IllegalArgumentException regular = assertThrows(
                IllegalArgumentException.class,
                () -> runner.runLoom(
                        localRecordPlan(directoryUri).toByteArray(),
                        RunLimits.defaults(),
                        directoryPolicy));
        assertTrue(regular.getMessage().contains("regular file"));

        SparkPlanRunner.LocalFilePolicy validPolicy = new SparkPlanRunner.LocalFilePolicy(
                uri,
                path,
                data.length,
                "b5c9ba865fbf8b6a96f38f11c1cbaf357bfe5ecd6ebada9c3a3a7cc54d413f2b");
        for (Plan invalid : List.of(
                localRecordPlan(uri + "*.bin"),
                localRecordPlan("https://example.com/input.bin"))) {
            assertThrows(
                    IllegalArgumentException.class,
                    () -> runner.runLoom(invalid.toByteArray(), RunLimits.defaults(), validPolicy));
        }

        ReadRel read = plan.getRelations(0).getRoot().getInput().getRead();
        ReadRel.LocalFiles.FileOrFiles item = read.getLocalFiles().getItems(0);
        Plan multiple = replaceRootInput(
                plan,
                Rel.newBuilder()
                        .setRead(read.toBuilder()
                                .setLocalFiles(read.getLocalFiles().toBuilder()
                                        .addItems(item))
                                .build())
                        .build());
        assertThrows(
                IllegalArgumentException.class,
                () -> runner.runLoom(multiple.toByteArray(), RunLimits.defaults(), validPolicy));
    }

    @Test
    void rejectsUnauthorizedNamesAndPaths() throws Exception {
        Plan source = Plan.parseFrom(runner.toProtobuf(spark.table(VIEW), VIEW));
        ReadRel read = source.getRelations(0).getRoot().getInput().getRead();
        ReadRel unauthorizedRead = read.toBuilder()
                .setNamedTable(read.getNamedTable().toBuilder()
                        .clearNames()
                        .addNames("/tmp/unauthorized-loom-input"))
                .build();
        Plan unauthorizedPlan = replaceRootInput(
                source, Rel.newBuilder().setRead(unauthorizedRead).build());

        IllegalArgumentException protobufError = assertThrows(
                IllegalArgumentException.class,
                () -> runner.toSparkDataset(unauthorizedPlan.toByteArray()));
        IllegalArgumentException sparkError = assertThrows(
                IllegalArgumentException.class,
                () -> runner.toProtobuf(spark.table(VIEW), "file:/tmp/unauthorized"));

        assertTrue(protobufError.getMessage().contains("Unauthorized NamedTable"));
        assertTrue(sparkError.getMessage().contains("Unauthorized NamedTable"));
    }

    @Test
    void rejectsUnsupportedSubstraitRelations() throws Exception {
        Plan source = Plan.parseFrom(runner.toProtobuf(spark.table(VIEW), VIEW));
        Rel input = source.getRelations(0).getRoot().getInput();
        Plan joinPlan = replaceRootInput(
                source,
                Rel.newBuilder()
                        .setJoin(JoinRel.newBuilder().setLeft(input).setRight(input))
                        .build());

        UnsupportedOperationException error = assertThrows(
                UnsupportedOperationException.class,
                () -> runner.toSparkDataset(joinPlan.toByteArray()));
        assertTrue(error.getMessage().contains("JOIN"));
        assertFalse(joinPlan.getRelations(0).getRoot().getInput().hasRead());
    }

    private static Plan localRecordPlan(String uri) throws Exception {
        Plan source = Plan.parseFrom(Base64.getDecoder().decode(
                "GiMSIQocChoSDQoBbhIICgQqAhACGAI6CQoHbnVtYmVycxIBbjIWEG4qEnN1YnN0cmFpdC1sMmNvcmUvMVICCAE="));
        ReadRel read = source.getRelations(0).getRoot().getInput().getRead();
        Any recordInput = Any.newBuilder()
                .setTypeUrl("type.googleapis.com/loom.scan.v1.RecordInput")
                .setValue(ByteString.copyFrom(new byte[] {
                    0x12, 0x05, 0x0a, 0x01, 0x6e, 0x10, 0x09, 0x18, 0x02
                }))
                .build();
        ReadRel local = read.toBuilder()
                .clearNamedTable()
                .setLocalFiles(ReadRel.LocalFiles.newBuilder()
                        .addItems(ReadRel.LocalFiles.FileOrFiles.newBuilder()
                                .setUriFile(uri)
                                .setExtension(recordInput)))
                .build();
        return replaceRootInput(
                source.toBuilder().clearExpectedTypeUrls().build(),
                Rel.newBuilder().setRead(local).build());
    }

    private static void assertNativeFallback(
            Dataset<Row> query, SparkPlanRunner.Execution execution) {
        assertEquals(SparkPlanRunner.Provider.SPARK_NATIVE, execution.provider());
        assertSame(query, execution.sparkNative());
        assertSame(query, execution.result());
        assertNull(execution.loom());
        assertNull(execution.arrowIpc());
        assertFalse(execution.fallbackReason().isBlank());
        assertTrue(execution.fallbackComponent() != SupportComponent.NONE);
        assertTrue(execution.explain().contains("Spark native"));
    }

    private static Dataset<Row> input() {
        StructType schema = DataTypes.createStructType(Arrays.asList(
                DataTypes.createStructField("id", DataTypes.IntegerType, false),
                DataTypes.createStructField("amount", DataTypes.DoubleType, false)));
        List<Row> rows = Arrays.asList(
                RowFactory.create(1, 10.5),
                RowFactory.create(2, 20.0),
                RowFactory.create(3, 30.25),
                RowFactory.create(4, 40.75));
        JavaSparkContext context = JavaSparkContext.fromSparkContext(spark.sparkContext());
        return spark.createDataFrame(context.parallelize(rows, 1), schema);
    }

    private static Dataset<Row> integerInput() {
        StructType schema = DataTypes.createStructType(List.of(
                DataTypes.createStructField("id", DataTypes.IntegerType, false)));
        List<Row> rows = List.of(
                RowFactory.create(1),
                RowFactory.create(2),
                RowFactory.create(3),
                RowFactory.create(4));
        JavaSparkContext context = JavaSparkContext.fromSparkContext(spark.sparkContext());
        return spark.createDataFrame(context.parallelize(rows, 1), schema);
    }

    private static Dataset<Row> stringInput() {
        StructType schema = DataTypes.createStructType(List.of(
                DataTypes.createStructField("value", DataTypes.StringType, false)));
        List<Row> rows = List.of(RowFactory.create("unsupported"));
        JavaSparkContext context = JavaSparkContext.fromSparkContext(spark.sparkContext());
        return spark.createDataFrame(context.parallelize(rows, 1), schema);
    }

    private static boolean containsAggregate(Plan plan) {
        Rel current = plan.getRelations(0).getRoot().getInput();
        while (!current.hasRead()) {
            if (current.hasAggregate()) {
                return true;
            }
            if (current.hasProject()) {
                current = current.getProject().getInput();
            } else if (current.hasFilter()) {
                current = current.getFilter().getInput();
            } else if (current.hasSort()) {
                current = current.getSort().getInput();
            } else {
                return false;
            }
        }
        return false;
    }

    private static ReadRel leaf(Plan plan) {
        Rel current = plan.getRelations(0).getRoot().getInput();
        while (!current.hasRead()) {
            if (current.hasProject()) {
                current = current.getProject().getInput();
            } else if (current.hasFilter()) {
                current = current.getFilter().getInput();
            } else if (current.hasAggregate()) {
                current = current.getAggregate().getInput();
            } else if (current.hasSort()) {
                current = current.getSort().getInput();
            } else {
                throw new AssertionError("Unexpected relation " + current.getRelTypeCase());
            }
        }
        return current.getRead();
    }

    private static Plan replaceRootInput(Plan plan, Rel input) {
        PlanRel relation = plan.getRelations(0);
        RelRoot root = relation.getRoot();
        return plan.toBuilder()
                .setRelations(
                        0,
                        relation.toBuilder()
                                .setRoot(root.toBuilder().setInput(input))
                                .build())
                .build();
    }
}
